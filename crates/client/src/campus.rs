//! Policy only. iroh still discovers, authenticates and validates all paths.
//! Its 1.7 selector runs on connection/path events, not on every ACK. Reuse
//! the ordinary UI/media stats snapshots so a new candidate can be compared
//! against recent traffic even after a long period without a path event.
use iroh::endpoint::{
    Connection, LocalTransportAddr, Path, PathStats,
    transports::{AddrKind, FourTuple, PathSelection, PathSelectionContext, PathSelector},
};
use iroh_base::TransportAddr;
use std::{
    hash::{BuildHasher, RandomState},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

// Four concurrent flows per approved device. Allocation grows only on use.
const MAX_FLOWS: usize = 4 * connect_link::MAX_PEERS;
const WINDOW: Duration = Duration::from_secs(6);
const BUCKETS: usize = 3;

#[derive(Default, Clone, Copy)]
struct Traffic {
    frames: u64,
    packets: u64,
    losses: u64,
    bytes: u64,
    lost_bytes: u64,
}
impl Traffic {
    fn from_stats(s: &PathStats) -> Self {
        Self {
            frames: s.frame_tx.datagram.saturating_add(s.frame_tx.stream),
            packets: s.sent_packets.saturating_sub(s.sent_plpmtud_probes),
            losses: s.lost_packets.saturating_sub(s.lost_plpmtud_probes),
            bytes: s.sent_bytes,
            lost_bytes: s.lost_bytes,
        }
    }
    fn since(self, old: Self) -> Option<Self> {
        Some(Self {
            frames: self.frames.checked_sub(old.frames)?,
            packets: self.packets.checked_sub(old.packets)?,
            losses: self.losses.checked_sub(old.losses)?,
            bytes: self.bytes.checked_sub(old.bytes)?,
            lost_bytes: self.lost_bytes.checked_sub(old.lost_bytes)?,
        })
    }
    fn merge(&mut self, next: Self) {
        self.frames = self.frames.saturating_add(next.frames);
        self.packets = self.packets.saturating_add(next.packets);
        self.losses = self.losses.saturating_add(next.losses);
        self.bytes = self.bytes.saturating_add(next.bytes);
        self.lost_bytes = self.lost_bytes.saturating_add(next.lost_bytes);
    }
    fn penalty_us(self) -> i64 {
        // Require real STREAM/DATAGRAM traffic and multiple losses. noq's
        // byte counts exclude pure ACKs. Its packet counters let us exclude
        // MTU discovery probes. The lesser fraction is a conservative proxy
        // for payload loss, not a count of lost application frames.
        if self.frames < 64 || self.packets < 64 || self.bytes < 32 * 1024 || self.losses < 3 {
            return 0;
        }
        let packets = self.losses as f64 / self.packets as f64;
        let bytes = self.lost_bytes as f64 / self.bytes as f64;
        // Policy, not a latency measurement: 4ms per percentage point,
        // capped at 90ms. A relay never competes on this score.
        (packets.min(bytes) * 400_000.0).min(90_000.0) as i64
    }
}

#[derive(Clone, Copy)]
struct Sample {
    at: Instant,
    total: Traffic,
}
struct Flow {
    route: u64,
    tag: u64,
    last: Sample,
    starts: [Option<Sample>; BUCKETS],
}
impl Flow {
    fn record(&mut self, sample: Sample) {
        if sample.at < self.last.at {
            return;
        }
        if sample.total.since(self.last.total).is_none() {
            // Connection handles can be recycled. Never mix counter epochs.
            self.starts.fill(None);
        }
        let span = WINDOW / BUCKETS as u32;
        if self.starts[0].is_none_or(|s| sample.at.duration_since(s.at) >= span) {
            self.starts.rotate_right(1);
            self.starts[0] = Some(sample);
        }
        self.last = sample;
    }
    fn recent(&self, now: Instant) -> Option<Traffic> {
        let first = self
            .starts
            .iter()
            .rev()
            .flatten()
            .find(|s| now.saturating_duration_since(s.at) <= WINDOW)?;
        self.last.total.since(first.total)
    }
}

#[derive(Default)]
struct History(Vec<Flow>);
impl History {
    fn record(&mut self, route: u64, tag: u64, sample: Sample) {
        self.0
            .retain(|f| sample.at.saturating_duration_since(f.last.at) <= WINDOW);
        if let Some(flow) = self.0.iter_mut().find(|f| f.route == route && f.tag == tag) {
            flow.record(sample);
            return;
        }
        if self.0.len() == MAX_FLOWS {
            let oldest = self
                .0
                .iter()
                .enumerate()
                .min_by_key(|(_, f)| f.last.at)
                .unwrap()
                .0;
            self.0.swap_remove(oldest);
        }
        let mut flow = Flow {
            route,
            tag,
            last: sample,
            starts: [None; BUCKETS],
        };
        flow.record(sample);
        self.0.push(flow);
    }
    fn traffic(&self, route: u64, now: Instant) -> Traffic {
        let mut total = Traffic::default();
        for flow in self.0.iter().filter(|f| f.route == route) {
            if let Some(delta) = flow.recent(now) {
                total.merge(delta);
            }
        }
        total
    }
}

// Only opaque process-random tags and counters. No peer IDs, IPs, connection
// objects, disk state, extra timers or probe packets. A different local NIC
// is a different path even when the remote socket stays the same.
static TAGS: LazyLock<RandomState> = LazyLock::new(RandomState::new);
static HISTORY: Mutex<History> = Mutex::new(History(Vec::new()));
pub(super) fn observe(conn: &Connection, path: &Path<'_>, stats: &PathStats) {
    let (TransportAddr::Ip(remote), LocalTransportAddr::Ip(local)) =
        (path.remote_addr(), path.local_addr())
    else {
        return;
    };
    let route = TAGS.hash_one(FourTuple::Ip {
        remote: *remote,
        local: *local,
    });
    let tag = TAGS.hash_one((conn.stable_id(), path.id()));
    let sample = Sample {
        at: Instant::now(),
        total: Traffic::from_stats(stats),
    };
    // No OS/QUIC operations under this lock. A snapshot can be the only
    // baseline before a burst, so don't drop it during a simultaneous sample.
    HISTORY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .record(route, tag, sample);
}

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
struct Rank {
    backup: bool,
    cost_us: i64,
}
impl Rank {
    #[cfg(test)]
    fn new(kind: AddrKind, rtt: Duration, traffic: Traffic) -> Self {
        let mut r=Self::base(kind,rtt);
        r.cost_us=r.cost_us.saturating_add(traffic.penalty_us());
        r
    }
    fn base(kind: AddrKind, rtt: Duration) -> Self {
        let backup = !matches!(kind, AddrKind::IpV4 | AddrKind::IpV6);
        let bias = if kind == AddrKind::IpV6 { 3_000 } else { 0 };
        let cost_us = i64::try_from(rtt.as_micros()).unwrap_or(i64::MAX) - bias;
        Self { backup, cost_us }
    }
    fn add_penalty(&mut self, route: u64, now: Instant) {
        let traffic = HISTORY
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .traffic(route, now);
        self.cost_us = self.cost_us.saturating_add(traffic.penalty_us());
    }
    fn replaces(self, current: Option<Self>) -> bool {
        current.is_none_or(|old| {
            if old.backup != self.backup {
                !self.backup
            } else {
                self.cost_us <= old.cost_us - 5_000
            }
        })
    }
}

#[derive(Debug)]
pub(super) struct Selector;
impl PathSelector for Selector {
    fn select(&self, ctx: &PathSelectionContext<'_>) -> PathSelection {
        let now = Instant::now();
        let mut best: Option<(Rank, _)> = None;
        let mut current = None;
        let mut deferred = false;
        let mut selection = PathSelection::none();
        for path in ctx.paths() {
            let Some(stats) = path.stats() else { continue };
            let addr = path.network_path();
            let is_current = ctx.current() == Some(addr);
            let mut rank = Rank::base(addr.addr_kind(), stats.rtt);
            let (old, winner) = match best.as_mut() {
                Some((old, winner)) if old.backup == rank.backup => (old, winner),
                Some(_) if rank.backup => continue,
                _ => {
                    // First usable path or first IP: a lone winner needs no loss score.
                    current = is_current.then_some(rank);
                    deferred = addr.is_ip();
                    best = Some((rank, path));
                    continue;
                }
            };
            if deferred {
                old.add_penalty(TAGS.hash_one(winner.network_path()), now);
                current = current.map(|_| *old);
                deferred = false;
            }
            // Loss can only increase cost. A current path also sets the switch threshold.
            if rank.cost_us >= old.cost_us
                && (!is_current || current.is_some_and(|prev| rank.cost_us >= prev.cost_us))
            {
                continue;
            }
            if addr.is_ip() {
                rank.add_penalty(TAGS.hash_one(addr), now);
            }
            if is_current && current.is_none_or(|prev| rank.cost_us < prev.cost_us) {
                current = Some(rank);
            }
            if rank.cost_us < old.cost_us {
                *old = rank;
                *winner = path;
            }
        }
        if let Some((rank, path)) = best
            && rank.replaces(current)
        {
            selection.set(&path);
        }
        selection
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context, Result, ensure};
    use iroh::{Endpoint, EndpointAddr, RelayMode, endpoint::presets};
    use std::{
        net::{IpAddr, Ipv4Addr, Ipv6Addr},
        sync::Arc,
    };
    use tokio::time::timeout;

    fn traffic(packets: u64, losses: u64) -> Traffic {
        Traffic {
            frames: packets,
            packets,
            losses,
            bytes: packets * 1000,
            lost_bytes: losses * 1000,
        }
    }
    fn score(kind: AddrKind, ms: u64, loss: u64) -> Rank {
        Rank::new(kind, Duration::from_millis(ms), traffic(100, loss))
    }

    #[test]
    fn direct_is_first_even_when_impaired() {
        let relay = score(AddrKind::Relay, 1, 0);
        for kind in [AddrKind::IpV4, AddrKind::IpV6] {
            for loss in [0, 2, 10, 50, 100] {
                let ip = score(kind.clone(), 950, loss);
                assert!(ip < relay && ip.replaces(Some(relay)));
                assert!(!relay.replaces(Some(ip)));
            }
        }
        assert!(relay.replaces(None));
    }

    #[test]
    fn stable_dual_stack_favors_delivery_not_one_fast_bad_path() {
        let fast = score(AddrKind::IpV4, 12, 0);
        let v6 = score(AddrKind::IpV6, 27, 0);
        assert!(fast.replaces(Some(v6)));
        assert!(!v6.replaces(Some(fast)));
        assert!(v6.replaces(Some(score(AddrKind::IpV4, 12, 8))));
        assert!(fast.replaces(Some(score(AddrKind::IpV6, 8, 9))));
        // Very close competitors keep the current path under jitter.
        for ms in 11..=18 {
            let close = score(AddrKind::IpV6, ms, 0);
            assert!(!close.replaces(Some(fast)) && !fast.replaces(Some(close)));
        }
        assert!(score(AddrKind::IpV6, 14, 0) < fast);
        assert!(score(AddrKind::IpV4, 19, 0).replaces(Some(v6)));
    }

    #[test]
    fn ignore_small_samples_acks_and_mtu_probes() {
        assert_eq!(traffic(40, 20).penalty_us(), 0);
        assert_eq!(traffic(100, 2).penalty_us(), 0);
        assert_eq!(
            Traffic {
                frames: 0,
                ..traffic(100, 20)
            }
            .penalty_us(),
            0
        );
        assert_eq!(
            Traffic {
                lost_bytes: 0,
                ..traffic(100, 20)
            }
            .penalty_us(),
            0
        );
        let mut stats = PathStats::default();
        stats.frame_tx.datagram = 100;
        stats.sent_packets = 110;
        stats.lost_packets = 10;
        stats.sent_bytes = 110_000;
        stats.lost_bytes = 10_000;
        stats.sent_plpmtud_probes = 10;
        stats.lost_plpmtud_probes = 10;
        assert_eq!(Traffic::from_stats(&stats).penalty_us(), 0);
        assert_eq!(traffic(100, 8).penalty_us(), 32_000);
        assert_eq!(traffic(100, 100).penalty_us(), 90_000);
    }

    #[test]
    fn merged_flows_expire_and_recycled_counters_do_not_poison_new_links() {
        let start = Instant::now();
        let t = |secs| start + Duration::from_secs(secs);
        let sample = |s, n, l| Sample {
            at: t(s),
            total: traffic(n, l),
        };
        let mut h = History::default();
        for tag in 1..=2 {
            h.record(1, tag, sample(0, 0, 0));
            h.record(1, tag, sample(1, 50, 4));
            h.record(1, tag, sample(1, 50, 4));
        }
        h.record(2, 3, sample(1, 10_000, 2_000));
        let combined = h.traffic(1, t(2));
        assert_eq!((combined.packets, combined.losses), (100, 8));
        assert_eq!(combined.penalty_us(), 32_000);
        assert_eq!(h.traffic(2, t(2)).penalty_us(), 0);
        h.record(1, 1, sample(2, 3, 1));
        assert_eq!(h.traffic(1, t(2)).packets, 50);
        assert_eq!(h.traffic(1, t(8)).packets, 0);
        for i in 0..(MAX_FLOWS as u64 * 3) {
            h.record(i, i, sample(20, 100, 8));
        }
        assert_eq!(h.0.len(), MAX_FLOWS);
    }

    #[test]
    fn older_loss_ages_out_even_on_a_continuous_stream() {
        let start = Instant::now();
        let mut h = History::default();
        for second in 0..=10 {
            let now = start + Duration::from_secs(second);
            h.record(
                1,
                1,
                Sample {
                    at: now,
                    total: traffic(second * 100, if second > 0 { 20 } else { 0 }),
                },
            );
            let recent = h.traffic(1, now);
            if second == 1 {
                assert!(recent.penalty_us() > 0);
            }
            if second >= 7 {
                assert!(recent.packets >= 300 && recent.penalty_us() == 0);
            }
        }
    }

    async fn local(ip: IpAddr) -> Result<Endpoint> {
        Ok(Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .clear_ip_transports()
            .bind_addr((ip, 0))?
            .alpns(vec![super::super::MEDIA2.to_vec()])
            .path_selector(Arc::new(Selector))
            .transport_config(super::super::transport(true))
            .bind()
            .await?)
    }

    async fn transfer(a: &Endpoint, b: &Endpoint, target: std::net::SocketAddr) -> Result<Traffic> {
        use super::super::{MEDIA2, Route, path};
        let dial = async {
            Ok::<_, anyhow::Error>(
                a.connect(EndpointAddr::new(b.id()).with_ip_addr(target), MEDIA2)
                    .await?,
            )
        };
        let accept = async { Ok::<_, anyhow::Error>(b.accept().await.context("incoming")?.await?) };
        let (out, inc) = tokio::try_join!(dial, accept)?;
        ensure!(path(&out).0 == Route::Lan && path(&inc).0 == Route::Lan);
        let send = async {
            let mut tx = out.open_uni().await?;
            tx.write_all(&vec![0x5a; 256 * 1024]).await?;
            tx.finish()?;
            Ok::<_, anyhow::Error>(())
        };
        let receive = async {
            let mut rx = inc.accept_uni().await?;
            let payload = rx.read_to_end(256 * 1024).await?;
            ensure!(payload.len() == 256 * 1024 && payload.iter().all(|v| *v == 0x5a));
            Ok::<_, anyhow::Error>(())
        };
        tokio::try_join!(send, receive)?;
        ensure!(path(&out).0 == Route::Lan);
        let paths = out.paths();
        let chosen = paths
            .iter()
            .find(|p| p.is_selected())
            .context("no selected path")?;
        let LocalTransportAddr::Ip(local) = chosen.local_addr() else {
            anyhow::bail!("expected IP")
        };
        let key = TAGS.hash_one(FourTuple::Ip {
            remote: target,
            local: *local,
        });
        let observed = HISTORY.lock().unwrap().traffic(key, Instant::now());
        ensure!(
            observed.frames >= 64 && observed.bytes >= 256 * 1024,
            "missing payload sample"
        );
        out.close(0u32.into(), b"done");
        Ok(observed)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn actual_endpoints_use_both_ip_families_and_collect_payload_stats() -> Result<()> {
        for ip in [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ] {
            timeout(Duration::from_secs(5), async {
                let (a, b) = tokio::try_join!(local(ip), local(ip))?;
                let target = b.bound_sockets()[0];
                ensure!(target.ip() == ip && ip.is_loopback());
                let observed = transfer(&a, &b, target).await?;
                eprintln!(
                    "loopback IPv{}: {} payload frames, {} sent packets",
                    if ip.is_ipv4() { 4 } else { 6 },
                    observed.frames,
                    observed.packets
                );
                tokio::join!(a.close(), b.close());
                Ok::<_, anyhow::Error>(())
            })
            .await??;
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn impaired_loopback_yields_real_payload_loss() -> Result<()> {
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (a, b) = tokio::try_join!(local(ip), local(ip))?;
        let link = tokio::net::UdpSocket::bind((ip, 0)).await?;
        let target = link.local_addr()?;
        let ends = [a.bound_sockets()[0], b.bound_sockets()[0]];
        ensure!(ends.iter().all(|s| s.ip() == ip));
        // Only these two ephemeral loopback sockets participate. Drop
        // every twelfth full-sized forward datagram, leave ACKs intact.
        let network = async {
            let mut datagrams = 0u32;
            let mut buf = [0; 2048];
            loop {
                let (n, from) = link.recv_from(&mut buf).await?;
                let Some(i) = ends.iter().position(|s| *s == from) else {
                    continue;
                };
                if i == 0 && n >= 1000 {
                    datagrams += 1;
                    if datagrams.is_multiple_of(12) {
                        continue;
                    }
                }
                link.send_to(&buf[..n], ends[1 - i]).await?;
            }
        };
        let stats = tokio::select! {
            failure=network=>return failure,
            done=timeout(Duration::from_secs(6), transfer(&a,&b,target))=>done??,
        };
        tokio::join!(a.close(), b.close());
        ensure!(stats.losses >= 3 && stats.penalty_us() > 0);
        let impaired = Rank::new(AddrKind::IpV4, Duration::from_millis(12), stats);
        ensure!(score(AddrKind::IpV6, 27, 0).replaces(Some(impaired)));
        eprintln!(
            "lossy loopback: {} lost of {} sent, {} us policy penalty",
            stats.losses,
            stats.packets,
            stats.penalty_us()
        );
        Ok(())
    }
}
