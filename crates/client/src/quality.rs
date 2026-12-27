use crate::{
    rules,
    video::{self, Format},
};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

pub const RESOLUTIONS: &[u32] = &[0, 720, 1080, 1440, 2160];
pub const FPS: &[u32] = &[0, 30, 60, 90, 120, 144];
pub const RATES: &[u32] = &[0, 5, 10, 15, 25, 40, 60, 80, 100];
#[derive(Debug, Copy, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Settings {
    pub height: u32,
    pub fps: u32,
    pub mbps: u32,
    pub sdr_only: bool,
    pub h264_only: bool,
}
impl Settings {
    pub fn valid(self) -> bool {
        RESOLUTIONS.contains(&self.height) && FPS.contains(&self.fps) && RATES.contains(&self.mbps)
    }
}
#[derive(Debug, Copy, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Display {
    pub width: u32,
    pub height: u32,
    pub hz: u32,
    pub dpi: u32,
    pub hdr: bool,
    pub hevc: bool,
    pub main10: bool,
    pub h264: bool,
    pub choice: Settings,
}
impl Display {
    pub fn local(choice: Settings) -> Self {
        Self::with_caps(choice, video::capabilities())
    }
    pub fn with_caps(choice: Settings, features: u32) -> Self {
        use windows_sys::Win32::{
            Graphics::Gdi::*,
            UI::{HiDpi::GetDpiForSystem, WindowsAndMessaging::*},
        };
        unsafe {
            let mut mode = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            let ok = EnumDisplaySettingsW(std::ptr::null(), ENUM_CURRENT_SETTINGS, &mut mode) != 0;
            let (width, height, hz) = if ok {
                (mode.dmPelsWidth, mode.dmPelsHeight, mode.dmDisplayFrequency)
            } else {
                (
                    GetSystemMetrics(SM_CXSCREEN) as u32,
                    GetSystemMetrics(SM_CYSCREEN) as u32,
                    60,
                )
            };
            Self {
                width,
                height,
                hz: if hz < 24 { 60 } else { hz.min(1000) },
                dpi: GetDpiForSystem().clamp(72, 768),
                hdr: features & 1 != 0,
                hevc: features & 2 != 0,
                main10: features & 4 != 0,
                h264: features & 8 != 0,
                choice,
            }
        }
    }
    pub fn valid(&self) -> bool {
        (240..=32768).contains(&self.width)
            && (144..=32768).contains(&self.height)
            && (1..=1000).contains(&self.hz)
            && (48..=768).contains(&self.dpi)
            && self.choice.valid()
    }
    fn fit(&self, aspect: f64, portrait: bool) -> u32 {
        let (long, short) = if portrait {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        };
        short.min((long as f64 / aspect).floor() as u32)
    }
}
#[derive(Clone, Copy, Debug, Default)]
pub struct Sample {
    pub tcp: bool,
    pub route_changed: bool,
    pub fps: u32,
    // Milliseconds per second spent waiting for an image at the source.
    pub capture_wait_ms: u32,
    pub receipts: usize,
    pub rtt_ms: u32,
    pub loss_per_mille: u32,
    pub blocked: bool,
    pub codec_us: u32,
    pub decode_us: u32,
    pub queued_ms: u32,
    pub relay: bool,
    pub real_kbps: u32,
    pub confirmed_kbps: u32,
    pub viewer_drop: bool,
    pub protected: bool,
    pub wire_kbps: u32,
    pub repair_per_mille: u32,
}
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    pub host: Display,
    pub viewer: Display,
    pub measured_kbps: u32,
    pub relay: bool,
}
fn lower_nonzero(a: u32, b: u32) -> u32 {
    if a == 0 {
        b
    } else if b == 0 {
        a
    } else {
        a.min(b)
    }
}
fn cost(height: u32, fps: u32, codec: u32, aspect: f64) -> u32 {
    let scale = match codec {
        video::H264 => 15_000,
        video::HDR => 12_500,
        _ => 10_500,
    };
    // Temporal redundancy means that doubling FPS needs less than twice the bitrate.
    let temporal = (fps as f64 / 60.).powf(0.74);
    ((height as f64 / 1080.).powf(1.7) * temporal * scale as f64 * (aspect * 9. / 16.).powf(0.85))
        .round() as u32
}
impl Policy {
    pub fn encoding(&self) -> u32 {
        let (h, v) = (self.host, self.viewer);
        if h.choice.h264_only || v.choice.h264_only {
            return video::H264;
        }
        if h.hdr && v.hdr && v.main10 && !h.choice.sdr_only && !v.choice.sdr_only {
            return video::HDR;
        }
        if v.hevc { video::HEVC } else { video::H264 }
    }
    pub fn ceiling(&self) -> u32 {
        let cap = lower_nonzero(self.host.choice.mbps, self.viewer.choice.mbps);
        let requested = if cap == 0 { 80_000 } else { cap * 1000 };
        // The node accepts 4 MB/s per device. Leave a quarter for the
        // transport, audio and bursts, even with a higher manual setting.
        requested.min(if self.relay { 24_000 } else { 100_000 })
    }
    fn initial_budget(&self) -> u32 {
        let initial = if self.measured_kbps == 0 {
            if self.relay { 4500 } else { 9500 }
        } else {
            self.measured_kbps
                .saturating_mul(if self.relay { 60 } else { 72 })
                / 100
        };
        initial.clamp(850, self.ceiling())
    }
    pub fn choose(&self, bitrate: u32, codec: u32, device_fps: u32, software: bool) -> Format {
        self.select(bitrate, codec, device_fps, software, false)
    }
    fn select(
        &self,
        bitrate: u32,
        codec: u32,
        device_fps: u32,
        software: bool,
        low_delay: bool,
    ) -> Format {
        let (h, v) = (self.host, self.viewer);
        // Express both orientations in short-edge pixels. A 720x1280
        // screen has the same bitrate and resolution budget as 1280x720.
        let portrait = h.height > h.width;
        let min_short = if portrait { 240 } else { 144 };
        let aspect = h.width.max(h.height) as f64 / h.width.min(h.height).max(1) as f64;
        // Even the shortest legal edge must fit the encoder's 3840 px limit.
        let aspect = aspect.min(3840. / min_short as f64);
        let hard_h = h
            .width
            .min(h.height)
            .min(2160)
            .min((3840. / aspect).floor() as u32);
        let fit = v.fit(aspect, portrait);
        let minimum = if portrait {
            240
        } else {
            144u32.max((240. / aspect).ceil() as u32)
        };
        let minimum = (minimum + 1) & !1;
        let manual_h = lower_nonzero(h.choice.height, v.choice.height);
        let manual_f = lower_nonzero(h.choice.fps, v.choice.fps);
        let max_h = if manual_h == 0 {
            hard_h.min(fit.max(minimum))
        } else {
            hard_h
        };
        let threads = if software {
            std::thread::available_parallelism().map_or(2, |n| n.get())
        } else {
            0
        };
        let max_h = if software && threads <= 4 {
            max_h.min(720)
        } else {
            max_h
        };
        let max_h = if software || !v.h264 && codec == video::H264 {
            max_h.min(1080)
        } else {
            max_h
        };
        let max_f = if software && threads <= 4 {
            30
        } else if software || !v.h264 && codec == video::H264 {
            60
        } else {
            144
        };
        let refresh = if manual_f == 0 {
            h.hz.min(v.hz).min(max_f)
        } else {
            max_f
        };
        let max_f = refresh.min(device_fps).clamp(10, 144);
        let budget = bitrate.min(self.ceiling());
        let mut best = (0u32, 0u32, 0f64);
        // Keep the original scan order, including duplicate caps and the late 270p fallback.
        let heights = [360, 480, 540, 720, 900, 1080, 1440, 1800, 2160, max_h, 270];
        let heights: &[u32] = if manual_h > 0 {
            &[manual_h.min(max_h)]
        } else if low_delay && budget < 600 {
            &heights
        } else {
            &heights[..10]
        };
        let rates: &[u32] = if manual_f > 0 {
            &[manual_f.min(max_f)]
        } else {
            &[15, 24, 30, 45, 60, 72, 90, 120, 144, max_f]
        };
        let min_f = if manual_f == 0 && low_delay {
            let floor = if budget >= cost(540, 60, codec, aspect) {
                60
            } else if budget >= cost(480, 45, codec, aspect) {
                45
            } else {
                30
            };
            floor.min(max_f)
        } else {
            0
        };

        let logical = (fit as f64 * 96. / v.dpi as f64).min(max_h as f64);
        for y in heights.iter().copied().filter(|y| *y <= max_h) {
            let resolution = (y as f64 / max_h.max(1) as f64).powf(0.95);
            let text = (y as f64 / logical.max(1.)).min(1.).powf(0.32);
            for f in rates.iter().copied().filter(|f| min_f <= *f && *f <= max_f) {
                let needed = cost(y, f, codec, aspect).max(300) as f64;
                let clarity = (budget as f64 / needed).min(1.);
                let motion =
                    (f as f64 / 60.).min(1.).powf(0.76) * (1. + f.saturating_sub(60) as f64 / 290.);
                let score = resolution * motion * text * clarity.powf(1.28);
                if score > best.2 {
                    best = (y, f, score);
                }
            }
        }
        // Enforce both codec minima after even alignment. For example, 240x145
        // rounds down to 144 lines and would otherwise yield just 238 columns.
        let y = (rules::bounded(best.0, manual_h, max_h, hard_h, 2160) & !1).max(min_short);
        let f = rules::bounded(best.1, manual_f, max_f, device_fps, 144).max(10);
        let w = ((y as f64 * aspect).round() as u32)
            .min(h.width.max(h.height))
            .clamp(240, 3840)
            & !1;
        let floor = if low_delay { 300 } else { 600 };
        // A manual cap permits extra detail in complex scenes, while both
        // endpoints and the measured network budget still bound the encoder.
        let headroom = if h.choice.mbps != 0 || v.choice.mbps != 0 {
            300
        } else if self.relay {
            220
        } else {
            145
        };
        let target = (cost(y, f, codec, aspect).saturating_mul(headroom) / 100)
            .clamp(floor, budget.max(floor));
        let (width, height) = if portrait { (y, w) } else { (w, y) };
        Format {
            width,
            height,
            fps: f,
            kbps: target,
            encoding: codec,
            engine: if software { 4 } else { 0 },
        }
    }
}

// A probe result or a busy second on its own is not a safe recovery target.
// Remember the lower of two consecutive clean, displayed rates on this path.
#[derive(Default)]
struct RelayHistory {
    previous: u32,
    proven: u32,
    age: u8,
    restoring: bool,
}
impl RelayHistory {
    fn sample(&mut self, rate: u32) {
        let sustained = self.previous.min(rate);
        self.previous = rate;
        self.age = self.age.saturating_add(1);
        if sustained >= self.proven || self.age >= 40 {
            self.proven = sustained;
            self.age = 0;
            self.restoring = false;
        }
    }
}

pub struct Adaptive {
    pub policy: Policy,
    pub protected: bool,
    pub kbps: u32,
    pub device_fps: u32,
    base_rtt: u32,
    // Last format actually running before a capacity collapse. Only that
    // previously exercised range gets a faster, still feedback-limited climb.
    recovery: u32,
    good: u8,
    bad: u8,
    slow: u8,
    quiet: u8,
    relay_hold: u8,
    relay_knee: u32,
    relay_history: RelayHistory,
    pub codec: u32,
    pub software: bool,
    pub last_change: Instant,
}
impl Adaptive {
    pub fn new(policy: Policy) -> Self {
        Self {
            protected: false,
            kbps: policy.initial_budget(),
            device_fps: 144,
            base_rtt: u32::MAX,
            recovery: 0,
            good: 0,
            bad: 0,
            slow: 0,
            quiet: 0,
            relay_hold: 0,
            relay_knee: 0,
            relay_history: RelayHistory::default(),
            codec: policy.encoding(),
            software: false,
            last_change: Instant::now(),
            policy,
        }
    }
    pub fn configure(&mut self, choice: Settings, host: bool, current: Format) -> Format {
        let before = self.policy.ceiling();
        let side = if host {
            &mut self.policy.host
        } else {
            &mut self.policy.viewer
        };
        let previous = std::mem::replace(&mut side.choice, choice);
        let rate_only = Settings {
            mbps: choice.mbps,
            ..previous
        } == choice;
        if !rate_only {
            self.codec = self.policy.encoding();
            self.software = false;
            self.device_fps = 144;
        }
        let ceiling = self.policy.ceiling();
        // Restore measured capacity only if the previous user limit was
        // binding. A network-induced cut must survive changing the setting.
        if ceiling > before && self.kbps >= before && self.bad == 0 && self.recovery == 0 {
            self.kbps = self.kbps.max(self.policy.initial_budget());
        }
        self.kbps = self.kbps.min(ceiling);
        self.recovery = self.recovery.min(ceiling);
        self.good = 0;
        let mut next = self.target();
        if rate_only {
            next.engine = current.engine;
        }
        next
    }
    pub fn target(&self) -> Format {
        self.policy.select(
            self.kbps,
            self.codec,
            self.device_fps,
            self.software,
            self.protected && !self.policy.relay,
        )
    }
    // A sustained backlog measured on the video connection itself. React
    // before the next one-second tick without repeatedly resetting the codec
    // on receipts for pictures that predate the change.
    pub fn tcp_limit(&mut self, limit: u32, current: Format) -> Option<Format> {
        if self.policy.relay
            || limit >= current.kbps * 79 / 100
            || self.last_change.elapsed()
                < Duration::from_millis(if self.recovery != 0 { 1250 } else { 470 })
        {
            return None;
        }
        let ceiling = self.policy.ceiling();
        self.recovery = self.recovery.max(current.kbps).min(ceiling);
        self.kbps = limit.clamp(300, ceiling);
        self.last_change = Instant::now();
        self.good = 0;
        self.bad = 0;
        let mut next = self.target();
        next.engine = current.engine;
        Some(next)
    }
    // The two TCP legs of an authenticated relay hide packet loss. Use
    // display-confirmed bytes and sustained queues instead of treating one
    // late packet in an entire second as evidence of a link collapse.
    fn relay_sample(
        &mut self,
        s: Sample,
        current: Format,
        drift: u32,
        overloaded: bool,
        reroute: bool,
    ) -> Option<Format> {
        let ceiling = self.policy.ceiling();
        let active = current.kbps.min(ceiling);
        let loaded = s.real_kbps >= active * 2 / 5 || s.wire_kbps >= active / 2;
        let confirmed = if self.protected {
            s.confirmed_kbps
        } else {
            s.real_kbps
        };
        let delivered = s.receipts >= 3 && confirmed > 0;
        // Low-detail desktop frames can stall on presentation or return
        // feedback in a burst, with almost no video bytes in flight. Cutting
        // the encoder budget on every such sample changes the resolution
        // and forces repeated IDRs without relieving that bottleneck.
        let light_delivery = delivered
            && s.fps >= 6
            && s.queued_ms < 400
            && drift < 130
            && s.loss_per_mille < 30
            && s.real_kbps.max(s.wire_kbps) <= 1100.min(active / 6)
            && confirmed.saturating_mul(2) >= s.real_kbps;
        let late = s.queued_ms > 50 || drift > 42;
        let stalled = s.blocked && (late || s.receipts < 3);
        // A deliberately small flight window can block capture while every
        // frame is being delivered on time. Do not count that as fresh loss.
        let severe = stalled || s.queued_ms > 120 || drift > 95
            || s.loss_per_mille >= 60 && (!delivered || late);
        let pressure = late || s.blocked && (!delivered || s.queued_ms > 30)
            || s.loss_per_mille >= 20 && (drift > 25 || !delivered);
        self.bad = if pressure {
            self.bad.saturating_add(1)
        } else {
            0
        };
        let clean = !pressure
            && !overloaded
            && s.receipts >= 2
            && s.fps > 0
            && confirmed > 0
            && s.queued_ms < 36
            && drift < 35
            && s.loss_per_mille < 20;
        let busy = confirmed >= active * 3 / 10 && s.receipts >= 4;
        self.relay_history.sample(if clean && busy && self.protected {
            confirmed.min(s.real_kbps).min(active)
        } else {
            0
        });
        self.good = if clean {
            self.good.saturating_add(1)
        } else if pressure {
            0
        } else {
            self.good.saturating_sub(1)
        };
        self.relay_hold = self.relay_hold.saturating_sub(1);
        let elapsed = self.last_change.elapsed();
        // After a cut, a long relay queue can return a whole second of
        // feedback for the previous encoder settings. Give those pictures
        // time to drain, but never delay a first cut or an ACK blackout.
        let settling = self.relay_hold != 0
            && delivered
            && elapsed < Duration::from_millis(
                u64::from(s.queued_ms.saturating_add(s.rtt_ms)).min(1800)
            );
        let cut = (severe || self.bad >= 2)
            && !settling
            && !light_delivery
            && (loaded || stalled || self.bad >= 3)
            && elapsed >= Duration::from_millis(850);
        let before = active.min(self.kbps).max(750);
        if cut {
            // A failed recovery invalidates the old high-water mark.
            // Do not keep overshooting a path whose capacity has changed.
            if self.relay_history.restoring {
                self.relay_history = RelayHistory::default();
            }
            // Use confirmed throughput only with a backlog. A quiet desktop
            // supplies a lower bound, not the capacity of the connection.
            self.recovery = self.recovery.max(active).min(ceiling);
            let mut decreased = rules::budget(before, 750, ceiling, true, false);
            if severe && confirmed > 0 && s.receipts >= 3 && loaded && late {
                decreased = decreased.min((confirmed * 84 / 100).max(before / 4).max(750));
            }
            self.kbps = decreased;
            self.good = 0;
            self.bad = 0;
            self.relay_hold = if severe { 3 } else { 2 };
            // Repeated observations at the floor often refer to one old
            // burst. They do not establish a new capacity limit at 750 kbps.
            if active > 1200 && (delivered || self.relay_knee == 0) {
                self.relay_knee = active;
            }
        } else if clean
            && self.good >= 2
            && self.relay_hold == 0
            && elapsed >= Duration::from_millis(1500)
        {
            // Sparse screens can restore a modest picture budget but cannot
            // justify another bandwidth increase without actual delivery.
            let source_limited = s.capture_wait_ms >= 400
                && s.fps <= current.fps / 3
                && confirmed.saturating_mul(2) >= s.real_kbps;
            // Once the queue has drained, use previous successful delivery
            // for a bounded recovery even if DXGI has little new to capture.
            // Do not infer capacity from an idle screen or pad the stream.
            let restore = if !s.blocked && delivered && (busy || source_limited) {
                (self.relay_history.proven * 4 / 5).min(self.recovery).min(ceiling)
            } else {
                0
            };
            let room = if busy {
                ceiling
            } else {
                // A clear static desktop benefits from a detail refresh
                // despite compressing to a tiny fraction of its target.
                self.recovery.max(self.policy.initial_budget()).clamp(10_000, 14_000).min(ceiling)
                    .max(restore)
            };
            if before < room {
                let near_limit = self.relay_knee > 0 && before >= self.relay_knee * 8 / 10;
                let gain = if near_limit {
                    22
                } else if before < 4000 {
                    90
                } else if before < 10000 {
                    52
                } else {
                    27
                };
                let normal = (before + before * gain / 100)
                    .max(if before < 1800 && !near_limit { 1900 } else { 0 })
                    .min(room);
                let fast = (before * if source_limited { 3 } else { 2 }).min(restore);
                self.relay_history.restoring |= fast > normal;
                self.kbps = normal.max(fast);
                if near_limit && before >= self.relay_knee {
                    self.relay_knee = 0;
                }
            }
        }
        if self.slow >= 3 {
            self.device_fps = match current.fps {
                121.. => 120,
                91.. => 90,
                61.. => 60,
                46.. => 45,
                31.. => 30,
                _ => 24,
            };
            self.slow = 0;
        } else if self.quiet >= 10 && self.good >= 3 && self.device_fps < 144 {
            self.device_fps = match self.device_fps {
                0..=24 => 30,
                25..=30 => 45,
                31..=45 => 60,
                46..=60 => 90,
                61..=90 => 120,
                _ => 144,
            };
            self.quiet = 0;
        }
        self.kbps = self.kbps.min(ceiling);
        let immediate = reroute || cut || current.kbps > ceiling;
        let rate_cooldown = Duration::from_millis(1600);
        if !immediate && elapsed < rate_cooldown {
            return None;
        }
        let mut next = self.target();
        next.engine = current.engine;
        let resize = next.height != current.height || next.fps != current.fps;
        let cooldown = if resize {
            Duration::from_millis(2900)
        } else {
            rate_cooldown
        };
        let meaningful = next.kbps.abs_diff(current.kbps) >= current.kbps / 10
            || (next.kbps == ceiling && current.kbps < ceiling)
            || current.kbps > ceiling;
        if (resize || meaningful)
            && (immediate || elapsed >= cooldown && (next.kbps <= current.kbps || clean))
        {
            self.last_change = Instant::now();
            self.good = 0;
            Some(next)
        } else {
            None
        }
    }
    // Called once a second. Rapid cuts on queue buildup, gradual increases on clear links.
    pub fn observe(&mut self, s: Sample, current: Format) -> Option<Format> {
        let reroute = self.policy.relay != s.relay;
        if reroute || s.route_changed {
            self.base_rtt = u32::MAX;
            self.recovery = 0;
            self.relay_hold = 0;
            self.relay_knee = 0;
            self.relay_history = RelayHistory::default();
            self.good = 0;
            self.bad = 0;
            self.policy.relay = s.relay;
        }
        self.base_rtt = self.base_rtt.min(s.rtt_ms);
        // TCP control and video have separate send windows. A late pong
        // alone is not evidence that the video socket has filled up.
        let drift = if s.tcp && !s.blocked && s.queued_ms < 45 {
            0
        } else {
            s.rtt_ms.saturating_sub(self.base_rtt)
        };
        // Sparse desktop updates can wake an idle GPU slowly without filling
        // its frame budget. Require sustained work, not just one slow frame.
        let frame_us = s.codec_us.max(s.decode_us);
        let busy = frame_us.saturating_mul(s.fps) >= 700_000;
        let overloaded = busy && frame_us > 920_000 / current.fps.max(1) || s.viewer_drop;
        self.slow = if overloaded {
            self.slow.saturating_add(1)
        } else {
            0
        };
        let faster = match self.device_fps {
            0..=24 => 30,
            25..=30 => 45,
            31..=45 => 60,
            46..=60 => 90,
            61..=90 => 120,
            _ => 144,
        };
        self.quiet = if !overloaded
            && s.fps >= current.fps / 3
            && s.receipts >= 3
            && frame_us <= 920_000 / faster
        {
            self.quiet.saturating_add(1)
        } else {
            0
        };
        if s.relay {
            return self.relay_sample(s, current, drift, overloaded, reroute);
        }
        // Recovered wireless loss is not equivalent to a growing playout
        // queue. Keep a high raw loss visible in telemetry but use delivered
        // timing, repair pressure and actual wire budget for protected video.
        let ceiling = self.policy.ceiling();
        let protected = s.protected && !s.relay;
        let loaded = s.real_kbps > current.kbps / 3 || s.wire_kbps > current.kbps / 2;
        // A capture slot also blocks while the transport is waiting for a
        // presentation receipt. This is not an independent congestion signal.
        // With small frames on an otherwise clean path, resolve the backlog
        // at the sender instead of opening a new encoder and emitting an IDR.
        let light = (protected || s.tcp && !s.blocked) && !loaded;
        let loss_pressure = if protected {
            s.repair_per_mille >= 120
                || (s.loss_per_mille >= 200 && s.queued_ms > 25)
                || s.wire_kbps > ceiling * 105 / 100
        } else {
            s.loss_per_mille >= 20
        };
        // Presentation receipts also traverse the return path. A slow
        // receipt alone is not a capacity measurement when the encoder is
        // underusing its budget and no transport pressure corroborates it.
        let isolated_delay =
            light && drift < 15 && s.loss_per_mille < 20 && s.repair_per_mille < 30;
        let queue_pressure = !isolated_delay && s.queued_ms > if protected { 50 } else { 55 };
        let congested = (s.blocked && !isolated_delay)
            || queue_pressure
            || loss_pressure
            || (drift > 35 && (!light || s.blocked));
        self.bad = if congested {
            self.bad.saturating_add(1)
        } else {
            0
        };
        let clean_loss = if protected {
            s.loss_per_mille < 130 && s.repair_per_mille < 30 && s.wire_kbps < ceiling * 85 / 100
        } else {
            s.loss_per_mille < 5
        };
        self.recovery = self.recovery.min(ceiling);
        // Keep the short recovery timer until the encoder has actually
        // adopted its restored budget, not just the estimator.
        let recovering = (protected || s.tcp) && self.kbps.min(current.kbps) < self.recovery;
        let clean = !congested
            && !s.blocked
            && s.receipts > 0
            && s.fps != 0
            && drift < 15
            && clean_loss
            && s.queued_ms < if recovering { 28 } else { 20 }
            && !overloaded;
        self.good = if clean {
            self.good.saturating_add(1)
        } else {
            0
        };
        let stable = if s.tcp && recovering {
            2
        } else if recovering {
            3
        } else {
            5
        };
        // Recovery may restore the previous target on confirmed clean frames
        // even when a static menu needs only a fraction of that target. Never
        // infer *new* capacity from such frames or insert padding traffic.
        let can_grow = self.good >= stable && (s.real_kbps > current.kbps / 3 || recovering);
        let urgent = s.queued_ms > 150 && (!light || s.blocked) && !isolated_delay
            || current.kbps > ceiling
            || s.wire_kbps > ceiling * 115 / 100;
        // After a large cut the very next snapshot can still be dominated
        // by receipts for the old format. Let that one sample drain without
        // rebuilding the encoder, unless the link is still collapsing.
        let collapsing = drift > 20 || s.loss_per_mille > 150;
        let settling =
            s.tcp && recovering && self.last_change.elapsed() < Duration::from_millis(1450)
                || recovering
                    && current.kbps <= self.recovery / 2
                    && self.last_change.elapsed() < Duration::from_millis(1500)
                    && !collapsing
                    && s.wire_kbps <= ceiling;
        let cut = !settling && congested && (!(protected || s.tcp) || self.bad >= 2 || urgent);
        if (protected || s.tcp) && cut {
            self.recovery = self.recovery.max(current.kbps).min(ceiling);
        }
        let floor = if protected || s.tcp { 300 } else { 750 };
        // A high initial probe or an earlier faster format can leave a much
        // higher theoretical budget than the encoder is currently using.
        let before = if cut {
            self.kbps.min(current.kbps)
        } else {
            self.kbps
        };
        self.kbps = rules::budget(before, floor, ceiling, cut, can_grow);
        let usable_rate =
            s.wire_kbps > 0 && (s.wire_kbps >= current.kbps / 4 || s.blocked && self.bad >= 2);
        if protected && cut && usable_rate && s.queued_ms > 150 && collapsing {
            // A link collapse leaves a backlog of interdependent pictures.
            // Shed the excess in a single reconfigure. The wire budget must
            // also leave headroom for parity, audio and input.
            let delivered = s
                .wire_kbps
                .saturating_mul(1000u32.saturating_sub(s.loss_per_mille))
                / 1000;
            self.kbps = self.kbps.min((delivered * 70 / 100).max(floor));
        } else if can_grow && recovering {
            let step = if s.tcp { self.kbps / 3 } else { self.kbps / 5 };
            self.kbps = (self.kbps + step).min(self.recovery).min(ceiling);
        }
        if self.slow >= 3 {
            self.device_fps = match current.fps {
                121.. => 120,
                91.. => 90,
                61.. => 60,
                46.. => 45,
                31.. => 30,
                _ => 24,
            };
            self.slow = 0;
        } else if self.quiet >= 10 && self.good >= stable && self.device_fps < 144 {
            self.device_fps = faster;
            self.quiet = 0;
        }
        let mut next = self.target();
        next.engine = current.engine;
        let lower =
            next.height < current.height || next.fps < current.fps || next.kbps < current.kbps;
        let format_changed = next.height != current.height || next.fps != current.fps;
        let rate_changed = next.kbps.abs_diff(current.kbps) > current.kbps / 5;
        if !format_changed && !rate_changed && self.kbps >= self.recovery {
            self.recovery = 0;
        }
        let elapsed = self.last_change.elapsed();
        let urgent = urgent || (s.blocked && !isolated_delay && (!protected || self.bad >= 2));
        let cooldown = if s.tcp && recovering {
            Duration::from_millis(1650)
        } else {
            Duration::from_secs(if lower || recovering { 3 } else { 12 })
        };
        if (format_changed || rate_changed)
            && (reroute || urgent || elapsed > cooldown)
            && (lower || self.good >= stable || reroute)
        {
            self.last_change = Instant::now();
            self.good = if recovering && !lower { stable - 1 } else { 0 };
            return Some(next);
        }
        None
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn display(h: u32, hz: u32) -> Display {
        Display {
            width: h * 16 / 9,
            height: h,
            hz,
            dpi: 96,
            hdr: true,
            hevc: true,
            main10: true,
            h264: true,
            choice: Default::default(),
        }
    }
    fn policy() -> Policy {
        Policy {
            host: display(2160, 144),
            viewer: display(1440, 90),
            measured_kbps: 90_000,
            relay: false,
        }
    }
    fn game() -> Adaptive {
        let mut p = policy();
        p.host = display(1440, 144);
        p.viewer = p.host;
        p.viewer.hdr = false;
        p.measured_kbps = 64_000;
        let mut a = Adaptive::new(p);
        a.protected = true;
        a
    }
    #[test]
    fn quick_rate_is_live_and_respects_peer_and_congestion() {
        let mut a = game();
        let mut f = a.target();
        f.engine = 1;
        let cap = |mbps| Settings {
            mbps,
            ..Default::default()
        };
        f = a.configure(cap(5), false, f);
        assert_eq!((f.kbps, f.engine), (5000, 1));
        f = a.configure(cap(25), true, f);
        assert_eq!(f.kbps, 5000);
        f = a.configure(cap(40), false, f);
        assert_eq!(f.kbps, 25000);
        f = a.configure(cap(0), true, f);
        assert_eq!(f.kbps, 40000);
        a.kbps = 3500;
        f = a.configure(cap(80), false, f);
        assert!(f.kbps <= 3500);
        a.policy.relay = true;
        a.kbps = 40000;
        assert_eq!(a.configure(cap(100), true, f).kbps, 24000);
    }
    fn menu() -> Sample {
        Sample {
            rtt_ms: 14,
            protected: true,
            fps: 37,
            receipts: 37,
            real_kbps: 204,
            wire_kbps: 291,
            codec_us: 1850,
            decode_us: 620,
            queued_ms: 4,
            ..Default::default()
        }
    }
    // Model one-second observations without sleeping or opening any devices.
    fn tick(a: &mut Adaptive, current: &mut Format, s: Sample) {
        a.last_change -= Duration::from_secs(1);
        if let Some(next) = a.observe(s, *current) {
            *current = next;
        }
    }
    #[test]
    fn tcp_control_stalls_do_not_degrade_uncongested_video() {
        let mut quality = game();
        let mut current = quality.target();
        let original = current;
        let sample = Sample {
            tcp: true,
            protected: false,
            real_kbps: original.kbps * 2 / 3,
            wire_kbps: original.kbps * 2 / 3,
            queued_ms: 8,
            ..menu()
        };
        for rtt_ms in [80, 170, 160, 130, 170, 180, 115, 160, 180, 140] {
            tick(&mut quality, &mut current, Sample { rtt_ms, ..sample });
        }
        assert_eq!(current, original);
    }
    #[test]
    fn tcp_adjusts_early_recovers_and_honors_caps() {
        let mut quality = game();
        quality.last_change -= Duration::from_secs(1);
        let original = quality.target();
        let mut current = quality.tcp_limit(5040, original).unwrap();
        assert!(current.kbps <= 5040);
        assert!(quality.tcp_limit(1000, current).is_none());
        let low = current;
        tick(
            &mut quality,
            &mut current,
            Sample {
                tcp: true,
                protected: false,
                blocked: true,
                queued_ms: 250,
                real_kbps: 5000,
                wire_kbps: 5100,
                ..menu()
            },
        );
        assert_eq!(current, low);
        for _ in 0..12 {
            let rate = current.kbps * 2 / 3;
            tick(
                &mut quality,
                &mut current,
                Sample {
                    tcp: true,
                    protected: false,
                    real_kbps: rate,
                    wire_kbps: rate,
                    ..menu()
                },
            );
            assert!(current.kbps <= original.kbps);
        }
        assert!(current.kbps > low.kbps * 2);
        current = quality.configure(
            Settings {
                mbps: 5,
                ..Default::default()
            },
            false,
            current,
        );
        assert!(current.kbps <= 5000);
        for _ in 0..20 {
            tick(
                &mut quality,
                &mut current,
                Sample {
                    tcp: true,
                    protected: false,
                    real_kbps: 4000,
                    wire_kbps: 4000,
                    ..menu()
                },
            );
            assert!(current.kbps <= 5000);
        }
    }
    #[test]
    fn idle_menu_does_not_measure_the_line_or_throttle_the_gpu() {
        let mut a = game();
        let first = a.target();
        let mut f = first;
        assert_eq!((f.height, f.fps), (1440, 144));
        for _ in 0..30 {
            tick(
                &mut a,
                &mut f,
                Sample {
                    fps: 5,
                    receipts: 5,
                    codec_us: 19_000,
                    ..menu()
                },
            );
        }
        // One delayed group on a 200 kbps screen used to collapse to 300 kbps.
        tick(
            &mut a,
            &mut f,
            Sample {
                rtt_ms: 39,
                queued_ms: 230,
                ..menu()
            },
        );
        for _ in 0..60 {
            tick(&mut a, &mut f, menu());
        }
        assert_eq!(first, f);
        assert_eq!(a.kbps, a.policy.initial_budget());
        assert_eq!(a.device_fps, 144);
    }
    #[test]
    fn delayed_receipts_alone_cannot_ratchet_down_a_quiet_picture() {
        let mut a = game();
        let mut f = a.target();
        let first = f;
        tick(&mut a, &mut f, menu());
        for _ in 0..40 {
            tick(
                &mut a,
                &mut f,
                Sample {
                    fps: 4,
                    receipts: 4,
                    queued_ms: 225,
                    ..menu()
                },
            );
        }
        assert_eq!(f, first);
        assert_eq!(a.good, 0);
    }
    #[test]
    fn short_clean_path_blocked_on_presentation_preserves_game_budget() {
        let mut a = game();
        a.policy.host = display(1080, 60);
        a.policy.viewer = a.policy.host;
        a.policy.viewer.hdr = false;
        a.codec = a.policy.encoding();
        let mut f = a.target();
        let first = f;
        tick(&mut a, &mut f, menu());
        for (rtt, queued, kbps, wire, fps) in [
            (13, 184, 137, 386, 29),
            (13, 121, 989, 1106, 10),
            (13, 1370, 444, 515, 4),
            (12, 0, 750, 796, 8),
            (12, 1098, 216, 235, 15),
            (13, 606, 774, 813, 12),
            (14, 4208, 168, 183, 6),
            (13, 7597, 273, 303, 5),
        ] {
            tick(
                &mut a,
                &mut f,
                Sample {
                    rtt_ms: rtt,
                    blocked: true,
                    queued_ms: queued,
                    real_kbps: kbps,
                    wire_kbps: wire,
                    fps,
                    receipts: if queued == 0 { 0 } else { fps as usize },
                    ..menu()
                },
            );
            assert_eq!(f, first);
        }
        assert_eq!(a.good, 0);
        assert_eq!(a.bad, 0);
        for _ in 0..3 {
            tick(
                &mut a,
                &mut f,
                Sample {
                    rtt_ms: 75,
                    loss_per_mille: 212,
                    blocked: true,
                    queued_ms: 366,
                    real_kbps: 1000,
                    wire_kbps: 1336,
                    ..menu()
                },
            );
        }
        assert!(f.kbps < first.kbps / 2);
    }
    #[test]
    fn route_switch_resets_rtt_baseline_even_without_relay() {
        let mut a = game();
        let mut f = a.target();
        let first = f;
        tick(&mut a, &mut f, menu());
        for n in 0..4 {
            tick(
                &mut a,
                &mut f,
                Sample {
                    route_changed: n == 0,
                    rtt_ms: 71,
                    real_kbps: 18_500,
                    wire_kbps: 20_000,
                    ..menu()
                },
            );
        }
        assert_eq!(f, first);
        assert_eq!(a.base_rtt, 71);
    }
    #[test]
    fn after_a_large_cut_distinguish_old_receipts_from_another_collapse() {
        let mut a = game();
        a.kbps = 7218;
        let mut f = a.target();
        tick(
            &mut a,
            &mut f,
            Sample {
                rtt_ms: 56,
                ..menu()
            },
        );
        let collapse = Sample {
            rtt_ms: 85,
            queued_ms: 301,
            wire_kbps: 2386,
            real_kbps: 1005,
            loss_per_mille: 307,
            blocked: true,
            ..menu()
        };
        tick(&mut a, &mut f, collapse);
        assert!(f.kbps < 1220 && f.kbps > 1100);
        let reduced = f;
        let settling = Sample {
            rtt_ms: 68,
            queued_ms: 153,
            wire_kbps: 1617,
            real_kbps: 786,
            loss_per_mille: 142,
            ..collapse
        };
        tick(&mut a, &mut f, settling);
        assert_eq!(f, reduced);
        tick(&mut a, &mut f, settling);
        assert!(f.kbps < reduced.kbps);
        let before = f;
        tick(
            &mut a,
            &mut f,
            Sample {
                wire_kbps: 600,
                ..collapse
            },
        );
        assert!(f.kbps < before.kbps);
    }
    #[test]
    fn confirmed_collapse_then_static_recovery_without_padded_traffic() {
        let mut a = game();
        let mut f = a.target();
        let first = f;
        tick(&mut a, &mut f, menu());
        let congested = Sample {
            queued_ms: 320,
            loss_per_mille: 250,
            rtt_ms: 82,
            blocked: true,
            fps: 6,
            receipts: 5,
            real_kbps: 1420,
            wire_kbps: 2100,
            ..menu()
        };
        tick(&mut a, &mut f, congested);
        assert!(f.kbps > first.kbps / 2);
        tick(&mut a, &mut f, congested);
        assert!(f.kbps < 1200 && f.height <= 540, "{f:?}");
        let low = f;
        for _ in 0..12 {
            tick(
                &mut a,
                &mut f,
                Sample {
                    fps: 0,
                    receipts: 0,
                    real_kbps: 0,
                    wire_kbps: 0,
                    ..menu()
                },
            );
        }
        assert_eq!(f, low);
        for _ in 0..24 {
            tick(&mut a, &mut f, menu());
            assert!(f.kbps <= first.kbps);
        }
        assert_eq!((f.height, f.fps), (first.height, first.fps), "{f:?}");
        assert!(f.kbps >= first.kbps * 8 / 10, "{f:?}");
    }
    #[test]
    fn light_content_never_assumes_capacity_missing_from_the_probe() {
        let mut a = game();
        a.policy.measured_kbps = 900;
        a.kbps = 495;
        let mut f = a.target();
        let first = f;
        for _ in 0..90 {
            tick(
                &mut a,
                &mut f,
                Sample {
                    real_kbps: 95,
                    wire_kbps: 136,
                    fps: 8,
                    receipts: 8,
                    ..menu()
                },
            );
        }
        assert_eq!(f, first);
        assert_eq!(a.kbps, 495);
    }
    #[test]
    fn sustained_codec_load_can_still_cut_and_restore_fps() {
        let mut a = game();
        a.policy.viewer.choice.fps = 60;
        let mut f = a.target();
        for _ in 0..4 {
            tick(
                &mut a,
                &mut f,
                Sample {
                    fps: 41,
                    receipts: 41,
                    codec_us: 22_000,
                    ..menu()
                },
            );
        }
        assert_eq!(f.fps, 45);
        for _ in 0..12 {
            tick(&mut a, &mut f, menu());
        }
        assert_eq!(f.fps, 60);
    }
    #[test]
    fn screen_limit_and_gaming() {
        let mut p = policy();
        let high = Adaptive::new(p).target();
        assert_eq!(
            (high.height, high.fps, high.encoding),
            (1440, 90, video::HDR)
        );
        p.viewer.hdr = false;
        p.measured_kbps = 3_000;
        let low = Adaptive::new(p).target();
        assert!(low.height < high.height && low.kbps <= 2160 && low.encoding == video::HEVC);
        p.viewer.choice.height = 2160;
        p.viewer.choice.fps = 60;
        let manual = Adaptive::new(p).target();
        assert_eq!((manual.width, manual.height, manual.fps), (3840, 2160, 60));
    }
    #[test]
    fn odd_and_extreme_displays_always_select_a_legal_format() {
        let mut p = policy();
        for (width, height) in [
            (240, 144),
            (240, 145),
            (240, 239),
            (241, 241),
            (241, 321),
            (32768, 144),
            (240, 32768),
            (32768, 32768),
        ] {
            p.host.width = width;
            p.host.height = height;
            p.viewer = p.host;
            for manual in [0, 720, 2160] {
                p.viewer.choice.height = manual;
                assert!(p.host.valid() && p.viewer.valid());
                for (budget, cap, software, low_delay) in [
                    (300, 30, true, true),
                    (9500, 144, false, false),
                    (0, 0, false, true),
                ] {
                    let f = p.select(budget, video::H264, cap, software, low_delay);
                    assert!(f.validate().is_ok(), "{width}x{height} -> {f:?}");
                    assert!(f.width <= width && f.height <= height);
                    if (width, height) == (240, 145) {
                        assert_eq!((f.width, f.height), (240, 144));
                    }
                }
            }
        }
    }
    #[test]
    fn horizontal_and_vertical_budgets() {
        let mut p = policy();
        p.viewer = display(2160, 144);
        for (w, h) in [
            (3840, 2160),
            (3440, 1440),
            (1280, 720),
            (2560, 1600),
            (1440, 900),
            (1366, 768),
            (1920, 1080),
            (1024, 768),
            (5120, 1440),
        ] {
            for (vw, vh) in [
                (2560, 1440),
                (1920, 1080),
                (1600, 900),
                (1440, 900),
                (1920, 1200),
                (3840, 2160),
                (1920, 1280),
            ] {
                for portrait in [true, false] {
                    p.host.width = if portrait { h } else { w };
                    p.host.height = if portrait { w } else { h };
                    p.viewer.width = vw;
                    p.viewer.height = vh;
                    for scale in [96, 120, 144, 168, 192, 240] {
                        p.viewer.dpi = scale;
                        for kbps in [750, 3000, 14000, 80000] {
                            let f = p.choose(kbps, video::HEVC, 144, false);
                            assert!(f.validate().is_ok(), "{f:?}");
                            assert!(f.width <= p.host.width && f.height <= p.host.height);
                            assert!(f.width <= vw && f.height <= vh, "{vw} x {vh} -> {f:?}");
                            assert!(f.kbps <= kbps);
                            assert!(
                                (f.width as f64
                                    / f.height as f64
                                    / (p.host.width as f64 / p.host.height as f64)
                                    - 1.)
                                    .abs()
                                    < 0.012
                            );
                        }
                    }
                }
            }
        }
        p.host.width = 2160;
        p.host.height = 3840;
        p.viewer = p.host;
        p.viewer.choice.height = 2160;
        p.viewer.choice.fps = 90;
        let f = p.choose(80000, video::HEVC, 144, false);
        assert_eq!((f.width, f.height, f.fps), (2160, 3840, 90));
        assert!(Format { width: 3840, ..f }.validate().is_err());
    }
    #[test]
    fn protected_loss_is_not_a_capacity_drop() {
        let mut p = policy();
        p.measured_kbps = 10_000;
        p.viewer.hdr = false;
        let mut a = Adaptive::new(p);
        a.protected = true;
        let initial = a.target();
        let mut current = initial;
        let clean = Sample {
            fps: 60,
            receipts: 55,
            rtt_ms: 55,
            loss_per_mille: 86,
            protected: true,
            real_kbps: 3000,
            wire_kbps: 5000,
            queued_ms: 5,
            ..Default::default()
        };
        for _ in 0..6 {
            if let Some(f) = a.observe(clean, current) {
                current = f;
            }
        }
        assert!(current.height >= initial.height && current.fps >= 60);
        let pressed = Sample {
            rtt_ms: 95,
            loss_per_mille: 250,
            blocked: true,
            wire_kbps: 2100,
            queued_ms: 320,
            ..clean
        };
        current = a.observe(pressed, current).unwrap();
        let narrow = current;
        assert!(narrow.kbps < initial.kbps / 3 && narrow.fps >= 30);
        for _ in 0..20 {
            a.last_change = Instant::now() - Duration::from_secs(4);
            if let Some(f) = a.observe(clean, current) {
                current = f;
            }
        }
        assert!(current.height > narrow.height && current.fps >= 60);
        a.policy.host.choice.fps = 30;
        a.policy.viewer.choice.mbps = 5;
        assert!(a.target().kbps <= 5000 && a.target().fps == 30);
    }
    #[test]
    fn sparse_relay_with_delivered_frames_does_not_trigger_resolution_collapse(){
        let mut p=policy();
        p.host=display(1440,144);
        p.viewer=display(1080,60);
        p.viewer.hdr=false;
        p.relay=true;
        p.measured_kbps=16667;
        let mut a=Adaptive::new(p);
        a.protected=true;
        let mut f=a.target();
        assert_eq!((f.height,f.fps,f.kbps),(1080,60,10000));
        // RTT, useful payload, FPS, queue and stalls from a low-motion relay.
        // Replay with positive display receipts, then take the receipts away.
        for (rtt,kbps,fps,queue,stalls) in [
            (71,430,47,71,3),(97,371,33,154,4),(81,260,32,55,1),(117,284,30,123,2),
            (108,185,30,106,1),(90,175,34,65,2),(67,156,31,132,3),(81,117,20,272,4),
            (78,108,23,102,1),(86,114,20,144,2),(76,22,15,340,2)]{
            tick(&mut a,&mut f,Sample{relay:true,protected:false,real_kbps:kbps,
                wire_kbps:kbps+15,confirmed_kbps:kbps,receipts:fps as usize,fps,
                rtt_ms:rtt,queued_ms:queue,blocked:stalls>0,..menu()});
            assert_eq!((f.height,f.fps,f.kbps),(1080,60,10000));
        }
        tick(&mut a,&mut f,Sample{relay:true,protected:false,real_kbps:150,wire_kbps:170,
            confirmed_kbps:0,receipts:0,rtt_ms:175,blocked:true,queued_ms:320,..menu()});
        assert!(f.kbps<10000);
    }
    #[test]
    fn relay_recovers_recent_displayed_capacity_after_a_long_queue() {
        let mut p = policy();
        p.relay = true;
        p.viewer.choice = Settings { height: 1080, fps: 60, ..Default::default() };
        p.viewer.hdr = false;
        let mut a = Adaptive::new(p);
        a.protected = true;
        let mut f = a.target();
        let clear = Sample {
            relay: true, protected: false, rtt_ms: 44, receipts: 55, fps: 55,
            real_kbps: 21_000, wire_kbps: 21_010, confirmed_kbps: 20_000,
            ..menu()
        };
        for _ in 0..2 {
            tick(&mut a, &mut f, clear);
        }
        let congested = Sample {
            rtt_ms: 255, queued_ms: 1373, blocked: true, fps: 4, receipts: 4,
            real_kbps: 1608, wire_kbps: 1612, confirmed_kbps: 1310,
            ..clear
        };
        tick(&mut a, &mut f, congested);
        let reduced = f;
        assert!(reduced.kbps < 20_000);
        tick(&mut a, &mut f, congested);
        assert_eq!(f, reduced, "still receiving pre-cut pictures");
        for _ in 0..14 {
            tick(&mut a, &mut f, congested);
        }
        assert!(f.kbps <= 1500, "genuine sustained overload: {f:?}");
        let quiet = Sample {
            rtt_ms: 45, queued_ms: 2, capture_wait_ms: 770, fps: 5, receipts: 5,
            real_kbps: 350, wire_kbps: 353, confirmed_kbps: 350,
            ..clear
        };
        let low = f;
        tick(&mut a, &mut f, quiet);
        assert_eq!(f, low, "one good sample is insufficient");
        for _ in 0..6 {
            tick(&mut a, &mut f, quiet);
        }
        assert!((14_000..=16_000).contains(&f.kbps), "{f:?}");
        tick(&mut a, &mut f, congested);
        assert!(f.kbps < 14_000, "renewed congestion must cut again");
        assert_eq!(a.relay_history.proven, 0);
    }
    #[test]
    fn relay_recent_history_shortens_clean_sparse_recovery() {
        fn seconds(proven: u32) -> u32 {
            let mut p = policy();
            p.relay = true;
            p.viewer.choice = Settings { height: 1080, fps: 60, ..Default::default() };
            p.viewer.hdr = false;
            let mut a = Adaptive::new(p);
            a.protected = true;
            a.relay_history.proven = proven;
            a.kbps = 1094;
            a.recovery = 19_405;
            a.relay_knee = 1458;
            a.relay_hold = 3;
            let mut f = a.target();
            for second in 1..=20 {
                tick(&mut a, &mut f, Sample {
                    relay: true, protected: false, rtt_ms: 45, queued_ms: 2,
                    capture_wait_ms: 770, fps: 5, receipts: 5, real_kbps: 350,
                    wire_kbps: 353, confirmed_kbps: 350, ..menu()
                });
                if f.kbps >= 14_000 {
                    return second;
                }
            }
            panic!("failed to recover: {f:?}");
        }
        let (measured, unknown) = (seconds(20_000), seconds(0));
        assert_eq!((measured, unknown), (7, 13));
    }
    #[test]
    fn relay_recovery_requires_recent_consecutive_receipts_on_this_path() {
        let mut history = RelayHistory::default();
        for rate in [20_000, 0, 20_000] {
            history.sample(rate);
            assert_eq!(history.proven, 0);
        }
        history.sample(17_000);
        assert_eq!(history.proven, 17_000);
        for _ in 0..40 {
            history.sample(0);
        }
        assert_eq!(history.proven, 0);
        let mut a = game();
        a.policy.relay = true;
        a.relay_history.proven = 20_000;
        a.recovery = 24_000;
        a.kbps = 1094;
        let mut f = a.target();
        for i in 0..2 {
            tick(&mut a, &mut f, Sample {
                relay: true, route_changed: i == 0, protected: false, rtt_ms: 45,
                fps: 4, receipts: 4, confirmed_kbps: 190, capture_wait_ms: 750,
                ..menu()
            });
        }
        assert!(f.kbps < 2200);
        assert_eq!(a.relay_history.proven, 0);
    }
    #[test]
    fn relay_needs_receipts_and_recovers_after_a_low_probe() {
        let mut p = policy();
        p.relay = true;
        p.measured_kbps = 1400;
        p.viewer.hdr = false;
        p.viewer.choice = Settings {
            height: 1080,
            fps: 60,
            ..Default::default()
        };
        let mut a = Adaptive::new(p);
        a.protected = true;
        let mut f = a.target();
        for _ in 0..6 {
            let sample = Sample {
                relay: true,
                protected: false,
                receipts: 0,
                confirmed_kbps: 0,
                real_kbps: 820,
                wire_kbps: 842,
                rtt_ms: 50,
                ..menu()
            };
            tick(&mut a, &mut f, sample);
        }
        assert_eq!(f.kbps, 850);
        for i in 0..20 {
            let sample = Sample {
                relay: true,
                protected: false,
                receipts: 57,
                confirmed_kbps: f.kbps * 9 / 10,
                real_kbps: f.kbps,
                wire_kbps: f.kbps + 24,
                rtt_ms: 50 + i % 8,
                queued_ms: 10,
                ..menu()
            };
            tick(&mut a, &mut f, sample);
        }
        assert!((20_000..=24_000).contains(&f.kbps));
        assert_eq!((f.height, f.fps), (1080, 60));
        for _ in 0..2 {
            tick(
                &mut a,
                &mut f,
                Sample {
                    relay: true,
                    protected: false,
                    blocked: true,
                    queued_ms: 410,
                    confirmed_kbps: 3500,
                    real_kbps: 14000,
                    wire_kbps: 14023,
                    rtt_ms: 310,
                    ..menu()
                },
            );
        }
        assert!(f.kbps < 7000);
        assert_eq!(f.height, 1080);
    }
    #[test]
    fn pressure_and_path_switch() {
        let mut a = Adaptive::new(policy());
        let high = a.target();
        for _ in 0..5 {
            a.observe(
                Sample {
                    rtt_ms: 150,
                    loss_per_mille: 35,
                    queued_ms: 180,
                    ..Default::default()
                },
                high,
            );
        }
        assert!(a.kbps < 20000);
        a.observe(
            Sample {
                relay: true,
                ..Default::default()
            },
            high,
        );
        assert!(a.target().kbps <= 24_000);
        assert!(a.target().height <= high.height);
    }
}
