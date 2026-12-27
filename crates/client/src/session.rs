//! One explicit consent exchange per connection. No media worker or remote
//! input sink exists before both people agree on the roles and permissions.
use crate::haptics::{self, Feedback, Mode, Seat};
use crate::{
    audio, input,
    media::{self, Media, Source},
    model::*,
    net::{self, Route},
    pads,
    quality::{Display, Policy, Settings},
    rules,
};
use anyhow::{Context, Result, bail, ensure};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use connect_link::{Device, Wire};
use iroh::{
    Endpoint,
    endpoint::{Connection, RecvStream, SendStream},
};
use serde::{Deserialize, Serialize};
use std::{
    future::pending,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use tokio::{
    sync::mpsc,
    time::{MissedTickBehavior, interval, timeout},
};
const WAIT: Duration = Duration::from_secs(50);
const IO: Duration = Duration::from_secs(6);
const AUDIO: u8 = 1;
const TYPING: u8 = 6;
#[path = "mouse_lane.rs"]
mod mouse_lane;
#[path = "pad_lane.rs"]
mod pad_lane;
#[path = "realtime.rs"]
pub(crate) mod realtime;
#[path = "tcp.rs"]
pub(crate) mod tcp;
type Pipe = Wire<tokio::io::Join<RecvStream, SendStream>>;

#[derive(Serialize, Deserialize, Debug)]
enum Signal {
    Hello { v: u8, host: bool },
    Consent(Display, Access),
    Declined,
    Ready,
    Sample(u32),
    Grant(u64, Access),
    Choice(Settings),
    Beat(u64),
    Chat(String),
    End,
    Action(u64, u64, Input),
    Controller(u64, u64, u8, u32, Option<Pad>),
    Subscribe(u64, Option<Seat>),
    Alert(u8),
    Refresh,
    // Only after MEDIA3+ negotiation. Optional action is executed between
    // two groups, after the sender's last pre-click delta is accounted for.
    Pointer(u64, u64, mouse_lane::Mark, Option<Input>),
    Gamepad(u64, u64, pad_lane::Report),
    PadHealth(u64, u16),
    Motor([u8; 30]),
    Ready5(bool),
    Tcp(Option<tcp::Offer>),
    Paths(u8),
    UdpPair(Option<tcp::udp_pair::Offer>),
    NearbyHello { host: bool },
    LocalIntro(tcp::nearby::Intro),
    LocalOffer(Option<tcp::nearby::Offer>),
    Radio(bool),
}
async fn write(wire: &mut Pipe, msg: Signal) -> Result<()> {
    let bytes = postcard::to_stdvec(&msg)?;
    ensure!(bytes.len() <= 2060);
    timeout(Duration::from_secs(2), wire.send_bytes(bytes.into())).await??;
    Ok(())
}
async fn read(wire: &mut Pipe) -> Result<Signal> {
    let data = wire.bytes().await?;
    ensure!(data.len() <= 2060);
    Ok(postcard::from_bytes(&data)?)
}
pub enum Start {
    Dial(Endpoint, bool),
    Incoming(Connection),
}
// The outer cancellation branch can drop negotiate() while serving or while
// writing End. Do not depend on the last connection clone going out of scope.
struct CloseSession<'a>(&'a Connection);
impl Drop for CloseSession<'_> {
    fn drop(&mut self) {
        self.0.close(0u32.into(), b"end");
    }
}
pub struct Call {
    pub id: u64,
    pub pair_key: Option<iroh::SecretKey>,
    pub peer: Device,
    pub prefs: Prefs,
    pub events: Events,
    pub guard: Arc<Guard>,
    pub source: Source,
    #[cfg(test)]
    pub test_display: Option<Display>,
}
impl Call {
    pub async fn run(self, start: Start) {
        // Keep ownership outside select!: cancellation drops negotiate and Media,
        // but must not detach the capture/display worker before we can join it.
        let mut worker = None;
        let result = tokio::select! {
            result=self.negotiate(start, &mut worker)=>result,
            _=self.guard.cancelled()=>Ok("已结束串流"),
        };
        self.guard.stop();
        let mut message = match result {
            Ok(s) => s.to_string(),
            Err(e) => {
                #[cfg(test)]
                eprintln!("session {}: {e:#}", self.id);
                let s = e.to_string();
                if s.chars()
                    .next()
                    .is_some_and(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
                {
                    s
                } else {
                    "连接已断开，请检查双方网络或重新连接".into()
                }
            }
        };
        if let Some(handle) = worker && !media::retire(handle).await {
            message.push_str("（未确认视频线程已退出）");
        }
        self.events.finish(Event::End(self.id, message), &self.guard.missed_end);
    }
    fn display(&self) -> Display {
        #[cfg(test)]
        if let Some(d) = self.test_display {
            return d;
        }
        Display::local(self.prefs.settings)
    }
    async fn negotiate(
        &self,
        start: Start,
        worker: &mut Option<std::thread::JoinHandle<()>>,
    ) -> Result<&'static str> {
        let (tx, mut actions) = mpsc::channel(256);
        let offer = |hosting, incoming| {
            self.events.transition(Event::Offer(Handle {
                id: self.id,
                peer: self.peer.clone(),
                hosting,
                incoming,
                tx,
                guard: self.guard.clone(),
            }))
        };
        let (conn, mut wire, hosting, incoming) = match start {
            Start::Dial(ep, hosting) => {
                offer(hosting, false).await?;
                let conn = net::dial(&ep, self.peer.id)
                    .await
                    .context("未能联系对方，请确认双方在线")?;
                let (send, recv) = timeout(IO, conn.open_bi()).await??;
                send.set_priority(5)?;
                let mut w = Wire::with_limit(tokio::io::join(recv, send), 2060);
                write(
                    &mut w,
                    if conn.alpn() == net::MEDIA8 && self.guard.nearby_requested.load(Ordering::Acquire) {
                        Signal::NearbyHello { host: hosting }
                    } else {
                        Signal::Hello { v: 3, host: hosting }
                    },
                )
                .await?;
                (conn, w, hosting, false)
            }
            Start::Incoming(conn) => {
                ensure!(conn.remote_id() == self.peer.id);
                let (send, recv) = timeout(IO, conn.accept_bi()).await??;
                send.set_priority(5)?;
                let mut w = Wire::with_limit(tokio::io::join(recv, send), 2060);
                let host = match timeout(IO, read(&mut w)).await?? {
                    Signal::Hello { v: 3, host } => host,
                    Signal::NearbyHello { host } if conn.alpn() == net::MEDIA8 => {
                        self.guard.nearby_requested.store(true,Ordering::Release);
                        host
                    }
                    _ => bail!("对方版本不兼容，请更新"),
                };
                offer(!host, true).await?;
                (conn, w, !host, true)
            }
        };
        ensure!(conn.remote_id() == self.peer.id);
        let path_started = Instant::now();
        let (local, other, access) = if incoming {
            let choice = tokio::select! {
                command=timeout(WAIT,actions.recv())=>command.ok().flatten(),
                _=conn.closed()=>return Ok("对方取消了请求"),
            };
            let Some(Action::Accept(access)) = choice else {
                let _ = write(&mut wire, Signal::Declined).await;
                return Ok("已拒绝或请求超时");
            };
            let local = self.display();
            write(&mut wire, Signal::Consent(local, access)).await?;
            let Signal::Consent(other, other_access) = timeout(IO, read(&mut wire)).await?? else {
                bail!("请求已取消")
            };
            (local, other, if hosting { access } else { other_access })
        } else {
            // Clicking "share" is a separate, confirmed action in the host UI.
            // Outgoing requests to view still require a click on the other PC.
            let answer = timeout(WAIT, read(&mut wire))
                .await
                .context("对方未及时响应")??;
            let Signal::Consent(other, a) = answer else {
                return Ok("对方没有接受本次串流");
            };
            let local = self.display();
            write(&mut wire, Signal::Consent(local, self.prefs.access)).await?;
            (local, other, if hosting { self.prefs.access } else { a })
        };
        ensure!(other.valid() && local.valid(), "显示参数超出范围");
        // Keep the confirmation UI visible while Windows handles a possible
        // first pairing. Never open a capture or input worker before consent.
        let nearby = if conn.alpn() == net::MEDIA8 {
            tcp::nearby::establish(&mut wire, hosting, self, &conn).await?
        } else {
            None
        };
        self.events.transition(Event::Established(self.id, access)).await?;
        // Even a nearby media link still needs this connection for control.
        let ready = tokio::select! {
            biased;
            _ = conn.closed() => return Ok("连接已结束"),
            ready = timeout(IO, actions.recv()) => ready?,
        };
        let window = match ready {
            Some(Action::Ready(window)) => window,
            _ => return Ok("准备串流时已取消"),
        };
        if !hosting && !cfg!(test) {
            ensure!(window != 0, "未能创建播放窗口");
        }
        // ICE starts as soon as the connection exists, including during consent.
        let grace = Duration::from_millis(1900);
        let budget = if nearby.is_some() { Duration::ZERO } else { grace.saturating_sub(path_started.elapsed()) };
        let trace = tcp::Trace::new(&self.events, "iroh");
        let route = net::prefer_direct(&conn, budget).await;
        trace.route(route);
        let native = if nearby.is_some() {
            nearby
        } else if matches!(conn.alpn(), net::MEDIA5 | net::MEDIA6 | net::MEDIA7 | net::MEDIA8) {
            let offer_tcp = !route.direct() && (!cfg!(test) || self.guard.test_tcp());
            write(&mut wire, Signal::Ready5(offer_tcp)).await?;
            let Signal::Ready5(other_tcp) = timeout(IO, read(&mut wire)).await?? else {
                bail!("对方尚未准备好")
            };
            if offer_tcp && other_tcp {
                let extra = matches!(conn.alpn(),net::MEDIA6 | net::MEDIA7 | net::MEDIA8);
                #[cfg(test)]
                let extra = extra && matches!(tcp::udp_pair::QA.load(Ordering::Relaxed),4|6);
                let sim = matches!(conn.alpn(),net::MEDIA7 | net::MEDIA8).then_some(self.pair_key.as_ref()).flatten();
                let udp = async {
                    if extra {
                        tcp::udp_pair::establish(&mut wire, hosting, &self.guard, &conn, &self.events).await
                    } else {
                        Ok(None)
                    }
                };
                let direct = if let Some(key) = sim {
                    let (ordinary, trial) = tcp::punch::parallel(udp, key, &conn).await?;
                    if let Some(trial) = trial {
                        let selected=trial.commit(&mut wire,hosting,&self.guard,&conn,&self.events).await?;
                        #[cfg(test)]
                        ensure!(selected.is_some(),"simultaneous TCP did not pass");
                        selected
                    } else { ordinary }
                } else { udp.await? };
                if direct.is_some() {
                    direct
                } else {
                    tcp::establish(&mut wire, hosting, &self.guard, &conn, &self.events).await?
                }
            } else {
                None
            }
        } else {
            write(&mut wire, Signal::Ready).await?;
            ensure!(matches!(
                timeout(IO, read(&mut wire)).await??,
                Signal::Ready
            ));
            None
        };
        let trace = tcp::Trace::new(&self.events, "media");
        let measured = if let Some((link, kbps)) = native {
            ensure!(self.guard.attach_tcp(link), "串流已停止");
            kbps
        } else {
            timeout(Duration::from_secs(9), media::probe(&conn, hosting))
                .await
                .context("网络测速未完成")??
        };
        let mut route = tcp::path(&conn, &self.guard).0;
        // A direct path may have disappeared during the speed test. Give
        // discovery the remainder of the same budget, never a second budget.
        let remaining = grace.saturating_sub(path_started.elapsed());
        if !route.direct() && !remaining.is_zero() {
            net::prefer_direct(&conn, remaining).await;
            route = tcp::path(&conn, &self.guard).0;
        }
        ensure!(
            rules::media_allowed(
                route.udp_direct(),
                route.tcp_direct(),
                route == Route::Relay,
                path_started.elapsed().as_millis() as u64,
                grace.as_millis() as u64
            ),
            "没有找到可用的网络路径"
        );
        trace.route(route);
        let policy = if hosting {
            let Signal::Sample(kbps) = timeout(IO, read(&mut wire)).await?? else {
                bail!("对方没有完成测速")
            };
            Some(Policy {
                host: local,
                viewer: other,
                measured_kbps: kbps.min(500_000),
                relay: !route.direct(),
            })
        } else {
            write(&mut wire, Signal::Sample(measured)).await?;
            None
        };
        let (media, handle) = Media::start_tracked(
            conn.clone(),
            self.guard.clone(),
            policy,
            window,
            self.source,
            local.hz,
        )?;
        *worker = Some(handle);
        let _close = CloseSession(&conn);
        let mut state = Ongoing::new(self, access, hosting, media);
        let result = state.serve(&conn, &mut wire, &mut actions).await;
        self.guard.stop();
        drop(state);
        if conn.close_reason().is_none() {
            let _ = write(&mut wire, Signal::End).await;
        }
        result
    }
}

#[cfg(test)]
#[derive(Default)]
struct TestStats {
    baseline_input: bool,
    pad_sent: Vec<(Instant, i16)>,
    game_sent: Vec<(Instant, i16)>,
    pad_times: Vec<(Instant, u8, Option<Pad>)>,
    pulses: usize,
    trial: [u32; 4],
    bad_trigger: usize,
    samples: Vec<(i64, i64, i64, i64)>,
}
struct Ongoing<'a> {
    call: &'a Call,
    access: Access,
    host: bool,
    media: Media,
    #[cfg(test)]
    sync_stats: TestStats,
    sink: Option<audio::Playback>,
    source: Option<audio::Capture>,
    pad: Option<pads::Worker>,
    input: input::Injector,
    motion_tx: mouse_lane::Sender,
    motion_rx: mouse_lane::Receiver,
    pad_tx: [pad_lane::Sender; 4],
    pad_rx: [pad_lane::Receiver; 4],
    pad_flags: u16,
    last_motor: [bool; 4],
    epoch: u64,
    stamp: u64,
    last_touch: Instant,
    last_input: Instant,
    settings: haptics::Settings,
    subscription: Option<Seat>,
    feed: Option<haptics::Feed>,
    trial: Option<crate::trial::Link>,
    testing: bool,
    gate: haptics::OrderingGate,
    motor_seq: u32,
    seen: [u32; 4],
    last_effect: Option<Instant>,
    metrics: Metrics,
    audio_failed: bool,
    device_warn: bool,
    last_audio: Instant,
    typing_seq: u32,
    peer_typing: u32,
    typing_since: Option<Instant>,
    audio_seq: u32,
    audio_stats: SoundMetrics,
    mute: Option<tokio::task::JoinHandle<u32>>,
    mute_check: Option<Instant>,
    last_capture: Option<u32>,
    swap: bool,
}
impl<'a> Ongoing<'a> {
    fn new(call: &'a Call, access: Access, host: bool, media: Media) -> Self {
        let now = Instant::now();
        #[allow(unused_mut)]
        let mut input = input::Injector::default();
        #[cfg(test)]
        {
            input.simulate = call.test_display.is_some();
        }
        Self {
            call,
            access,
            host,
            media,
            #[cfg(test)]
            sync_stats: Default::default(),
            sink: None,
            source: None,
            pad: None,
            input,
            motion_tx: Default::default(),
            motion_rx: Default::default(),
            pad_tx: Default::default(),
            pad_rx: Default::default(),
            pad_flags: 0,
            last_motor: [false; 4],
            epoch: 1,
            stamp: 0,
            last_touch: now,
            last_input: now,
            metrics: Default::default(),
            trial: None,
            testing: false,
            settings: call.prefs.feedback,
            subscription: None,
            feed: None,
            gate: Default::default(),
            motor_seq: 0,
            seen: [0; 4],
            last_effect: None,
            audio_failed: false,
            device_warn: false,
            last_audio: now,
            typing_seq: 0,
            peer_typing: 0,
            typing_since: None,
            audio_seq: 0,
            audio_stats: Default::default(),
            mute: None,
            mute_check: None,
            last_capture: None,
            swap: call.prefs.playback_swap,
        }
    }
    fn elapsed(&self) -> u64 {
        self.media.clock.now()
    }
    fn alert(&self, s: &str) {
        self.call.events.send(Event::Alert(s.into()))
    }
    fn permitted(&self, conn: &Connection, epoch: u64, stamp: u64, consent: bool) -> bool {
        let now = self.elapsed();
        let fresh = rules::fresh(now, stamp);
        rules::input_allowed(
            !self.call.guard.stopped(),
            self.host,
            conn.remote_id() == self.call.peer.id,
            consent,
            fresh,
            epoch,
            self.epoch,
        )
    }
    fn open_devices(&mut self) {
        if self.access.sound {
            let failed = if self.host {
                if self.source.is_none() {
                    self.last_capture = None;
                    self.source = audio::Capture::open().ok();
                }
                self.source.is_none()
            } else {
                if self.sink.is_none() {
                    self.sink = audio::Playback::open(self.media.clock.clone()).ok();
                }
                if let Some(s) = &self.sink {
                    s.swap.store(self.swap, Ordering::Relaxed);
                }
                self.sink.is_none()
            };
            if failed && !self.audio_failed {
                self.alert("声音设备不可用，画面仍可继续");
            }
            self.audio_failed = failed;
            self.last_audio = Instant::now();
        } else {
            self.source = None;
            self.sink = None;
            self.media.clock.clear_audio();
            self.audio_failed = false;
        }
        if self.access.pads {
            if self.pad.is_none() {
                let sink = self.call.guard.realtime.get().map(|_| {
                    let g = self.call.guard.clone();
                    Box::new(move |i, token, state| {
                        let sent = g.realtime.get().unwrap().pad(&g, i, token, state);
                        if !sent {
                            g.stop();
                        }
                        sent
                    }) as pads::StateSink
                });
                self.pad = pads::Worker::start_with_sink(
                    self.host,
                    self.settings,
                    self.access.sound,
                    sink,
                )
                .ok();
                if self.pad.is_none() {
                    self.alert("无法启动手柄支持");
                }
            }
            if !self.host {
                if let Some(pad) = &self.pad {
                    pad.submit(pads::Packet::Configure(self.settings, self.access.sound));
                }
            }
        } else {
            self.pad = None;
            self.metrics.pads = 0;
            self.seen = [0; 4];
            self.subscription = None;
        }
        if !self.access.sound {
            self.subscription = None;
        }
        self.focus();
        self.update_feed();
    }
    fn update_feed(&mut self) {
        let dest = self.subscription.filter(|s| {
            self.host
                && s.valid()
                && self.seen[s.index as usize] == s.id
                && haptics::permitted(self.access, self.settings, Some(*s))
        });
        if dest != self.feed.as_ref().map(|f| f.seat) {
            self.feed = dest.map(haptics::Feed::start);
            self.last_effect = None;
        }
    }
    fn test_allowed(&self) -> bool {
        rules::trial_allowed(
            self.host,
            self.access.sound,
            self.access.pads,
            !self.settings.no_share,
            self.call.guard.stopped(),
            self.call.guard.shield.load(Ordering::Acquire),
        )
    }
    fn test_status(&mut self) {
        let Some(link) = self.trial.as_ref() else {
            return;
        };
        let allowed = self.test_allowed();
        link.status(
            pads::virtual_slots(),
            self.seen.iter().filter(|id| **id != 0).count() as u8,
            allowed,
        );
        self.testing = allowed && link.live();
    }
    fn test_feedback(&mut self, conn: &Connection, pulse: haptics::Pulse, sampled: Instant) {
        if !self.test_allowed() {
            return;
        }
        for (index, token) in self.seen.into_iter().enumerate() {
            if token == 0 {
                continue;
            }
            let mut target = pulse;
            if !self
                .subscription
                .is_some_and(|s| s.index == index as u8 && s.id == token && s.trigger)
            {
                target.0[2..].fill(0);
            }
            let f = Feedback {
                index: index as u8,
                token,
                official: true,
                pulse: target,
            };
            self.motor_seq = self.motor_seq.wrapping_add(1);
            if tcp::send(
                conn,
                self.call.guard.tcp.get(),
                f.packet(
                    self.epoch,
                    self.motor_seq,
                    self.media.clock.ms(sampled),
                    true,
                ),
            )
            .is_ok()
            {
                self.last_effect = Some(Instant::now());
                if let Some(link) = &self.trial {
                    link.forwarded();
                }
            }
        }
    }
    fn feedback(&mut self, conn: &Connection, value: Feedback, sampled: Instant) {
        if self.call.guard.stopped()
            || self.call.guard.shield.load(Ordering::Acquire)
            || !self.access.pads
        {
            return;
        }
        self.motor_seq = self.motor_seq.wrapping_add(1);
        let _ = tcp::send(
            conn,
            self.call.guard.tcp.get(),
            value.encode(self.epoch, self.motor_seq, self.media.clock.ms(sampled)),
        );
        if value.official {
            self.last_effect = Some(Instant::now());
        }
    }
    fn focus(&mut self) {
        let shield = self.call.guard.shield.load(Ordering::Acquire);
        if let Some(p) = &self.pad {
            p.focus(if self.host {
                !shield
            } else {
                self.call.guard.viewer_focused.load(Ordering::Acquire) && !shield
            });
        }
        if self.input.held() {
            self.input
                .restrict(if self.last_input.elapsed() > Duration::from_millis(1500) {
                    input::Focus::Blocked
                } else {
                    input::focus(&self.call.guard)
                });
        }
    }
    fn change(&mut self, access: Access, epoch: u64) {
        self.input.release();
        self.epoch = epoch;
        self.motion_tx = Default::default();
        self.motion_rx = Default::default();
        self.pad_tx = Default::default();
        self.pad_rx = Default::default();
        self.pad_flags = 0;
        self.metrics.pad_status = 0;
        self.last_motor = [false; 4];
        self.access = access;
        self.sync_input();
        self.open_devices();
        self.call.events.send(Event::Access(self.call.id, access));
    }
    fn sync_input(&self) {
        if let Some(fast) = self.call.guard.realtime.get() {
            fast.sync(
                self.epoch,
                self.access,
                self.stamp,
                self.metrics.route.direct(),
            );
        }
    }
    async fn pointer_sync(&mut self, w: &mut Pipe, action: Option<Input>) -> Result<()> {
        let mark = self.motion_tx.checkpoint(action.is_some());
        write(w, Signal::Pointer(self.epoch, self.stamp, mark, action)).await
    }
    async fn send_input(&mut self, conn: &Connection, w: &mut Pipe, action: Input) -> Result<()> {
        if let Some(fast) = self.call.guard.realtime.get() {
            ensure!(
                fast.input(&self.call.guard, Instant::now(), action),
                "操作同步队列已满"
            );
            return Ok(());
        }
        if !net::fast_input(conn.alpn()) || !self.access.mouse {
            return write(w, Signal::Action(self.epoch, self.stamp, action)).await;
        }
        if let Input::Delta(x, y) = action {
            let packet = self
                .motion_tx
                .push(self.epoch, self.stamp, x, y, Instant::now());
            // A relay has an ordered transport already. Use the checkpoint
            // directly there and when the path has no datagram capacity.
            if self.metrics.route != Route::Relay
                && tcp::send(conn, self.call.guard.tcp.get(), packet).is_ok()
            {
                #[cfg(test)]
                self.sync_stats.game_sent.push((Instant::now(), x));
                return Ok(());
            }
            return self.pointer_sync(w, None).await;
        }
        self.pointer_sync(w, Some(action)).await
    }
    fn inject(&mut self, conn: &Connection, epoch: u64, stamp: u64, ev: Input) -> bool {
        if !self.permitted(conn, epoch, stamp, ev.permitted(self.access)) {
            self.input.release();
            return true;
        }
        self.last_input = Instant::now();
        self.input
            .inject(ev, self.access, input::focus(&self.call.guard))
    }
    // Both copies commit the same boundary. Only the current group can
    // execute a key/click; an ordered copy may subsequently be obsolete.
    fn pointer(
        &mut self,
        conn: &Connection,
        epoch: u64,
        stamp: u64,
        mark: mouse_lane::Mark,
        action: Option<Input>,
    ) -> bool {
        let mut ok = true;
        if self.access.mouse
            && let Some(delta) = self.motion_rx.apply(mark)
            && !matches!(action, Some(Input::Release))
        {
            ok &= self.inject(conn, epoch, stamp, delta);
        }
        if let Some(ev) = action {
            ok &= self.inject(conn, epoch, stamp, ev);
            if let Some((t, delta)) = self.motion_rx.advance()
                && self.permitted(conn, epoch, t, self.access.mouse)
            {
                ok &= self.inject(conn, epoch, t, delta);
            }
        }
        ok
    }
    async fn command(&mut self, act: Action, w: &mut Pipe, conn: &Connection) -> Result<bool> {
        match act {
            Action::End => return Ok(false),
            Action::Chat(s) => {
                let s = clean_message(&s);
                if !s.is_empty() {
                    write(w, Signal::Chat(s)).await?
                }
            }
            Action::Input(when, e) if !self.host && e.permitted(self.access) => {
                let release = matches!(e, Input::Release);
                if !release
                    && ((!e.releases() && when.elapsed() > input::MAX_INPUT_AGE)
                        || self.call.guard.shield.load(Ordering::Acquire)
                        || !self.call.guard.viewer_focused.load(Ordering::Acquire))
                {
                    return Ok(true);
                }
                self.send_input(conn, w, e).await?;
            }
            Action::SetAccess(access) if self.host => {
                self.change(access, self.epoch.checked_add(1).context("权限已过期")?);
                write(w, Signal::Grant(self.epoch, access)).await?;
            }
            Action::Settings(settings) if settings.valid() => {
                if self.host {
                    self.media.configure(settings, true);
                } else {
                    write(w, Signal::Choice(settings)).await?;
                }
            }
            Action::PauseControl(yes) => {
                if yes && self.host {
                    self.input.release();
                }
                self.focus();
                if !self.host && yes && self.call.guard.realtime.get().is_none() {
                    self.send_input(conn, w, Input::Release).await?
                }
            }
            Action::RemoteFocus(active) if !self.host => {
                // Handle::issue already applied the newest value. Never
                // reinstate stale focus when dequeuing an earlier command.
                self.focus();
                if !active && self.call.guard.realtime.get().is_none() {
                    self.send_input(conn, w, Input::Release).await?
                }
            }
            Action::Feedback(settings) => {
                self.settings = settings;
                if !self.host {
                    if let Some(pad) = &self.pad {
                        pad.submit(pads::Packet::Configure(settings, self.access.sound));
                    }
                }
                self.update_feed();
            }
            Action::AudioChanged(swap) => {
                self.swap = swap;
                if self.host {
                    self.source = None;
                }
                self.open_devices();
            }
            Action::Redraw if !self.host => self.media.redraw(),
            _ => {}
        }
        Ok(true)
    }

    async fn signal(&mut self, s: Signal, conn: &Connection, w: &mut Pipe) -> Result<bool> {
        self.last_touch = Instant::now();
        match s {
            Signal::End => return Ok(false),
            Signal::Beat(stamp) => {
                if !self.host {
                    self.stamp = stamp;
                    self.sync_input();
                    self.gate.sync(self.elapsed(), stamp);
                    // Publish readiness only after the active sender has a
                    // usable timestamp, including on the legacy action path.
                    if stamp != 0 && !self.call.guard.input_ready.swap(true, Ordering::AcqRel) {
                        self.focus();
                    }
                } else if self.permitted(conn, self.epoch, stamp, true) {
                    self.last_input = Instant::now();
                }
            }
            Signal::Grant(epoch, a) if !self.host && epoch == self.epoch + 1 => {
                self.change(a, epoch)
            }
            Signal::Choice(s) if self.host && s.valid() => self.media.configure(s, false),
            Signal::Action(epoch, stamp, ev) if self.host => {
                if !self.inject(conn, epoch, stamp, ev) && !self.device_warn {
                    self.device_warn = true;
                    self.alert("当前应用拒绝了远程操作，可能需要更高的系统权限");
                    write(w, Signal::Alert(1)).await?;
                }
            }
            Signal::Pointer(epoch, stamp, mark, action)
                if self.host && net::fast_input(conn.alpn()) =>
            {
                let edges = net::fast_edges(conn.alpn());
                if epoch != self.epoch
                    || (!edges && !self.access.mouse)
                    || (edges && self.motion_rx.already_applied(mark))
                {
                    return Ok(true);
                }
                ensure!(self.motion_rx.current(mark), "鼠标操作顺序异常");
                let ok = self.pointer(conn, epoch, stamp, mark, action);
                if !ok && !self.device_warn {
                    self.device_warn = true;
                    self.alert("当前应用拒绝了远程操作，可能需要更高的系统权限");
                    write(w, Signal::Alert(1)).await?;
                }
            }
            Signal::Controller(epoch, stamp, index, token, state)
                if self.host && index < 4 && !net::fast_input(conn.alpn()) =>
            {
                ensure!(state.is_none() || token != 0);
                if self.permitted(conn, epoch, stamp, self.access.pads) {
                    self.apply_pad(index, token, state);
                }
            }
            Signal::Gamepad(epoch, stamp, r) if self.host && net::fast_input(conn.alpn()) => {
                ensure!(r.valid());
                self.receive_pad(conn, epoch, stamp, r, true);
            }
            Signal::PadHealth(epoch, flags) if self.host && net::fast_input(conn.alpn()) => {
                if self.access.pads && epoch == self.epoch {
                    self.pad_flags = flags & pads::health::MASK;
                }
            }
            Signal::Motor(bytes) if !self.host && net::fast_input(conn.alpn()) => {
                ensure!(bytes[0] == haptics::GAME);
                self.datagram(conn, Bytes::copy_from_slice(&bytes));
            }
            Signal::Subscribe(epoch, seat) if self.host => {
                ensure!(seat.is_none_or(Seat::valid));
                if epoch == self.epoch {
                    self.subscription = seat.filter(|_| self.access.sound && self.access.pads);
                    self.update_feed();
                }
            }
            Signal::Chat(msg) => {
                let s = clean_message(&msg);
                if !s.is_empty() {
                    self.call.events.send(Event::Chat(self.call.id, s));
                }
            }
            Signal::Alert(1) if !self.host => self.alert("主机当前的应用不接受远程输入"),
            Signal::Alert(2) => self.alert("对方的手柄设备或驱动未就绪"),
            Signal::Alert(3) => self.alert("对方的声音设备暂时不可用"),
            Signal::Refresh if self.host => self.media.refresh(),
            _ => bail!("收到了无效的串流请求"),
        }
        Ok(true)
    }
    fn apply_pad(&mut self, index: u8, token: u32, state: Option<Pad>) {
        let id = if state.is_some() { token } else { 0 };
        if self.seen[index as usize] != id {
            self.seen[index as usize] = id;
            self.last_motor[index as usize] = false;
            self.update_feed();
        }
        #[cfg(test)]
        if self.input.simulate {
            self.sync_stats
                .pad_times
                .push((Instant::now(), index, state));
        }
        if let Some(pad) = &self.pad {
            pad.submit(pads::Packet::State(index, token, state));
        }
    }
    fn receive_pad(
        &mut self,
        conn: &Connection,
        epoch: u64,
        stamp: u64,
        r: pad_lane::Report,
        reliable: bool,
    ) {
        if self.permitted(conn, epoch, stamp, self.access.pads)
            && self
                .pad_rx
                .get_mut(r.slot as usize)
                .is_some_and(|rx| rx.accept(r, reliable))
        {
            self.apply_pad(r.slot, r.token, r.state);
        }
    }
    async fn from_pad(
        &mut self,
        packet: pads::Packet,
        w: &mut Pipe,
        conn: &Connection,
    ) -> Result<()> {
        match packet {
            pads::Packet::State(i, token, state) if !self.host && self.access.pads => {
                if let Some(fast) = self.call.guard.realtime.get() {
                    ensure!(
                        fast.pad(&self.call.guard, i, token, state),
                        "手柄同步队列已满"
                    );
                    return Ok(());
                }
                if let Some(seen) = self.seen.get_mut(i as usize) {
                    *seen = if state.is_some() { token } else { 0 };
                }
                if net::fast_input(conn.alpn()) {
                    let (r, fast, sync) =
                        self.pad_tx[i as usize].next(i, token, state, Instant::now());
                    let sent = fast
                        && self.metrics.route != Route::Relay
                        && r.packet(self.epoch, self.stamp)
                            .is_some_and(|b| tcp::send(conn, self.call.guard.tcp.get(), b).is_ok());
                    #[cfg(test)]
                    if let Some(s) = state {
                        self.sync_stats.pad_sent.push((Instant::now(), s.axes[0]));
                    }
                    if sync || !sent {
                        write(w, Signal::Gamepad(self.epoch, self.stamp, r)).await?;
                    }
                } else {
                    write(
                        w,
                        Signal::Controller(self.epoch, self.stamp, i, token, state),
                    )
                    .await?;
                }
            }
            pads::Packet::Rumble(token, r, at)
                if self.host && at.elapsed() < Duration::from_millis(60) =>
            {
                let i = r.index as usize;
                if self.seen.get(i) != Some(&token)
                    || token == 0
                    || !self.access.pads
                    || self.call.guard.stopped()
                    || self.call.guard.shield.load(Ordering::Acquire)
                {
                    return Ok(());
                }
                let on = r.large != 0 || r.small != 0;
                let edge = self.last_motor[i] != on;
                self.last_motor[i] = on;
                self.motor_seq = self.motor_seq.wrapping_add(1);
                let bytes = Feedback::standard(token, r).encode(
                    self.epoch,
                    self.motor_seq,
                    self.media.clock.ms(at),
                );
                let sent = tcp::send(conn, self.call.guard.tcp.get(), bytes.clone()).is_ok();
                // A reliable copy of starts and stops only. The common
                // sequence gate suppresses duplicates and stale pulses.
                if net::fast_input(conn.alpn()) && (edge || !sent) {
                    write(w, Signal::Motor(bytes.as_ref().try_into()?)).await?;
                }
            }
            pads::Packet::Selected(seat) if !self.host => {
                self.subscription = seat.filter(|_| {
                    self.access.pads && self.access.sound && self.settings.mode == Mode::Auto
                });
                write(w, Signal::Subscribe(self.epoch, self.subscription)).await?;
            }
            pads::Packet::Count(n) => self.metrics.pads = n,
            pads::Packet::Error(text) => {
                self.alert(text);
                write(w, Signal::Alert(2)).await?;
            }
            _ => {}
        }
        Ok(())
    }
    fn sound_metrics(&mut self) -> SoundMetrics {
        let mut m = std::mem::take(&mut self.audio_stats);
        if !self.access.sound {
            return SoundMetrics {
                mode: "off",
                ..Default::default()
            };
        }
        if let Some(cap) = &self.source {
            cap.metrics(&mut m)
        } else if let Some(play) = &mut self.sink {
            play.metrics(&mut m)
        } else {
            m.mode = "failed";
        }
        self.audio_stats.muted = m.muted;
        if self.mute.is_none()
            && self
                .mute_check
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(4))
        {
            self.mute_check = Some(Instant::now());
            self.mute = Some(tokio::task::spawn_blocking(audio::mute_flags));
        }
        m
    }
    fn from_audio(&mut self, conn: &Connection, seq: u32, at: Instant, bytes: Bytes) {
        if self.host && self.access.sound {
            self.audio_stats.packets += 1;
            if at.elapsed() > Duration::from_millis(75) {
                self.audio_stats.late += 1;
                return;
            }
            let skip = self
                .last_capture
                .replace(seq)
                .map_or(5, |last| seq.wrapping_sub(last).clamp(1, 5));
            self.audio_seq = self.audio_seq.wrapping_add(skip);
            if self.audio_stats.packets > 1 {
                self.audio_stats.missing += skip - 1;
            }
            let mut data = BytesMut::with_capacity(bytes.len() + 21);
            data.put_u8(AUDIO);
            data.put_u64(self.epoch);
            data.put_u32(self.audio_seq);
            data.put_u64(self.media.clock.ms(at));
            data.put_slice(&bytes);
            if tcp::send(conn, self.call.guard.tcp.get(), data.freeze()).is_ok() {
                self.audio_stats.ok += 1;
            }
        }
    }
    fn typing(&mut self, conn: &Connection, on: bool) {
        self.typing_seq = self.typing_seq.wrapping_add(1);
        let mut b = BytesMut::with_capacity(6);
        b.put_u8(TYPING);
        b.put_u32(self.typing_seq);
        b.put_u8(on as u8);
        let _ = tcp::send(conn, self.call.guard.tcp.get(), b.freeze());
    }
    fn datagram(&mut self, conn: &Connection, mut data: Bytes) {
        if self.host
            && net::fast_edges(conn.alpn())
            && let Some((epoch, prev, current)) = realtime::Edge::parse(&data)
        {
            for edge in prev.into_iter().chain([current]) {
                if self.motion_rx.current(edge.mark)
                    && !matches!(edge.action, Input::Delta(..))
                    && self.permitted(conn, epoch, edge.stamp, edge.action.permitted(self.access))
                    && !self.pointer(conn, epoch, edge.stamp, edge.mark, Some(edge.action))
                    && !self.device_warn
                {
                    self.device_warn = true;
                    self.alert("当前应用拒绝了远程操作，可能需要更高的系统权限");
                }
            }
            return;
        }
        if self.host
            && net::fast_input(conn.alpn())
            && let Some((epoch, stamp, r)) = pad_lane::Report::parse(&data)
        {
            self.receive_pad(conn, epoch, stamp, r, false);
            return;
        }
        if self.host
            && net::fast_input(conn.alpn())
            && let Some((epoch, stamp, m)) = mouse_lane::Mark::parse(&data)
        {
            if self.permitted(conn, epoch, stamp, self.access.mouse)
                && let Some(delta) = self.motion_rx.datagram(stamp, m)
                && !self.inject(conn, epoch, stamp, delta)
                && !self.device_warn
            {
                self.device_warn = true;
                self.alert("当前应用拒绝了远程鼠标操作");
            }
            return;
        }
        if data.len() == 6 && data[0] == TYPING {
            data.advance(1);
            let seq = data.get_u32();
            let active = data.get_u8();
            if seq <= self.peer_typing || active > 1 {
                return;
            }
            self.peer_typing = seq;
            if active == 1 {
                if self
                    .typing_since
                    .is_some_and(|at| at.elapsed().as_millis() < 300)
                {
                    return;
                }
                self.typing_since = Some(Instant::now());
            } else if self.typing_since.take().is_none() {
                return;
            }
            self.call
                .events
                .send(Event::Typing(self.call.id, active == 1));
            return;
        }
        if self.host {
            self.media.receipt(&data, self.metrics.rtt);
        } else if matches!(
            data.first().copied(),
            Some(haptics::GAME | haptics::FLY | haptics::TRIAL)
        ) {
            let trial = data[0] == haptics::TRIAL;
            if self.access.pads {
                self.pad_flags |= if data[0] == haptics::GAME {
                    pads::health::RX_GAME
                } else {
                    pads::health::RX_EFFECT
                };
            }
            if !self.access.pads
                || self.settings.mode == Mode::Off
                || self.call.guard.shield.load(Ordering::Acquire)
                || !self.call.guard.viewer_focused.load(Ordering::Acquire)
            {
                return;
            }
            let now = self.elapsed();
            let Some((f, stamp)) = self.gate.timed(&data, self.epoch, now) else {
                return;
            };
            if self.seen[f.index as usize] != f.token {
                self.pad_flags |= pads::health::UNMATCHED;
                return;
            }
            if f.official {
                if !self.access.sound || self.settings.mode != Mode::Auto {
                    return;
                }
                let selected = self
                    .subscription
                    .is_some_and(|s| s.id == f.token && s.index == f.index);
                if trial {
                    if f.pulse.0[2..] != [0, 0]
                        && (!selected || !self.subscription.is_some_and(|s| s.trigger))
                    {
                        return;
                    }
                } else if !selected {
                    self.pad_flags |= pads::health::UNMATCHED;
                    return;
                }
                self.last_effect = Some(Instant::now());
            }
            let Some(delay) =
                self.media
                    .clock
                    .effect_wait(stamp, now, f.official, f.pulse.is_zero())
            else {
                self.pad_flags |= pads::health::LATE;
                return;
            };
            self.pad_flags |= pads::health::ACCEPTED;
            #[cfg(test)]
            {
                self.sync_stats.pulses += 1;
                if trial {
                    self.sync_stats.trial[f.index as usize] += 1;
                    if (f.index == 0 && f.pulse.0[2..] != [0, 0])
                        || (f.index == 1 && f.pulse.0[2..] != [29, 55])
                    {
                        self.sync_stats.bad_trigger += 1;
                    }
                }
                if let Some((v, a)) = self.media.clock.readings(now) {
                    let raw = now as i64 - stamp as i64;
                    let aim = raw + delay.as_millis() as i64;
                    self.sync_stats.samples.push((
                        a - v,
                        (raw - a).abs(),
                        (aim - a).abs(),
                        (aim - v).abs(),
                    ));
                }
            }
            if let Some(p) = &self.pad {
                let at = Instant::now();
                p.submit(if trial {
                    pads::Packet::Trial(f, at, delay)
                } else {
                    pads::Packet::Effect(f, at, delay)
                });
            }
        } else if self.access.sound
            && (22..=921).contains(&data.len())
            && data.get_u8() == AUDIO
            && data.get_u64() == self.epoch
        {
            self.audio_stats.packets += 1;
            let seq = data.get_u32();
            let stamp = data.get_u64();
            let now = self.elapsed();
            if stamp == 0
                || now.abs_diff(stamp) > 6000
                || self
                    .media
                    .clock
                    .video_wait(stamp, now)
                    .is_some_and(|v| v < -90)
            {
                self.audio_stats.late += 1;
                return;
            }
            if let Some(playback) = &mut self.sink {
                playback.feed(seq, stamp, &data)
            }
        }
    }
    async fn serve(
        &mut self,
        conn: &Connection,
        w: &mut Pipe,
        actions: &mut mpsc::Receiver<Action>,
    ) -> Result<&'static str> {
        let realtime = !self.host && net::fast_input(conn.alpn());
        #[cfg(test)]
        let realtime = realtime && !self.sync_stats.baseline_input;
        let mut orders = if realtime {
            let (mut lane, rx) = realtime::Sender::open(
                conn.clone(),
                self.epoch,
                self.access,
                tcp::path(conn, &self.call.guard).0.direct(),
            );
            lane.tcp = self.call.guard.tcp.get().cloned();
            ensure!(self.call.guard.realtime.set(Box::new(lane)).is_ok());
            Some(rx)
        } else {
            None
        };
        let mut wake: Option<Instant> = None;
        self.open_devices();
        #[cfg(not(test))]
        if self.host {
            self.trial = crate::trial::Link::connect(true);
        }
        let mut test_tick = interval(Duration::from_millis(4));
        test_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        if self.audio_failed {
            write(w, Signal::Alert(3)).await?;
        }
        let mut beat = interval(Duration::from_millis(230));
        beat.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut tick = interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        tick.tick().await;
        let mut messages = 0usize;
        let mut pointer = input::PointerBatch::default();
        let mut chats = 0usize;
        let mut config = 0usize;
        let mut datagrams = 0usize;
        let mut last = Instant::now();
        let mut events = self.call.guard.tcp.get().and_then(|t| t.inbox());
        let (route, rtt) = tcp::path(conn, &self.call.guard);
        self.metrics.route = route;
        self.metrics.rtt = rtt;
        self.call
            .events
            .send(Event::Stats(self.call.id, self.metrics));
        while !self.call.guard.stopped() {
            let due = pointer.deadline();
            let checkpoint = self.motion_tx.deadline;
            tokio::select! {
                order=async{if let Some(rx)=&mut orders {rx.recv().await} else {pending().await}}=>{
                    match order.context("操作同步已关闭")? {
                        realtime::Work::Arm(at)=> wake=Some(at),
                        realtime::Work::Reliable(msg)=>{
                            let epoch=match &msg {
                                Signal::Pointer(epoch,..)|Signal::Action(epoch,..)=>*epoch,
                                Signal::Gamepad(epoch,_,r)=>{
                                    if *epoch==self.epoch && self.access.pads {
                                        self.seen[r.slot as usize]=if r.state.is_some(){r.token}else{0};
                                    }
                                    *epoch
                                }
                                _=>unreachable!(),
                            };
                            if epoch==self.epoch {write(w,msg).await?;}
                        }
                    }
                }
                _=async{if let Some(t)=wake {tokio::time::sleep_until(t.into()).await} else {pending().await}}=>{
                    wake=None;
                    if let Some(fast)=self.call.guard.realtime.get(){
                        ensure!(fast.tick(&self.call.guard), "操作同步队列已满");
                    }
                }
                _=async {if let Some(t)=checkpoint {tokio::time::sleep_until(t.into()).await} else {pending().await}}=>{
                    self.pointer_sync(w,None).await?;
                }
                _=async {if let Some(t)=due {tokio::time::sleep_until(t.into()).await} else {pending().await}}=>{
                    if let Some((at,ev))=pointer.flush(Instant::now()){
                        self.command(Action::Input(at,ev),w,conn).await?;
                    }
                }
                act=actions.recv()=>{
                    let Some(a)=act else{break};
                    match a {
                        Action::Input(at, ev @ (Input::Move(..)|Input::Delta(..)))=>{
                            if let Some((t,ev))=pointer.push(at,ev,Instant::now()){
                                self.command(Action::Input(t,ev),w,conn).await?;
                            }
                            continue;
                        }
                        Action::Input(_,Input::Release)|Action::RemoteFocus(_)|Action::PauseControl(_)|Action::End=>{
                            pointer=input::PointerBatch::default();
                        }
                        Action::Input(..)=>{
                            if let Some((t,ev))=pointer.flush(Instant::now()){
                                self.command(Action::Input(t,ev),w,conn).await?;
                            }
                        }
                        _=>{}
                    }
                    if let Action::Typing(on)=a{self.typing(conn,on);}else if !self.command(a,w,conn).await?{break}
                }
                result=read(w)=>{
                    let msg=result?;
                    messages+=1;
                    if matches!(msg,Signal::Chat(_)){chats+=1;}
                    if matches!(msg,Signal::Grant(..)|Signal::Choice(_)|Signal::Refresh|Signal::Subscribe(..)|Signal::Alert(_)){config+=1;}
                    ensure!(messages<=5000&&chats<=12&&config<=12,"对方消息过于频繁");
                    if matches!(msg,Signal::Grant(..)){pointer=input::PointerBatch::default();}
                    if !self.signal(msg,conn,w).await?{return Ok("对方结束了串流")}
                }
                a=async{if let Some(capture)=&mut self.source{capture.data.recv().await}else{pending().await}}=>{
                    if let Some((seq,at,bytes))=a{self.from_audio(conn,seq,at,bytes)}else{self.source=None;self.audio_failed=true;}
                }
                p=async{if let Some(p)=&mut self.pad{p.rx.recv().await}else{pending().await}}=>{
                    if let Some(msg)=p{self.from_pad(msg,w,conn).await?;}else{self.pad=None;}
                }
                _=test_tick.tick(),if self.testing=>{
                    if let Some((pulse,at))=self.trial.as_mut().and_then(crate::trial::Link::take){
                        self.test_feedback(conn,pulse,at);
                    }
                }
                packet=async{if let Some(s)=&mut self.feed{s.timed().await}else{pending().await}}=>{
                    if let Some((at,sampled,pulse))=packet{
                        if let Some(seat)=self.feed.as_ref().map(|f|f.seat){
                            if !self.testing&&at.elapsed()<=Duration::from_millis(45)&&haptics::permitted(self.access,self.settings,Some(seat)){
                                let mut pulse=pulse;
                                if !seat.trigger{pulse.0[2..].fill(0);}
                                self.feedback(conn,Feedback{index:seat.index,token:seat.id,official:true,pulse},sampled);
                            }
                        }
                    }else{self.feed=None;}
                }
                got=async{tokio::select!{
                    got=conn.read_datagram()=>got,
                    data=tcp::next(&mut events)=>Ok(data),
                }}=>{
                    let packet=got?;
                    if !self.media.packet(&packet) {
                        datagrams+=1;
                        let limit=if self.host && self.access.pads && net::fast_input(conn.alpn()) { 6400 }else{2200};
                        ensure!(datagrams<=limit);
                        self.datagram(conn,packet);
                    }
                }
                _=beat.tick()=>{
                    self.test_status();self.focus();
                    if !self.host { self.media.repeat_receipt(conn,&self.call.guard); }
                    if self.last_touch.elapsed()>Duration::from_secs(7){bail!("对方网络长时间没有响应")}
                    write(w,Signal::Beat(if self.host{self.elapsed().max(1)}else{self.stamp})).await?;
                }
                _=tick.tick()=>{
                    let (route,rtt)=tcp::path(conn,&self.call.guard);
                    let mut metrics=self.media.snapshot(conn,route,rtt);
                    if self.mute.as_ref().is_some_and(|t|t.is_finished()) {
                        if let Some(job)=self.mute.take(){self.audio_stats.muted=job.await.unwrap_or(0);}
                    }
                    metrics.audio=self.sound_metrics();
                    metrics.pads=self.metrics.pads;
                    if self.access.pads {
                        if !self.host {
                            let mut flags=std::mem::take(&mut self.pad_flags);
                            if let Some(pad)=&self.pad { flags|=pad.take_health(); }
                            if !self.call.guard.shield.load(Ordering::Acquire) && self.call.guard.viewer_focused.load(Ordering::Acquire) {flags|=pads::health::FOCUSED;}
                            flags|=match self.settings.mode {Mode::Off=>0,Mode::Auto=>pads::health::AUTO,Mode::Standard=>pads::health::STANDARD};
                            if flags & pads::health::SEEN==0 {flags=0;}
                            if net::fast_input(conn.alpn()) && flags!=self.metrics.pad_status {
                                write(w,Signal::PadHealth(self.epoch,flags)).await?;
                            }
                            metrics.pad_status=flags;
                        }else{metrics.pad_status=self.pad_flags;}
                    }
                    metrics.effect=self.access.sound&&self.access.pads&&self.last_effect.is_some_and(|at|at.elapsed()<Duration::from_secs(2));
                    self.metrics=metrics;
                    self.sync_input();
                    self.call.events.send(Event::Stats(self.call.id,self.metrics));
                    if let Some(cap)=&self.source{
                        cap.bitrate.store(audio::desired_bitrate(metrics.format.map_or(0,|f|f.kbps),metrics.loss,!route.direct()),Ordering::Relaxed);
                    }
                    if self.access.sound&&self.last_audio.elapsed()>=Duration::from_millis(950){
                        self.last_audio=Instant::now();
                        if self.source.as_ref().is_some_and(|s|!s.current()){self.source=None;self.audio_failed=true;}
                        if self.sink.as_ref().is_some_and(|s|s.bad.load(Ordering::Acquire)||audio::default_device().ok().as_ref()!=Some(&s.device)){self.sink=None;self.audio_failed=true;}
                        if self.audio_failed{self.open_devices();}
                    }
                }
                _=self.media.refresh_requested.notified(),if !self.host=>write(w,Signal::Refresh).await?,
                result=&mut self.media.task=>{result??;break}
                _=conn.closed()=>return Ok("连接已结束"),
            }
            if last.elapsed() >= Duration::from_secs(1) {
                last = Instant::now();
                datagrams = 0;
                chats = 0;
                messages = 0;
                config = 0;
            }
        }
        Ok("已结束串流")
    }
}

#[cfg(test)]
mod integration {
    include!("mouse_lab.rs");
    use super::*;
    use connect_link::{Device, Notice, Request, Roster, directory::Channel};
    use iroh::SecretKey;
    mod relay_lab {
        include!("../checks/relay_lab.rs");
    }
    async fn expect(w: &mut Channel, ok: impl Fn(&Roster) -> bool) -> Result<Roster> {
        timeout(Duration::from_secs(9), async {
            loop {
                match w.recv::<Notice>().await? {
                    Notice::List(l) if ok(&l) => return Ok(l),
                    Notice::Warning(s) => bail!(s),
                    _ => {}
                }
            }
        })
        .await?
    }
    fn device(key: &SecretKey, name: &str) -> Device {
        Device {
            id: key.public(),
            name: name.into(),
            computer: "Connect QA".into(),
        }
    }
    type Rx = crossbeam_channel::Receiver<Event>;
    fn test_call(id: u64, peer: Device) -> (Call, Rx) {
        let (tx, rx) = crossbeam_channel::bounded(64);
        let events = Events { tx, hwnd: 0 };
        let guard = Arc::new(Guard::default());
        let choice = Settings {
            height: 720,
            fps: 60,
            mbps: 5,
            h264_only: true,
            ..Default::default()
        };
        let test_display = Some(Display {
            width: 2560,
            height: 1440,
            hz: 144,
            dpi: 120,
            hdr: false,
            h264: true,
            main10: false,
            hevc: true,
            choice,
        });
        let prefs = Prefs {
            access: Access {
                sound: false,
                ..Access::default()
            },
            settings: choice,
            ..Default::default()
        };
        (
            Call {
                id,
                pair_key: None,
                peer,
                prefs,
                events,
                guard,
                source: Source::Bars,
                test_display,
            },
            rx,
        )
    }
    async fn take(rx: &Rx, match_event: impl Fn(&Event) -> bool) -> Result<Event> {
        timeout(Duration::from_secs(16), async {
            loop {
                match rx.try_recv() {
                    Ok(e) if match_event(&e) => return Ok(e),
                    Ok(Event::End(_, msg)) => bail!("early end: {msg}"),
                    Ok(Event::Alert(a)) => bail!("unexpected alert: {a}"),
                    Err(crossbeam_channel::TryRecvError::Disconnected) => {
                        bail!("session thread closed")
                    }
                    _ => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await?
    }
    async fn session(
        a: &SecretKey,
        b: &SecretKey,
        direct: bool,
        local_host: bool,
        native: bool,
    ) -> Result<()> {
        let (l, r) = tokio::try_join!(net::bind(a.clone(), direct), net::bind(b.clone(), direct))?;
        timeout(Duration::from_secs(10), async {
            tokio::join!(l.online(), r.online());
        })
        .await?;
        let (mut left, le) = test_call(1, device(b, "乙"));
        let (mut right, re) = test_call(2, device(a, "甲"));
        let scenario=tcp::udp_pair::QA.load(Ordering::Relaxed);
        if matches!(scenario,10..=12) {
            left.guard.nearby_requested.store(true,Ordering::Release);
            left.guard.nearby_agreed.store(true,Ordering::Release);
            right.guard.nearby_agreed.store(scenario!=12,Ordering::Release);
        }
        if tcp::udp_pair::QA.load(Ordering::Relaxed)==7 {
            left.pair_key=Some(a.clone());
            right.pair_key=Some(b.clone());
        }
        for c in [&left, &right] {
            c.guard.loopback_tcp.store(native, Ordering::Release);
        }
        let lt = tokio::spawn(left.run(Start::Dial(l.clone(), local_host)));
        let incoming = timeout(IO, r.accept()).await?.context("accept")?.await?;
        let rt = tokio::spawn(right.run(Start::Incoming(incoming)));
        let Event::Offer(h1) = take(&le, |e| matches!(e, Event::Offer(_))).await? else {
            unreachable!()
        };
        let Event::Offer(h2) = take(&re, |e| matches!(e, Event::Offer(_))).await? else {
            unreachable!()
        };
        ensure!(h1.hosting == local_host && h2.hosting != local_host && h2.incoming);
        tokio::time::sleep(Duration::from_millis(120)).await;
        ensure!(
            le.is_empty() && re.is_empty(),
            "media before explicit consent"
        );
        h2.issue(Action::Accept(Access {
            sound: false,
            ..Default::default()
        }));
        for (rx, h) in [(&le, &h1), (&re, &h2)] {
            let Event::Established(_, access) =
                take(rx, |e| matches!(e, Event::Established(..))).await?
            else {
                unreachable!()
            };
            ensure!(!access.sound && !access.keyboard && !access.mouse && !access.pads);
            if !h.hosting {
                ensure!(h.issue(Action::Ready(0)));
                // Hold the other endpoint before Ready. The viewer window
                // already receives raw input during this part of a redial.
                ensure!(!h.guard.input_ready.load(Ordering::Acquire));
                ensure!(h.issue(Action::RemoteFocus(true)));
                for _ in 0..6000 {
                    ensure!(h.issue(Action::Input(Instant::now(), Input::Delta(1, -1))));
                }
                for (vk, scan) in [(0x11, 0x1d), (0x09, 0x0f), (0x41, 0x1e)] {
                    for down in [true, false] {
                        let key = Input::Key { vk, scan, down, extended: false };
                        ensure!(h.issue(Action::Input(Instant::now(), key)));
                    }
                }
                ensure!(!h.guard.stopped() && h.tx.capacity() >= h.tx.max_capacity() - 1);
            }
        }
        let ((host, he), (view, ve)) = if local_host {
            ((&h1, &le), (&h2, &re))
        } else {
            ((&h2, &re), (&h1, &le))
        };
        ensure!(host.issue(Action::Ready(0)));
        let Event::Stats(_, m) = take(
            ve,
            |e| matches!(e,Event::Stats(_,m) if m.fps>1&&m.format.is_some()),
        )
        .await?
        else {
            unreachable!()
        };
        ensure!(m.route.direct() == (direct || native) && m.format.unwrap().height == 720);
        ensure!(view.guard.input_ready.load(Ordering::Acquire));
        if native && !direct {
            ensure!(
                m.route
                    == match tcp::udp_pair::QA.load(Ordering::Relaxed) {
                        4 => Route::V4,
                        6 => Route::V6,
                        8 | 9 => Route::LanTcp,
                        10 => Route::WifiDirect,
                        _ => Route::Tcp,
                    }
                    && m.decode_us > 0,
                "missing direct media route {:?} ",
                m.route
            );
            for h in [host, view] {
                ensure!(h.guard.tcp.get().is_some_and(|t| t.active()));
            }
        }
        eprintln!(
            "{:?} viewer {}fps {}kbps HW={} encode{}us decode{}us",
            m.route, m.fps, m.kbps, m.hardware, m.encode_us, m.decode_us
        );
        // Exercise a bitrate-only change through both real session endpoints.
        // With the viewer still capped at 5, the host cannot raise the rate.
        // Releasing the viewer limit must reach the frame header without a
        // redial, a codec change or a new display mode.
        let base = m.format.unwrap();
        let limits = |mbps| {
            Action::Settings(Settings {
                height: 720,
                fps: 60,
                mbps,
                h264_only: true,
                ..Default::default()
            })
        };
        if base.kbps == 5000 {
            host.issue(limits(10));
            take(ve, |e| {
                matches!(e, Event::Stats(_, m) if m.fps > 0 &&
                m.format.is_some_and(|f| f.kbps == 5000))
            })
            .await?;
            for (limit, higher) in [(10, true), (5, false)] {
                view.issue(limits(limit));
                let Event::Stats(_, report) = take(ve, |e| matches!(e, Event::Stats(_, m) if m.fps > 0 &&
                    m.format.is_some_and(|f| if higher { f.kbps > 5000 && f.kbps <= 10000 } else { f.kbps == 5000 }))).await?
                else { unreachable!() };
                let frame = report.format.unwrap();
                ensure!(
                    frame
                        == crate::video::Format {
                            kbps: frame.kbps,
                            ..base
                        }
                );
                eprintln!(
                    "live rate {:?} viewer limit={} target={} actual={} kbps",
                    report.route, limit, frame.kbps, report.kbps
                );
            }
            host.issue(limits(5));
        }
        if native && !direct {
            let start = Instant::now();
            host.guard.tcp.get().unwrap().close();
            let Event::Stats(_, m) = take(
                ve,
                |e| matches!(e,Event::Stats(_,m) if m.route==Route::Relay&&m.fps>3&&m.decode_us>0),
            )
            .await?
            else {
                unreachable!()
            };
            eprintln!(
                "Direct recovery {:?} {}fps after {}ms (one second statistics)",
                m.route,
                m.fps,
                start.elapsed().as_millis()
            );
            ensure!(!view.guard.tcp.get().unwrap().live());
        }
        let access = Access {
            mouse: true,
            keyboard: true,
            sound: false,
            pads: false,
        };
        host.issue(Action::SetAccess(access));
        take(ve, |e| matches!(e,Event::Access(_,a) if *a==access)).await?;
        view.issue(Action::RemoteFocus(true));
        view.issue(Action::Input(
            Instant::now(),
            Input::Key {
                vk: 65,
                scan: 30,
                down: true,
                extended: false,
            },
        ));
        view.issue(Action::PauseControl(true));
        view.issue(Action::Chat("测试 · 中文输入".into()));
        take(he, |e| matches!(e,Event::Chat(_,s) if s=="测试 · 中文输入")).await?;
        host.issue(Action::Chat("正在串流 123".into()));
        take(ve, |e| matches!(e,Event::Chat(_,s) if s=="正在串流 123")).await?;
        host.issue(Action::SetAccess(Access {
            sound: false,
            ..Default::default()
        }));
        take(
            ve,
            |e| matches!(e,Event::Access(_,a) if !a.mouse&&!a.keyboard),
        )
        .await?;
        view.issue(Action::Settings(Settings {
            height: 720,
            fps: 30,
            mbps: 5,
            h264_only: true,
            ..Default::default()
        }));
        let Event::Stats(_, m) = take(
            ve,
            |e| matches!(e,Event::Stats(_,m) if m.fps>0&&m.format.is_some_and(|f|f.fps==30)),
        )
        .await?
        else {
            unreachable!()
        };
        eprintln!(
            "acknowledged chat, grant/revoke, 60 -> 30fps, path {:?}, rtt {}ms",
            m.route, m.rtt
        );
        view.issue(Action::End);
        timeout(Duration::from_secs(10), async { tokio::try_join!(lt, rt) }).await??;
        tokio::join!(l.close(), r.close());
        Ok(())
    }
    // Uses generated bars and encoded synthetic stereo. The normal WASAPI
    // render callback erases samples after scheduling; no audible test sound.
    // Observe feedback after authentication, before commanding actual hardware.
    async fn synced(a: &SecretKey, b: &SecretKey, direct: bool, native: bool) -> Result<()> {
        let (l, r) = tokio::try_join!(net::bind(a.clone(), direct), net::bind(b.clone(), direct))?;
        timeout(Duration::from_secs(10), async {
            tokio::join!(l.online(), r.online());
        })
        .await?;
        let (out, inc) = tokio::try_join!(net::dial(&l, b.public()), async {
            Ok::<_, anyhow::Error>(r.accept().await.context("missing peer")?.await?)
        })?;
        let route = net::prefer_direct(&out, Duration::from_millis(2100)).await;
        ensure!(route.direct() == direct);
        let (hc, _) = test_call(11, device(b, "乙"));
        let (vc, _) = test_call(12, device(a, "甲"));
        if native {
            let (mut hs, hr) = out.open_bi().await?;
            hs.write_all(&[42]).await?;
            let (vs, mut vr) = inc.accept_bi().await?;
            vr.read_exact(&mut [0]).await?;
            let mut hw = Wire::with_limit(tokio::io::join(hr, hs), 2060);
            let mut vw = Wire::with_limit(tokio::io::join(vr, vs), 2060);
            let (a, b) = tokio::try_join!(
                tcp::establish(&mut hw, true, &hc.guard, &out, &hc.events),
                tcp::establish(&mut vw, false, &vc.guard, &inc, &vc.events)
            )?;
            ensure!(hc.guard.attach_tcp(a.context("host TCP")?.0));
            ensure!(vc.guard.attach_tcp(b.context("viewer TCP")?.0));
        }
        let mut host_events = hc.guard.tcp.get().and_then(|t| t.inbox());
        let mut viewer_events = vc.guard.tcp.get().and_then(|t| t.inbox());
        let access = Access {
            sound: true,
            pads: true,
            mouse: false,
            keyboard: false,
        };
        let policy = Policy {
            host: hc.display(),
            viewer: vc.display(),
            measured_kbps: 8500,
            relay: !(direct || native),
        };
        let pcm = audio::synthetic_opus()?;
        let hm = Media::start(
            out.clone(),
            hc.guard.clone(),
            Some(policy),
            0,
            Source::Bars,
            144,
        )?;
        let vm = Media::start(inc.clone(), vc.guard.clone(), None, 0, Source::Bars, 144)?;
        let mut host = Ongoing::new(&hc, access, true, hm);
        let mut guest = Ongoing::new(&vc, access, false, vm);
        guest.sink = Some(audio::Playback::muted(guest.media.clock.clone())?);
        vc.guard.viewer_focused.store(true, Ordering::Release);
        guest.subscription = Some(Seat {
            index: 1,
            id: 9,
            period: 10,
            trigger: true,
        });
        host.subscription = guest.subscription;
        host.seen = [31, 9, 0, 0];
        guest.seen = host.seen;
        host.access.pads = false;
        ensure!(!host.test_allowed());
        host.access.pads = true;
        host.access.sound = false;
        ensure!(!host.test_allowed());
        host.access.sound = true;
        host.settings.no_share = true;
        ensure!(!host.test_allowed());
        host.settings.no_share = false;
        host.call.guard.shield.store(true, Ordering::Release);
        ensure!(!host.test_allowed());
        host.call.guard.shield.store(false, Ordering::Release);
        ensure!(host.test_allowed());
        let mut trial_sent = 0;
        let mut timer = interval(Duration::from_millis(audio::FRAME_MS));
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut seq = 0;
        let mut sent = 0;
        let begin = Instant::now();
        while begin.elapsed() < Duration::from_millis(4300) {
            tokio::select! {
                _=timer.tick()=>{
                    let now=Instant::now();
                    host.from_audio(&out,seq,now-Duration::from_millis(audio::FRAME_MS),pcm[seq as usize%pcm.len()].clone());
                    if seq as u64*audio::FRAME_MS>300&&seq as u64*audio::FRAME_MS%40==0{
                        let sample=now-Duration::from_millis(2+(seq%31)as u64);
                        host.feedback(&out,Feedback{index:1,token:9,official:true,pulse:haptics::Pulse([63,27,0,0])},sample);
                        sent+=1;
                        if seq%32==0{
                            host.test_feedback(&out,haptics::Pulse([39,61,29,55]),sample);
                            trial_sent+=1;sent+=2;
                        }
                    }
                    seq+=1;
                }
                packet=inc.read_datagram()=>{let p=packet?;if !guest.media.packet(&p){guest.datagram(&inc,p)}},
                packet=out.read_datagram()=>{let p=packet?;if !host.media.packet(&p){host.datagram(&out,p)}},
                p=tcp::next(&mut viewer_events)=>guest.datagram(&inc,p),
                p=tcp::next(&mut host_events)=>host.datagram(&out,p),
                result=&mut guest.media.task=>{result??;bail!("decoder exited");},
                result=&mut host.media.task=>{result??;bail!("encoder exited");}
            }
        }
        let (actual, rtt) = tcp::path(&inc, &vc.guard);
        if native {
            ensure!(actual == Route::Tcp);
            ensure!(hc.guard.tcp.get().unwrap().sent[1].load(Ordering::Relaxed) > sent);
        }
        let metrics = guest.media.snapshot(&inc, actual, rtt);
        hc.guard.stop();
        vc.guard.stop();
        let mut obs = std::mem::take(&mut guest.sync_stats.samples);
        let accepted = guest.sync_stats.pulses;
        let trial = guest.sync_stats.trial;
        eprintln!(
            "test pulse routes {trial:?} of {trial_sent} each, wrong triggers {}",
            guest.sync_stats.bad_trigger
        );
        ensure!(
            trial_sent > 12
                && trial[0] > trial_sent * 8 / 10
                && trial[1] > trial_sent * 8 / 10
                && trial[2..] == [0, 0]
                && guest.sync_stats.bad_trigger == 0
        );
        drop((host, guest));
        tokio::join!(l.close(), r.close());
        let n = obs.len();
        eprintln!(
            "{actual:?} rtt={rtt}ms video={}fps received={accepted}/{sent} synced={n}",
            metrics.fps
        );
        ensure!(n > 50 && metrics.fps > 8);
        let mut series = |f: fn(&(i64, i64, i64, i64)) -> i64| {
            obs.sort_unstable_by_key(f);
            [f(&obs[n / 2]), f(&obs[n * 95 / 100])]
        };
        let av = series(|s| s.0);
        let before = series(|s| s.1);
        let after = series(|s| s.2);
        let visual = series(|s| s.3);
        eprintln!(
            "estimated [median,p95] ms: sound minus video {av:?}, trigger vs sound {before:?} -> {after:?}, trigger vs video {visual:?}"
        );
        ensure!(after[0] <= before[0] + 2 && after[1] <= 58 && visual[1] <= 65);
        Ok(())
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "Requires scripts/isolated-tests.py. Synthetic bars only."]
    async fn consent_chat_quality_and_swap() -> Result<()> {
        let owner = net::isolated::require()?;
        let guest = SecretKey::generate();
        ensure!(owner.public() == net::owner());
        let mut ow = net::login(device(&owner, "甲"), &owner, u64::MAX).await?;
        expect(&mut ow, |l| l.admin && l.allowed).await?;
        let mut gu = net::login(device(&guest, "乙"), &guest, u64::MAX).await?;
        expect(&mut ow, |l| {
            l.pending.iter().any(|d| d.id == guest.public())
        })
        .await?;
        ow.send(&Request::Admit(guest.public())).await?;
        expect(&mut gu, |l| l.allowed).await?;
        let pass = async {
            for family in [7, 6, 4, 8, 9, 10, 11, 12] {
                if std::env::var_os("CONNECT_QA_LOCAL_ONLY").is_some() && family<8 { continue; }
                tcp::udp_pair::QA.store(family, Ordering::Relaxed);
                session(&owner, &guest, false, matches!(family,4|8|10), true).await?;
                if std::env::var_os("CONNECT_QA_SIM_ONLY").is_some(){break;}
            }
            tcp::udp_pair::QA.store(0, Ordering::Relaxed);
            if std::env::var_os("CONNECT_QA_DIRECT_ONLY").is_some() {
                return Ok(());
            }
            session(&owner, &guest, false, false, false).await?;
            session(&owner, &guest, false, false, false).await?;
            session(&owner, &guest, true, false, true).await?;
            session(&owner, &guest, false, true, false).await?;
            session(&owner, &guest, false, true, true).await?;
            synced(&owner, &guest, true, false).await?;
            synced(&owner, &guest, false, false).await?;
            synced(&owner, &guest, false, true).await?;
            Ok::<_, anyhow::Error>(())
        };
        // The full matrix now outlives the directory server's 65s idle
        // limit. These test logins don't run Engine's normal heartbeats.
        tokio::pin!(pass);
        let mut ping = tokio::time::interval(Duration::from_secs(12));
        let result = loop {
            tokio::select! {
                result = &mut pass => break result,
                _ = ping.tick() => {
                    ow.send(&Request::Ping).await?;
                    gu.send(&Request::Ping).await?;
                }
            }
        };
        result?;
        ow.send(&Request::Remove(guest.public())).await?;
        expect(&mut ow, |l| {
            !l.peers.iter().any(|d| d.id == guest.public()) && !l.offline.contains(&guest.public())
        })
        .await?;
        Ok(())
    }
}
