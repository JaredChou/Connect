//! Feasibility experiment only. Two in-process peers with disposable keys,
//! one preconnected loopback TCP stream, no discovery service or relay.
//! The endpoint adapter follows iroh 1.7's custom-transport example.
use super::SimulatedPair;
use crate::net;
use anyhow::{Context, Result, ensure};
use iroh::{
    Endpoint, EndpointAddr, RelayMode, TransportAddr,
    endpoint::{
        Connection, presets,
        transports::{CustomEndpoint, CustomSender, CustomTransport, RecvInfo, Transmit},
    },
};
use iroh_base::CustomAddr;
use std::{
    io,
    net::IpAddr,
    sync::{Arc, Mutex},
    task::{Context as Task, Poll},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    time::{Duration, Instant, sleep_until},
};

const MAX: usize = 2048;
const DEPTH: usize = 256;

// A regular TCP simultaneous-open is very sensitive to timing. Measure it
// separately; no listener, guessed port, external IP or user network here.
async fn simultaneous(ip: IpAddr) -> Result<()> {
    use tokio::{net::TcpSocket, sync::Barrier};
    ensure!(ip.is_loopback());
    let bound = || -> io::Result<TcpSocket> {
        let socket = if ip.is_ipv4() {
            TcpSocket::new_v4()?
        } else {
            TcpSocket::new_v6()?
        };
        socket.bind((ip, 0).into())?;
        Ok(socket)
    };
    let a = bound()?;
    let b = bound()?;
    let (x, y) = (a.local_addr()?, b.local_addr()?);
    let barrier = Arc::new(Barrier::new(2));
    let dial = |s: TcpSocket, addr: std::net::SocketAddr| {
        let start = barrier.clone();
        tokio::spawn(async move {
            start.wait().await;
            tokio::time::timeout(Duration::from_millis(350), s.connect(addr)).await
        })
    };
    let (aa, bb) = tokio::join!(dial(a, y), dial(b, x));
    let (mut one, mut two) = (aa???, bb???);
    ensure!(one.peer_addr()? == y && two.peer_addr()? == x);
    one.write_all(b"x").await?;
    ensure!(two.read_u8().await? == b'x');
    two.write_all(b"y").await?;
    ensure!(one.read_u8().await? == b'y');
    Ok(())
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "Measure simultaneous open on paired loopback sockets, without listeners"]
async fn tcp_both_dial() -> Result<()> {
    for ip in [
        IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
    ] {
        let mut connected = 0;
        let mut refused = 0;
        let mut late = 0;
        for _ in 0..12 {
            match tokio::time::timeout(Duration::from_secs(1), simultaneous(ip)).await? {
                Ok(()) => connected += 1,
                Err(e) if e.is::<tokio::time::error::Elapsed>() => late += 1,
                Err(e)
                    if e.downcast_ref::<io::Error>()
                        .is_some_and(|e| e.kind() == io::ErrorKind::ConnectionRefused) =>
                {
                    refused += 1
                }
                Err(e) => return Err(e),
            }
        }
        eprintln!(
            "TCP SIMULTANEOUS IPv{} paired={connected}/12 refused={refused} deadline={late}",
            if ip.is_ipv4() { 4 } else { 6 }
        );
    }
    Ok(())
}

// A delay to application delivery, not OS packet loss. Never change the
// machine's routing or firewall. Keep original byte order through a pause.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Condition {
    Local,
    Delayed,
    InputStall,
    VideoStall,
}
impl Condition {
    pub fn target(self) -> u32 {
        if self == Self::Local { 0 } else { 80 }
    }
    fn delivery(self, start: Instant, now: Instant, receiver_is_host: bool) -> Instant {
        let normal = now + Duration::from_millis(u64::from(self.target()) / 2);
        if !matches!(
            (self, receiver_is_host),
            (Self::InputStall, true) | (Self::VideoStall, false)
        ) {
            return normal;
        }
        let dt = now.saturating_duration_since(start).as_micros() as u64;
        if dt < 1_000_000 {
            return normal;
        }
        normal + Duration::from_micros(80_000u64.saturating_sub(dt % 500_000))
    }
}
fn addr(side: u8) -> CustomAddr {
    CustomAddr::from((net::LAB_LOOPBACK_TCP, &[side][..]))
}
#[derive(Debug, Clone)]
struct Port {
    local: CustomAddr,
    remote: CustomAddr,
    addrs: n0_watcher::Watchable<Vec<CustomAddr>>,
    tx: mpsc::Sender<Vec<u8>>,
    rx: Arc<Mutex<mpsc::Receiver<Vec<u8>>>>,
}
struct Pump {
    socket: TcpStream,
    from_stack: mpsc::Receiver<Vec<u8>>,
    to_stack: mpsc::Sender<Vec<u8>>,
}
impl Pump {
    async fn run(self, condition: Condition, receiver_is_host: bool) -> Result<()> {
        let Self {
            socket,
            mut from_stack,
            to_stack,
        } = self;
        let (mut rd, mut wr) = socket.into_split();
        let send = async {
            while let Some(packet) = from_stack.recv().await {
                wr.write_all(&packet).await?;
            }
            Ok::<(), anyhow::Error>(())
        };
        let (queued, mut ordered) = mpsc::channel::<(Instant, Vec<u8>)>(1024);
        let start = Instant::now();
        let receive = async {
            loop {
                let length = rd.read_u16().await? as usize;
                ensure!((1..=MAX).contains(&length));
                let mut packet = vec![0; length];
                rd.read_exact(&mut packet).await?;
                let due = condition.delivery(start, Instant::now(), receiver_is_host);
                if queued.send((due, packet)).await.is_err() {
                    return Ok::<(), anyhow::Error>(());
                }
            }
        };
        let deliver = async {
            while let Some((due, packet)) = ordered.recv().await {
                if due > Instant::now() {
                    sleep_until(due).await;
                }
                if to_stack.send(packet).await.is_err() {
                    break;
                }
            }
            Ok::<(), anyhow::Error>(())
        };
        tokio::select! {s=send=>s,r=receive=>r,d=deliver=>d}
    }
}
impl CustomTransport for Port {
    fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>> {
        Ok(Box::new(self.clone()))
    }
}
impl CustomEndpoint for Port {
    fn watch_local_addrs(&self) -> n0_watcher::Direct<Vec<CustomAddr>> {
        self.addrs.watch()
    }
    fn create_sender(&self) -> Arc<dyn CustomSender> {
        Arc::new(self.clone())
    }
    fn poll_recv(
        &mut self,
        cx: &mut Task<'_>,
        bufs: &mut [io::IoSliceMut<'_>],
        metas: &mut [noq::udp::RecvMeta],
        infos: &mut [RecvInfo],
    ) -> Poll<io::Result<usize>> {
        let mut rx = self.rx.lock().unwrap();
        let mut n = 0;
        for ((buf, meta), info) in bufs.iter_mut().zip(metas).zip(infos) {
            match rx.poll_recv(cx) {
                Poll::Ready(Some(b)) if b.len() <= buf.len() => {
                    buf[..b.len()].copy_from_slice(&b);
                    meta.len = b.len();
                    meta.stride = b.len();
                    *info = RecvInfo::new(self.remote.clone(), Some(self.local.clone()));
                    n += 1;
                }
                Poll::Ready(Some(_)) => {
                    return Poll::Ready(Err(io::Error::other("oversize packet")));
                }
                Poll::Ready(None) => {
                    return Poll::Ready(Err(io::Error::other("TCP reader stopped")));
                }
                Poll::Pending => break,
            }
        }
        if n == 0 {
            Poll::Pending
        } else {
            Poll::Ready(Ok(n))
        }
    }
}
impl CustomSender for Port {
    fn is_valid_send_addr(&self, dst: &CustomAddr) -> bool {
        *dst == self.remote
    }
    fn poll_send(
        &self,
        _: &mut Task<'_>,
        dst: &CustomAddr,
        _: Option<&CustomAddr>,
        t: &Transmit<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.is_valid_send_addr(dst) || t.contents.is_empty() {
            return Poll::Ready(Err(io::Error::other("unpaired endpoint")));
        }
        for b in t
            .contents
            .chunks(t.segment_size.unwrap_or(t.contents.len()))
        {
            if b.len() > MAX {
                return Poll::Ready(Err(io::Error::other("oversize datagram")));
            }
            let mut packet = Vec::with_capacity(b.len() + 2);
            packet.extend_from_slice(&(b.len() as u16).to_be_bytes());
            packet.extend_from_slice(b);
            if self.tx.try_send(packet).is_err() {
                return Poll::Ready(Err(io::Error::other("test TCP queue full or closed")));
            }
        }
        Poll::Ready(Ok(()))
    }
}
async fn endpoint(socket: TcpStream, side: u8) -> Result<(Endpoint, Pump)> {
    ensure!(socket.local_addr()?.ip().is_loopback() && socket.peer_addr()?.ip().is_loopback());
    socket.set_nodelay(true)?;
    let (tx, from_stack) = mpsc::channel(DEPTH);
    let (to_stack, rx) = mpsc::channel(DEPTH);
    let port = Port {
        local: addr(side),
        remote: addr(side ^ 1),
        addrs: n0_watcher::Watchable::new(vec![addr(side)]),
        tx,
        rx: Arc::new(Mutex::new(rx)),
    };
    let ep = Endpoint::builder(presets::Minimal)
        .clear_ip_transports()
        .relay_mode(RelayMode::Disabled)
        .clear_relay_transports()
        .alpns(vec![net::MEDIA4.to_vec()])
        .transport_config(net::transport(true))
        .add_custom_transport(Arc::new(port))
        .bind()
        .await?;
    ensure!(ep.bound_sockets().is_empty(), "unexpected IP socket");
    Ok((
        ep,
        Pump {
            socket,
            from_stack,
            to_stack,
        },
    ))
}
pub(crate) fn only_tcp(a: &Connection, b: &Connection) -> Result<()> {
    for conn in [a, b] {
        ensure!(conn.alpn() == net::MEDIA4);
        let paths = conn.paths();
        ensure!(paths.iter().any(|p| p.is_selected()));
        ensure!(paths.iter().all(
            |p| matches!(p.remote_addr(),TransportAddr::Custom(c) if c.id()==net::LAB_LOOPBACK_TCP)
        ));
    }
    Ok(())
}
pub(crate) async fn pair(ip: IpAddr, reverse: bool, condition: Condition) -> Result<SimulatedPair> {
    ensure!(ip.is_loopback());
    let listener = TcpListener::bind((ip, 0)).await?;
    let (dialed, (accepted, _)) = tokio::try_join!(
        TcpStream::connect(listener.local_addr()?),
        listener.accept()
    )?;
    drop(listener);
    let (left, right) = if reverse {
        (dialed, accepted)
    } else {
        (accepted, dialed)
    };
    let ((a, pa), (b, pb)) = tokio::try_join!(endpoint(left, 0), endpoint(right, 1))?;
    let pump = tokio::spawn(async move {
        tokio::select! {s=pa.run(condition,true)=>s,r=pb.run(condition,false)=>r}
    });
    let target = EndpointAddr::new(b.id()).with_addrs([TransportAddr::Custom(addr(1))]);
    let (out, inc) = tokio::try_join!(
        async { Ok::<_, anyhow::Error>(a.connect(target, net::MEDIA4).await?) },
        async { Ok::<_, anyhow::Error>(b.accept().await.context("inbound")?.await?) }
    )?;
    ensure!(out.remote_id() == b.id() && inc.remote_id() == a.id());
    only_tcp(&out, &inc)?;
    Ok((a, b, out, inc, pump))
}
