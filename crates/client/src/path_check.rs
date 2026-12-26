//! Short, authenticated, fixed-format probes. Never open a session or a network adapter.
use crate::{lan, net, node_udp};
use connect_link::{Check, CheckResult, Id, LanCheck, PathCheck, Request, Roster};
use iroh::{Endpoint, Watcher as _, endpoint::Connection};
use iroh_base::TransportAddr;
use std::future::pending;
use tokio::{
    task::JoinSet,
    time::{Duration, Instant, sleep, timeout},
};

const SAMPLES: u8 = 6;
const WINDOW: Duration = Duration::from_secs(12);

#[derive(Default)]
pub struct Checks {
    active: Option<(Check, Instant, bool)>,
    simultaneous: Option<tokio::sync::oneshot::Sender<connect_link::OpenCheck>>,
    jobs: JoinSet<Option<Request>>,
}
impl Checks {
    pub fn cancel(&mut self) {
        *self = Self::default();
    }
    pub fn reconcile(&mut self, roster: &Roster) {
        if !roster.allowed
            || self.active.is_some_and(|(c, _, _)| {
                c.peer
                    .is_some_and(|id| !roster.peers.iter().any(|p| p.id == id))
            })
        {
            self.cancel();
        }
    }
    pub fn start(
        &mut self,
        c: Check,
        ep: &Endpoint,
        r: &Roster,
        mesh: lan::MeshDiag,
        auto_lan: bool,
        manual: bool,
    ) -> bool {
        if !r.allowed
            || c.round == 0
            || (c.pair && c.peer.is_none())
            || c.peer.is_some_and(|id| {
                id == ep.id() || !r.leases.contains_key(&id) || !r.peers.iter().any(|p| p.id == id)
            })
            || self.active.is_some_and(|(_, t, _)| t.elapsed() < WINDOW)
        {
            return false;
        }
        self.cancel();
        self.active = Some((c, Instant::now(), false));
        let ep = ep.clone();
        let mut remote_probe=None;
        if c.pair && c.simultaneous && c.peer.is_some_and(|id|id<ep.id()) {
            let (tx,rx)=tokio::sync::oneshot::channel();
            self.simultaneous=Some(tx);
            remote_probe=Some(rx);
        }
        let sleeping = c.peer.is_some_and(|id| !r.wants(id));
        self.jobs.spawn(async move {
            let (udp_ms, path) = tokio::join!(node_udp::check(), async {
                if c.pair {
                    let mut report=outgoing(&ep,c.peer?,c.round,c.simultaneous && remote_probe.is_none()).await;
                    if let Some(rx)=remote_probe {
                        report.tcp_open=timeout(Duration::from_secs(4),rx).await.ok().and_then(Result::ok);
                    }
                    Some(report)
                } else {
                    None
                }
            });
            let (lan, virtual_ping_ms) = if manual {
                (LanCheck::Manual, None)
            } else if !auto_lan {
                (LanCheck::Disabled, None)
            } else if sleeping {
                (LanCheck::OnDemand, None)
            } else if let Some(peer) = c.peer {
                let (stage, ms) = mesh.ping(peer).await;
                use lan::MeshState::*;
                (
                    match stage {
                        Disabled => LanCheck::Offline,
                        Offline => LanCheck::Offline,
                        Waiting => LanCheck::Waiting,
                        Adapter => LanCheck::Adapter,
                        Denied => LanCheck::Denied,
                        AdapterError => LanCheck::AdapterError,
                        Conflict => LanCheck::Conflict,
                        Ready => LanCheck::Ready,
                        Timeout => LanCheck::Timeout,
                        Busy => LanCheck::Busy,
                    },
                    ms,
                )
            } else {
                (LanCheck::NoPeer, None)
            };
            let relay_connected = ep
                .home_relay_status()
                .get()
                .iter()
                .any(|s| s.url() == &net::url() && s.is_connected());
            Some(Request::Checked(
                c.round,
                CheckResult {
                    udp_ms,
                    relay_connected,
                    auto_lan,
                    lan,
                    virtual_ping_ms,
                    path,
                },
            ))
        });
        true
    }
    pub fn incoming(&mut self, conn: Connection, key:&iroh::SecretKey) {
        if let Some((c, t, answered)) = &mut self.active {
            if c.pair && c.peer == Some(conn.remote_id()) && !*answered && t.elapsed() < WINDOW {
                *answered = true;
                let round = c.round;
                let sim=self.simultaneous.take().map(|tx|(tx,key.clone()));
                self.jobs.spawn(async move {
                    let _ = timeout(Duration::from_secs(6), async {
                        if let Some((tx,key))=sim{
                            let (_,result)=tokio::join!(respond(conn.clone(),round),crate::session::tcp::punch::check(&key,&conn));
                            let _=tx.send(result);
                        } else {
                            respond(conn,round).await;
                        }
                    }).await;
                    None
                });
                return;
            }
        }
        conn.close(1u32.into(), b"not scheduled");
    }
    pub async fn next(&mut self) -> Option<Request> {
        loop {
            if self.jobs.is_empty() {
                return pending().await;
            }
            if let Some(Ok(Some(r))) = self.jobs.join_next().await {
                return Some(r);
            }
        }
    }
}
fn payload(round: u64, i: u8) -> [u8; 9] {
    let mut buf = [0; 9];
    buf[..8].copy_from_slice(&round.to_be_bytes());
    buf[8] = i;
    buf
}
async fn respond(c: Connection, round: u64) {
    let mut seen = 0u8;
    for _ in 0..SAMPLES {
        let Ok(data) = c.read_datagram().await else {
            return;
        };
        if data.len() != 9
            || data[8] >= SAMPLES
            || data[..] != payload(round, data[8])
            || seen & (1 << data[8]) != 0
        {
            return;
        }
        seen |= 1 << data[8];
        if c.send_datagram(data).is_err() {
            return;
        }
    }
    let _ = timeout(Duration::from_millis(950), c.closed()).await;
}
fn relay_exchange(c: &Connection) -> bool {
    c.paths().iter().any(|p| {
        matches!(p.remote_addr(), TransportAddr::Relay(_)) && {
            let s = p.stats();
            s.udp_rx.datagrams > 0 && s.udp_tx.datagrams > 0
        }
    })
}
async fn outgoing(ep: &Endpoint, id: Id, round: u64, simultaneous:bool) -> PathCheck {
    let mut report = PathCheck::default();
    // Give the other presence channel time to arm its matching one-use listener.
    sleep(Duration::from_millis(if ep.id() < id { 350 } else { 680 })).await;
    let Ok(Ok(c)) = timeout(
        Duration::from_secs(4),
        net::dial_protocol(ep, id, net::CHECK),
    )
    .await
    else {
        return report;
    };
    report.connected = true;
    let echo = async {
    for i in 0..SAMPLES {
        report.relay_exchange |= relay_exchange(&c);
        let request = payload(round, i);
        let before = net::path(&c).0;
        let start = Instant::now();
        if c.send_datagram(bytes::Bytes::copy_from_slice(&request))
            .is_err()
        {
            break;
        }
        report.sent += 1;
        let wait = if i == SAMPLES - 1 { 850 } else { 480 };
        match timeout(Duration::from_millis(wait), async {
            loop {
                let d = c.read_datagram().await.ok()?;
                if d[..] == request {
                    return Some(());
                }
            }
        })
        .await
        {
            Ok(Some(())) => {
                let ms = (start.elapsed().as_millis() as u32).max(1);
                report.min_ms = Some(report.min_ms.unwrap_or(u32::MAX).min(ms));
                report.echoes += 1;
                let after = net::path(&c).0;
                report.direct_echo |= before == after && after.direct();
                report.relay_echo |= before == after && after == net::Route::Relay;
            }
            Ok(None) => break,
            Err(_) => {}
        }
        if i + 1 < SAMPLES {
            tokio::time::sleep_until(start + Duration::from_millis(wait)).await;
        }
    }
    report.relay_exchange |= relay_exchange(&c);
    };
    if simultaneous {
        let (_,result)=tokio::join!(echo,crate::session::tcp::punch::check(ep.secret_key(),&c));
        report.tcp_open=Some(result);
    } else { echo.await; }
    let public = crate::session::tcp::public;
    let local = ep.addr();
    let mut candidates = connect_link::CandidateCheck {
        public_v4: local.ip_addrs().any(|a| a.is_ipv4() && public(*a)),
        public_v6: local.ip_addrs().any(|a| a.is_ipv6() && public(*a)),
        mapping_varies: ep.net_report().get().and_then(|r| r.mapping_varies_by_dest_ipv4),
        ..Default::default()
    };
    if let Ok(Some(peer)) = timeout(Duration::from_millis(280), ep.remote_info(id)).await {
        for addr in peer.into_addrs() {
            if let TransportAddr::Ip(ip) = addr.into_addr()
                && public(ip)
            {
                candidates.peer_v4 |= ip.is_ipv4();
                candidates.peer_v6 |= ip.is_ipv6();
            }
        }
    }
    report.candidates = Some(candidates);
    c.close(0u32.into(), b"done");
    report
}
