//! A presence-only QUIC connection for approved peers without an active mesh.
//! One side dials first, the other takes over after a grace period.
//! Three single-byte messages let *both* ends measure a round
//! trip without exchanging clocks, addresses, user data, or streaming grants.
use crate::{
    model::{Event, Events},
    net::{self, Route},
};
use anyhow::{Result, ensure};
use connect_link::{Id, Roster};
use iroh::{Endpoint, endpoint::Connection};
use std::{
    collections::BTreeMap,
    future::pending,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
    time::{sleep, timeout},
};

type MeshState = Option<watch::Receiver<bool>>;
type Measurement = Option<(Route, u32)>;
const PERIOD: Duration = Duration::from_secs(8);
const IO: Duration = Duration::from_secs(4);
const MESH_GRACE: Duration = Duration::from_millis(1200);
const REVERSE_AFTER: Duration = Duration::from_millis(4500);
const FIRST_RESULT: Duration = Duration::from_secs(7);
const COLLISION_GRACE: Duration = Duration::from_millis(350);

struct Live {
    events: Events,
    // None = still waiting, Some(None) = no usable sample yet. The UI
    // distinguishes these; the first failed attempt must emit an event.
    last: Option<Measurement>,
}

// Serialize removal versus sending a result. A canceled task cannot publish
// a delayed measurement after this identity has been removed and readmitted.
#[derive(Clone)]
struct Reporter {
    id: Id,
    live: Arc<Mutex<Option<Live>>>,
}
impl Reporter {
    fn new(id: Id, events: Events) -> Self {
        Self {
            id,
            live: Arc::new(Mutex::new(Some(Live { events, last: None }))),
        }
    }
    fn post(&self, value: Measurement) {
        let mut guard = self.live.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(live) = guard.as_mut().filter(|l| l.last != Some(value)) {
            live.events.send(Event::PeerRtt(self.id, value));
            live.last = Some(value);
        }
    }
    fn measured(&self) -> bool {
        self.live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|l| matches!(l.last, Some(Some(_))))
    }
    fn close(&self) {
        if let Some(live) = self.live.lock().unwrap_or_else(|e| e.into_inner()).take()
            && matches!(live.last, Some(Some(_)))
        {
            live.events.send(Event::PeerRtt(self.id, None));
        }
    }
}

struct Entry {
    job: JoinHandle<()>,
    mesh: MeshState,
    report: Reporter,
    incoming: mpsc::Sender<Connection>,
    accepted: Option<Instant>,
}
impl Drop for Entry {
    fn drop(&mut self) {
        self.report.close();
        self.job.abort();
    }
}
fn same_source(a: &MeshState, b: &MeshState) -> bool {
    match (a, b) {
        (Some(l), Some(r)) => l.same_channel(r),
        (None, None) => true,
        _ => false,
    }
}
fn up(source: &MeshState) -> bool {
    source
        .as_ref()
        .is_some_and(|s| s.has_changed().is_ok() && *s.borrow())
}
async fn wait_for(source: &mut MeshState, online: bool) -> bool {
    match source {
        None => pending().await,
        Some(s) if s.has_changed().is_err() => false,
        Some(s) => s.wait_for(|v| *v == online).await.is_ok(),
    }
}

#[derive(Default)]
pub struct Probes(BTreeMap<Id, Entry>);
impl Probes {
    pub fn clear(&mut self) {
        self.0.clear();
    }
    pub fn revoke(&mut self, id: Id) {
        self.0.remove(&id);
    }
    pub fn configure(
        &mut self,
        ep: &Endpoint,
        roster: &Roster,
        events: &Events,
        manual: Option<Id>,
        mut source: impl FnMut(Id) -> MeshState,
    ) {
        if !roster.allowed {
            self.clear();
            return;
        }
        self.0
            .retain(|id, _| Some(*id) != manual && roster.peers.iter().any(|p| p.id == *id));
        for peer in &roster.peers {
            let id = peer.id;
            if id == ep.id() || Some(id) == manual {
                continue;
            }
            let mesh = source(id);
            if self
                .0
                .get(&id)
                .is_some_and(|e| !e.job.is_finished() && same_source(&e.mesh, &mesh))
            {
                continue;
            }
            self.revoke(id);
            let report = Reporter::new(id, events.clone());
            let (incoming, rx) = mpsc::channel(1);
            let job = tokio::spawn(maintain(ep.clone(), report.clone(), mesh.clone(), rx));
            self.0.insert(
                id,
                Entry {
                    job,
                    mesh,
                    report,
                    incoming,
                    accepted: None,
                },
            );
        }
    }
    pub fn incoming(&mut self, conn: Connection) {
        let Some(entry) = self.0.get_mut(&conn.remote_id()) else {
            conn.close(1u32.into(), b"unavailable");
            return;
        };
        if conn.alpn() != net::RTT
            || up(&entry.mesh)
            || entry
                .accepted
                .is_some_and(|when| when.elapsed() < Duration::from_secs(1))
        {
            conn.close(1u32.into(), b"unavailable");
            return;
        }
        entry.accepted = Some(Instant::now());
        if let Err(e) = entry.incoming.try_send(conn) {
            e.into_inner().close(1u32.into(), b"busy");
        }
    }
}

async fn maintain(
    ep: Endpoint,
    report: Reporter,
    mut mesh: MeshState,
    mut incoming: mpsc::Receiver<Connection>,
) {
    loop {
        if up(&mesh) && !wait_for(&mut mesh, false).await {
            mesh = None;
        }
        let has_mesh = mesh.is_some();
        tokio::select! {
            biased;
            alive=wait_for(&mut mesh,true)=>{
                // An adapter worker can end before the next roster update.
                // Membership still gates this job. Fall back to bare RTT.
                if !alive{mesh=None;}
            }
            _=async{
                let task=probe(&ep,&report,has_mesh,&mut incoming);
                tokio::pin!(task);
                // The directory can outlive a lost QUIC endpoint. End the
                // initial UI wait without canceling a slow connection.
                if timeout(FIRST_RESULT,&mut task).await.is_err(){
                    if !report.measured(){report.post(None);}
                    task.await;
                }
            }=>return,
        }
        while let Ok(conn) = incoming.try_recv() {
            conn.close(0u32.into(), b"mesh");
        }
        if report.measured() {
            report.post(None);
        }
    }
}

fn pause(primary: bool, mesh: bool, failures: u32) -> Duration {
    if failures > 0 {
        // Different schedules keep failed reverse attempts out of sync with
        // the preferred side, including when the other endpoint is #28.
        let base = if primary { 2u64 } else { 5 };
        let cap = if primary { 32 } else { 55 };
        Duration::from_secs((base << (failures - 1).min(5)).min(cap))
    } else if !primary {
        REVERSE_AFTER
    } else if mesh {
        MESH_GRACE
    } else {
        Duration::ZERO
    }
}

async fn choose(
    ep: &Endpoint,
    id: Id,
    primary: bool,
    delay: Duration,
    incoming: &mut mpsc::Receiver<Connection>,
) -> Option<(Connection, bool)> {
    // Both sides can receive during backoff. Only the designated initiator
    // starts immediately. The reverse side may try this ALPN only.
    if !delay.is_zero() {
        tokio::select! {
            biased;
            conn=incoming.recv()=>return conn.map(|c|(c,false)),
            _=sleep(delay)=>{}
        }
    }
    let outgoing = net::dial_protocol(ep, id, net::RTT);
    tokio::pin!(outgoing);
    tokio::select! {
        biased;
        candidate=incoming.recv()=>{
            let candidate=candidate?;
            // Crossed handshakes: both sides prefer the lower-ID dial, but
            // don't let a stalled primary dial starve a working reverse one.
            if primary && let Ok(Ok(conn))=timeout(COLLISION_GRACE,&mut outgoing).await {
                candidate.close(0u32.into(),b"duplicate");
                return Some((conn,true))
            }
            Some((candidate,false))
        }
        out=&mut outgoing=>out.ok().map(|conn|(conn,true)),
    }
}

async fn exchange(
    conn: &Connection,
    report: &Reporter,
    outgoing: bool,
    primary: bool,
    incoming: &mut mpsc::Receiver<Connection>,
) -> Option<Connection> {
    let started = Instant::now();
    // A path migration may invalidate the RTT sample even though the other
    // side answered correctly. Never replace that working connection.
    let answered = AtomicBool::new(false);
    let work = async {
        if outgoing {
            ping(conn, report, &answered).await
        } else {
            respond(conn, report).await
        }
    };
    tokio::pin!(work);
    loop {
        tokio::select! {
            biased;
            _=&mut work=>return None,
            _=conn.closed()=>return None,
            extra=incoming.recv()=>{
                let extra=extra?;
                // An authenticated handshake alone doesn't prove RTT service
                // is responding. Accept a rescue when a primary handshake has
                // gone silent, but never disturb an established measurement.
                if outgoing && !answered.load(Ordering::Relaxed) && (!primary || started.elapsed() > COLLISION_GRACE){
                    return Some(extra)
                }
                extra.close(0u32.into(),b"duplicate");
            }
        }
    }
}

async fn probe(
    ep: &Endpoint,
    report: &Reporter,
    mesh: bool,
    incoming: &mut mpsc::Receiver<Connection>,
) {
    let primary = ep.id() < report.id;
    let mut failures = 0;
    while !ep.is_closed() && !incoming.is_closed() {
        let delay = pause(primary, mesh, failures);
        let mut next = choose(ep, report.id, primary, delay, incoming).await;
        while let Some((conn, outgoing)) = next {
            next = exchange(&conn, report, outgoing, primary, incoming)
                .await
                .map(|c| (c, false));
            conn.close(0u32.into(), b"done");
        }
        failures = if report.measured() {
            1
        } else {
            failures.saturating_add(1)
        };
        report.post(None);
    }
    report.post(None);
}
fn sampled(report: &Reporter, conn: &Connection, start: Instant, before: Route) {
    let after = net::path(conn).0;
    // During migration an RTT may straddle a direct and a relayed leg.
    if after != Route::Probing && before == after {
        report.post(Some((
            after,
            start.elapsed().as_millis().clamp(1, 9999) as u32,
        )));
    } else {
        report.post(None);
    }
}
async fn ping(conn: &Connection, report: &Reporter, answered: &AtomicBool) -> Result<()> {
    net::prefer_direct(conn, Duration::from_millis(1050)).await;
    let (mut tx, mut rx) = timeout(IO, conn.open_bi()).await??;
    tx.set_priority(-4)?;
    let mut sequence = 0u8;
    loop {
        let before = net::path(conn).0;
        let t = Instant::now();
        timeout(IO, tx.write_all(&[sequence])).await??;
        let mut reply = [0u8];
        timeout(IO, rx.read_exact(&mut reply)).await??;
        ensure!(reply[0] == !sequence);
        answered.store(true, Ordering::Relaxed);
        sampled(report, conn, t, before);
        timeout(IO, tx.write_all(&[sequence ^ 0x55])).await??;
        sequence = sequence.wrapping_add(1);
        // Allow a path migration to settle, retaining #28's 1s rate limit.
        sleep(if report.measured() {
            PERIOD
        } else {
            Duration::from_secs(2)
        })
        .await;
    }
}
async fn respond(conn: &Connection, report: &Reporter) -> Result<()> {
    let (mut tx, mut rx) = timeout(IO, conn.accept_bi()).await??;
    tx.set_priority(-4)?;
    let mut sequence = 0u8;
    let mut previous = None::<Instant>;
    loop {
        let mut byte = [0u8];
        let deadline = if previous.is_none() { IO } else { PERIOD + IO };
        timeout(deadline, rx.read_exact(&mut byte)).await??;
        ensure!(
            byte[0] == sequence && previous.is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        );
        let before = net::path(conn).0;
        let t = Instant::now();
        previous = Some(t);
        timeout(IO, tx.write_all(&[!sequence])).await??;
        timeout(IO, rx.read_exact(&mut byte)).await??;
        ensure!(byte[0] == sequence ^ 0x55);
        sampled(report, conn, t, before);
        sequence = sequence.wrapping_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;
    use connect_link::Device;
    use iroh::{EndpointAddr, RelayMode, address_lookup::memory::MemoryLookup, endpoint::presets};
    use std::net::Ipv4Addr;

    fn channel() -> (Events, crossbeam_channel::Receiver<Event>) {
        let (tx, rx) = crossbeam_channel::bounded(32);
        (Events { tx, hwnd: 0 }, rx)
    }
    fn roster(id: Id) -> Roster {
        Roster {
            allowed: true,
            peers: vec![Device {
                id,
                name: "Peer".into(),
                computer: "Workstation".into(),
            }],
            ..Default::default()
        }
    }
    async fn endpoint(book: &MemoryLookup) -> Result<Endpoint> {
        let ep = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::LOCALHOST, 0))?
            .address_lookup(book.clone())
            .alpns(vec![net::RTT.to_vec()])
            .bind()
            .await?;
        let ip = ep
            .bound_sockets()
            .into_iter()
            .find(|a| a.ip().is_loopback())
            .context("loopback")?;
        book.add_endpoint_info(EndpointAddr::new(ep.id()).with_ip_addr(ip));
        Ok(ep)
    }
    fn next(rx: &crossbeam_channel::Receiver<Event>, id: Id) -> Option<Measurement> {
        match rx.try_recv().ok()? {
            Event::PeerRtt(peer, measurement) => {
                assert_eq!(peer, id);
                Some(measurement)
            }
            _ => panic!("presence probe must not generate media requests"),
        }
    }
    async fn value(rx: &crossbeam_channel::Receiver<Event>, id: Id) -> Result<Measurement> {
        Ok(timeout(Duration::from_secs(3), async {
            loop {
                if let Some(v) = next(rx, id) {
                    return v;
                }
                sleep(Duration::from_millis(4)).await;
            }
        })
        .await?)
    }
    async fn pair() -> Result<(Endpoint, Endpoint)> {
        let book = MemoryLookup::new();
        let (a, b) = tokio::try_join!(endpoint(&book), endpoint(&book))?;
        Ok(if a.id() < b.id() { (a, b) } else { (b, a) })
    }
    async fn accept(ep: &Endpoint) -> Result<Connection> {
        let c = ep.accept().await.context("listener closed")?.await?;
        ensure!(c.alpn() == net::RTT);
        Ok(c)
    }
    async fn connect(from: &Endpoint, to: &Endpoint) -> Result<(Connection, Connection)> {
        let target = to.bound_sockets()[0];
        ensure!(target.ip().is_loopback());
        let direct = async {
            let c = from
                .connect(EndpointAddr::new(to.id()).with_ip_addr(target), net::RTT)
                .await?;
            Ok::<_, anyhow::Error>(c)
        };
        timeout(IO, async { tokio::try_join!(direct, accept(to)) }).await?
    }
    fn valid(value: Measurement) -> bool {
        matches!(value, Some((Route::Lan, 1..=3999)))
    }

    #[test]
    fn first_failure_is_visible_once_and_backoff_is_bounded() {
        let id = iroh::SecretKey::generate().public();
        let (events, rx) = channel();
        let report = Reporter::new(id, events);
        report.post(None);
        report.post(None);
        assert_eq!(next(&rx, id), Some(None));
        assert!(rx.is_empty());
        report.post(Some((Route::Relay, 41)));
        assert_eq!(next(&rx, id), Some(Some((Route::Relay, 41))));
        report.close();
        assert_eq!(next(&rx, id), Some(None));
        report.post(Some((Route::V6, 5)));
        assert!(rx.is_empty());
        assert_eq!(pause(true, false, 0), Duration::ZERO);
        assert!(pause(true, true, 0) < pause(false, true, 0));
        for n in [1, 2, 3, 6, 8, 64, u32::MAX] {
            let (a, b) = (pause(true, false, n), pause(false, false, n));
            assert!(a < b && a >= Duration::from_secs(2) && b <= Duration::from_secs(55));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stalled_outgoing_is_rescued_after_mesh_subscription_ends() -> Result<()> {
        let (low, high) = pair().await?;
        let (events, rx) = channel();
        let mut probes = Probes::default();
        let (mesh, state) = watch::channel(true);
        probes.configure(&low, &roster(high.id()), &events, None, |_| {
            Some(state.clone())
        });
        drop(mesh);
        let stalled = timeout(IO, accept(&high)).await??;
        let (_tx, mut read) = timeout(IO, stalled.accept_bi()).await??;
        let mut byte = [0];
        timeout(IO, read.read_exact(&mut byte)).await??;
        ensure!(byte == [0]);
        sleep(COLLISION_GRACE + Duration::from_millis(100)).await;
        let (reverse, inc) = connect(&high, &low).await?;
        probes.incoming(inc);
        let (mut tx, mut read) = reverse.open_bi().await?;
        tx.write_all(&[0]).await?;
        timeout(IO, read.read_exact(&mut byte)).await??;
        ensure!(byte == [0xff]);
        tx.write_all(&[0x55]).await?;
        ensure!(valid(value(&rx, high.id()).await?));
        timeout(Duration::from_secs(1), stalled.closed()).await?;
        ensure!(reverse.close_reason().is_none() && rx.is_empty());
        probes.clear();
        tokio::join!(low.close(), high.close());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn silent_peer_times_out_then_recovers_on_same_probe() -> Result<()> {
        let (low, high) = pair().await?;
        let (events, rx) = channel();
        let mut probes = Probes::default();
        let start = Instant::now();
        probes.configure(&high, &roster(low.id()), &events, None, |_| None);
        let probe = timeout(REVERSE_AFTER + IO, accept(&low)).await??;
        ensure!(start.elapsed() >= REVERSE_AFTER && probe.remote_id() == high.id());
        let (mut tx, mut read) = timeout(IO, probe.accept_bi()).await??;
        let mut byte = [0];
        timeout(IO, read.read_exact(&mut byte)).await??;
        ensure!(byte == [0]);
        // Keep the authenticated socket open but withhold the #28 response.
        // A missing RTT must be reported before this read itself times out.
        ensure!(value(&rx, low.id()).await?.is_none());
        let elapsed = start.elapsed();
        ensure!(elapsed >= FIRST_RESULT && elapsed < FIRST_RESULT + Duration::from_millis(900));
        tx.write_all(&[0xff]).await?;
        timeout(IO, read.read_exact(&mut byte)).await??;
        ensure!(byte == [0x55] && valid(value(&rx, low.id()).await?));
        eprintln!(
            "initial unavailable in {}ms, late response accepted",
            elapsed.as_millis()
        );
        probes.clear();
        tokio::join!(low.close(), high.close());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn legacy_initiator_can_reconnect_after_rejecting_reverse() -> Result<()> {
        let (low, high) = pair().await?;
        let (events, rx) = channel();
        let mut probes = Probes::default();
        probes.configure(&high, &roster(low.id()), &events, None, |_| None);
        let reverse = timeout(REVERSE_AFTER + IO, accept(&low)).await??;
        reverse.close(1u32.into(), b"unavailable"); // #28's preferred initiator
        ensure!(value(&rx, low.id()).await?.is_none());
        let (old, inc) = connect(&low, &high).await?;
        probes.incoming(inc);
        let (mut tx, mut read) = old.open_bi().await?;
        tx.write_all(&[0]).await?;
        let mut byte = [0];
        timeout(IO, read.read_exact(&mut byte)).await??;
        ensure!(byte == [0xff]);
        tx.write_all(&[0x55]).await?;
        ensure!(valid(value(&rx, low.id()).await?));
        probes.clear();
        tokio::join!(low.close(), high.close());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reverse_probe_survives_a_late_primary_and_roster_refresh() -> Result<()> {
        let (low, high) = pair().await?;
        let (le, lrx) = channel();
        let (he, hrx) = channel();
        let mut l = Probes::default();
        let mut h = Probes::default();
        let high_roster = roster(low.id());
        h.configure(&high, &high_roster, &he, None, |_| None);
        let reverse = timeout(REVERSE_AFTER + IO, accept(&low)).await??;
        // A delayed preferred side comes online during its mesh grace period.
        let (_mesh, state) = watch::channel(false);
        l.configure(&low, &roster(high.id()), &le, None, |_| Some(state.clone()));
        l.incoming(reverse.clone());
        let (p, q) = tokio::try_join!(value(&lrx, high.id()), value(&hrx, low.id()))?;
        ensure!(valid(p) && valid(q));
        for _ in 0..3 {
            h.configure(&high, &high_roster, &he, None, |_| None);
        }
        let (duplicate, inc) = connect(&low, &high).await?;
        h.incoming(inc);
        timeout(Duration::from_secs(1), duplicate.closed()).await?;
        // Wait for a complete request/reply cycle. Neither role should redial.
        let quiet = timeout(PERIOD + Duration::from_millis(300), async {
            tokio::select! {_=low.accept()=>{},_=high.accept()=>{},_=reverse.closed()=>{}}
        })
        .await;
        ensure!(quiet.is_err());
        while let Some(v) = next(&lrx, high.id()) {
            ensure!(valid(v));
        }
        while let Some(v) = next(&hrx, low.id()) {
            ensure!(valid(v));
        }
        ensure!(l.0[&high.id()].report.measured() && h.0[&low.id()].report.measured());
        l.clear();
        h.clear();
        tokio::join!(low.close(), high.close());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn crossed_dials_keep_one_connection() -> Result<()> {
        let (low, high) = pair().await?;
        let (le, lrx) = channel();
        let (he, hrx) = channel();
        let mut l = Probes::default();
        let mut h = Probes::default();
        h.configure(&high, &roster(low.id()), &he, None, |_| None);
        let reverse = timeout(REVERSE_AFTER + IO, low.accept())
            .await?
            .context("reverse")?;
        l.configure(&low, &roster(high.id()), &le, None, |_| None);
        let primary = timeout(IO, high.accept()).await?.context("primary")?;
        let (at_low, at_high) = timeout(IO, async {
            tokio::try_join!(async { reverse.await }, async { primary.await })
        })
        .await??;
        l.incoming(at_low.clone());
        h.incoming(at_high.clone());
        let (a, b) = tokio::try_join!(value(&lrx, high.id()), value(&hrx, low.id()))?;
        ensure!(valid(a) && valid(b));
        timeout(Duration::from_secs(1), at_low.closed()).await?;
        ensure!(at_high.close_reason().is_none() && lrx.is_empty() && hrx.is_empty());
        l.clear();
        h.clear();
        tokio::join!(low.close(), high.close());
        Ok(())
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approved_peer_only_and_mesh_takeover() -> Result<()> {
        let book = MemoryLookup::new();
        let (a, b) = tokio::try_join!(endpoint(&book), endpoint(&book))?;
        let (left, right) = if a.id() < b.id() { (a, b) } else { (b, a) };
        let (le, lrx) = channel();
        let (re, rrx) = channel();
        let mut l = Probes::default();
        let mut r = Probes::default();
        let mut one = roster(right.id());
        let two = roster(left.id());
        one.allowed = false;
        l.configure(&left, &one, &le, None, |_| None);
        assert!(l.0.is_empty());
        one.allowed = true;
        let (mesh, watch) = watch::channel(true);
        r.configure(&right, &two, &re, None, |_| Some(watch.clone()));
        l.configure(&left, &one, &le, None, |_| Some(watch.clone()));
        ensure!(
            timeout(Duration::from_millis(80), right.accept())
                .await
                .is_err()
        );
        mesh.send_replace(false);
        let conn = timeout(Duration::from_secs(6), async {
            right
                .accept()
                .await
                .context("accept")?
                .await
                .map_err(anyhow::Error::from)
        })
        .await??;
        ensure!(conn.alpn() == net::RTT && conn.remote_id() == left.id());
        r.incoming(conn);
        let (p, q) = tokio::try_join!(value(&lrx, right.id()), value(&rrx, left.id()))?;
        ensure!(
            matches!(p, Some((Route::Lan, 1..=3000))) && matches!(q, Some((Route::Lan, 1..=3000)))
        );
        eprintln!("Authenticated peer RTT in ms {p:?}, {q:?}");
        mesh.send_replace(true);
        let (p, q) = tokio::try_join!(value(&lrx, right.id()), value(&rrx, left.id()))?;
        ensure!(p.is_none() && q.is_none());
        let late = l.0[&right.id()].report.clone();
        l.revoke(right.id());
        r.clear();
        late.post(Some((Route::Relay, 77)));
        ensure!(lrx.is_empty() && rrx.is_empty());
        l.configure(&left, &one, &le, Some(right.id()), |_| None);
        ensure!(l.0.is_empty());
        tokio::join!(left.close(), right.close());
        Ok(())
    }
}
