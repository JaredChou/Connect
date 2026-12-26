//! A fresh, short-lived pair of UDP candidates for a consented call.
//! Simultaneous mutual-TLS QUIC connects in both directions. A gateway may
//! translate the source port again for a peer, so accept an authenticated
//! inbound handshake from the candidate IP even if the port has changed.
use super::*;
use noq::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::pki_types::CertificateDer;
#[cfg(test)]
use std::net::{Ipv4Addr, Ipv6Addr};
#[cfg(test)]
pub(crate) static QA: AtomicU32 = AtomicU32::new(0);
type Stream = tokio::io::Join<noq::RecvStream, noq::SendStream>;
type Pair = (noq::Endpoint, noq::Connection, Channels<Stream>);
type Slots = [Option<Pair>; 4];
#[derive(Serialize, Deserialize)]
pub(crate) struct Offer {
    cert: Vec<u8>,
    addresses: [Option<SocketAddr>; 2],
}
impl std::fmt::Debug for Offer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UDP candidates")
    }
}
struct Local {
    id: auth::Identity,
    ports: [Option<(noq::Endpoint, SocketAddr)>; 2],
    lease: Option<Lease>,
}
fn socket(local: SocketAddr) -> std::io::Result<noq::Endpoint> {
    use socket2::{Domain, Protocol, Socket, Type};
    // Dedicated per-family sockets: Windows may reject a dual-stack bind
    // to a single IPv6 interface. Keep the user's physical interface policy.
    let socket = Socket::new(Domain::for_address(local), Type::DGRAM, Some(Protocol::UDP))?;
    if local.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    connect_interface::configure_udp(&socket, local)?;
    socket.bind(&local.into())?;
    socket.set_nonblocking(true)?;
    noq::Endpoint::new(
        noq::EndpointConfig::default(),
        None,
        socket.into(),
        Arc::new(noq::TokioRuntime),
    )
}
impl Local {
    async fn prepare(guard: &Guard) -> Result<Self> {
        #[cfg(test)]
        let (six, four) = (
            (QA.load(Ordering::Relaxed) != 4).then_some(Ipv6Addr::LOCALHOST),
            (QA.load(Ordering::Relaxed) != 6).then_some(Ipv4Addr::LOCALHOST),
        );
        #[cfg(not(test))]
        let (six, four) = {
            let mut p = connect_interface::selected();
            if p.v4.is_none() && p.v6.is_none() {
                p = net::physical();
            }
            // A newly acquired IPv6 prefix may arrive after the directory
            // login. Never assume a cached v4-only plan is still complete.
            let fresh = net::physical();
            (fresh.v6.or(p.v6).map(|v| v.0), fresh.v4.or(p.v4).map(|v| v.0))
        };
        let six = six.and_then(|ip| {
            let ep = socket((ip, 0).into()).ok()?;
            let a = ep.local_addr().ok()?;
            paths::eligible(a, true).then_some((ep, a))
        });
        let v4 = async {
            let ip = four?;
            let ep = socket((ip, 0).into()).ok()?;
            #[cfg(not(test))]
            let (node, cert) = (net::address(), net::certificate());
            #[cfg(test)]
            let (node, cert) = {
                let site = net::isolated::SITE.get()?;
                if !site.addr.ip().is_loopback() {
                    return None;
                }
                (site.addr, site.cert.as_slice())
            };
            let bound = ep.local_addr().ok()?;
            let (discovery, mapping) = tokio::join!(
                timeout(Duration::from_millis(850), crate::node_udp::observed(&ep, node, cert)),
                timeout(Duration::from_millis(1550), paths::map_port(bound, guard, true)),
            );
            let observed = discovery.ok().flatten().map(|(a, _)| a)
                .filter(|a| paths::eligible(*a,false));
            // An explicit UDP lease also supports devices where the mapping
            // made by a discovery packet is destination-dependent. Never
            // trust a private address or a different upstream public IP.
            if let Some((a, lease)) = mapping.ok().flatten()
                && observed.is_none_or(|other| other.ip() == a.ip())
            {
                return Some(((ep, a), Some(lease)));
            }
            let a = observed.or_else(|| paths::eligible(bound, false).then_some(bound))?;
            Some(((ep,a), None))
        };
        let (four, lease) = v4.await.map(|(v,l)| (Some(v),l)).unwrap_or_default();
        let ports = [six, four];
        ensure!(ports.iter().any(Option::is_some));
        Ok(Self {
            id: auth::Identity::new()?,
            ports,
            lease,
        })
    }
    fn offer(&self) -> Offer {
        Offer {
            cert: self.id.cert.to_vec(),
            addresses: self.ports.each_ref().map(|e| e.as_ref().map(|p| p.1)),
        }
    }
}
fn configs(
    id: auth::Identity,
    peer: &Offer,
) -> Result<(
    noq::ClientConfig,
    noq::ServerConfig,
    CertificateDer<'static>,
)> {
    let (mut c, mut s, pin) = id.configs(&peer.cert)?;
    c.alpn_protocols = vec![b"connect-pair/1".to_vec()];
    s.alpn_protocols = c.alpn_protocols.clone();
    let mut transport = noq_proto::TransportConfig::default();
    transport
        .initial_rtt(Duration::from_millis(80))
        .max_idle_timeout(Some(Duration::from_secs(5).try_into()?))
        .max_concurrent_bidi_streams(2u32.into())
        .max_concurrent_uni_streams(0u32.into())
        .stream_receive_window((2u32 << 20).into())
        .receive_window((3u32 << 20).into())
        .send_window(2 << 20)
        .datagram_receive_buffer_size(None);
    let transport = Arc::new(transport);
    let mut server = noq::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(s)?));
    server
        .migration(false)
        .max_incoming(4)
        .transport_config(transport.clone());
    let mut client = noq::ClientConfig::new(Arc::new(QuicClientConfig::try_from(c)?));
    client.transport_config(transport);
    Ok((client, server, pin))
}
async fn open(
    conn: &noq::Connection,
    pin: &CertificateDer<'_>,
    dial: bool,
) -> Result<Channels<Stream>> {
    let chain = conn
        .peer_identity()
        .and_then(|v| v.downcast::<Vec<CertificateDer<'static>>>().ok())
        .context("peer certificate")?;
    ensure!(chain.len() == 1 && chain[0] == *pin);
    let channel = async |tag: u8| -> Result<Stream> {
        let (mut tx, mut rx) = if dial {
            conn.open_bi().await?
        } else {
            conn.accept_bi().await?
        };
        tx.set_priority(if tag == 1 { 5 } else { -1 })?;
        tx.write_all(&[tag]).await?;
        let mut b = [0u8; 1];
        rx.read_exact(&mut b).await?;
        ensure!(b == [tag]);
        Ok(tokio::io::join(rx, tx))
    };
    Ok(Channels {
        quick: channel(1).await?,
        video: channel(2).await?,
    })
}
async fn race(local: Local, peer: Offer, host: bool, activity: Arc<AtomicU32>) -> Result<(Slots, u8)> {
    let (client, server, pin) = configs(local.id, &peer)?;
    // The owned pin would copy its DER per task. Allocate the shared handle only
    // if at least one family has a usable candidate on both sides.
    let shared_pin = std::cell::LazyCell::new(move || Arc::new(pin));
    let mut ready = 0u8;
    let mut tasks = tokio::task::JoinSet::new();
    let mut slots: Slots = Default::default();
    for (i, (own, addr)) in local.ports.into_iter().zip(peer.addresses).enumerate() {
        let (Some((ep, _)), Some(remote)) = (own, addr.filter(|a| paths::eligible(*a, i == 0)))
        else {
            continue;
        };
        #[cfg(test)]
        ensure!(remote.ip().is_loopback());
        ep.set_server_config(Some(server.clone()));
        for dial in [true, false] {
            let ep = ep.clone();
            let pin = Arc::clone(&shared_pin);
            let client = dial.then(|| client.clone());
            let activity = activity.clone();
            let slot = i * 2 + usize::from(host != dial);
            tasks.spawn(async move {
                let conn = if let Some(client) = client {
                    ep.connect_with(client, remote, auth::NAME)
                        .ok()?
                        .await
                        .ok()?
                } else {
                    let mut reported = false;
                    let mut accepted = None;
                    for _ in 0..4 {
                        let inc = ep.accept().await?;
                        if inc.remote_address().ip() != remote.ip() {
                            inc.ignore();
                            continue;
                        }
                        if !reported {
                            activity.fetch_or(1 << slot, Ordering::Relaxed);
                            reported = true;
                        }
                        if let Ok(c) = inc.await {
                            accepted = Some(c);
                            break;
                        }
                    }
                    accepted?
                };
                if dial {
                    activity.fetch_or(1 << slot, Ordering::Relaxed);
                }
                let pair = open(&conn, &pin, dial).await.ok()?;
                Some((slot, (ep, conn, pair)))
            });
        }
    }
    let mut until = Instant::now() + Duration::from_millis(1650);
    while let Ok(Some(result)) = timeout(
        until.saturating_duration_since(Instant::now()),
        tasks.join_next(),
    )
    .await
    {
        if let Ok(Some((slot, link))) = result {
            slots[slot] = Some(link);
            // Later successes cannot shorten this first-success deadline.
            if ready == 0 {
                until = until.min(Instant::now() + Duration::from_millis(185));
            }
            ready |= 1 << slot;
        }
    }
    // Dial and accept occupy separate slots but share one endpoint per family.
    for family in slots.chunks_exact(2) {
        if let Some((ep, _, _)) = family.iter().flatten().next() {
            ep.set_server_config(None);
        }
    }
    Ok((slots, ready))
}
pub(crate) async fn establish(
    w: &mut Pipe,
    host: bool,
    guard: &Guard,
    conn: &Connection,
    events: &crate::model::Events,
) -> Result<Option<(Arc<Link>, u32)>> {
    ensure!(!guard.stopped());
    let mut trace = Trace::new(events, "udp");
    let local = Local::prepare(guard).await.ok();
    super::super::write(w, Signal::UdpPair(local.as_ref().map(Local::offer))).await?;
    let Signal::UdpPair(remote) = timeout(IO, super::super::read(w)).await?? else {
        bail!("直连协商失败")
    };
    trace.info.local = local.as_ref().map_or(0, |v| families(v.ports[0].is_some(),v.ports[1].is_some()));
    trace.info.peer = remote.as_ref().map_or(0, |v| families(v.addresses[0].is_some_and(|a|paths::eligible(a,true)),v.addresses[1].is_some_and(|a|paths::eligible(a,false))));
    let (Some(mut local), Some(remote)) = (local, remote) else {
        trace.outcome(if trace.info.local==0 { "no_local" } else { "no_peer" });
        return Ok(None);
    };
    let lease = local.lease.take();
    let activity = Arc::new(AtomicU32::new(0));
    let raced = race(local, remote, host, activity.clone()).await;
    let failed = raced.is_err();
    let (mut slots, mask) = raced.unwrap_or_default();
    trace.info.rx = activity.load(Ordering::Relaxed) as u8;
    trace.info.ready = mask;
    let both = paths::exchange(w, mask).await?;
    trace.info.common = both;
    #[cfg(test)]
    eprintln!("QUIC candidates ready local={mask:04b} common={both:04b}");
    if both == 0 {
        trace.outcome(if failed { "setup" } else if trace.info.local & trace.info.peer == 0 { "no_family" }
            else if mask != 0 { "unmatched" } else if trace.info.rx != 0 { "handshake" } else { "no_reply" });
        return Ok(None);
    }
    let i = both.trailing_zeros() as usize;
    let (ep, c, mut pair) = slots[i].take().context("UDP pair")?;
    drop(slots);
    let measured = timeout(Duration::from_millis(1850), pair.probe(host))
        .await
        .ok()
        .and_then(Result::ok);
    let use_pair = !guard.stopped() && !net::path(conn).0.udp_direct();
    if paths::exchange(
        w,
        u8::from(measured.is_some() && use_pair),
    )
    .await?
        == 0
    {
        trace.outcome(if !use_pair { "superseded" } else if measured.is_none() { "test_failed" } else { "unmatched" });
        return Ok(None);
    }
    let (kbps, rtt) = measured.context("UDP speed")?;
    let path = if i < 2 { Route::V6 } else { Route::V4 };
    trace.route(path);
    Ok(Some((
        Link::start_io(pair, host, if i>=2 {lease} else {None}, rtt, path, Some((ep, c))),
        kbps,
    )))
}
