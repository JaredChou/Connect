//! Only for an accepted session after ordinary UDP discovery. Advertise
//! ephemeral routable addresses, never host names, internal subnets or the
//! node's address. The listening sockets live only through the TLS handshake.
use super::*;
use std::{
    net::{Ipv4Addr, Ipv6Addr},
    num::NonZeroU16,
};

#[derive(Serialize, Deserialize)]
pub(crate) struct Offer {
    cert: Vec<u8>,
    v6: Option<SocketAddr>,
    v4: Option<SocketAddr>,
    can_map: bool,
}
impl std::fmt::Debug for Offer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TCP candidates")
    }
}

// The mapping client releases asynchronously. Keep the actor alive through
// its release request even on negotiation timeout or cancellation.
pub(super) struct Lease {
    client: Option<portmapper::Client>,
    runtime: tokio::runtime::Handle,
    #[cfg(test)]
    dropped: Option<Arc<AtomicU32>>,
}
impl Drop for Lease {
    fn drop(&mut self) {
        #[cfg(test)]
        if let Some(count) = &self.dropped {
            count.fetch_add(1, Ordering::AcqRel);
        }
        if let Some(client) = self.client.take() {
            client.deactivate();
            // The last owner may be dropped on the Windows UI thread.
            self.runtime.spawn(async move {
                tokio::time::sleep(Duration::from_secs(3)).await;
                drop(client);
            });
        }
    }
}
fn global_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_private()
        && !ip.is_documentation()
        && a > 0
        && a < 224
        && !matches!(
            (a, b, c),
            (100, 64..=127, _) | (192, 0, 0) | (192, 88, 99) | (198, 18..=19, _)
        )
}
fn global_v6(ip: Ipv6Addr) -> bool {
    let [a, b, ..] = ip.segments();
    (0x2000..0x4000).contains(&a)
        && a != 0x2002
        && !matches!(
            (a, b),
            (0x2001, 0..=0x1ff) | (0x2001, 0xdb8) | (0x3fff, 0..=0xfff)
        )
}
pub(super) fn eligible(addr: SocketAddr, v6: bool) -> bool {
    if addr.is_ipv6() != v6 || addr.port() < 1024 {
        return false;
    }
    #[cfg(test)]
    if addr.ip().is_loopback() {
        return true;
    }
    match addr {
        SocketAddr::V4(a) => global_v4(*a.ip()),
        SocketAddr::V6(a) => a.scope_id() == 0 && a.flowinfo() == 0 && global_v6(*a.ip()),
    }
}
struct Entry {
    listener: TcpListener,
    announced: SocketAddr,
    lease: Option<Lease>,
}
async fn listen(ip: IpAddr, mapping: Option<&Guard>) -> Option<Entry> {
    let listener = TcpListener::bind((ip, 0)).await.ok()?;
    let bound = listener.local_addr().ok()?;
    if eligible(bound, bound.is_ipv6()) {
        return Some(Entry {
            listener,
            announced: bound,
            lease: None,
        });
    }
    let guard = mapping?;
    let (announced, lease) = map_port(bound, guard, false).await?;
    Some(Entry { listener, announced, lease: Some(lease) })
}
pub(super) async fn map_port(bound: SocketAddr, guard: &Guard, udp: bool) -> Option<(SocketAddr, Lease)> {
    let ip = bound.ip();
    if cfg!(test) || guard.stopped() {
        return None;
    }
    // The gateway library uses the system interface. Don't publish a
    // mapping through a different network (e.g. a VPN on another adapter).
    let router = netwatch::interfaces::HomeRouter::new()?;
    if !crate::rules::mapping_allowed(
        matches!(ip,IpAddr::V4(a) if a.is_private()),
        guard.stopped(),
        router.my_ip == Some(ip),
        matches!(router.gateway,IpAddr::V4(a) if a.is_private()),
    ) {
        return None;
    }
    // portmapper 0.20.3 NAT-PMP unmaps UDP even for a TCP request.
    // PCP and UPnP preserve the requested transport on removal.
    let client = portmapper::Client::new(portmapper::Config {
        protocol: if udp { portmapper::Protocol::Udp } else { portmapper::Protocol::Tcp },
        enable_pcp: true,
        enable_upnp: true,
        enable_nat_pmp: udp,
    });
    // Without probing, the library selects UPnP unconditionally, even
    // when the local gateway supports only PCP.
    let available = timeout(Duration::from_millis(1350), client.probe())
        .await
        .ok()?
        .ok()?
        .ok()?;
    if !(available.pcp || available.upnp || (udp && available.nat_pmp)) || guard.stopped() {
        return None;
    }
    let mut watch = client.watch_external_address();
    // update_local_port already starts a mapping. A second request here
    // could cancel and replace that operation.
    client.update_local_port(NonZeroU16::new(bound.port())?);
    let lease = Lease {
        client: Some(client),
        runtime: tokio::runtime::Handle::current(),
        #[cfg(test)]
        dropped: None,
    };
    let public = *timeout(Duration::from_millis(1150), watch.wait_for(Option::is_some))
        .await
        .ok()?
        .ok()?;
    let announced = SocketAddr::V4(public?);
    if guard.stopped() || !eligible(announced, false) {
        return None;
    }
    Some((announced, lease))
}
struct Local {
    identity: auth::Identity,
    v6: Option<Entry>,
    v4: Option<Entry>,
    router: Option<Ipv4Addr>,
}
impl Local {
    async fn prepare() -> Result<Self> {
        let identity = auth::Identity::new()?;
        #[cfg(test)]
        let (six, four) = (Some(Ipv6Addr::LOCALHOST), Some(Ipv4Addr::LOCALHOST));
        #[cfg(not(test))]
        let (six, four) = {
            let p = connect_interface::selected();
            let p = if p.v6.is_none() && p.v4.is_none() {
                net::physical()
            } else {
                p
            };
            (
                p.v6.map(|v| v.0).filter(|a| global_v6(*a)),
                p.v4.map(|v| v.0)
                    .filter(|a| global_v4(*a) || a.is_private()),
            )
        };
        let router = four.filter(|ip| ip.is_private());
        let (v6, v4) = tokio::join!(async { listen(six?.into(), None).await }, async {
            listen(four.filter(|ip| !ip.is_private())?.into(), None).await
        });
        Ok(Self {
            identity,
            v6,
            v4,
            router,
        })
    }
    async fn mapped(source: Option<Ipv4Addr>, guard: &Guard) -> Result<Self> {
        Ok(Self {
            identity: auth::Identity::new()?,
            v6: None,
            v4: match source {
                Some(ip) => listen(ip.into(), Some(guard)).await,
                None => None,
            },
            router: None,
        })
    }
    fn offer(&self) -> Offer {
        Offer {
            cert: self.identity.cert.as_ref().to_vec(),
            v6: self.v6.as_ref().map(|v| v.announced),
            v4: self.v4.as_ref().map(|v| v.announced),
            can_map: self.router.is_some(),
        }
    }
}
type Candidate = (Channels, Option<Lease>);
type Slots = [Option<Candidate>; 4];
fn bits(slots: &Slots) -> u8 {
    slots
        .iter()
        .enumerate()
        .fold(0, |b, (i, s)| b | ((s.is_some() as u8) << i))
}
async fn race(host: bool, local: Local, remote: Offer, slots: &mut Slots, activity: Arc<AtomicU32>) -> Result<()> {
    let auth = local.identity.pin(&remote.cert)?;
    let mut work = tokio::task::JoinSet::new();
    for (base, own, other) in [(0, local.v6, remote.v6), (2, local.v4, remote.v4)] {
        if let Some(Entry {
            listener, lease, ..
        }) = own
        {
            let auth = auth.clone();
            let activity = activity.clone();
            work.spawn(async move {
                let index = base + usize::from(!host);
                let pair = auth.accept_observed(listener, activity, index).await.ok()?;
                Some((index, (pair, lease)))
            });
        }
        if let Some(addr) = other.filter(|addr| eligible(*addr, base == 0)) {
            #[cfg(test)]
            ensure!(addr.ip().is_loopback());
            #[cfg(test)]
            let lab = lab::current();
            let auth = auth.clone();
            let activity = activity.clone();
            work.spawn(async move {
                #[cfg(not(test))]
                let pair = auth.dial_observed(addr, activity, base + usize::from(host)).await.ok()?;
                #[cfg(test)]
                let pair = match lab {
                    Some(test) => test.dial(auth, addr).await.ok()?,
                    None => auth.dial_observed(addr, activity, base + usize::from(host)).await.ok()?,
                };
                Some((base + usize::from(host), (pair, None)))
            });
        }
    }
    // Both peers use the same rank: v6 before v4, then listener role.
    // Allow the other simultaneous dial to finish, then exchange bitmaps.
    let end = Instant::now() + Duration::from_millis(1550);
    let mut until = end;
    while let Ok(Some(res)) = timeout(
        until.saturating_duration_since(Instant::now()),
        work.join_next(),
    )
    .await
    {
        if let Ok(Some((i, candidate))) = res {
            slots[i] = Some(candidate);
            until = until.min(Instant::now() + Duration::from_millis(155));
        }
    }
    Ok(())
}
pub(super) async fn exchange(w: &mut Pipe, mask: u8) -> Result<u8> {
    super::super::write(w, Signal::Paths(mask)).await?;
    let Signal::Paths(theirs) = timeout(IO, super::super::read(w)).await?? else {
        bail!("连接方式协商失败")
    };
    Ok(theirs & mask)
}
pub(crate) async fn establish(
    w: &mut Pipe,
    host: bool,
    guard: &Guard,
    conn: &Connection,
    events: &crate::model::Events,
) -> Result<Option<(Arc<Link>, u32)>> {
    ensure!(!guard.stopped(), "串流已停止");
    let trace = Trace::new(events, "tcp");
    let local = Local::prepare().await.ok();
    let router = local.as_ref().and_then(|l| l.router);
    let (result, can_map) = attempt(w, host, local, trace).await?;
    if result.is_some() || !can_map {
        return Ok(result);
    }
    // Give native IPv6 and existing public IPv4 the first chance, and
    // re-check UDP before modifying router state on either end.
    if exchange(
        w,
        u8::from(!guard.stopped() && !net::path(conn).0.udp_direct()),
    )
    .await?
        == 0
    {
        return Ok(None);
    }
    let trace = Trace::new(events, "map");
    let mapped = Local::mapped(router, guard).await.ok();
    Ok(attempt(w, host, mapped, trace).await?.0)
}
type ConnectionResult = Option<(Arc<Link>, u32)>;
async fn attempt(
    w: &mut Pipe,
    host: bool,
    local: Option<Local>,
    mut trace: Trace<'_>,
) -> Result<(ConnectionResult, bool)> {
    super::super::write(w, Signal::Tcp(local.as_ref().map(Local::offer))).await?;
    let Signal::Tcp(remote) = timeout(IO, super::super::read(w)).await?? else {
        bail!("没有收到备用路径")
    };
    trace.info.local = local.as_ref().map_or(0, |v| families(v.v6.is_some(), v.v4.is_some()));
    trace.info.peer = remote.as_ref().map_or(0, |v| families(v.v6.is_some_and(|a| eligible(a,true)), v.v4.is_some_and(|a| eligible(a,false))));
    let (Some(local), Some(remote)) = (local, remote) else {
        trace.outcome("setup");
        return Ok((None, false));
    };
    let can_map = local.router.is_some() || remote.can_map;
    if local.v4.is_none() && local.v6.is_none() && remote.v4.is_none() && remote.v6.is_none() {
        trace.outcome(if trace.info.stage == "map" { "no_map" } else { "no_listener" });
        return Ok((None, can_map));
    }
    let mut slots: Slots = Default::default();
    let activity = Arc::new(AtomicU32::new(0));
    let result = race(host, local, remote, &mut slots, activity.clone()).await;
    trace.info.rx = activity.load(Ordering::Relaxed) as u8;
    trace.info.ready = bits(&slots);
    let mask = exchange(w, bits(&slots)).await?;
    trace.info.common = mask;
    if mask == 0 {
        trace.outcome(if result.is_err() { "setup" } else if trace.info.ready != 0 { "unmatched" } else if trace.info.rx != 0 { "handshake" } else { "no_reply" });
        return Ok((None, can_map));
    }
    let (mut pair, lease) = slots[mask.trailing_zeros() as usize].take().unwrap();
    drop(slots);
    let measured = timeout(Duration::from_millis(2050), pair.probe(host))
        .await
        .ok()
        .and_then(Result::ok);
    if exchange(w, u8::from(measured.is_some())).await? == 0 {
        trace.outcome(if measured.is_some() { "peer_test_failed" } else { "test_failed" });
        return Ok((None, can_map));
    }
    let (kbps, rtt) = measured.context("测速未完成")?;
    trace.outcome(if mask & 3 != 0 { "v6" } else { "v4" });
    Ok((Some((Link::start(pair, host, lease, rtt), kbps)), false))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn either_party_can_dial_both_families_with_one_listener() -> Result<()> {
        for (version, host_listens) in [(4, true), (4, false), (6, true), (6, false)] {
            let dropped = Arc::new(AtomicU32::new(0));
            let mut a = Local::prepare().await?;
            let mut b = Local::prepare().await?;
            ensure!(a.router.is_none() && b.router.is_none());
            let mut selected = if version == 6 {
                a.v6.take()
            } else {
                a.v4.take()
            }
            .context("loopback bind failed")?;
            selected.lease = Some(Lease {
                client: None,
                runtime: tokio::runtime::Handle::current(),
                dropped: Some(dropped.clone()),
            });
            a.v6 = None;
            a.v4 = None;
            b.v6 = None;
            b.v4 = None;
            if version == 6 {
                a.v6 = Some(selected)
            } else {
                a.v4 = Some(selected)
            };
            let x = a.offer();
            let y = b.offer();
            let (mut ma, mut mb) = (Slots::default(), Slots::default());
            tokio::try_join!(
                race(host_listens, a, y, &mut ma, Arc::default()),
                race(!host_listens, b, x, &mut mb, Arc::default())
            )?;
            ensure!(bits(&ma) == bits(&mb) && bits(&ma).count_ones() == 1);
            let rank = bits(&ma).trailing_zeros() as usize;
            let (mut left, lease) = ma[rank].take().unwrap();
            let (mut right, empty) = mb[rank].take().unwrap();
            ensure!(lease.is_some() && empty.is_none());
            timeout(Duration::from_secs(2), async {
                tokio::try_join!(left.probe(host_listens), right.probe(!host_listens))
            })
            .await??;
            let link = Link::start(left, host_listens, lease, 3);
            let _other = Link::start(right, !host_listens, None, 3);
            let guard = Guard::default();
            ensure!(!guard.stopped());
            ensure!(link.choose((Route::Relay, 80)).0 == Route::Tcp);
            ensure!(link.choose((Route::V6, 20)).0 == Route::V6 && !link.active());
            ensure!(link.choose((Route::Relay, 80)).0 == Route::Tcp && link.active());
            match (version, host_listens) {
                (4, true) => {
                    ensure!(guard.attach_tcp(link.clone()));
                    ensure!(link.active() && dropped.load(Ordering::Acquire) == 0);
                    link.close();
                    ensure!(!link.active() && !guard.stopped());
                }
                (4, false) => {
                    ensure!(guard.attach_tcp(link.clone()));
                    guard.stop();
                    guard.stop();
                }
                (6, true) => {
                    guard.stop();
                    ensure!(!guard.attach_tcp(link.clone()));
                }
                _ => {
                    ensure!(guard.attach_tcp(link.clone()));
                    ensure!(dropped.load(Ordering::Acquire) == 0);
                    guard.stop();
                }
            }
            ensure!(dropped.load(Ordering::Acquire) == 1);
            guard.stop();
            ensure!(!link.active() && dropped.load(Ordering::Acquire) == 1);
        }
        Ok(())
    }
    #[test]
    fn reject_nonpublic_and_service_addresses() {
        for ip in [
            "10.0.0.1:60000",
            "100.64.0.5:61234",
            "169.254.169.254:9999",
            "8.8.8.8:53",
            "224.0.0.1:60200",
            "192.0.2.4:56000",
            "[fe80::a]:50200",
            "[fd50::15]:65000",
            "[::ffff:192.168.0.2]:17000",
            "[2001:db8::1]:56000",
        ] {
            let a = ip.parse::<SocketAddr>().unwrap();
            assert!(!eligible(a, a.is_ipv6()));
        }
        assert!(!eligible("8.8.8.8:52100".parse().unwrap(), true));
        assert!(eligible(
            "[2606:4700:4700::1111]:50123".parse().unwrap(),
            true
        ));
    }
}
