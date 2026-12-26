//! Local-only real QUIC connections, no production keys, node, public
//! network, virtual devices or administrator privileges.
use super::*;
use connect_link::Device;
use etherparse::PacketBuilder;
use iroh::{EndpointAddr, RelayMode, SecretKey, endpoint::presets};
use tokio::io::DuplexStream;
type TestWire = Wire<DuplexStream>;
#[cfg(test)]
#[derive(Default, Clone)]
pub(super) struct Loopback(Arc<Mutex<HashMap<Id, std::net::SocketAddr>>>);
#[cfg(test)]
impl Loopback {
    pub(super) async fn dial(&self, ep: &Endpoint, id: Id) -> Result<Connection> {
        let addr = self
            .0
            .lock()
            .unwrap()
            .get(&id)
            .copied()
            .context("peer not on loopback")?;
        ensure!(addr.ip().is_loopback());
        Ok(ep
            .connect(EndpointAddr::new(id).with_ip_addr(addr), net::AUTO)
            .await?)
    }
}
fn mock(pair: Pair, events: &Events, id: Id) -> Arc<Approval> {
    Arc::new(Approval {
        pair,
        id,
        events: events.clone(),
        allowed: AtomicBool::new(true),
        linked: watch::channel(false).0,
        monitor: Mutex::new(Monitor::default()),
    })
}
#[cfg(all(test, not(feature = "diagnostics")))]
fn events() -> Events {
    Events {
        tx: crossbeam_channel::bounded(32).0,
        hwnd: 0,
    }
}
fn addr(n: u8) -> Ipv4Addr {
    connect_link::private_ip(net::owner(), n).unwrap()
}
fn packet(p: Pair, n: u8) -> Bytes {
    let mut data = vec![];
    let builder = PacketBuilder::ipv4(p.local.octets(), p.other.octets(), 64);
    if n == 0 {
        builder
            .icmpv4_echo_request(7760, 214)
            .write(&mut data, &[99; 32])
            .unwrap();
    } else if n.is_multiple_of(2) {
        builder
            .tcp(31339, 31340, 15444, 3500)
            .syn()
            .write(&mut data, &[n; 40])
            .unwrap();
    } else {
        builder
            .udp(31340, 31339)
            .write(&mut data, &[n; 1072])
            .unwrap();
    }
    data.into()
}
#[cfg(all(test, not(feature = "diagnostics")))]
fn fake(pair: Pair) -> (Binding, mpsc::Receiver<Bytes>) {
    let (output, rx) = mpsc::channel(6);
    let grant = mock(pair, &events(), SecretKey::generate().public());
    (
        Binding {
            session: Arc::new(Session {
                active: AtomicBool::new(true),
                retired: AtomicBool::new(false),
                grant,
            }),
            output,
        },
        rx,
    )
}
#[cfg(not(feature = "diagnostics"))]
#[test]
fn roster_and_generation_gate_all_queued_traffic() {
    let p = Pair {
        local: addr(2),
        other: addr(3),
    };
    let q = Pair {
        local: addr(2),
        other: addr(4),
    };
    let (a, mut ar) = fake(p);
    let (b, mut br) = fake(q);
    let aa = a.session.clone();
    let bb = b.session.clone();
    let mut routes = Table::from([(p.other, a), (q.other, b)]);
    for i in 1..=6 {
        dispatch(&routes, packet(p, i));
        dispatch(&routes, packet(q, 10 + i));
        assert_eq!(ar.try_recv().unwrap(), packet(p, i));
        assert_eq!(br.try_recv().unwrap(), packet(q, 10 + i));
        assert!(deliver(&routes, &aa, &packet(p.reverse(), i)));
        assert!(!deliver(&routes, &bb, &packet(p.reverse(), i)));
        assert!(!deliver(&routes, &aa, &packet(q.reverse(), i)));
    }
    aa.grant.allowed.store(false, Ordering::Release);
    assert!(!deliver(&routes, &aa, &packet(p.reverse(), 1)));
    dispatch(&routes, packet(p, 1));
    assert!(ar.try_recv().is_err());
    let (new, mut nr) = fake(q);
    routes.insert(q.other, new);
    assert!(!deliver(&routes, &bb, &packet(q.reverse(), 1)));
    dispatch(&routes, packet(q, 3));
    assert_eq!(nr.try_recv().unwrap(), packet(q, 3));
    assert!(br.try_recv().is_err());
}
async fn make(key: SecretKey) -> Result<Endpoint> {
    Ok(Endpoint::builder(presets::Minimal)
        .secret_key(key)
        .clear_ip_transports()
        .bind_addr((Ipv4Addr::LOCALHOST, 0))?
        .relay_mode(RelayMode::Disabled)
        .alpns(vec![net::AUTO.to_vec()])
        .transport_config(net::transport(false))
        .bind()
        .await?)
}
struct Sim {
    ep: Endpoint,
    io: TestWire,
    task: JoinHandle<Result<()>>,
    driver: JoinHandle<Result<()>>,
    registry: Arc<Mutex<Registry>>,
}
fn registry(grant: &Arc<Approval>) -> Arc<Mutex<Registry>> {
    Arc::new(Mutex::new(Registry {
        peers: HashMap::from([(grant.id, Arc::downgrade(grant))]),
        error: None,
    }))
}
fn diag(registry: &Arc<Mutex<Registry>>) -> MeshDiag {
    MeshDiag(Arc::downgrade(registry))
}
impl Drop for Sim {
    fn drop(&mut self) {
        self.task.abort();
        self.driver.abort();
    }
}
async fn connect(e: Endpoint, dest: &mut Mesh, pair: Pair) -> Result<Sim> {
    let addr = EndpointAddr::new(dest.ep.id()).with_ip_addr(dest.ep.bound_sockets()[0]);
    let (out, accepted) = tokio::try_join!(
        async { Ok::<_, anyhow::Error>(e.connect(addr, net::AUTO).await?) },
        async { Ok::<_, anyhow::Error>(dest.ep.accept().await.context("no peer")?.await?) },
    )?;
    let grant = mock(pair.reverse(), &dest.events, dest.ep.id());
    let registry = registry(&grant);
    let mut up = grant.linked.subscribe();
    let mut me = dest.watch(e.id()).context("unknown peer")?;
    dest.incoming(accepted);
    let (hub, mut channels) = Hub::pair();
    let (tx, mut rx) = mpsc::channel(1);
    let driver = tokio::spawn(async move {
        drive(&mut channels, move |config| {
            let tx = tx.clone();
            async move {
                ensure!(config == pair.reverse());
                let (device, host) = tokio::io::duplex(65536);
                tx.send(Wire::with_limit(host, MTU))
                    .await
                    .ok()
                    .context("no device")?;
                Ok((Wire::with_limit(device, MTU), ()))
            }
        })
        .await
    });
    let ep = e.clone();
    let task = tokio::spawn(async move { serve(&ep, &out, grant, &hub, true).await });
    let io = rx.recv().await.context("no remote adapter")?;
    up.wait_for(|v| *v).await?;
    me.wait_for(|v| *v).await?;
    ensure!(dest.connected(e.id()) && dest.busy());
    Ok(Sim {
        ep: e,
        io,
        task,
        driver,
        registry,
    })
}
async fn command(io: &mut TestWire, op: u8, host: u8) -> Result<()> {
    ensure!(io.bytes().await?.as_ref() == [op, host]);
    io.send_bytes(Bytes::copy_from_slice(&[op, host, 0])).await
}
async fn round_trip(notify: Events) -> Result<()> {
    let mut keys = [
        SecretKey::generate(),
        SecretKey::generate(),
        SecretKey::generate(),
    ];
    keys.sort_by_key(|k| k.public());
    let [a, b, c] = keys;
    let peer = |k: &SecretKey| Device {
        id: k.public(),
        computer: "TEST".into(),
        name: "临时设备".into(),
    };
    let mut roster = Roster {
        allowed: true,
        peers: vec![peer(&a), peer(&b)],
        leases: [(a.public(), 3), (b.public(), 4), (c.public(), 2)]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let (left, right, local) = tokio::try_join!(make(a), make(b), make(c))?;
    let (tx, mut rx) = mpsc::channel(1);
    let mut mesh = Mesh::with_adapter(local, notify, move |pair| {
        let tx = tx.clone();
        async move {
            ensure!(
                pair == Pair {
                    local: addr(2),
                    other: addr(3)
                }
            );
            let (device, host) = tokio::io::duplex(65536);
            tx.send(Wire::with_limit(host, MTU))
                .await
                .ok()
                .context("no simulated Wintun")?;
            Ok((Wire::with_limit(device, MTU), ()))
        }
    });
    let p = Pair {
        local: addr(2),
        other: addr(3),
    };
    let q = Pair {
        local: addr(2),
        other: addr(4),
    };
    mesh.configure(&roster);
    let checks = mesh.diagnostics();
    ensure!(MeshDiag::default().ping(left.id()).await == (MeshState::Disabled, None));
    ensure!(checks.ping(left.id()).await == (MeshState::Waiting, None));
    ensure!(checks.ping(mesh.ep.id()).await == (MeshState::Offline, None));
    ensure!(!mesh.busy() && rx.try_recv().is_err());
    let l = connect(left, &mut mesh, p).await?;
    let mut io = rx.recv().await.context("no simulated Wintun")?;
    // Drop the sole QUIC connection while the roster still admits this
    // device. Its /32 must vanish and come back without a second elevation.
    let left = l.ep.clone();
    let mut watch = mesh.watch(left.id()).context("original peer missing")?;
    drop(l);
    watch.wait_for(|v| !*v).await?;
    command(&mut io, 2, 3).await?;
    ensure!(mesh.busy() && !mesh.connected(left.id()));
    ensure!(checks.ping(left.id()).await == (MeshState::Waiting, None));
    let (mut l, _) = tokio::try_join!(connect(left, &mut mesh, p), command(&mut io, 1, 3))?;
    ensure!(
        rx.try_recv().is_err(),
        "transient disconnect launched a second helper"
    );
    let (mut r, _) = tokio::try_join!(connect(right, &mut mesh, q), command(&mut io, 1, 4))?;
    let left = diag(&l.registry);
    let right = diag(&r.registry);
    let probes = tokio::join!(
        checks.ping(l.ep.id()),
        checks.ping(r.ep.id()),
        left.ping(mesh.ep.id()),
        right.ping(mesh.ep.id())
    );
    for result in [probes.0, probes.1, probes.2, probes.3] {
        ensure!(matches!(result, (MeshState::Ready, Some(1..=9999))));
    }
    // A diagnostic request or reply appearing on any adapter would
    // contaminate these exact packet checks.
    for num in 1..=6 {
        io.send_bytes(packet(p, num)).await?;
        io.send_bytes(packet(q, num + 8)).await?;
        ensure!(l.io.bytes().await? == packet(p, num));
        ensure!(r.io.bytes().await? == packet(q, num + 8));
        l.io.send_bytes(packet(p.reverse(), num)).await?;
        ensure!(io.bytes().await? == packet(p.reverse(), num));
        r.io.send_bytes(packet(q.reverse(), num + 6)).await?;
        ensure!(io.bytes().await? == packet(q.reverse(), num + 6));
    }
    // Both directions pass through the real network and peer implementation.
    ping(&mut io, p).await?;
    ping(&mut l.io, p.reverse()).await?;
    ping(&mut io, q).await?;
    ping(&mut r.io, q.reverse()).await?;
    let first = l.ep.id();
    let second = r.ep.id();
    mesh.revoke(first);
    ensure!(checks.ping(first).await == (MeshState::Offline, None));
    ensure!(!mesh.connected(first) && mesh.connected(second));
    command(&mut io, 2, 3).await?;
    io.send_bytes(packet(p, 0)).await?;
    ping(&mut io, q).await?;
    ensure!(
        timeout(Duration::from_millis(90), io.bytes())
            .await
            .is_err(),
        "local ping was fabricated"
    );
    roster.leases.remove(&first);
    roster.peers.remove(0);
    mesh.configure(&roster);
    ensure!(mesh.watch(first).is_none());
    ensure!(mesh.connected(second));
    mesh.configure(&Roster::default());
    command(&mut io, 2, 4).await?;
    ensure!(io.bytes().await.is_err(), "adapter not released");
    ensure!(!mesh.connected(second) && !mesh.busy());
    ensure!(rx.try_recv().is_err(), "more than one adapter created");
    drop(mesh);
    ensure!(checks.ping(second).await == (MeshState::Disabled, None));
    eprintln!(
        "three local QUIC peers: one adapter through reconnect, bidirectional TCP/UDP, four ordinary and four diagnostic ICMP echoes, route withdrawal, no local spoofing, exact cleanup"
    );
    Ok(())
}
async fn ping(pipe: &mut TestWire, ips: Pair) -> Result<()> {
    let req = packet(ips, 0);
    pipe.send_bytes(req.clone()).await?;
    // A physical interface can also generate unrelated Windows traffic.
    // Match the full echo exchange before checking its payload.
    let response = timeout(Duration::from_secs(2), async {
        loop {
            let b = pipe.bytes().await?;
            if b.len() >= 28 && b[9] == 1 && b[20] == 0 && b[24..28] == req[24..28] {
                return Ok::<_, anyhow::Error>(b);
            }
        }
    })
    .await
    .context("no reply to peer-originated echo")??;
    ensure!(
        response.len() == req.len()
            && response[20] == 0
            && response[12..20] == ips.reverse().encode()
            && req[24..] == response[24..]
    );
    Ok(())
}
#[cfg(not(feature = "diagnostics"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn three_peers_one_adapter() -> Result<()> {
    timeout(Duration::from_secs(12), round_trip(events())).await?
}
#[cfg(not(feature = "diagnostics"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unauthorized_mismatched_or_expired_lease_never_opens_an_adapter() -> Result<()> {
    timeout(Duration::from_secs(7), async {
        let mut keys = [
            SecretKey::generate(),
            SecretKey::generate(),
            SecretKey::generate(),
        ];
        keys.sort_by_key(|k| k.public());
        let [bad, approved, local] = keys;
        let (left, right, server) = tokio::try_join!(make(bad), make(approved), make(local))?;
        let mut roster = Roster {
            allowed: true,
            peers: vec![Device {
                id: right.id(),
                name: "test".into(),
                computer: "approved".into(),
            }],
            leases: [(right.id(), 3), (server.id(), 2)].into_iter().collect(),
            ..Default::default()
        };
        let opened = Arc::new(AtomicBool::new(false));
        let invoked = opened.clone();
        let mut mesh = Mesh::with_adapter(server, events(), move |_| {
            invoked.store(true, Ordering::Release);
            async { Ok((Wire::with_limit(tokio::io::duplex(16).0, MTU), ())) }
        });
        mesh.configure(&roster);
        for (n, e) in [&left, &right, &right].into_iter().enumerate() {
            let destination =
                EndpointAddr::new(mesh.ep.id()).with_ip_addr(mesh.ep.bound_sockets()[0]);
            let (out, accepted) = tokio::try_join!(
                async { Ok::<_, anyhow::Error>(e.connect(destination, net::AUTO).await?) },
                async { Ok::<_, anyhow::Error>(mesh.ep.accept().await.context("accept")?.await?) }
            )?;
            if n == 2 {
                mesh.revoke(e.id());
            }
            mesh.incoming(accepted);
            if n == 1 {
                let (s, r) = out.open_bi().await?;
                let mut stream = Wire::with_limit(tokio::io::join(r, s), 16);
                let wrong = Pair {
                    local: addr(4),
                    other: addr(2),
                };
                stream
                    .send_bytes(Bytes::copy_from_slice(&wrong.encode()))
                    .await?;
            }
            out.closed().await;
            ensure!(!opened.load(Ordering::Acquire) && !mesh.connected(e.id()));
        }
        roster.leases.insert(right.id(), 2);
        mesh.configure(&roster);
        ensure!(mesh.watch(right.id()).is_none());
        Ok(())
    })
    .await?
}
#[cfg(not(feature = "diagnostics"))]
mod recovery {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::mpsc;
    // Exercise the original pair -> ready exchange without calling the
    // new peer code on the other end, once in each possible legacy role.
    async fn legacy(old_is_primary: bool) -> Result<()> {
        let mut keys = [SecretKey::generate(), SecretKey::generate()];
        keys.sort_by_key(|k| k.public());
        let [small, big] = keys;
        let (lo, hi) = tokio::try_join!(make(small), make(big))?;
        let addr = EndpointAddr::new(hi.id()).with_ip_addr(hi.bound_sockets()[0]);
        let (out, inc) = tokio::try_join!(
            async { Ok::<_, anyhow::Error>(lo.connect(addr, net::AUTO).await?) },
            async { Ok::<_, anyhow::Error>(hi.accept().await.context("no connection")?.await?) }
        )?;
        let (old, local, ep) = if old_is_primary {
            (out, inc, hi)
        } else {
            (inc, out, lo)
        };
        let ips = Pair {
            local: super::addr(3),
            other: super::addr(4),
        };
        let grant = mock(ips, &events(), local.remote_id());
        let mut up = grant.linked.subscribe();
        let store = registry(&grant);
        let checks = diag(&store);
        let peer = grant.id;
        let (hub, mut io) = Hub::pair();
        let worker =
            tokio::spawn(async move { serve(&ep, &local, grant, &hub, !old_is_primary).await });
        let (s, r) = if old_is_primary {
            old.open_bi().await?
        } else {
            old.accept_bi().await?
        };
        let mut ctrl = Wire::with_limit(tokio::io::join(r, s), 16);
        ctrl.send_bytes(Bytes::copy_from_slice(&ips.reverse().encode()))
            .await?;
        ensure!(ctrl.bytes().await?.as_ref() == ips.encode());
        let attached = io.attach.recv().await.context("adapter")?;
        attached.result.send(true).unwrap();
        ensure!(ctrl.bytes().await?.as_ref() == b"ready");
        ctrl.send_bytes(Bytes::from_static(b"ready")).await?;
        up.wait_for(|v| *v).await?;
        let probe = async {
            let req = old.read_datagram().await?;
            ensure!(checks.ping(peer).await == (MeshState::Busy, None));
            let Some(Disposition::Reply(resp)) = Echo::default().inbound(ips, &req) else {
                anyhow::bail!("no echo")
            };
            old.send_datagram(resp)?;
            Ok::<_, anyhow::Error>(())
        };
        let (out, done) = tokio::join!(checks.ping(peer), probe);
        done?;
        ensure!(matches!(out, (MeshState::Ready, Some(_))));
        ensure!(attached.binding.session.up() && io.writes.try_recv().is_err());
        worker.abort();
        Ok(())
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn original_protocol_works_in_either_role_and_busy_probes_never_overlap() -> Result<()> {
        timeout(Duration::from_secs(4), legacy(true)).await??;
        timeout(Duration::from_secs(4), legacy(false)).await?
    }

    fn connect_side(
        ep: Endpoint,
        other: &Endpoint,
        grant: Arc<Approval>,
        hub: Hub,
        blocked: bool,
        delay: Duration,
        observed: mpsc::Sender<bool>,
    ) -> JoinHandle<Result<()>> {
        let addr = EndpointAddr::new(other.id()).with_ip_addr(other.bound_sockets()[0]);
        tokio::spawn(async move {
            let (tx, mut rx) = mpsc::channel(1);
            let server = ep.clone();
            let listener = tokio::spawn(async move {
                let incoming = server.accept().await.context("listener ended")?;
                let _ = tx.send(incoming.await?).await;
                // Keep the receiver alive while the outbound dial is pending.
                tx.closed().await;
                Ok::<_, anyhow::Error>(())
            });
            let candidate = choose(&ep, &grant, &mut rx, delay, || async {
                if blocked {
                    return std::future::pending().await;
                }
                Ok(ep.connect(addr.clone(), net::AUTO).await?)
            })
            .await
            .context("no candidate")?;
            listener.abort();
            observed.send(candidate.reverse).await?;
            run(&ep, candidate, grant, &hub).await
        })
    }
    async fn handshake_case(blocked: bool) -> Result<()> {
        let mut keys = [SecretKey::generate(), SecretKey::generate()];
        keys.sort_by_key(|k| k.public());
        let [low, high] = keys;
        let (low, high) = tokio::try_join!(make(low), make(high))?;
        let pair = Pair {
            local: addr(3),
            other: addr(4),
        };
        let lg = mock(pair, &events(), high.id());
        let hg = mock(pair.reverse(), &events(), low.id());
        let (lh, mut lc) = Hub::pair();
        let (hh, mut hc) = Hub::pair();
        let mut lr = lg.linked.subscribe();
        let mut hr = hg.linked.subscribe();
        let (obs, mut observed) = mpsc::channel(2);
        let l = connect_side(
            low.clone(),
            &high,
            lg.clone(),
            lh,
            blocked,
            Duration::ZERO,
            obs.clone(),
        );
        // Zero delay induces both simultaneous dials. The stuck case
        // accelerates the seven-second production grace for this test.
        let delay = if blocked {
            Duration::from_millis(20)
        } else {
            Duration::ZERO
        };
        let h = connect_side(high.clone(), &low, hg.clone(), hh, false, delay, obs);
        let (lb, hb) = tokio::join!(lc.attach.recv(), hc.attach.recv());
        let (lb, hb) = (
            lb.context("missing low adapter")?,
            hb.context("missing high adapter")?,
        );
        ensure!(observed.recv().await == Some(blocked));
        ensure!(observed.recv().await == Some(blocked));
        lb.result.send(true).unwrap();
        hb.result.send(true).unwrap();
        let _ = tokio::try_join!(lr.wait_for(|v| *v), hr.wait_for(|v| *v))?;
        let (ra, rb) = (registry(&lg), registry(&hg));
        let (da, db) = (diag(&ra), diag(&rb));
        let (a, b) = tokio::join!(da.ping(high.id()), db.ping(low.id()));
        ensure!(
            matches!(a, (MeshState::Ready, Some(_))) && matches!(b, (MeshState::Ready, Some(_)))
        );
        ensure!(lc.attach.try_recv().is_err() && hc.attach.try_recv().is_err());
        ensure!(lc.writes.try_recv().is_err() && hc.writes.try_recv().is_err());
        ensure!(lb.binding.session.up() && hb.binding.session.up());
        l.abort();
        h.abort();
        eprintln!(
            "cross-dial arbitration: stalled={blocked}, reverse={blocked}, one attachment per peer, both probes passed"
        );
        Ok(())
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn reverse_rescues_stalled_primary_and_crossed_dials_only_attach_once() -> Result<()> {
        timeout(Duration::from_secs(5), handshake_case(true)).await??;
        timeout(Duration::from_secs(5), handshake_case(false)).await?
    }
    #[tokio::test]
    async fn denied_or_failed_adapter_never_reopened_by_diagnostics() -> Result<()> {
        for (message, state) in [
            ("没有获得虚拟网卡授权", MeshState::Denied),
            ("虚拟 IP 与现有网络冲突", MeshState::Conflict),
            ("虚拟网卡组件无法加载", MeshState::AdapterError),
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let counter = calls.clone();
            let ep = make(SecretKey::generate()).await?;
            let mesh = Mesh::with_adapter(ep, events(), move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
                async move { Err::<(TestWire, ()), _>(anyhow::anyhow!(message)) }
            });
            let (binding, _rx) = fake(Pair {
                local: addr(2),
                other: addr(4),
            });
            let id = binding.session.grant.id;
            let diag = mesh.diagnostics();
            mesh.registry
                .lock()
                .unwrap()
                .peers
                .insert(id, Arc::downgrade(&binding.session.grant));
            let (tx, rx) = oneshot::channel();
            ensure!(
                mesh.hub
                    .attach
                    .try_send(Attach {
                        binding,
                        result: tx
                    })
                    .is_ok()
            );
            ensure!(rx.await.is_err());
            timeout(IO, mesh.hub.attach.closed()).await?;
            for _ in 0..32 {
                ensure!(diag.ping(id).await == (state, None));
            }
            ensure!(calls.load(Ordering::SeqCst) == 1 && !mesh.busy());
        }
        Ok(())
    }
    #[tokio::test]
    async fn wrong_nonce_seq_or_stale_reply_cannot_complete_a_probe() -> Result<()> {
        let pair = Pair {
            local: addr(2),
            other: addr(5),
        };
        let g = mock(pair, &events(), SecretKey::generate().public());
        let (tx, mut rx) = oneshot::channel();
        let nonce = [1; 8];
        g.monitor.lock().unwrap().pending = Some(Probe {
            nonce,
            started: Instant::now(),
            result: tx,
        });
        let mut b = vec![];
        let payload = [PING_TAG.as_slice(), &nonce].concat();
        PacketBuilder::ipv4(pair.other.octets(), pair.local.octets(), 128)
            .icmpv4_echo_reply(PING_ID, 0x0101)
            .write(&mut b, &payload)?;
        b[43] ^= 1;
        ensure!(g.consume_reply(&b) && rx.try_recv().is_err());
        b[43] ^= 1;
        b[27] ^= 1;
        ensure!(g.consume_reply(&b) && rx.try_recv().is_err());
        b[27] ^= 1;
        ensure!(g.consume_reply(&b) && rx.try_recv().is_ok());
        ensure!(g.consume_reply(&b));
        Ok(())
    }
}
#[cfg(all(test, not(feature = "diagnostics")))]
mod four {
    use super::*;
    use std::collections::BTreeSet;
    use tokio::sync::Mutex as AsyncMutex;
    #[derive(Default)]
    struct Nic {
        opens: usize,
        closes: usize,
        error: bool,
        routes: BTreeSet<u8>,
        received: u64,
        by_source: HashMap<(u8, u8), usize>,
        inject: Option<mpsc::Sender<Bytes>>,
    }
    type Record = Arc<Mutex<Nic>>;
    async fn emulate(record: Record, mut wire: TestWire, me: u8, mut feed: mpsc::Receiver<Bytes>) {
        loop {
            tokio::select! {
                Some(pkt)=feed.recv()=>{
                    if wire.send_bytes(pkt).await.is_err(){break}
                }
                b=wire.bytes()=>{
                    let Ok(b)=b else{break};
                    if let [op,host]=*b {
                        {
                            let mut nic=record.lock().unwrap();
                            let valid=match op{1=>nic.routes.insert(host),2=>nic.routes.remove(&host),_=>false};
                            nic.error |= !valid || host==me;
                        }
                        if wire.send_bytes(Bytes::from(vec![op,host,0])).await.is_err(){break}
                    } else {
                        let mut nic=record.lock().unwrap();
                        let valid=b.len()==MTU && b[9]==17 && b[19]==me && nic.routes.contains(&b[15]);
                        nic.error|=!valid;
                        nic.received+=1;
                        if valid {
                            *nic.by_source.entry((b[15], b[28])).or_default()+=1;
                        }
                    }
                }
            }
        }
        let mut nic = record.lock().unwrap();
        nic.closes += 1;
        nic.inject = None;
        nic.routes.clear();
    }
    struct Station {
        host: u8,
        ep: Endpoint,
        mesh: Arc<AsyncMutex<Mesh>>,
        diag: MeshDiag,
        nic: Record,
        listener: JoinHandle<()>,
    }
    impl Drop for Station {
        fn drop(&mut self) {
            self.listener.abort();
        }
    }
    impl Station {
        async fn open(network: &Loopback, key: SecretKey, host: u8) -> Result<Self> {
            let ep = make(key).await?;
            let addr = ep.bound_sockets()[0];
            ensure!(addr.ip().is_loopback());
            network.0.lock().unwrap().insert(ep.id(), addr);
            let nic = Record::default();
            let record = nic.clone();
            let mut mesh = Mesh::with_adapter(ep.clone(), events(), move |pair| {
                let record = record.clone();
                async move {
                    ensure!(pair.local == super::addr(host));
                    let (client, server) = tokio::io::duplex(256 * 1024);
                    let (tx, rx) = mpsc::channel(192);
                    {
                        let mut n = record.lock().unwrap();
                        n.opens += 1;
                        n.error |= n.inject.replace(tx).is_some();
                        n.routes.insert(pair.other.octets()[3]);
                    }
                    tokio::spawn(emulate(record, Wire::with_limit(server, MTU), host, rx));
                    Ok((Wire::with_limit(client, MTU), ()))
                }
            });
            mesh.loopback = Some(network.clone());
            let diag = mesh.diagnostics();
            let mesh = Arc::new(AsyncMutex::new(mesh));
            let owner = Arc::downgrade(&mesh);
            let endpoint = ep.clone();
            let listener = tokio::spawn(async move {
                while let Some(incoming) = endpoint.accept().await {
                    let owner = owner.clone();
                    tokio::spawn(async move {
                        if let Ok(c) = incoming.await
                            && let Some(mesh) = owner.upgrade()
                        {
                            mesh.lock().await.incoming(c);
                        }
                    });
                }
            });
            Ok(Self {
                host,
                ep,
                mesh,
                diag,
                nic,
                listener,
            })
        }
        async fn close(self) -> Result<()> {
            self.mesh.lock().await.configure(&Roster::default());
            timeout(Duration::from_secs(2), async {
                while self.nic.lock().unwrap().closes == 0 {
                    sleep(Duration::from_millis(8)).await;
                }
            })
            .await?;
            {
                let n = self.nic.lock().unwrap();
                ensure!(
                    n.opens == 1
                        && n.closes == 1
                        && n.routes.is_empty()
                        && n.inject.is_none()
                        && !n.error,
                    "adapter leak, duplicate or stale route"
                );
            }
            self.ep.close().await;
            Ok(())
        }
    }
    async fn configure(group: &[Station]) -> Result<()> {
        for s in group {
            let roster = Roster {
                allowed: true,
                peers: group
                    .iter()
                    .filter(|p| p.host != s.host)
                    .map(|p| Device {
                        id: p.ep.id(),
                        name: "test".into(),
                        computer: "local".into(),
                    })
                    .collect(),
                leases: group.iter().map(|p| (p.ep.id(), p.host)).collect(),
                ..Default::default()
            };
            s.mesh.lock().await.configure(&roster);
        }
        let result = timeout(Duration::from_secs(5), async {
            for s in group {
                let peers: Vec<_> = group.iter().filter(|p| p.host != s.host).collect();
                let routes: BTreeSet<_> = peers.iter().map(|p| p.host).collect();
                while !peers
                    .iter()
                    .all(|p| s.diag.state(p.ep.id()) == MeshState::Ready)
                    || s.nic.lock().unwrap().routes != routes
                {
                    sleep(Duration::from_millis(8)).await;
                }
                let n = s.nic.lock().unwrap();
                ensure!(n.opens == 1 && n.closes == 0 && !n.error);
            }
            Ok::<_, anyhow::Error>(())
        })
        .await;
        if result.is_err() {
            for s in group {
                let missing = group
                    .iter()
                    .filter(|p| p.host != s.host)
                    .map(|p| (p.host, s.diag.state(p.ep.id())))
                    .filter(|(_, state)| *state != MeshState::Ready)
                    .collect::<Vec<_>>();
                let nic = s.nic.lock().unwrap();
                if !missing.is_empty() || nic.routes.len() != group.len() - 1 || nic.error {
                    eprintln!(
                        "station {} pending={missing:?} routes={:?} opens={} closes={} error={}",
                        s.host, nic.routes, nic.opens, nic.closes, nic.error
                    );
                }
            }
        }
        result?
    }
    async fn ping_all(group: &[Station]) -> Result<Vec<u32>> {
        let mut jobs = tokio::task::JoinSet::new();
        for a in group {
            for b in group.iter().filter(|b| b.host != a.host) {
                let diag = a.diag.clone();
                let id = b.ep.id();
                let pair = (a.host, b.host);
                jobs.spawn(async move { (pair, diag.ping(id).await) });
            }
        }
        let mut times = Vec::with_capacity(jobs.len());
        let mut failures = Vec::new();
        while let Some(j) = jobs.join_next().await {
            match j? {
                (_, (MeshState::Ready, Some(ms))) => times.push(ms),
                failure => failures.push(failure),
            }
        }
        ensure!(failures.is_empty(), "ping failures: {failures:?}");
        ensure!(times.len() == group.len() * (group.len() - 1));
        Ok(times)
    }
    async fn mixed_load(group: &[Station]) -> Result<()> {
        let before: Vec<_> = group
            .iter()
            .map(|s| s.nic.lock().unwrap().received)
            .collect();
        // Distinct offered loads. No claim about measured WAN bandwidth.
        for tick in 0..12 {
            for (i, s) in group.iter().enumerate() {
                let tx = s
                    .nic
                    .lock()
                    .unwrap()
                    .inject
                    .clone()
                    .context("adapter stopped")?;
                let other = &group[(i + 1 + tick % (group.len() - 1)) % group.len()];
                let data = packet(
                    Pair {
                        local: addr(s.host),
                        other: addr(other.host),
                    },
                    1,
                );
                for _ in 0..[1, 3, 8, 16][i] {
                    tx.send(data.clone()).await?;
                }
            }
            if tick % 4 == 2 {
                ping_all(group).await?;
            }
            sleep(Duration::from_millis(8)).await;
        }
        for (s, start) in group.iter().zip(before) {
            let n = s.nic.lock().unwrap();
            ensure!(
                n.received > start && !n.error,
                "missing app data or crossed peer traffic"
            );
        }
        Ok(())
    }
    async fn scenario() -> Result<()> {
        let network = Loopback::default();
        let mut group = Vec::new();
        let fourth = SecretKey::generate();
        for i in 0..3 {
            group.push(Station::open(&network, SecretKey::generate(), 61 + i).await?);
        }
        group.push(Station::open(&network, fourth.clone(), 96).await?);
        configure(&group).await?;
        mixed_load(&group).await?;
        let mut stable = Vec::new();
        for a in &group[..3] {
            for b in group[..3].iter().filter(|p| p.host != a.host) {
                let mut source = a.mesh.lock().await.watch(b.ep.id()).context("no watcher")?;
                ensure!(*source.borrow_and_update());
                stable.push(source);
            }
        }
        let leaving = group.pop().unwrap();
        network.0.lock().unwrap().remove(&leaving.ep.id());
        tokio::try_join!(leaving.close(), configure(&group), ping_all(&group))?;
        mixed_load(&group).await?;
        let returning = Station::open(&network, fourth, 96).await?;
        group.push(returning);
        tokio::try_join!(configure(&group), ping_all(&group[..3]))?;
        mixed_load(&group).await?;
        for source in stable {
            ensure!(
                !source.has_changed()? && *source.borrow(),
                "a surviving pair reconnected"
            );
        }
        eprintln!(
            "4->3->4 loopback QUIC: 6 pairs, 3 routes/device, 102 directed diagnostic pings, no surviving link reset or duplicate adapter"
        );
        for s in group {
            s.close().await?;
        }
        Ok(())
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn four_stations_mixed_load_one_leaves_and_rejoins() -> Result<()> {
        timeout(Duration::from_secs(15), scenario()).await?
    }

    // Virtual ICMP is answered inside the peer protocol. Separately inject
    // UDP at each simulated NIC, checking the far-end NIC for every source.
    // Distinct phase tags prevent late packets from satisfying a later phase.
    async fn sweep(group: &[Station], marker: u8, setup: Duration) -> Result<()> {
        const ROUNDS: usize = 8;
        let n = group.len();
        let directions = n * (n - 1);
        let mut traffic = Vec::with_capacity(directions);
        for (i, a) in group.iter().enumerate() {
            let send = a
                .nic
                .lock()
                .unwrap()
                .inject
                .clone()
                .context("adapter stopped")?;
            for b in group.iter().filter(|b| b.host != a.host) {
                let pair = Pair {
                    local: addr(a.host),
                    other: addr(b.host),
                };
                traffic.push((send.clone(), packet(pair, marker), 1 + i % 4));
            }
        }
        let total = ROUNDS * traffic.iter().map(|(_, _, count)| count).sum::<usize>();
        let mut rtts = Vec::with_capacity(directions * ROUNDS);
        let started = Instant::now();
        for _ in 0..ROUNDS {
            for (send, packet, count) in &traffic {
                for _ in 0..*count {
                    send.send(packet.clone()).await?;
                }
            }
            rtts.extend(ping_all(group).await?);
            sleep(Duration::from_millis(8)).await;
        }
        let settle = Instant::now();
        let (arrived, paths) = loop {
            let (mut arrived, mut paths) = (0, 0);
            for b in group {
                let nic = b.nic.lock().unwrap();
                ensure!(
                    !nic.error && nic.opens == 1 && nic.closes == 0 && nic.routes.len() == n - 1
                );
                for (i, a) in group.iter().enumerate().filter(|(_, a)| a.host != b.host) {
                    let count = nic.by_source.get(&(a.host, marker)).copied().unwrap_or(0);
                    ensure!(
                        count <= ROUNDS * (1 + i % 4),
                        "duplicated UDP {} -> {}",
                        a.host,
                        b.host
                    );
                    paths += usize::from(count > 0);
                    arrived += count;
                }
            }
            if arrived == total || settle.elapsed() >= Duration::from_millis(250) {
                break (arrived, paths);
            }
            sleep(Duration::from_millis(4)).await;
        };
        rtts.sort_unstable();
        let percentile = |p: usize| rtts[(p * rtts.len()).div_ceil(100) - 1];
        eprintln!(
            "mesh phase={marker} peers={n} pairs={} routes/peer={} setup_ms={} pings={}/{} rtt_ms(p50/p95/max)={}/{}/{} udp_paths={paths}/{directions} udp_1100B={arrived}/{total} elapsed_ms={}",
            directions / 2,
            n - 1,
            setup.as_millis(),
            rtts.len(),
            ROUNDS * directions,
            percentile(50),
            percentile(95),
            percentile(100),
            started.elapsed().as_millis()
        );
        ensure!(paths == directions, "unreachable UDP direction");
        Ok(())
    }

    async fn full_mesh(n: usize) -> Result<()> {
        let network = Loopback::default();
        let mut group = Vec::with_capacity(n);
        let returning = SecretKey::generate();
        for i in 1..n {
            group.push(Station::open(&network, SecretKey::generate(), 60 + i as u8).await?);
        }
        group.push(Station::open(&network, returning.clone(), 96).await?);
        let begin = Instant::now();
        configure(&group).await.context("initial full mesh")?;
        sweep(&group, 3, begin.elapsed()).await?;
        let mut stable = Vec::new();
        for a in &group[..n - 1] {
            let mesh = a.mesh.lock().await;
            for b in group[..n - 1].iter().filter(|b| b.host != a.host) {
                let mut rx = mesh.watch(b.ep.id()).context("missing survivor")?;
                ensure!(*rx.borrow_and_update());
                stable.push(rx);
            }
        }
        let leaving = group.pop().unwrap();
        network.0.lock().unwrap().remove(&leaving.ep.id());
        let begin = Instant::now();
        tokio::try_join!(leaving.close(), configure(&group), ping_all(&group))?;
        for s in &group {
            ensure!(s.diag.state(returning.public()) == MeshState::Offline);
            ensure!(!s.nic.lock().unwrap().routes.contains(&96));
        }
        sweep(&group, 5, begin.elapsed()).await?;
        let begin = Instant::now();
        group.push(Station::open(&network, returning, 96).await?);
        tokio::try_join!(configure(&group), ping_all(&group[..n - 1]))?;
        sweep(&group, 7, begin.elapsed()).await?;
        for source in &stable {
            ensure!(
                !source.has_changed()? && *source.borrow(),
                "survivor dropped"
            );
        }
        let mut closing = tokio::task::JoinSet::new();
        for s in group {
            closing.spawn(s.close());
        }
        while let Some(done) = closing.join_next().await {
            done??;
        }
        eprintln!(
            "mesh {n} -> {} -> {n}: stable directions={} transition pings={} clean adapters={}",
            n - 1,
            stable.len(),
            stable.len() * 2,
            n + 1
        );
        Ok(())
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 6)]
    async fn ten_and_fifteen_stations_all_directions_leave_rejoin() -> Result<()> {
        for n in [10, 15] {
            timeout(Duration::from_secs(35), full_mesh(n)).await??;
        }
        Ok(())
    }

    // Run a single size in its own test process. One runtime hosts all the
    // stations; neither the process memory nor its CPU is a retail-client
    // figure. UDP byte counts are QUIC payload on the wire, excluding IP/UDP.
    struct Sample {
        private: usize,
        resident: usize,
        cpu_ticks: u64,
        cycles: u64,
        stamp: Instant,
    }
    impl Sample {
        fn now() -> Result<Self> {
            use windows_sys::Win32::{
                Foundation::FILETIME,
                System::{
                    ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
                    Threading::{GetCurrentProcess, GetProcessTimes},
                    WindowsProgramming::QueryProcessCycleTime,
                },
            };
            let [mut start, mut end, mut kernel, mut user] = [FILETIME::default(); 4];
            let mut cycles = 0;
            let mut mem = PROCESS_MEMORY_COUNTERS_EX {
                cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
                ..Default::default()
            };
            unsafe {
                let process = GetCurrentProcess();
                ensure!(K32GetProcessMemoryInfo(process, (&raw mut mem).cast(), mem.cb) != 0);
                ensure!(
                    GetProcessTimes(process, &mut start, &mut end, &mut kernel, &mut user) != 0
                );
                ensure!(QueryProcessCycleTime(process, &mut cycles) != 0);
            }
            let ticks = |t: FILETIME| (t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64;
            Ok(Self {
                private: mem.PrivateUsage,
                resident: mem.WorkingSetSize,
                cycles,
                cpu_ticks: ticks(kernel) + ticks(user),
                stamp: Instant::now(),
            })
        }
        fn log(&self, n: usize, phase: &str, prev: &Self) {
            let seconds = self.stamp.duration_since(prev.stamp).as_secs_f64();
            eprintln!(
                "sample n={n} phase={phase} s={seconds:.3} private_KiB={} ws_KiB={} cpu_ms={:.3} single_core_pct={:.4} Mcycles_s={:.3}",
                self.private / 1024,
                self.resident / 1024,
                (self.cpu_ticks - prev.cpu_ticks) as f64 / 1e4,
                (self.cpu_ticks - prev.cpu_ticks) as f64 / 1e5 / seconds,
                (self.cycles - prev.cycles) as f64 / 1e6 / seconds
            );
        }
    }
    fn counts(conns: &[Connection]) -> [u64; 6] {
        let mut sum = [0; 6];
        for c in conns {
            let stats = c.stats();
            for (slot, n) in sum.iter_mut().zip([
                stats.udp_tx.datagrams,
                stats.udp_tx.bytes,
                stats.udp_rx.datagrams,
                stats.udp_rx.bytes,
                stats.frame_tx.stream,
                stats.frame_tx.datagram,
            ]) {
                *slot += n;
            }
        }
        sum
    }
    fn delta(before: [u64; 6], after: [u64; 6]) -> [u64; 6] {
        std::array::from_fn(|i| after[i] - before[i])
    }
    fn per_station(conns: &[Connection], n: usize) -> Vec<[u64; 6]> {
        conns.chunks_exact(n - 1).map(counts).collect()
    }
    fn report(phase: &str, prev: &[[u64; 6]], next: &[[u64; 6]]) -> [u64; 6] {
        let n = prev.len();
        let mut total = [0; 6];
        for (i, (&before, &after)) in prev.iter().zip(next).enumerate() {
            let diff = delta(before, after);
            eprintln!(
                "station n={n} phase={phase} index={i} tx_pkts_bytes_rx_pkts_bytes_stream_dgram={diff:?}"
            );
            for (slot, x) in total.iter_mut().zip(diff) {
                *slot += x;
            }
        }
        total
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 6)]
    #[ignore = "Run just this test in a fresh process with CONNECT_MESH_COUNT=2..15"]
    async fn isolated_mesh_profile() -> Result<()> {
        let n: usize = std::env::var("CONNECT_MESH_COUNT")?.parse()?;
        ensure!((2..=15).contains(&n));
        let network = Loopback::default();
        let mut group = Vec::with_capacity(n);
        let baseline = Sample::now()?;
        eprintln!(
            "base n={n} private_KiB={} ws_KiB={}",
            baseline.private / 1024,
            baseline.resident / 1024
        );
        for i in 0..n {
            group.push(Station::open(&network, SecretKey::generate(), 61 + i as u8).await?);
        }
        sleep(Duration::from_millis(300)).await;
        let endpoints = Sample::now()?;
        endpoints.log(n, "endpoints", &baseline);
        configure(&group).await?;
        let setup = Sample::now()?;
        setup.log(n, "setup", &endpoints);
        let mut conns = Vec::with_capacity(n * (n - 1));
        for a in &group {
            for b in group.iter().filter(|b| b.host != a.host) {
                let grant = a
                    .diag
                    .peer(b.ep.id())
                    .map_err(|e| anyhow::anyhow!("not ready {e:?}"))?;
                let conn = grant
                    .monitor
                    .lock()
                    .unwrap()
                    .connection
                    .clone()
                    .context("no live connection")?;
                ensure!(net::path(&conn).0.direct());
                conns.push(conn);
            }
        }
        sleep(Duration::from_secs(2)).await;
        let start = per_station(&conns, n);
        let idle = Sample::now()?;
        idle.log(n, "warm", &setup);
        // Five complete 4 s heartbeat intervals. No synthetic probes, no
        // monitors polling connection stats or the NIC during the interval.
        sleep(Duration::from_secs(20)).await;
        let end = Sample::now()?;
        let after_idle = per_station(&conns, n);
        end.log(n, "idle", &idle);
        let quiet = report("idle", &start, &after_idle);
        eprintln!("idle n={n} tx_pkts_bytes_rx_pkts_bytes_stream_dgram={quiet:?}");
        ensure!(quiet[0] > 0 && quiet[2] > 0 && quiet[4] > 0 && quiet[5] == 0);
        let mut flows = Vec::with_capacity(conns.len());
        for a in &group {
            let send = a
                .nic
                .lock()
                .unwrap()
                .inject
                .clone()
                .context("missing NIC")?;
            for b in group.iter().filter(|b| b.host != a.host) {
                flows.push((
                    send.clone(),
                    packet(
                        Pair {
                            local: addr(a.host),
                            other: addr(b.host),
                        },
                        9,
                    ),
                ));
            }
        }
        // Fixed offered rate independent of group size: ten 1100 B packets
        // per second per direction. Include the test NIC and scheduling cost.
        let mut tick = interval(Duration::from_millis(100));
        let before_load = per_station(&conns, n);
        let begin = Sample::now()?;
        for _ in 0..30 {
            tick.tick().await;
            for (tx, data) in &flows {
                tx.send(data.clone()).await?;
            }
        }
        tick.tick().await;
        let load = Sample::now()?;
        let traffic = report("active", &before_load, &per_station(&conns, n));
        load.log(n, "active", &begin);
        let mut total = 0u64;
        for s in &group {
            let nic = s.nic.lock().unwrap();
            ensure!(nic.opens == 1 && nic.closes == 0 && !nic.error && nic.routes.len() == n - 1);
            ensure!(nic.by_source.len() == n - 1);
            total += nic.received;
        }
        ensure!(conns.iter().all(|c| c.close_reason().is_none()));
        eprintln!(
            "active n={n} udp_1100B={total}/{} tx_pkts_bytes_rx_pkts_bytes_stream_dgram={traffic:?}",
            30 * flows.len()
        );
        drop(conns);
        drop(flows);
        ping_all(&group).await?;
        let mut closing = tokio::task::JoinSet::new();
        for s in group {
            closing.spawn(s.close());
        }
        while let Some(done) = closing.join_next().await {
            done??;
        }
        Ok(())
    }
}
#[cfg(feature = "diagnostics")]
impl Mesh {
    pub async fn local_audit(notify: Events, physical: bool, crash: bool) -> Result<()> {
        if !physical {
            return timeout(Duration::from_secs(12), round_trip(notify)).await?;
        }
        let mut keys = [
            SecretKey::generate(),
            SecretKey::generate(),
            SecretKey::generate(),
        ];
        keys.sort_by_key(|k| k.public());
        let [a, b, c] = keys;
        let peer = |k: &SecretKey| Device {
            id: k.public(),
            computer: "TEST".into(),
            name: "临时设备".into(),
        };
        let roster = Roster {
            allowed: true,
            peers: vec![peer(&a), peer(&b)],
            leases: [(a.public(), 237), (b.public(), 238), (c.public(), 236)]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let (left, right, local) = tokio::try_join!(make(a), make(b), make(c))?;
        let mut mesh = Mesh::new(local, notify);
        let p = Pair {
            local: addr(236),
            other: addr(237),
        };
        let q = Pair {
            local: addr(236),
            other: addr(238),
        };
        mesh.configure(&roster);
        let mut l = timeout(Duration::from_secs(90), connect(left, &mut mesh, p)).await??;
        let mut r = timeout(Duration::from_secs(12), connect(right, &mut mesh, q)).await??;
        sleep(Duration::from_millis(550)).await;
        println!("Temporary Wintun adapter ready for two independent QUIC peers");
        timeout(Duration::from_secs(30), async {
            tokio::try_join!(ping_windows(p.other), ping_windows(q.other))?;
            println!("Windows ping.exe reported 6/6 replies");
            ping(&mut l.io, p.reverse()).await?;
            ping(&mut r.io, q.reverse()).await?;
            tokio::try_join!(test_udp(p, &mut l.io), test_udp(q, &mut r.io))?;
            println!("Verified 6 Windows ICMP replies, 2 peer-initiated pings and 24 UDP payloads");
            if crash {
                // Abruptly exit only this disposable diagnostic process,
                // without disconnecting any of its two active routes first.
                println!("Simulating abrupt parent exit (expected code 73)");
                std::process::exit(73);
            }
            mesh.revoke(l.ep.id());
            ensure!(!mesh.connected(l.ep.id()) && mesh.connected(r.ep.id()));
            sleep(Duration::from_millis(250)).await;
            ping(&mut r.io, q.reverse()).await?;
            println!("Withdrawn route did not break the remaining peer");
            mesh.configure(&Roster::default());
            while mesh.busy() {
                sleep(Duration::from_millis(30)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        drop(mesh);
        sleep(Duration::from_millis(250)).await;
        adapter::drain();
        Ok(())
    }
}
#[cfg(feature = "diagnostics")]
async fn ping_windows(ip: Ipv4Addr) -> Result<()> {
    use std::os::windows::process::CommandExt;
    tokio::task::spawn_blocking(move || {
        let app = std::path::PathBuf::from(std::env::var_os("SystemRoot").context("Windows root")?)
            .join("System32")
            .join("PING.EXE");
        let output = std::process::Command::new(app)
            .args(["-4", "-n", "3", "-w", "1300", &ip.to_string()])
            .creation_flags(0x08000000)
            .output()?;
        let replies = output
            .stdout
            .windows(4)
            .filter(|s| s.eq_ignore_ascii_case(b"ttl="))
            .count();
        ensure!(
            output.status.success() && replies == 3,
            "ping.exe accepted {replies}/3 echoes"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await?
}
#[cfg(feature = "diagnostics")]
async fn test_udp(pair: Pair, other: &mut TestWire) -> Result<()> {
    let app = tokio::net::UdpSocket::bind((pair.local, 0)).await?;
    app.connect((pair.other, 39110)).await?;
    let mut echoed = [0; 1072];
    for n in [1, 7, 100, 400, 520, 812, 1072, 33, 1071, 5, 120, 778] {
        let data: Vec<u8> = (0..n).map(|n| (n % 199) as u8).collect();
        app.send(&data).await?;
        let port = app.local_addr()?.port();
        let packet = timeout(Duration::from_secs(2), async {
            loop {
                let b = other.bytes().await?;
                if b.len() >= 28
                    && b[9] == 17
                    && b[20..22] == port.to_be_bytes()
                    && b[22..24] == 39110u16.to_be_bytes()
                {
                    return Ok::<_, anyhow::Error>(b);
                }
            }
        })
        .await
        .context("no outbound UDP datagram")??;
        ensure!(
            packet.len() == 28 + n
                && packet[9] == 17
                && packet[12..20] == pair.encode()
                && packet[28..] == data
        );
        let mut reply = Vec::new();
        PacketBuilder::ipv4(pair.other.octets(), pair.local.octets(), 64)
            .udp(39110, port)
            .write(&mut reply, &packet[28..])?;
        other.send_bytes(reply.into()).await?;
        ensure!(
            timeout(Duration::from_secs(2), app.recv(&mut echoed))
                .await
                .context("no incoming UDP datagram")??
                == n
                && echoed[..n] == data
        );
    }
    Ok(())
}
