//! Bounded streaming path. Decode acknowledgements cap the number of pictures
//! in transit. If the network falls behind, skip captures before encoding;
//! never discard a reference frame that a later picture will need.
use crate::{
    model::{Guard, Metrics},
    net::{self, Route},
    playout::Clock,
    quality::{Adaptive, Policy, Sample, Settings},
    session::tcp,
    video::{self, Decoder, Encoder, Format},
};
use anyhow::{Context, Result, bail, ensure};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use iroh::endpoint::{Connection, RecvStream};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
    time::timeout,
};

const HEADER: usize = 45;
const ACK: u8 = 2;
const TAG: u8 = 0x43;
const WARM: usize = 48 * 1024;
const BLOCK: usize = 128 * 1024;
const BEAT: Duration = Duration::from_secs(1);
#[path = "media_fast.rs"]
mod fast;
#[cfg(test)]
#[path = "media_lab.rs"]
pub(crate) mod lab;
struct Frame {
    format: Format,
    sequence: u64,
    encode_us: u32,
    stamp: u64,
    key: bool,
    bytes: Bytes,
}
impl Frame {
    fn header(&self) -> Bytes {
        let mut b = BytesMut::with_capacity(HEADER);
        b.put_u8(TAG);
        b.put_u32(self.bytes.len() as u32);
        b.put_u64(self.sequence);
        b.put_u64(self.stamp);
        b.put_u32(self.encode_us);
        let f = self.format;
        b.put_u32(f.width);
        b.put_u32(f.height);
        b.put_u32(f.kbps);
        b.put_u32(f.fps);
        b.put_u8(f.encoding as u8);
        b.put_u8(f.engine as u8);
        b.put_u8(self.key as u8);
        b.put_u8(0);
        debug_assert_eq!(b.len(), HEADER);
        b.freeze()
    }
    fn parse_header(mut b: &[u8]) -> Result<(Self, usize)> {
        ensure!(b.len() == HEADER);
        ensure!(b.get_u8() == TAG);
        let len = b.get_u32() as usize;
        ensure!((1..=video::MAX_FRAME).contains(&len));
        let sequence = b.get_u64();
        let stamp = b.get_u64();
        let encode_us = b.get_u32().min(1_000_000);
        let format = Format {
            width: b.get_u32(),
            height: b.get_u32(),
            kbps: b.get_u32(),
            fps: b.get_u32(),
            encoding: b.get_u8().into(),
            engine: b.get_u8().into(),
        };
        format.validate()?;
        let key = b.get_u8() != 0;
        ensure!(b.get_u8() == 0);
        Ok((
            Self {
                format,
                sequence,
                encode_us,
                stamp,
                key,
                bytes: Bytes::new(),
            },
            len,
        ))
    }
    async fn read(rx: &mut RecvStream) -> Result<Self> {
        let mut raw = [0; HEADER];
        rx.read_exact(&mut raw).await?;
        let (mut frame, len) = Self::parse_header(&raw)?;
        let mut bytes = vec![0; len];
        rx.read_exact(&mut bytes).await?;
        frame.bytes = bytes.into();
        Ok(frame)
    }
}
pub async fn probe(conn: &Connection, host: bool) -> Result<u32> {
    // Stop the probe early on slow links. Keep the maximum transfer small
    // and let actual decode feedback refine the estimate during playback.
    let span = Duration::from_millis(1350);
    if host {
        net::media_cc::relay_video(conn);
        let mut tx = conn.open_uni().await?;
        tx.set_priority(-2)?;
        let bytes = vec![0; BLOCK];
        // The first byte establishes a distinct stream before any optional
        // probe data. Early STOP_SENDING is a normal outcome on narrow links.
        tx.write_all(&bytes[..1]).await?;
        // Include several post-handshake RTTs. A single 128 KiB block
        // mostly times slow start on a 50-100 ms relay path.
        let n = if net::path(conn).0.direct() { 4 } else { 3 };
        let _ = timeout(span, async {
            tx.write_all(&bytes[..WARM - 1]).await?;
            for _ in 0..n {
                tx.write_all(&bytes).await?;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await;
        let _ = tx.finish();
        ensure!(conn.close_reason().is_none(), "对方已断开");
        Ok(0)
    } else {
        let mut rx = conn.accept_uni().await?;
        let mut scratch = [0; 16384];
        let start = Instant::now();
        let mut warm = None;
        let mut bytes = 0;
        let read = timeout(span, async {
            while let Some(n) = rx.read(&mut scratch).await? {
                bytes += n;
                ensure!(bytes <= WARM + 4 * BLOCK);
                if bytes >= WARM && warm.is_none() {
                    warm = Some((bytes, Instant::now()));
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await;
        match read {
            Ok(result) => result?,
            Err(_) => {
                let _ = rx.stop(0u32.into());
            }
        }
        let (excluded, from) = warm
            .filter(|(prefix, _)| bytes > *prefix + 4096)
            .unwrap_or((0, start));
        let kbps = ((bytes - excluded) as u64 * 8000) / from.elapsed().as_micros().max(100) as u64;
        Ok(kbps.clamp(1, 500_000) as u32)
    }
}

#[derive(Clone, Copy, Default)]
struct Receipt {
    seq: u64,
    stamp: u64,
    decode_us: u32,
    flags: u32,
}
impl Receipt {
    fn encode(self) -> Bytes {
        let mut packet = BytesMut::with_capacity(25);
        packet.put_u8(ACK);
        packet.put_u64(self.seq);
        packet.put_u64(self.stamp);
        packet.put_u32(self.decode_us);
        packet.put_u32(self.flags);
        packet.freeze()
    }
    fn parse(mut b: &[u8]) -> Option<Self> {
        if b.len() != 25 || b.get_u8() != ACK {
            return None;
        }
        Some(Self {
            seq: b.get_u64(),
            stamp: b.get_u64(),
            decode_us: b.get_u32().min(1_000_000),
            flags: b.get_u32() & 15,
        })
    }
}
// Shorten the in-flight window before the next one-second quality sample.
// Timestamps come from the existing receipt path. No timer or codec reset.
#[derive(Default, Clone, Copy)]
struct FlightGuard {
    last: u64,
    since: u64,
    held_until: u64,
    delayed: u8,
    clear: u8,
}
impl FlightGuard {
    fn receipt(&mut self, now_us: u64, delay_ms: u32, under_pressure: bool) {
        if now_us.saturating_sub(self.last) > 400_000 {
            *self = Self::default();
        }
        self.last = now_us;
        if delay_ms >= 60 {
            self.clear = 0;
            if self.delayed == 0 {
                self.since = now_us;
            }
            self.delayed = self.delayed.saturating_add(1);
            if self.delayed >= 3 && now_us.saturating_sub(self.since) >= 80_000 && under_pressure {
                self.held_until = now_us.saturating_add(450_000);
            }
        } else {
            self.delayed = 0;
            self.clear = if delay_ms < 30 {
                self.clear.saturating_add(1)
            } else {
                0
            };
            if self.clear >= 4 {
                self.held_until = 0;
            }
        }
    }
    fn limited(&self) -> bool {
        self.held_until > self.last
    }
}
#[derive(Default)]
struct Counts {
    flight: FlightGuard,
    latest: Option<(Receipt, Instant)>,
    last_route: Route,
    presented: u32,
    bytes: u64,
    confirmed_bytes: u64,
    wire: u64,
    repairs: u32,
    stalls: u32,
    feedback: usize,
    delays: [u16; 32],
    frames: u32,
    encode_sum: u64,
    decode_sum: u64,
    decodes: u32,
    queued_ms: u32,
    blocked: bool,
    format: Option<Format>,
    flags: u32,
}
impl Counts {
    fn queue(&mut self, now: u64, delay: u32, rtt: u32, protected: bool) {
        // While switching paths, zero means unknown. Counting the whole
        // round trip as queueing would contaminate the next good sample.
        if rtt == 0 {
            return;
        }
        self.queued_ms = self.queued_ms.max(delay);
        self.delays[self.feedback % self.delays.len()] = delay.min(9999) as u16;
        self.feedback = self.feedback.saturating_add(1);
        if protected && self.last_route != Route::Probing {
            let pressure = (self.stalls >= 2 || self.repairs >= 2)
                && self.frames > 0
                && self.bytes >= u64::from(self.frames) * 1024;
            self.flight.receipt(now, delay, pressure);
        }
    }
    fn pressure(&mut self, protected: bool) -> u32 {
        if !protected {
            return self.queued_ms;
        }
        let n = self.feedback.min(self.delays.len());
        if n < 3 {
            return 0;
        }
        let (_, p, _) = self.delays[..n].select_nth_unstable((n - 1) * 3 / 4);
        u32::from(*p)
    }
}
#[cfg(test)]
mod flight_tests {
    use super::*;

    fn loaded() -> Counts {
        Counts {
            last_route: Route::V6,
            frames: 10,
            bytes: 120_000,
            stalls: 2,
            ..Default::default()
        }
    }
    #[test]
    fn sustained_queue_reacts_before_one_second_and_releases_on_clear_frames() {
        let mut c = loaded();
        for at in [0, 20, 42, 73] {
            c.queue(at * 1000, 79, 14, true);
            assert!(!c.flight.limited());
        }
        c.queue(94_000, 83, 14, true);
        assert!(c.flight.limited());
        for at in [113, 129, 146, 163] {
            c.queue(at * 1000, 12, 14, true);
        }
        assert!(!c.flight.limited());
        assert_eq!(c.feedback, 9);
    }
    #[test]
    fn relay_busy_window_releases_once_confirmed_frames_catch_up() {
        let mut c = Counts {
            last_route: Route::Relay,
            ..loaded()
        };
        for i in 1..=6 {
            c.queue(i * 20_000, 220, 50, true);
        }
        assert!(c.flight.limited());
        for i in 7..=10 {
            c.queue(i * 20_000, 12, 50, true);
        }
        assert!(!c.flight.limited());
        let mut q = Counts {
            last_route: Route::Relay,
            ..loaded()
        };
        for i in 1..=30 {
            q.queue(i * 16_000, 7, 50, true);
        }
        q.queue(500_000, 480, 50, true);
        assert_eq!(q.pressure(true), 7);
        assert!(!q.flight.limited());
    }
    #[test]
    fn probing_idle_returns_and_uncorroborated_delays_cannot_throttle() {
        for mut c in [
            Counts {
                last_route: Route::Probing,
                ..loaded()
            },
            Counts {
                last_route: Route::Relay,
                stalls: 0,
                ..loaded()
            },
            Counts {
                bytes: 5400,
                ..loaded()
            },
            Counts {
                stalls: 1,
                ..loaded()
            },
        ] {
            for tick in 1..40 {
                c.queue(tick * 20_000, 220, 14, true);
                assert!(!c.flight.limited());
            }
        }
        let mut c = loaded();
        for tick in 1..40 {
            c.queue(tick * 20_000, 220, 0, true);
        }
        assert_eq!(c.feedback, 0);
        assert_eq!(c.pressure(true), 0);
        assert!(!c.flight.limited());
    }
}
#[derive(Clone, Copy)]
enum Adjust {
    Network(Sample),
    Choice(Settings, bool),
    Key,
}
#[derive(Default)]
struct Flow {
    protected: bool,
    tcp_limit: std::sync::atomic::AtomicU32,
    // Count capture waits separately from time blocked on the send queue.
    capture_wait_us: std::sync::atomic::AtomicU32,
    counts: Mutex<Counts>,
    redraw: AtomicBool,
    refresh: Arc<tokio::sync::Notify>,
}
impl Flow {
    fn update(&self, f: impl FnOnce(&mut Counts)) {
        f(&mut self.counts.lock().unwrap_or_else(|e| e.into_inner()));
    }
}
#[derive(Clone, Copy)]
pub enum Source {
    Desktop,
    #[cfg(test)]
    Bars,
    #[cfg(test)]
    Motion,
}
impl Source {
    fn mode(self) -> u32 {
        match self {
            Self::Desktop => 0,
            #[cfg(test)]
            Self::Bars => 1,
            #[cfg(test)]
            Self::Motion => 6,
        }
    }
}

pub struct Media {
    direct_lane: Option<Arc<tcp::Link>>,
    viewer: bool,
    pub task: JoinHandle<Result<()>>,
    pub refresh_requested: Arc<tokio::sync::Notify>,
    pub clock: Clock,
    shared: Arc<Flow>,
    port: Option<fast::Port>,
    ack: watch::Sender<Receipt>,
    start: Instant,
    adjust: crossbeam_channel::Sender<Adjust>,
    prev: (u64, u64),
    last: Instant,
}
impl Drop for Media {
    fn drop(&mut self) {
        self.task.abort();
    }
}
// Called after the network task is aborted and the frame channels can close.
// Don't occupy a blocking-pool thread waiting for a stuck codec. Even after
// is_finished(), thread-local destructors can still run, so join off-runtime.
pub(crate) async fn retire(worker: thread::JoinHandle<()>) -> bool {
    timeout(Duration::from_millis(250), async move {
        while !worker.is_finished() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        tokio::task::spawn_blocking(move || worker.join().is_ok())
            .await
            .unwrap_or(false)
    })
    .await
    .unwrap_or(false)
}
impl Media {
    #[cfg(test)]
    pub fn start(conn: Connection, guard: Arc<Guard>, host: Option<Policy>, window: isize, mode: Source, hz: u32) -> Result<Self> {
        Self::start_tracked(conn, guard, host, window, mode, hz).map(|(media, _)| media)
    }
    pub fn start_tracked(
        conn: Connection,
        guard: Arc<Guard>,
        host: Option<Policy>,
        window: isize,
        source: Source,
        hz: u32,
    ) -> Result<(Self, thread::JoinHandle<()>)> {
        let stats = conn.stats();
        let direct_lane = guard.tcp.get().cloned();
        let viewer = host.is_none();
        if viewer {
            net::media_cc::viewer(&conn);
        }
        let protected = net::protected_media(conn.alpn());
        let (port, packets) = if protected {
            let (p, rx) = fast::Port::open(host.is_some());
            (Some(p), Some(rx))
        } else {
            (None, None)
        };
        let shared = Arc::new(Flow {
            protected,
            ..Flow::default()
        });
        let (ack, rx) = watch::channel(Receipt::default());
        let (adjust, changes) = crossbeam_channel::bounded(16);
        let flow = shared.clone();
        let clock = Clock::new(hz);
        let start = clock.start();
        let worker;
        let task = if let Some(policy) = host {
            let (frames, input) = mpsc::channel(1);
            let flow2 = flow.clone();
            let guard2 = guard.clone();
            let runtime = tokio::runtime::Handle::current();
            worker = thread::Builder::new()
                .name("Connect capture".into())
                .spawn(move || {
                    let _entered = runtime.enter();
                    let r = encode(policy, source, start, guard2, flow2, changes, &frames);
                    if let Err(e) = r {
                        let _ = frames.blocking_send(Err(e));
                    }
                })?;
            if let Some(inbox) = packets {
                tokio::spawn(fast::send(conn, input, rx, flow, guard, inbox))
            } else {
                tokio::spawn(send(conn, input, rx, flow, guard))
            }
        } else {
            let (frames, input) = mpsc::channel(2);
            let flow2 = flow.clone();
            let conn2 = conn.clone();
            let playout = clock.clone();
            let guard2 = guard.clone();
            let (finish, done) = tokio::sync::oneshot::channel();
            worker = thread::Builder::new()
                .name("Connect display".into())
                .spawn(move || {
                    let _ = finish.send(decode(window, conn2, guard2, flow2, input, playout));
                })?;
            tokio::spawn(async move {
                tokio::select! {
                    result=done=>result?,
                    r=async move {
                        if let Some(inbox)=packets{
                            fast::receive(conn,frames,guard,inbox).await
                        }else{
                            receive(conn,frames,guard).await
                        }
                    }=>r
                }
            })
        };
        let media = Self {
            direct_lane,
            viewer,
            clock,
            task,
            refresh_requested: shared.refresh.clone(),
            shared,
            port,
            ack,
            start,
            adjust,
            prev: (stats.sent_packets, stats.lost_packets),
            last: start,
        };
        Ok((media, worker))
    }
    pub fn packet(&self, packet: &Bytes) -> bool {
        self.port.as_ref().is_some_and(|p| p.packet(packet))
    }
    pub fn redraw(&self) {
        self.shared.redraw.store(true, Ordering::Relaxed)
    }
    pub fn configure(&self, settings: Settings, host: bool) {
        if settings.valid() {
            let _ = self.adjust.try_send(Adjust::Choice(settings, host));
        }
    }
    pub fn refresh(&self) {
        let _ = self.adjust.try_send(Adjust::Key);
    }
    // A lost display receipt should not need a new video frame to unstick
    // the flow window. Reuse the existing session heartbeat, no new timer.
    pub fn repeat_receipt(&self, conn: &Connection, guard: &Guard) {
        if self.viewer && self.shared.protected {
            let latest = self
                .shared
                .counts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .latest;
            if let Some((a, when)) = latest
                && when.elapsed() >= Duration::from_millis(100)
            {
                let _ = tcp::send(conn, guard.tcp.get(), a.encode());
            }
        }
    }
    pub fn receipt(&self, data: &[u8], rtt: u32) {
        if let Some(ack) = Receipt::parse(data) {
            let last = self.ack.borrow().seq;
            let now = self.start.elapsed().as_micros() as u64;
            if ack.seq <= last || ack.seq > last + 5000 || ack.stamp > now {
                return;
            }
            self.shared.update(|c| {
                let end = ((now - ack.stamp) / 1000).min(9999) as u32;
                let queue = end.saturating_sub(rtt + ack.decode_us / 1000 + 3);
                c.queue(now, queue, rtt, self.shared.protected);
                c.presented += u32::from(ack.flags & 9 == 9);
                if ack.flags & 8 != 0 {
                    c.decode_sum += ack.decode_us as u64;
                    c.decodes += 1;
                }
                c.flags = ack.flags;
            });
            self.ack.send_replace(ack);
        }
    }
    pub fn snapshot(&mut self, conn: &Connection, route: Route, rtt: u32) -> Metrics {
        // Repeat on path changes (including migrations within an IP family).
        if self.viewer {
            net::media_cc::viewer(conn);
        }
        let stats = conn.stats();
        let packets = stats.sent_packets.saturating_sub(self.prev.0);
        let lost = stats.lost_packets.saturating_sub(self.prev.1);
        self.prev = (stats.sent_packets, stats.lost_packets);
        // The primary connection may still carry control messages via the
        // relay. Its loss does not describe the separate TCP video socket.
        let lane =
            route.tcp_direct() || self.direct_lane.as_ref().is_some_and(|link| link.active());
        let loss = if lane {
            0
        } else {
            (lost * 1000 / packets.max(1)).min(1000) as u32
        };
        let ms = self.last.elapsed().as_millis().max(1) as u64;
        self.last = Instant::now();
        let mut c = self.shared.counts.lock().unwrap_or_else(|e| e.into_inner());
        let kbps = (c.bytes * 8 / ms) as u32;
        let denom = c.frames.max(1) as u64;
        let encode_us = (c.encode_sum / denom) as u32;
        let decode_us = (c.decode_sum / u64::from(c.decodes.max(1))) as u32;
        let fps = (c.frames as u64 * 1000 / ms) as u32;
        let protected = self.shared.protected && route.udp_direct() && !lane;
        // Both the dedicated QUIC stream and native TCP use ordered
        // video with a separate event stream and display receipt window.
        let tcp = lane;
        let relay = route == Route::Relay;
        if !self.viewer && relay && route != c.last_route {
            net::media_cc::relay_video(conn);
        }
        let pressure = c.pressure(protected || tcp || relay);
        let wire_kbps = (c.wire * 8 / ms).min(500_000) as u32;
        let m = Metrics {
            pad_status: 0,
            delivery: Some(crate::model::Delivery {
                wire_kbps,
                queue_ms: pressure,
                stalls: c.stalls,
                present_fps: (u64::from(c.presented) * 1000 / ms).min(2000) as u32,
            }),
            audio: Default::default(),
            route,
            rtt,
            loss,
            kbps,
            format: c.format,
            fps,
            encode_us,
            decode_us,
            hardware: c.flags & 2 != 0,
            hdr: c.flags & 4 != 0,
            pads: 0,
            effect: false,
        };
        let sample = Sample {
            tcp,
            route_changed: route != c.last_route,
            fps,
            capture_wait_ms: (u64::from(self.shared.capture_wait_us.swap(0, Ordering::Relaxed))
                / ms).min(1000) as u32,
            receipts: c.feedback,
            rtt_ms: rtt,
            loss_per_mille: loss,
            blocked: if relay {
                c.stalls >= 3 || (c.stalls != 0 && (pressure >= 45 || c.feedback == 0))
            } else if tcp {
                c.stalls >= 3 || (c.stalls != 0 && pressure > 45)
            } else if protected {
                c.stalls >= 2 || c.stalls != 0 && pressure > 35
            } else {
                c.blocked
            },
            codec_us: encode_us,
            decode_us,
            queued_ms: pressure,
            protected,
            wire_kbps,
            // A single late repair on an almost idle screen is not 100% loss.
            repair_per_mille: (u64::from(c.repairs) * 1000 / denom.max(12)).min(1000) as u32,
            relay: !route.direct(),
            real_kbps: kbps,
            confirmed_kbps: (c.confirmed_bytes * 8 / ms).min(500_000) as u32,
            viewer_drop: false,
        };
        // No selected path during migration means the RTT baseline is unknown.
        // Don't feed a synthetic 0 ms relay sample into bitrate control.
        if route != Route::Probing && rtt != 0 {
            let _ = self.adjust.try_send(Adjust::Network(sample));
        }
        *c = Counts {
            latest: c.latest,
            flight: if route == c.last_route {
                c.flight
            } else {
                FlightGuard::default()
            },
            last_route: route,
            format: c.format,
            flags: c.flags,
            ..Default::default()
        };
        drop(c);
        // An application-limited menu can train a delivery-rate pacer down
        // to audio speed. A later IDR then waits seconds for local pacing
        // despite flat RTT and no network loss. Change only this selected
        // direct media path, keeping standard QUIC loss and ECN control.
        if !self.viewer
            && protected
            && rtt > 0
            && loss < 15
            && fps > 0
            && let Some(f) = m.format
            && f.kbps >= 1500
            && (kbps < f.kbps / 3 && wire_kbps < f.kbps / 2
                || (sample.route_changed && net::media_cc::clean_probe(rtt, packets, lost)))
        {
            net::media_cc::Permit::selected(conn).windowed();
        }
        m
    }
}

fn encoder(
    a: &mut Adaptive,
    mode: u32,
    preferred: u32,
    stopped: impl Fn() -> bool,
) -> Result<Encoder> {
    let wanted = a.codec;
    let software = a.software;
    let hevc = a.policy.viewer.hevc;
    let mut open = |codec, engine| {
        if stopped() {
            return None;
        }
        a.codec = codec;
        a.software = engine == 4;
        let mut f = a.target();
        f.engine = engine;
        Encoder::new(f, mode)
            .ok()
            .filter(|enc| enc.format.engine != 4 || a.software)
    };
    if !software {
        // A rate update batched after a format change may carry the old software engine.
        let preferred = if preferred == 4 { 0 } else { preferred };
        let mut intel_copy = match preferred {
            0 => None,
            3 => Some(true),
            _ => Some(false), // 6 already selects the QSV copy path.
        };
        for codec in [video::HDR, video::HEVC, video::H264] {
            if codec > wanted || codec == video::HEVC && !hevc {
                continue;
            }
            if let Some(enc) = open(codec, preferred) {
                return Ok(enc);
            }
            ensure!(!stopped(), "串流已停止");
            // cv_capabilities creates a second D3D device; only probe on fallback.
            if *intel_copy.get_or_insert_with(|| video::capabilities() >> 16 == 0x8086)
                && let Some(enc) = open(codec, 6)
            {
                return Ok(enc);
            }
        }
    }
    open(video::H264, 4).context("无法访问主屏幕或启动编码器，请确认桌面已解锁")
}
fn matches_surface(a: Format, b: Format) -> bool {
    (a.width, a.height, a.encoding) == (b.width, b.height, b.encoding)
}

// A desktop update can arrive part-way through the negotiated frame period.
// Keep the existing cadence through ordinary DXGI/scheduler jitter. After a
// long idle or backpressure, discard missed slots instead of bursting frames.
fn next_capture(slot: Instant, acquired: Instant, period: Duration) -> Instant {
    (slot + period).max(acquired + period * 3 / 4)
}

// Coalesce duplicate requests without dropping the last one. Some encoders
// may return a frame already in flight before honoring a forced keyframe.
#[derive(Default)]
struct KeyRefresh {
    pending: bool,
    attempted: Option<Instant>,
}
impl KeyRefresh {
    fn issue(&mut self, now: Instant) -> bool {
        if self.pending
            && self
                .attempted
                .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(400))
        {
            self.attempted = Some(now);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod capture_timing {
    use super::*;

    #[test]
    fn coalesced_requests_wait_for_a_real_key_frame() {
        let t = Instant::now();
        let mut refresh = KeyRefresh::default();
        assert!(!refresh.issue(t));
        refresh.pending = true;
        assert!(refresh.issue(t));
        assert!(!refresh.issue(t + Duration::from_millis(399)));
        assert!(refresh.issue(t + Duration::from_millis(400)));
        refresh.pending = false;
        assert!(!refresh.issue(t + Duration::from_secs(2)));
    }

    #[test]
    fn waits_do_not_slide_each_future_frame() {
        for hz in [30, 60, 90, 120, 144] {
            let t = Instant::now();
            let period = Duration::from_nanos(1_000_000_000 / hz);
            let mut slot = t;
            for i in 0..240 {
                let arrival = slot + period * (i % 3) / 10;
                slot = next_capture(slot, arrival, period);
                assert_eq!(slot, t + period * (i + 1));
                assert!(slot >= arrival + period * 3 / 4);
            }
        }
    }

    #[test]
    fn idle_or_backpressure_never_causes_a_burst() {
        let t = Instant::now();
        let period = Duration::from_nanos(1_000_000_000 / 60);
        for late in [5, 20, 39, 230, 3600] {
            let arrival = t + Duration::from_millis(late);
            let next = next_capture(t, arrival, period);
            assert!(next >= arrival + period * 3 / 4 && next <= arrival + period);
            assert_eq!(next_capture(next, next, period), next + period);
        }
    }
}

fn encode(
    policy: Policy,
    mode: Source,
    start: Instant,
    guard: Arc<Guard>,
    flow: Arc<Flow>,
    changes: crossbeam_channel::Receiver<Adjust>,
    frames: &mpsc::Sender<Result<Frame>>,
) -> Result<()> {
    let stopped = || guard.stopped() || frames.is_closed();
    if stopped() {
        return Ok(());
    }
    let mut control = Adaptive::new(policy);
    control.protected = flow.protected;
    if flow.protected && !policy.relay && (1..1200).contains(&policy.measured_kbps) {
        // On a sub-megabit path the initial reliable probe already includes
        // retransmissions. Budget for audio and the first protected keyframe.
        control.kbps = (policy.measured_kbps * 55 / 100).max(300);
    }
    let mode = mode.mode();
    let mut enc = encoder(&mut control, mode, 0, stopped)?;
    let runtime = tokio::runtime::Handle::current();
    let mut due = Instant::now();
    let mut last = due;
    let mut key = true;
    let mut sequence = 0u64;
    let mut failures = 0u8;
    let mut refresh = KeyRefresh::default();
    let mut refine = 0u8;
    let mut empty = 0;
    while !stopped() {
        let mut request = None;

        for adjust in changes.try_iter().take(16) {
            match adjust {
                Adjust::Network(sample) => {
                    if let Some(f) = control.observe(sample, enc.format) {
                        request = Some(f)
                    }
                }
                Adjust::Choice(s, host) => {
                    request = Some(control.configure(s, host, enc.format));
                }
                Adjust::Key => refresh.pending = true,
            }
        }
        if request.is_none() && guard.tcp.get().is_some_and(|link| link.active()) {
            let limit = flow.tcp_limit.swap(0, Ordering::AcqRel);
            if limit != 0 {
                request = control.tcp_limit(limit, enc.format);
            }
        }
        if let Some(new) = request {
            let old = enc.format;
            if new.kbps > old.kbps && new.kbps >= 2500 {
                refine = 5;
            } else if new.kbps < old.kbps {
                refine = 0;
            }
            if old != new
                && matches_surface(old, new)
                && old.fps == new.fps
                && matches!(old.engine, 1 | 2)
                && enc.rate(new.kbps).is_ok()
            {
                if old.engine == 1 {
                    key = true;
                    empty = 0;
                    // Request a key at the next slot, not an extra capture.
                    due = due.max(Instant::now());
                }
            } else if old != new || old.engine == 4 && !control.software {
                // A batched rate update can restore every old field after a software reset.
                drop(enc);
                enc = encoder(&mut control, mode, new.engine, stopped)?;
                // Anchor a changed cadence to output, never to each new request.
                if old.fps != enc.format.fps && sequence != 0 {
                    due = last + Duration::from_nanos(1_000_000_000 / u64::from(enc.format.fps));
                }
                due = due.max(Instant::now());
                key = true;
                empty = 0;
            }
        }
        if let Some(wait) = due.checked_duration_since(Instant::now())
            && !wait.is_zero()
        {
            thread::sleep(wait);
            continue;
        }
        let slot = match frames.try_reserve() {
            Ok(p) => p,
            Err(mpsc::error::TrySendError::Closed(_)) => break,
            Err(mpsc::error::TrySendError::Full(_)) => {
                let blocked_at = Instant::now();
                let Ok(p) = runtime.block_on(frames.reserve()) else {
                    break;
                };
                if blocked_at.elapsed() >= Duration::from_millis(25) {
                    flow.update(|c| {
                        c.blocked = true;
                        c.stalls += 1;
                    });
                }
                // A held permit can outlive the receiver while this thread wakes.
                if frames.is_closed() {
                    break;
                }
                p
            }
        };
        if guard.stopped() {
            break;
        }
        let f = enc.format;
        let frame_time = Duration::from_nanos(1_000_000_000 / (f.fps as u64));
        let now = Instant::now();
        let force = key || refresh.issue(now);
        // A low-rate IDR used to remain the only reference on a still
        // desktop. Allow a bounded set of inter pictures to recover text.
        let repeat = force || refine != 0 || last.elapsed() > Duration::from_millis(330);
        // A new desktop frame wakes DXGI immediately. Static desktops do
        // not need a timer firing at the negotiated video frame rate.
        let next = enc.step(if repeat { 0 } else { 40 }, force, repeat);
        if stopped() {
            break;
        }
        // A timeout with no packet is normally DXGI waiting for a desktop
        // change. Bound the estimate to the requested wait, exclude retries
        // and never count time spent waiting for a network permit.
        if !repeat {
            let waited = match &next {
                Ok(Some(p)) => p.waited.min(40_000),
                Ok(None) => now.elapsed().as_micros().min(40_000) as u32,
                Err(_) => 0,
            };
            if waited >= 1000 {
                flow.capture_wait_us.fetch_add(waited, Ordering::Relaxed);
            }
        }
        let encoded = match next {
            Ok(Some(p)) => {
                empty = 0;
                failures = 0;
                p
            }
            Ok(None) => {
                due = (due + frame_time).max(now);
                if repeat {
                    empty += 1;
                }
                if empty < 12 {
                    continue;
                }
                if f.engine == 4 {
                    bail!("编码器没有返回画面")
                }
                control.software = true;
                control.codec = video::H264;
                drop(enc);
                enc = encoder(&mut control, mode, 4, stopped)?;
                key = true;
                empty = 0;
                continue;
            }
            Err(e) => {
                failures += 1;
                if failures > 3 {
                    return Err(e);
                }
                drop(enc);
                thread::sleep(Duration::from_millis(120));
                if stopped() {
                    return Ok(());
                }
                if failures == 2 {
                    control.codec = video::H264
                }
                if failures >= 3 {
                    control.software = true;
                    control.codec = video::H264;
                }
                enc = encoder(&mut control, mode, 0, stopped)?;
                key = true;
                empty = 0;
                continue;
            }
        };
        key = false;
        if encoded.key {
            refresh.pending = false;
            if f.kbps >= 2500 {
                refine = 5;
            }
        } else {
            refine = refine.saturating_sub(1);
        }
        last = Instant::now();
        let acquired = now + Duration::from_micros(u64::from(encoded.waited));
        due = next_capture(due, acquired, frame_time);
        sequence += 1;
        let encode_us = (now.elapsed().as_micros() as u32)
            .saturating_sub(encoded.waited)
            .min(1_000_000);
        let frame = Frame {
            format: enc.format,
            sequence,
            encode_us,
            stamp: start.elapsed().as_micros() as u64,
            key: encoded.key,
            bytes: encoded.data,
        };
        if guard.stopped() {
            break;
        }
        slot.send(Ok(frame));
    }
    Ok(())
}
async fn send(
    conn: Connection,
    mut input: mpsc::Receiver<Result<Frame>>,
    mut rx: watch::Receiver<Receipt>,
    flow: Arc<Flow>,
    guard: Arc<Guard>,
) -> Result<()> {
    let mut tx = conn.open_uni().await?;
    tx.set_priority(-1)?;
    let mut last_path = Instant::now();
    let mut rtt = net::path(&conn).1;
    let mut last_ack = Instant::now();
    let mut acked = 0;
    while let Some(frame) = input.recv().await {
        let frame = frame?;
        if guard.stopped() {
            break;
        }
        if last_path.elapsed() >= Duration::from_millis(400) {
            rtt = net::path(&conn).1;
            last_path = Instant::now();
        }
        let max_inflight =
            ((u64::from(rtt) * u64::from(frame.format.fps)).div_ceil(1000) + 2).clamp(2, 32);
        let since = Instant::now();
        loop {
            let seq = rx.borrow_and_update().seq;
            if seq != acked {
                acked = seq;
                last_ack = Instant::now();
            }
            if frame.sequence <= acked.saturating_add(max_inflight) {
                break;
            }
            if last_ack.elapsed() > Duration::from_secs(7) {
                bail!("对方没有确认显示画面")
            }
            if guard.stopped() {
                return Ok(());
            }
            if let Ok(result) = timeout(Duration::from_millis(120), rx.changed()).await {
                result?
            } else {
                // A lost receipt must not deadlock the flow window.
                flow.update(|c| c.blocked = true);
                break;
            }
        }
        let n = frame.bytes.len() as u64;
        let f = frame.format;
        tx.write_chunk(frame.header()).await?;
        tx.write_chunk(frame.bytes).await?;
        flow.update(|c| {
            c.bytes += n;
            c.wire += n;
            c.frames += 1;
            c.encode_sum += frame.encode_us as u64;
            c.format = Some(f);
            if since.elapsed() > Duration::from_millis(50) {
                c.stalls += 1;
                c.blocked = true
            }
        });
    }
    let _ = tx.finish();
    Ok(())
}

async fn receive(conn: Connection, frames: mpsc::Sender<Frame>, guard: Arc<Guard>) -> Result<()> {
    let mut rx = timeout(Duration::from_secs(15), conn.accept_uni()).await??;
    let mut sequence = 0;
    let mut since = Instant::now();
    let mut unit = 0;
    let mut changes = 0;
    let mut previous = None;
    while !guard.stopped() {
        let frame = timeout(Duration::from_secs(12), Frame::read(&mut rx)).await??;
        sequence += 1;
        ensure!(sequence == frame.sequence, "视频顺序无效");
        if since.elapsed() >= BEAT {
            since = Instant::now();
            unit = 0;
            changes = 0;
        }
        unit += 1;
        if previous.is_some_and(|f| !matches_surface(f, frame.format)) {
            changes += 1;
        }
        previous = Some(frame.format);
        ensure!(unit <= 400 && changes <= 5, "视频频率异常");
        if frames.send(frame).await.is_err() {
            bail!("画面显示中断")
        }
    }
    Ok(())
}
fn decode(
    window: isize,
    conn: Connection,
    guard: Arc<Guard>,
    flow: Arc<Flow>,
    mut input: mpsc::Receiver<Frame>,
    clock: Clock,
) -> Result<()> {
    let mut decoder: Option<(Format, Decoder)> = None;
    let mut software = false;
    let mut wait_key = false;
    let mut delayed = 0;
    while let Some(frame) = input.blocking_recv() {
        if guard.stopped() {
            return Ok(());
        }
        let f = frame.format;
        if wait_key && !frame.key {
            let ack = Receipt {
                seq: frame.sequence,
                stamp: frame.stamp,
                decode_us: 0,
                flags: 0,
            };
            let _ = tcp::send(&conn, guard.tcp.get(), ack.encode());
            flow.update(|c| c.latest = Some((ack, Instant::now())));
            continue;
        }
        if !decoder
            .as_ref()
            .is_some_and(|(old, _)| matches_surface(*old, f))
        {
            decoder.take();
            if guard.stopped() {
                return Ok(());
            }
            wait_key = false;
            decoder = Some((
                f,
                Decoder::new(f, window, software).or_else(|err| {
                    if guard.stopped() {
                        return Err(err);
                    }
                    software = true;
                    Decoder::new(f, window, true)
                })?,
            ));
            // Creating a device may outlive the session's bounded shutdown wait.
            if guard.stopped() {
                return Ok(());
            }
        }
        let now = Instant::now();
        let result = decoder
            .as_mut()
            .context("解码器不可用")?
            .1
            .frame(&frame.bytes);
        if guard.stopped() {
            return Ok(());
        }
        let flags = match result {
            Ok(flags) => flags,
            Err(e) if !software => {
                decoder.take();
                if guard.stopped() {
                    return Ok(());
                }
                software = true;
                if !frame.key {
                    wait_key = true;
                    flow.refresh.notify_one();
                    continue;
                }
                let mut d = Decoder::new(f, window, true)?;
                if guard.stopped() {
                    return Ok(());
                }
                let v = d.frame(&frame.bytes).context(e)?;
                decoder = Some((f, d));
                v
            }
            Err(e) => return Err(e),
        };
        if flags & 8 == 0 {
            delayed += 1;
            ensure!(delayed < 15, "解码器没有输出画面");
        } else {
            delayed = 0;
        }
        if flags & 9 == 9 {
            clock.presented(frame.stamp, frame.encode_us);
        }
        let decode_us = now.elapsed().as_micros().min(1_000_000) as u32;
        let ack = Receipt {
            seq: frame.sequence,
            stamp: frame.stamp,
            decode_us,
            flags,
        };
        let _ = tcp::send(&conn, guard.tcp.get(), ack.encode());
        flow.update(|c| {
            c.latest = Some((ack, Instant::now()));
            c.frames += 1;
            c.format = Some(f);
            c.bytes += frame.bytes.len() as u64;
            c.encode_sum += u64::from(frame.encode_us);
            c.presented += u32::from(flags & 9 == 9);
            if flags & 8 != 0 {
                c.decode_sum += u64::from(decode_us);
                c.decodes += 1;
            }
            c.flags = flags;
        });
        if flow.redraw.swap(false, Ordering::Relaxed) && flags & 1 == 0 {
            if let Some((_, d)) = &mut decoder {
                let _ = d.redraw();
            }
        }
    }
    Ok(())
}
