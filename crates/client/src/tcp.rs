//! Optional, authenticated, per-call TCP data path. The consented iroh
//! session remains live for ordered control, recovery and UDP rediscovery.
//! Send complete encoded frames once. Never tunnel QUIC congestion control
//! or add UDP parity to an already reliable TCP connection.
use super::{IO, Pipe, Signal};
use crate::{
    model::Guard,
    net::{self, Route},
};
use anyhow::{Context, Result, bail, ensure};
use bytes::{BufMut, Bytes, BytesMut};
use iroh::endpoint::Connection;
use serde::{Deserialize, Serialize};
use std::{
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    task::JoinHandle,
    time::timeout,
};
type Tls = tokio_rustls::TlsStream<TcpStream>;
#[path = "tcp_auth.rs"]
mod auth;
#[cfg(test)]
#[path = "../checks/native_tcp.rs"]
pub(crate) mod lab;
#[path = "tcp_paths.rs"]
mod paths;
#[path = "udp_pair.rs"]
pub(crate) mod udp_pair;
#[path = "tcp_punch.rs"]
pub(crate) mod punch;
#[path = "nearby.rs"]
pub(crate) mod nearby;
use paths::Lease;
pub(crate) use paths::{Offer, establish};

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Attempt {
    pub stage: &'static str,
    pub local: u8,
    pub peer: u8,
    pub rx: u8,
    pub ready: u8,
    pub common: u8,
    pub ms: u32,
    pub result: &'static str,
}
pub(super) struct Trace<'a> {
    events: &'a crate::model::Events,
    since: Instant,
    info: Attempt,
}
impl<'a> Trace<'a> {
    pub(super) fn new(events: &'a crate::model::Events, stage: &'static str) -> Self {
        Self {
            events,
            since: Instant::now(),
            info: Attempt { stage, result: "negotiation", ..Default::default() },
        }
    }
    fn outcome(&mut self, reason: &'static str) {
        self.info.result = reason;
    }
    pub(super) fn route(mut self, route: Route) {
        self.outcome(match route {
            Route::V4 => "v4",
            Route::V6 => "v6",
            Route::Tcp => "tcp",
            Route::LanTcp => "lan_tcp",
            Route::WifiDirect => "wifi",
            Route::Lan => "lan",
            Route::Relay => "relay",
            Route::Probing => "probe",
        });
    }
}
impl Drop for Trace<'_> {
    fn drop(&mut self) {
        self.info.ms = self.since.elapsed().as_millis().min(60_000) as u32;
        #[cfg(test)]
        eprintln!("NATIVE trace {:?}", self.info);
        self.events.send(crate::model::Event::Direct(self.info));
    }
}

// Bit 0 is IPv6, bit 1 IPv4. Each family has two authenticated dial roles.
fn families(six: bool, four: bool) -> u8 {
    u8::from(six) | (u8::from(four) << 1)
}
pub(crate) fn public(ip: SocketAddr) -> bool {
    paths::eligible(ip, ip.is_ipv6())
}

const MAX_EVENT: usize = 2048;
const PING: u8 = 250;
const PONG: u8 = 251;
const EVENTS: usize = 32;
const PROBE_BYTES: usize = 224 * 1024;
const WARM: usize = 32 * 1024;
const MAX_IMAGE: usize = crate::video::MAX_FRAME + 45;
struct Channels<S = Tls> {
    quick: S,
    video: S,
}
impl<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin> Channels<S> {
    async fn probe(&mut self, host: bool) -> Result<(u32, u32)> {
        // Each end times one complete exchange on the interactive path.
        let mut rtt = 0;
        for initiator in [true, false] {
            if initiator == host {
                let start = Instant::now();
                self.quick.write_u8(1).await?;
                self.quick.flush().await?;
                ensure!(self.quick.read_u8().await? == 2);
                rtt = start.elapsed().as_millis().clamp(1, 9999) as u32;
            } else {
                ensure!(self.quick.read_u8().await? == 1);
                self.quick.write_u8(2).await?;
                self.quick.flush().await?;
            }
        }
        let mut block = [0; 16 * 1024];
        if host {
            for _ in 0..PROBE_BYTES / block.len() {
                self.video.write_all(&block).await?;
            }
            self.video.flush().await?;
            return Ok((0, rtt));
        }
        let mut start = Instant::now();
        for n in 0..PROBE_BYTES / block.len() {
            self.video.read_exact(&mut block).await?;
            if (n + 1) * block.len() == WARM {
                start = Instant::now();
            }
        }
        let rate = (PROBE_BYTES - WARM) as u64 * 8000 / start.elapsed().as_micros().max(1) as u64;
        Ok((rate.clamp(1, 120_000) as u32, rtt))
    }
}
struct State {
    live: AtomicBool,
    preferred: AtomicBool,
    rtt: AtomicU32,
    lease: Mutex<Option<Lease>>,
    radio: Mutex<Option<nearby::Radio>>,
}
impl State {
    fn finish(&self) {
        self.live.store(false, Ordering::Release);
        self.lease.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.radio.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}
pub(crate) struct Link {
    route: Route,
    #[cfg(test)]
    simulate_relay: bool,
    #[cfg(test)]
    pub(crate) sent: [AtomicU32; 2],
    state: Arc<State>,
    task: JoinHandle<()>,
    events: mpsc::Sender<Bytes>,
    inbox: Mutex<Option<mpsc::Receiver<Bytes>>>,
    frames: mpsc::Sender<Bytes>,
    video: Mutex<Option<mpsc::Receiver<Bytes>>>,
}
impl std::fmt::Debug for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Direct media")
    }
}
impl Drop for Link {
    fn drop(&mut self) {
        self.close();
    }
}
impl Link {
    fn start(ch: Channels, host: bool, lease: Option<Lease>, rtt: u32) -> Arc<Self> {
        Self::start_io(ch, host, lease, rtt, Route::Tcp, None)
    }
    fn start_io<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static>(
        ch: Channels<S>,
        host: bool,
        lease: Option<Lease>,
        rtt: u32,
        route: Route,
        udp: Option<(noq::Endpoint, noq::Connection)>,
    ) -> Arc<Self> {
        let (events, send) = mpsc::channel(EVENTS);
        let (output, inbox) = mpsc::channel(128);
        let (frames, upload) = mpsc::channel(1);
        let (received, video) = mpsc::channel(1);
        let state = Arc::new(State {
            live: AtomicBool::new(true),
            preferred: AtomicBool::new(true),
            rtt: AtomicU32::new(rtt),
            lease: Mutex::new(lease),
            radio: Mutex::new(None),
        });
        let s = state.clone();
        let task = tokio::spawn(async move {
            let _udp_owner = udp;
            let _result = tokio::select! {
                r=interactive(ch.quick,&s,send,output)=>r,
                r=images(ch.video,host,upload,received)=>r,
            };
            s.finish();
        });
        Arc::new(Self {
            route,
            #[cfg(test)]
            simulate_relay: lab::current().is_some(),
            #[cfg(test)]
            sent: Default::default(),
            state,
            task,
            events,
            inbox: Mutex::new(Some(inbox)),
            frames,
            video: Mutex::new(Some(video)),
        })
    }
    pub fn close(&self) {
        self.state.finish();
        self.task.abort();
    }
    pub fn live(&self) -> bool {
        self.state.live.load(Ordering::Acquire)
    }
    pub fn active(&self) -> bool {
        self.live() && self.state.preferred.load(Ordering::Acquire)
    }
    pub fn congested(&self) -> bool {
        self.events.capacity() < EVENTS - 3
    }
    pub fn inbox(&self) -> Option<mpsc::Receiver<Bytes>> {
        self.inbox.lock().ok()?.take()
    }
    pub fn video(&self) -> Option<mpsc::Receiver<Bytes>> {
        self.video.lock().ok()?.take()
    }
    pub async fn picture(&self, b: Bytes) -> bool {
        if !self.active() {
            return false;
        }
        let limit =
            Duration::from_millis(u64::from(self.state.rtt.load(Ordering::Relaxed)).clamp(80, 250));
        if matches!(timeout(limit, self.frames.send(b)).await, Ok(Ok(()))) {
            #[cfg(test)]
            self.sent[0].fetch_add(1, Ordering::Relaxed);
            return true;
        }
        self.close();
        false
    }
    fn choose(&self, original: (Route, u32)) -> (Route, u32, bool) {
        #[cfg(test)]
        let original = if self.simulate_relay {
            (Route::Relay, original.1)
        } else {
            original
        };
        // A verified nearby radio can replace a distant Internet UDP path.
        // A real on-link UDP path always wins. Use the original route again
        // as soon as the separate sockets disconnect.
        let tcp_ms = self.state.rtt.load(Ordering::Relaxed);
        let preferred = crate::rules::tcp_preferred(
            original.0.udp_direct(), original.0 == Route::Lan,
            self.route == Route::WifiDirect, self.live(), original.1, tcp_ms,
        );
        self.state.preferred.store(preferred, Ordering::Release);
        // A concurrent probe can publish a different preference immediately.
        // Keep this decision together; picture() still checks active() before use.
        if preferred && self.live() {
            (self.route, tcp_ms, true)
        } else {
            (original.0, original.1, false)
        }
    }
}
// A separate UDP pair can also be labelled V4/V6, so Route alone is insufficient.
pub(crate) fn media_path(conn: &Connection, guard: &Guard) -> (Route, u32, bool) {
    let route = net::path(conn);
    guard.tcp.get().map_or((route.0, route.1, false), |t| t.choose(route))
}
pub(crate) fn path(conn: &Connection, guard: &Guard) -> (Route, u32) {
    let (route, rtt, _) = media_path(conn, guard);
    (route, rtt)
}
pub(crate) fn send(conn: &Connection, link: Option<&Arc<Link>>, b: Bytes) -> Result<()> {
    if let Some(link) = link
        && link.active()
        && (1..=MAX_EVENT).contains(&b.len())
    {
        if link.events.try_send(b.clone()).is_ok() {
            #[cfg(test)]
            link.sent[1].fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
    }
    conn.send_datagram(b)?;
    Ok(())
}
pub(crate) async fn next(rx: &mut Option<mpsc::Receiver<Bytes>>) -> Bytes {
    if let Some(port) = rx {
        if let Some(b) = port.recv().await {
            return b;
        }
        *rx = None;
    }
    std::future::pending().await
}
async fn images(
    mut tls: impl tokio::io::AsyncWrite + tokio::io::AsyncRead + Unpin,
    host: bool,
    mut input: mpsc::Receiver<Bytes>,
    output: mpsc::Sender<Bytes>,
) -> Result<()> {
    if host {
        while let Some(b) = input.recv().await {
            ensure!((50..=MAX_IMAGE + 4).contains(&b.len()));
            timeout(Duration::from_secs(2), async {
                tls.write_all(&b).await?;
                tls.flush().await
            })
            .await??;
        }
    } else {
        loop {
            let n = tls.read_u32().await? as usize;
            ensure!((46..=MAX_IMAGE).contains(&n));
            let mut b = vec![0; n];
            timeout(Duration::from_secs(2), tls.read_exact(&mut b)).await??;
            ensure!(b[0] == 0x43);
            if output.send(Bytes::from(b)).await.is_err() {
                break;
            }
        }
    }
    Ok(())
}
async fn interactive(
    tls: impl tokio::io::AsyncWrite + tokio::io::AsyncRead + Unpin,
    state: &State,
    mut input: mpsc::Receiver<Bytes>,
    out: mpsc::Sender<Bytes>,
) -> Result<()> {
    let (mut rd, mut wr) = tokio::io::split(tls);
    let (reply, mut replies) = mpsc::channel(4);
    let start = Instant::now();
    let now = || start.elapsed().as_micros() as u64;
    let tx = async {
        // Avoid locking the RTT sample to common half-second traffic bursts.
        let mut beat = tokio::time::interval(Duration::from_millis(457));
        beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut buf = BytesMut::with_capacity(4096);
        loop {
            let b: Bytes = tokio::select! {
                p=input.recv()=>p.context("控制已结束")?,
                r=replies.recv()=>r.context("探测已结束")?,
                _=beat.tick()=>{let mut b=BytesMut::with_capacity(9);b.put_u8(PING);b.put_u64(now());b.freeze()},
            };
            buf.clear();
            buf.put_u16(b.len() as u16);
            buf.extend_from_slice(&b);
            // Batch only events already present. Never wait to fill a packet.
            while buf.len() < 1200 {
                let Ok(b) = input.try_recv() else { break };
                buf.put_u16(b.len() as u16);
                buf.extend_from_slice(&b);
            }
            timeout(Duration::from_millis(350), async {
                wr.write_all(&buf).await?;
                wr.flush().await
            })
            .await??;
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    let rx = async {
        let mut last = Instant::now();
        let mut buf = [0; MAX_EVENT];
        loop {
            let limit = Duration::from_secs(3).saturating_sub(last.elapsed());
            let n = timeout(limit, rd.read_u16()).await?? as usize;
            ensure!((1..=MAX_EVENT).contains(&n));
            timeout(Duration::from_millis(700), rd.read_exact(&mut buf[..n])).await??;
            match buf[0] {
                PING if n == 9 => {
                    buf[0] = PONG;
                    reply.try_send(Bytes::copy_from_slice(&buf[..n]))?;
                }
                PONG if n == 9 => {
                    let sent = u64::from_be_bytes(buf[1..9].try_into()?);
                    let sample = (now().checked_sub(sent).context("错误的探测时间")? / 1000)
                        .clamp(1, 9999) as u32;
                    let old = state.rtt.load(Ordering::Relaxed);
                    state
                        .rtt
                        .store((old * 3 + sample + 2) / 4, Ordering::Relaxed);
                    last = Instant::now();
                }
                _ => {
                    // Retransmission can release an entire input burst in a
                    // single read. Keep ordinary delivery non-blocking, but
                    // give the consumer one bounded chance to drain the
                    // burst before declaring this path stalled.
                    match out.try_send(Bytes::copy_from_slice(&buf[..n])) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(data)) => {
                            timeout(Duration::from_millis(100), out.send(data)).await??;
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => break,
                    }
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    };
    tokio::select! {r=tx=>r,r=rx=>r}
}
