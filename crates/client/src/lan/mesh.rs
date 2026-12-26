//! One temporary adapter for this roster, one authenticated QUIC connection
//! per approved peer. No screen, input, discovery or router permissions.
use super::{
    MTU, Pair, Stage, adapter,
    icmp::{Disposition, Echo},
};
use crate::{
    model::{Event, Events},
    net,
};
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use connect_link::{Id, MAX_PEERS, Roster, Wire};
use iroh::{
    Endpoint,
    endpoint::{Connection, RecvStream, SendStream},
};
use std::{
    collections::HashMap,
    future::Future,
    hash::{BuildHasher, RandomState},
    net::Ipv4Addr,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{Notify, mpsc, oneshot, watch},
    task::JoinHandle,
    time::{MissedTickBehavior, interval, sleep, timeout},
};
#[cfg(any(test, feature = "diagnostics"))]
#[path = "mesh_tests.rs"]
mod tests;
const IO: Duration = Duration::from_secs(6);
const WAIT: Duration = Duration::from_secs(80);
const READY: &[u8] = b"ready";
const PULSE: &[u8] = b"p";
const TX_QUEUE: usize = 64;
// A connection migration should not ask the user for admin rights again.
// Only the /32 on this computer may remain, never a peer's route.
const RECONNECT: Duration = Duration::from_secs(30);
const RESCUE: Duration = Duration::from_secs(7);
const PING_TIMEOUT: Duration = Duration::from_secs(2);
const PING_TAG: &[u8; 8] = b"CN-vping";
const PING_ID: u16 = 0x434e;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MeshState {
    Disabled,
    Offline,
    #[default]
    Waiting,
    Adapter,
    Denied,
    AdapterError,
    Conflict,
    Ready,
    Timeout,
    Busy,
}
struct Probe {
    nonce: [u8; 8],
    started: Instant,
    result: oneshot::Sender<u32>,
}
#[derive(Default)]
struct Monitor {
    state: MeshState,
    connection: Option<Connection>,
    pending: Option<Probe>,
}
#[derive(Default)]
struct Registry {
    peers: HashMap<Id, Weak<Approval>>,
    error: Option<MeshState>,
}
/// A weak, read-only view. It cannot open a socket, renew an approval,
/// recreate an adapter, or hold an obsolete mesh alive across logout.
#[derive(Default, Clone)]
pub struct MeshDiag(Weak<Mutex<Registry>>);
impl MeshDiag {
    fn peer(&self, id: Id) -> std::result::Result<Arc<Approval>, MeshState> {
        let store = self.0.upgrade().ok_or(MeshState::Disabled)?;
        let state = store.lock().unwrap_or_else(|e| e.into_inner());
        if !state.peers.contains_key(&id) {
            return Err(MeshState::Offline);
        }
        if let Some(failure) = state.error {
            return Err(failure);
        }
        state
            .peers
            .get(&id)
            .and_then(Weak::upgrade)
            .filter(|p| p.valid())
            .ok_or(MeshState::Offline)
    }
    pub fn state(&self, id: Id) -> MeshState {
        match self.peer(id) {
            Ok(p) => p.monitor.lock().unwrap_or_else(|e| e.into_inner()).state,
            Err(s) => s,
        }
    }
    /// One ICMP round trip through the already established QUIC datagram
    /// channel. No IP argument or raw packet can be supplied by the caller.
    pub async fn ping(&self, id: Id) -> (MeshState, Option<u32>) {
        let (session, result) = match self.peer(id).and_then(|p| p.probe()) {
            Ok(rx) => rx,
            Err(s) => return (s, None),
        };
        let response = timeout(PING_TIMEOUT, result).await;
        let current = self.state(id);
        if current != MeshState::Ready {
            return (current, None);
        }
        // Discard an old result if a reconnect crossed the reply.
        if !self.peer(id).is_ok_and(|p| {
            p.monitor
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .connection
                .as_ref()
                .is_some_and(|c| c.stable_id() == session)
        }) {
            return (MeshState::Waiting, None);
        }
        match response {
            Ok(Ok(ms)) => (MeshState::Ready, Some(ms)),
            Ok(Err(_)) => (MeshState::Waiting, None),
            Err(_) => (MeshState::Timeout, None),
        }
    }
}

struct Approval {
    id: Id,
    pair: Pair,
    allowed: AtomicBool,
    linked: watch::Sender<bool>,
    events: Events,
    monitor: Mutex<Monitor>,
}
impl Approval {
    fn valid(&self) -> bool {
        self.allowed.load(Ordering::Acquire)
    }
    fn stage(&self, stage: Option<Stage>) {
        let _guard = self.monitor.lock().unwrap_or_else(|e| e.into_inner());
        if self.valid() {
            self.events.send(Event::Mesh(self.id, stage));
        }
    }
    fn status(&self, state: MeshState) {
        let mut m = self.monitor.lock().unwrap_or_else(|e| e.into_inner());
        if self.valid() || state == MeshState::Offline {
            *m = Monitor {
                state,
                ..Default::default()
            };
            self.linked.send_if_modified(std::mem::take);
        }
    }
    fn activate(&self, conn: &Connection) -> Result<()> {
        let mut m = self.monitor.lock().unwrap_or_else(|e| e.into_inner());
        ensure!(self.valid() && conn.remote_id() == self.id && conn.alpn() == net::AUTO);
        m.state = MeshState::Ready;
        m.connection = Some(conn.clone());
        self.linked.send_replace(true);
        Ok(())
    }
    fn probe(&self) -> std::result::Result<(usize, oneshot::Receiver<u32>), MeshState> {
        let mut m = self.monitor.lock().unwrap_or_else(|e| e.into_inner());
        if !self.valid() {
            return Err(MeshState::Offline);
        }
        let Some(conn) = m.connection.as_ref() else {
            return Err(m.state);
        };
        if m.pending.as_ref().is_some_and(|q| !q.result.is_closed()) {
            return Err(MeshState::Busy);
        }
        let started = Instant::now();
        let nonce = RandomState::new()
            .hash_one((self.id, started))
            .to_be_bytes();
        let mut payload = [0u8; 16];
        payload[..8].copy_from_slice(PING_TAG);
        payload[8..].copy_from_slice(&nonce);
        let mut packet = Vec::with_capacity(44);
        etherparse::PacketBuilder::ipv4(self.pair.local.octets(), self.pair.other.octets(), 64)
            .icmpv4_echo_request(PING_ID, u16::from_be_bytes([nonce[0], nonce[1]]))
            .write(&mut packet, &payload)
            .map_err(|_| MeshState::AdapterError)?;
        conn.send_datagram(packet.into())
            .map_err(|_| MeshState::Waiting)?;
        let session = conn.stable_id();
        let (result, rx) = oneshot::channel();
        m.pending = Some(Probe {
            nonce,
            started,
            result,
        });
        Ok((session, rx))
    }
    // Called only after the IP tuple, fragment flags and both checksums
    // have been verified. Late probe replies never go to Windows.
    fn consume_reply(&self, b: &[u8]) -> bool {
        if b.len() != 44
            || b[9] != 1
            || b[20] != 0
            || b[24..26] != PING_ID.to_be_bytes()
            || &b[28..36] != PING_TAG
        {
            return false;
        }
        let mut m = self.monitor.lock().unwrap_or_else(|e| e.into_inner());
        if self.valid()
            && m.pending
                .as_ref()
                .is_some_and(|q| q.nonce == b[36..44] && q.nonce[..2] == b[26..28])
            && let Some(probe) = m.pending.take()
        {
            let _ = probe
                .result
                .send(probe.started.elapsed().as_millis().clamp(1, 9999) as u32);
        }
        true
    }
}
struct Member {
    grant: Arc<Approval>,
    incoming: mpsc::Sender<Connection>,
    task: JoinHandle<()>,
}
impl Drop for Member {
    fn drop(&mut self) {
        // Revocation must also gate already queued datagrams before either
        // async worker has a chance to observe task cancellation.
        self.grant.allowed.store(false, Ordering::Release);
        self.grant.status(MeshState::Offline);
        self.grant.events.send(Event::Mesh(self.grant.id, None));
        self.task.abort();
    }
}
/// Fresh per connection. A packet queued by the previous connection cannot
/// follow a reconnect or a change of address, even if its IPv4 tuple matches.
struct Session {
    grant: Arc<Approval>,
    active: AtomicBool,
    retired: AtomicBool,
}
impl Session {
    fn up(&self) -> bool {
        self.active.load(Ordering::Acquire) && self.grant.valid()
    }
}
struct Binding {
    session: Arc<Session>,
    output: mpsc::Sender<Bytes>,
}
impl Binding {
    fn expired(&self) -> bool {
        self.output.is_closed()
            || self.session.retired.load(Ordering::Acquire)
            || !self.session.grant.valid()
    }
}
struct Attach {
    binding: Binding,
    result: oneshot::Sender<bool>,
}
struct Packet(Arc<Session>, Bytes);
#[derive(Clone)]
struct Hub {
    attach: mpsc::Sender<Attach>,
    writes: mpsc::Sender<Packet>,
    release: Arc<Notify>,
    busy: Arc<AtomicBool>,
}
struct Channels {
    attach: mpsc::Receiver<Attach>,
    writes: mpsc::Receiver<Packet>,
    release: Arc<Notify>,
    busy: Arc<AtomicBool>,
}
impl Hub {
    fn pair() -> (Self, Channels) {
        let (attach, attaches) = mpsc::channel(MAX_PEERS);
        let (writes, packets) = mpsc::channel(128);
        let release = Arc::new(Notify::new());
        let busy = Arc::new(AtomicBool::new(false));
        (
            Self {
                attach,
                writes,
                release: release.clone(),
                busy: busy.clone(),
            },
            Channels {
                attach: attaches,
                writes: packets,
                release,
                busy,
            },
        )
    }
}

pub struct Mesh {
    ep: Endpoint,
    events: Events,
    members: HashMap<Id, Member>,
    hub: Hub,
    device: JoinHandle<()>,
    registry: Arc<Mutex<Registry>>,
    #[cfg(test)]
    loopback: Option<tests::Loopback>,
}
impl Mesh {
    pub fn diagnostics(&self) -> MeshDiag {
        MeshDiag(Arc::downgrade(&self.registry))
    }
    pub fn new(ep: Endpoint, events: Events) -> Self {
        #[cfg(test)]
        if net::isolated::SITE.get().is_some(){
            // No UAC or real routes in the integrated directory tests.
            return Self::with_adapter(ep,events,|pair|async move{
                let (local,remote)=tokio::io::duplex(64*1024);
                let worker=tokio::spawn(async move{
                    let mut wire=Wire::new(remote);
                    let mut routes=std::collections::BTreeSet::from([pair.other.octets()[3]]);
                    while let Ok(b)=wire.bytes().await{
                        let [op,n]=*b else{break};
                        let changed=match op{1=>routes.insert(n),2=>routes.remove(&n),_=>false};
                        if !changed || wire.send_bytes(Bytes::from(vec![op,n,0])).await.is_err(){break}
                    }
                });
                Ok((Wire::new(local),worker))
            });
        }
        Self::with_adapter(ep, events, adapter::open_mesh)
    }
    fn with_adapter<T, H, F, U>(ep: Endpoint, events: Events, open: F) -> Self
    where
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        H: Send + 'static,
        F: Fn(Pair) -> U + Send + 'static,
        U: Future<Output = Result<(Wire<T>, H)>> + Send + 'static,
    {
        let (hub, mut channels) = Hub::pair();
        let notify = events.clone();
        let registry = Arc::new(Mutex::new(Registry::default()));
        let failure = Arc::downgrade(&registry);
        let device = tokio::spawn(async move {
            // Return promptly when access is denied. Retrying every network
            // heartbeat would trap the user in repeated elevation prompts.
            let result = drive(&mut channels, open).await;
            channels.busy.store(false, Ordering::Release);
            if let Err(e) = result {
                let msg = e.to_string();
                if let Some(registry) = failure.upgrade() {
                    registry.lock().unwrap_or_else(|e| e.into_inner()).error =
                        Some(if msg.starts_with("没有获得") {
                            MeshState::Denied
                        } else if msg.contains("冲突") {
                            MeshState::Conflict
                        } else {
                            MeshState::AdapterError
                        });
                }
                let safe = if msg.starts_with("虚拟")
                    || msg.starts_with("没有获得")
                    || msg.starts_with("程序目录")
                {
                    msg
                } else {
                    "自动组网已暂停，请在设置中重新开启".into()
                };
                notify.send(Event::Alert(safe));
                #[cfg(test)]
                eprintln!("mesh adapter: {e:#}");
            }
        });
        Self {
            ep,
            events,
            members: Default::default(),
            hub,
            device,
            registry,
            #[cfg(test)]
            loopback: None,
        }
    }
    pub fn busy(&self) -> bool {
        self.hub.busy.load(Ordering::Acquire)
    }
    pub fn connected(&self, id: Id) -> bool {
        self.members
            .get(&id)
            .is_some_and(|m| *m.grant.linked.borrow())
    }
    pub fn watch(&self, id: Id) -> Option<watch::Receiver<bool>> {
        self.members.get(&id).map(|m| m.grant.linked.subscribe())
    }
    pub fn revoke(&mut self, id: Id) {
        self.members.remove(&id);
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .peers
            .remove(&id);
        self.hub.release.notify_one();
    }
    pub fn configure(&mut self, roster: &Roster) {
        let me = self.ep.id();
        let owner = net::owner();
        let local = roster
            .address(owner, me)
            .filter(|_| roster.peers.len() <= MAX_PEERS && roster.valid_leases(me));
        let Some(local) = local else {
            self.members.clear();
            self.registry
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .peers
                .clear();
            self.hub.release.notify_one();
            return;
        };
        self.members.retain(|id, m| {
            m.grant.pair.local == local
                && roster.peers.iter().any(|p| p.id == *id)
                && roster.address(owner, *id) == Some(m.grant.pair.other)
        });
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .peers
            .retain(|id, _| self.members.contains_key(id));
        self.hub.release.notify_one();
        if self.device.is_finished() {
            let mut state = self.registry.lock().unwrap_or_else(|e| e.into_inner());
            for peer in &roster.peers {
                state.peers.entry(peer.id).or_default();
            }
            return;
        }
        for peer in &roster.peers {
            let id = peer.id;
            let Some(other) = roster.address(owner, id) else {
                continue;
            };
            if self.members.contains_key(&id) || local == other {
                continue;
            }
            let (incoming, rx) = mpsc::channel(1);
            let grant = Arc::new(Approval {
                id,
                pair: Pair { local, other },
                allowed: AtomicBool::new(true),
                linked: watch::channel(false).0,
                events: self.events.clone(),
                monitor: Mutex::new(Monitor::default()),
            });
            self.registry
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .peers
                .insert(id, Arc::downgrade(&grant));
            let task = tokio::spawn(maintain(
                self.ep.clone(),
                grant.clone(),
                self.hub.clone(),
                rx,
                #[cfg(test)]
                self.loopback.clone(),
            ));
            self.members.insert(
                id,
                Member {
                    grant,
                    incoming,
                    task,
                },
            );
        }
    }
    pub fn incoming(&mut self, conn: Connection) {
        let id = conn.remote_id();
        let member = self.members.get(&id).filter(|m| {
            id != self.ep.id()
                && conn.alpn() == net::AUTO
                && m.grant.valid()
                && !self.connected(id)
                && !self.device.is_finished()
        });
        let Some(member) = member else {
            conn.close(1u32.into(), b"unavailable");
            return;
        };
        if let Err(e) = member.incoming.try_send(conn) {
            e.into_inner().close(1u32.into(), b"busy");
        }
    }
}
impl Drop for Mesh {
    fn drop(&mut self) {
        self.members.clear();
        self.device.abort();
    }
}

type Control = Wire<tokio::io::Join<RecvStream, SendStream>>;
struct Candidate {
    conn: Connection,
    ctrl: Control,
    started: Instant,
    reverse: bool,
    dial: bool,
}
const OFFER: &[u8] = b"reverse";
const ACCEPT: &[u8] = b"confirm";
async fn negotiate(
    ep: &Endpoint,
    conn: Connection,
    grant: &Approval,
    dial: bool,
) -> Result<Candidate> {
    ensure!(grant.valid() && conn.remote_id() == grant.id && conn.alpn() == net::AUTO);
    let started = Instant::now();
    let (s, r) = if dial {
        timeout(IO, conn.open_bi()).await??
    } else {
        timeout(IO, conn.accept_bi()).await??
    };
    let mut ctrl = Wire::with_limit(tokio::io::join(r, s), 16);
    timeout(
        IO,
        ctrl.send_bytes(Bytes::copy_from_slice(&grant.pair.encode())),
    )
    .await??;
    ensure!(timeout(IO, ctrl.bytes()).await??.as_ref() == grant.pair.reverse().encode());
    ensure!(conn.max_datagram_size().unwrap_or(0) >= MTU && grant.valid());
    let reverse = dial != (ep.id() < grant.id);
    if reverse {
        if dial {
            // Only the lower ID may select the rescue. Until then the
            // preferred inbound handshake can still cancel this candidate.
            ensure!(timeout(IO, ctrl.bytes()).await??.as_ref() == OFFER);
        } else {
            // If the two attempts crossed, prefer the original direction.
            sleep(Duration::from_millis(280)).await;
        }
    }
    ensure!(grant.valid() && conn.close_reason().is_none());
    Ok(Candidate {
        conn,
        ctrl,
        started,
        reverse,
        dial,
    })
}

// Incoming handshakes run during the entire outbound backoff and dial.
// An old client continues using the unmodified lower-ID-first handshake.
async fn choose<D, F>(
    ep: &Endpoint,
    grant: &Approval,
    incoming: &mut mpsc::Receiver<Connection>,
    pause: Duration,
    dial: D,
) -> Option<Candidate>
where
    D: Fn() -> F,
    F: Future<Output = Result<Connection>>,
{
    let primary = ep.id() < grant.id;
    let listen = async {
        while let Some(conn) = incoming.recv().await {
            if let Ok(c) = negotiate(ep, conn, grant, false).await {
                return Some(c);
            }
        }
        None
    };
    let outbound = async {
        let mut delay = pause;
        let mut retry = if primary { 2 } else { 20 };
        while grant.valid() && !ep.is_closed() {
            if !delay.is_zero() {
                sleep(delay).await;
            }
            if !grant.valid() {
                break;
            }
            grant.stage(Some(Stage::Await));
            if let Ok(conn) = dial().await
                && let Ok(c) = negotiate(ep, conn, grant, true).await
            {
                return Some(c);
            }
            grant.stage(None);
            delay = Duration::from_secs(retry);
            retry = (retry * 2).min(if primary { 24 } else { 60 });
        }
        None
    };
    tokio::select! {
        biased;
        c=listen=>c,
        c=outbound=>c,
    }
}
async fn maintain(
    ep: Endpoint,
    grant: Arc<Approval>,
    hub: Hub,
    mut incoming: mpsc::Receiver<Connection>,
    #[cfg(test)] loopback: Option<tests::Loopback>,
) {
    let primary = ep.id() < grant.id;
    let mut pause = if primary { Duration::ZERO } else { RESCUE };
    let mut backoff = 2;
    grant.stage(Some(Stage::Await));
    while grant.valid() && !hub.attach.is_closed() && !ep.is_closed() {
        let candidate = tokio::select! {
            c=choose(&ep,&grant,&mut incoming,pause,||async{
                #[cfg(test)]
                if let Some(routes)=&loopback{return routes.dial(&ep,grant.id).await;}
                net::dial_protocol(&ep,grant.id,net::AUTO).await
            })=>c,
            _=hub.attach.closed()=>None,
        };
        let Some(c) = candidate else { break };
        let started = Instant::now();
        let conn = c.conn.clone();
        let result = run(&ep, c, grant.clone(), &hub).await;
        conn.close(0u32.into(), b"finished");
        #[cfg(test)]
        if let Err(e) = &result {
            eprintln!("mesh peer: {e:#}");
        }
        drop(result);
        if started.elapsed() > Duration::from_secs(12) {
            backoff = 2;
        }
        pause = if primary {
            Duration::from_secs(backoff)
        } else {
            RESCUE
        };
        backoff = (backoff * 2).min(24);
        grant.stage(None);
    }
    grant.stage(None);
}
struct Mounted {
    session: Arc<Session>,
    release: Arc<Notify>,
}
impl Drop for Mounted {
    fn drop(&mut self) {
        self.session.active.store(false, Ordering::Release);
        self.session.retired.store(true, Ordering::Release);
        let grant = &self.session.grant;
        let mut monitor = grant.monitor.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(monitor.state, MeshState::Adapter | MeshState::Ready) {
            *monitor = Monitor::default();
        }
        grant.linked.send_if_modified(std::mem::take);
        self.release.notify_one();
    }
}
#[cfg(any(test, feature = "diagnostics"))]
async fn serve(
    ep: &Endpoint,
    conn: &Connection,
    grant: Arc<Approval>,
    hub: &Hub,
    dial: bool,
) -> Result<()> {
    let candidate = negotiate(ep, conn.clone(), &grant, dial).await?;
    run(ep, candidate, grant, hub).await
}
async fn run(ep: &Endpoint, c: Candidate, grant: Arc<Approval>, hub: &Hub) -> Result<()> {
    let Candidate {
        conn,
        mut ctrl,
        started,
        reverse,
        dial,
    } = c;
    let conn = &conn;
    let pair = grant.pair;
    // Only a reverse connection has extra control frames. A normal old
    // initiator and responder see exactly the original pair -> ready flow.
    // Both sides commit before any adapter work or elevation can begin.
    if reverse {
        if dial {
            timeout(IO, ctrl.send_bytes(Bytes::from_static(ACCEPT))).await??;
        } else {
            timeout(IO, ctrl.send_bytes(Bytes::from_static(OFFER))).await??;
            ensure!(timeout(IO, ctrl.bytes()).await??.as_ref() == ACCEPT);
        }
    }
    ensure!(grant.valid() && conn.close_reason().is_none());
    let session = Arc::new(Session {
        grant: grant.clone(),
        active: AtomicBool::new(false),
        retired: AtomicBool::new(false),
    });
    let (output, mut outgoing) = mpsc::channel(TX_QUEUE);
    let _mounted = Mounted {
        session: session.clone(),
        release: hub.release.clone(),
    };
    let (result, ready) = oneshot::channel();
    let attach = Attach {
        binding: Binding {
            session: session.clone(),
            output,
        },
        result,
    };
    grant.status(MeshState::Adapter);
    grant.stage(Some(Stage::Adapter));
    ensure!(hub.attach.try_send(attach).is_ok());
    tokio::select! {
        ok=timeout(WAIT,ready)=>if !ok??{
            grant.status(MeshState::Conflict);
            anyhow::bail!("route unavailable");
        },
        _=conn.closed()=>return Ok(()),
    }
    ensure!(grant.valid());
    grant.status(MeshState::Waiting);
    grant.stage(Some(Stage::Await));
    timeout(IO, ctrl.send_bytes(Bytes::from_static(READY))).await??;
    ensure!(timeout(WAIT, ctrl.bytes()).await??.as_ref() == READY && grant.valid());
    // NAT traversal already started before the local elevation dialog.
    // Give an unvalidated direct path the balance of that short head start.
    net::prefer_direct(
        conn,
        Duration::from_millis(1400).saturating_sub(started.elapsed()),
    )
    .await;
    ensure!(grant.valid() && conn.close_reason().is_none() && !outgoing.is_closed());
    session.active.store(true, Ordering::Release);
    grant.activate(conn)?;
    let mut path = net::path(conn);
    grant.stage(Some(Stage::Up(path.0, path.1)));
    let direct = AtomicBool::new(path.0.direct());
    let control = async {
        let mut tick = interval(Duration::from_secs(4));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut last = Instant::now();
        let mut pulses = 0;
        loop {
            tokio::select! {
                b = ctrl.bytes() => {
                    pulses += 1;
                    ensure!(pulses <= 6 && b?.as_ref() == PULSE);
                    last = Instant::now();
                }
                _ = tick.tick() => {
                    pulses = 0;
                    ensure!(last.elapsed() < Duration::from_secs(20) && conn.max_datagram_size().unwrap_or(0) >= MTU);
                    // The write may stall across a route change. Pace new heads until refreshed.
                    direct.store(false, Ordering::Relaxed);
                    timeout(IO, ctrl.send_bytes(Bytes::from_static(PULSE))).await??;
                    let current = net::path(conn);
                    direct.store(current.0.direct(), Ordering::Relaxed);
                    if path != current {
                        path = current;
                        grant.stage(Some(Stage::Up(path.0, path.1)));
                    }
                }
            }
            if !session.up() {
                return Ok(());
            }
        }
    };
    let port = ep
        .bound_sockets()
        .iter()
        .find(|a| a.is_ipv4())
        .map(|a| a.port());
    let closed = hub.writes.closed();
    tokio::pin!(control, closed);
    let mut echo = Echo::default();
    let mut next = Instant::now();
    // One in-flight FIFO head. Losing a select never cancels its pacing or IO deadline.
    let mut tx = std::pin::pin!(None);
    loop {
        // Only one data event per turn: even an always-ready reader must yield to control.
        let data = async {
            let busy = tx.is_some();
            let b = tokio::select! {
                b = outgoing.recv(), if !busy => {
                    let Some(b) = b else { return Ok(false) };
                    if pair.accepts(&b, port.map(|p| (p, true))) {
                        let paced = !direct.load(Ordering::Relaxed);
                        tx.set(Some(mesh_send(conn, &session, b, paced, next)));
                    }
                    return Ok(true);
                }
                done = async { tx.as_mut().as_pin_mut().unwrap().await }, if busy => {
                    next = done?;
                    tx.set(None);
                    return Ok(true);
                }
                b = conn.read_datagram() => b?,
            };
            tokio::task::consume_budget().await;
            if !session.up() {
                return Ok(false);
            }
            if !pair.reverse().accepts(&b, port.map(|p| (p, false))) {
                return Ok(true);
            }
            // Preserve ICMP rate accounting and writer order. If the adapter is
            // full, do not discard an early read before the old dispatch point.
            if let Some(send) = tx.as_mut().as_pin_mut()
                && (b[9] == 1 || hub.writes.capacity() == 0)
            {
                next = send.await?;
                tx.set(None);
                if !session.up() {
                    return Ok(false);
                }
            }
            match echo.inbound(pair.reverse(), &b) {
                Some(Disposition::Windows) => {
                    if !grant.consume_reply(&b) {
                        let _ = hub.writes.try_send(Packet(session.clone(), b));
                    }
                }
                Some(Disposition::Reply(reply)) => {
                    conn.send_datagram(reply)?;
                }
                None => {}
            }
            Ok::<_, anyhow::Error>(true)
        };
        tokio::pin!(data);
        tokio::select! {
            biased;
            _ = &mut closed => break,
            result = &mut control => return result,
            // Never resume a pending datagram after observing revocation.
            done = std::future::poll_fn(|cx| {
                if session.up() { data.as_mut().poll(cx) } else { std::task::Poll::Ready(Ok(false)) }
            }) => if !done? { break },
        }
    }
    Ok(())
}

async fn mesh_send(
    conn: &Connection,
    session: &Session,
    b: Bytes,
    paced: bool,
    mut next: Instant,
) -> Result<Instant> {
    if paced {
        let wait = next.saturating_duration_since(Instant::now());
        if wait >= Duration::from_millis(1) {
            sleep(wait).await;
        }
        next = next.max(Instant::now()) + Duration::from_micros(b.len() as u64 * 8 / 16);
    }
    ensure!(session.up());
    timeout(IO, conn.send_datagram_wait(b)).await??;
    Ok(next)
}

type Table = HashMap<Ipv4Addr, Binding>;
fn dispatch(routes: &Table, packet: Bytes) {
    if packet.len() < 20 {
        return;
    }
    let target = Ipv4Addr::new(packet[16], packet[17], packet[18], packet[19]);
    if let Some(b) = routes.get(&target)
        && b.session.up()
        && b.session.grant.pair.accepts(&packet, None)
    {
        let _ = b.output.try_send(packet);
    }
}
fn deliver(routes: &Table, session: &Arc<Session>, b: &[u8]) -> bool {
    let pair = session.grant.pair;
    session.up()
        && routes
            .get(&pair.other)
            .is_some_and(|r| Arc::ptr_eq(&r.session, session))
        && pair.reverse().accepts(b, None)
}
async fn route<T: AsyncRead + AsyncWrite + Unpin>(
    wire: &mut Wire<T>,
    routes: &Table,
    other: Ipv4Addr,
    add: bool,
) -> Result<bool> {
    let op = if add { 1u8 } else { 2u8 };
    let host = other.octets()[3];
    let response = timeout(IO, async {
        wire.send_bytes(Bytes::copy_from_slice(&[op, host])).await?;
        loop {
            let b = wire.bytes().await?;
            if b.len() == 3 && b[0] == op && b[1] == host {
                return Ok::<_, anyhow::Error>(b[2]);
            }
            ensure!(b.len() >= 20);
            dispatch(routes, b);
        }
    })
    .await??;
    Ok(response == 0)
}
async fn drive<T, H, F, U>(channels: &mut Channels, open: F) -> Result<()>
where
    T: AsyncRead + AsyncWrite + Unpin + Send,
    H: Send,
    F: Fn(Pair) -> U + Send,
    U: Future<Output = Result<(Wire<T>, H)>> + Send,
{
    let mut device: Option<(Wire<T>, H)> = None;
    let mut routes = Table::new();
    let mut local = None;
    let mut idle: Option<(Weak<Approval>, Instant)> = None;
    loop {
        let request = if let Some((wire, _guard)) = &mut device {
            let retiring = idle
                .as_ref()
                .map(|(_, start)| RECONNECT.saturating_sub(start.elapsed()));
            tokio::select! {
                _=channels.release.notified()=>None,
                _=sleep(retiring.unwrap_or_default()),if retiring.is_some()=>None,
                r=channels.attach.recv()=>Some(r.context("closed")?),
                packet=wire.bytes()=>{
                    dispatch(&routes,packet?); continue
                }
                packet=channels.writes.recv()=>{
                    let Some(Packet(session,b))=packet else{break};
                    if deliver(&routes,&session,&b){timeout(IO,wire.send_bytes(b)).await??;}
                    continue
                }
            }
        } else {
            // No route exists until the next attach is acknowledged. Retired
            // sessions may still have writes queued or a late try_send in flight.
            tokio::select! {
                biased;
                packet = channels.writes.recv() => {
                    if packet.is_none() { break; }
                    continue;
                }
                r = channels.attach.recv() => {
                    let Some(r) = r else { break };
                    Some(r)
                }
            }
        };
        if let Some((wire, _)) = &mut device {
            let expired: Vec<_> = routes
                .iter()
                .filter(|(_, e)| e.expired())
                .map(|(ip, _)| *ip)
                .collect();
            for ip in expired {
                if let Some(retired) = routes.remove(&ip)
                    && retired.session.grant.valid()
                {
                    idle = Some((Arc::downgrade(&retired.session.grant), Instant::now()));
                }
                ensure!(
                    route(wire, &routes, ip, false).await?,
                    "虚拟网卡路由移除失败，已关闭组网"
                );
            }
            // On revocation or shutdown the address disappears immediately.
            // Only transient network failures receive the short grace period.
            if !routes.is_empty()
                || idle.as_ref().is_some_and(|(grant, start)| {
                    start.elapsed() >= RECONNECT || grant.upgrade().is_none_or(|g| !g.valid())
                })
            {
                idle = None;
            }
            let changed = request
                .as_ref()
                .is_some_and(|r| Some(r.binding.session.grant.pair.local) != local);
            if routes.is_empty() && (changed || request.is_none() && idle.is_none()) {
                device = None;
                local = None;
                idle = None;
                channels.busy.store(false, Ordering::Release);
            }
        }
        let Some(attach) = request else { continue };
        let Attach { binding, result } = attach;
        if binding.expired() || result.is_closed() {
            if routes.is_empty() {
                channels.release.notify_one();
            }
            continue;
        }
        let pair = binding.session.grant.pair;
        if routes.contains_key(&pair.other) || local.is_some_and(|ip| ip != pair.local) {
            continue;
        }
        if let Some((wire, _)) = &mut device {
            if !route(wire, &routes, pair.other, true).await? {
                binding
                    .session
                    .grant
                    .events
                    .send(Event::Alert("虚拟 IP 与现有路由冲突，已跳过该设备".into()));
                let _ = result.send(false);
                continue;
            }
        } else {
            channels.busy.store(true, Ordering::Release);
            device = Some(
                timeout(WAIT, open(pair))
                    .await
                    .context("虚拟网卡授权超时")??,
            );
            local = Some(pair.local);
        }
        idle = None;
        routes.insert(pair.other, binding);
        if result.send(true).is_err() {
            channels.release.notify_one();
        }
    }
    Ok(())
}
