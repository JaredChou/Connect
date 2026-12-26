//! Full directory + UDP QAD + mixed direct and relay-only transport. Temporary
//! identities must never run with the normal installation's node.
use super::*;
use anyhow::bail;
use serde_json::Value;
use std::{collections::BTreeSet, net::Ipv4Addr};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn inspect(pair: [u8; 2]) -> Result<Value> {
    let site = net::isolated::SITE.get().context("isolated site")?;
    let port = std::fs::read_to_string(site.root.join("data/checks.port"))?.parse::<u16>()?;
    ensure!(port >= 1024 && port != connect_link::PORT);
    let mut conn = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
    conn.write_all(&pair).await?;
    let mut buf = Vec::new();
    conn.take(8192).read_to_end(&mut buf).await?;
    Ok(serde_json::from_slice(&buf)?)
}
struct Client {
    cmd: mpsc::Sender<Command>,
    events: crossbeam_channel::Receiver<Event>,
    job: JoinHandle<Result<()>>,
    online: Roster,
    measured: BTreeSet<Id>,
}
impl Client {
    async fn start(k: SecretKey, ip: bool) -> Result<Self> {
        let mut wire = net::login(
            Device {
                id: k.public(),
                name: "Test".into(),
                computer: "Isolated".into(),
            },
            &k,
            crate::model::build(),
        )
        .await?;
        let (cmd, rx) = mpsc::channel(12);
        let (tx, events) = crossbeam_channel::bounded(256);
        let mut svc = Service::new(k.clone(), Events { tx, hwnd: 0 }, rx);
        svc.prefs.auto_lan = true;
        svc.prefs.system_network = true;
        // A relay-only peer is pre-bound just after its admission in start_test.
        if !ip {
            svc.ep = Some(net::bind(k, false).await?);
        }
        let job = tokio::spawn(async move {
            svc.connected(&mut wire).await?;
            svc.disconnect_peers();
            drop(wire);
            if let Some(ep) = svc.ep.take() {
                let _ = timeout(Duration::from_millis(500), ep.close()).await;
            }
            Ok(())
        });
        Ok(Self {
            cmd,
            events,
            job,
            online: Default::default(),
            measured: Default::default(),
        })
    }
    fn drain(&mut self) -> Result<()> {
        ensure!(!self.job.is_finished(), "service stopped");
        for evt in self.events.try_iter() {
            match evt {
                Event::Online(r) => {
                    self.measured
                        .retain(|i| r.wants(*i) && r.peers.iter().any(|d| d.id == *i));
                    self.online = r;
                }
                Event::Mesh(id, Some(lan::Stage::Up(..))) if self.online.wants(id) => {
                    self.measured.insert(id);
                }
                Event::Mesh(id, _) => {
                    self.measured.remove(&id);
                }
                Event::Offer(_) | Event::LanOffer(_) | Event::Established(..) | Event::Alert(_) => {
                    bail!("unexpected interactive request")
                }
                _ => {}
            }
        }
        Ok(())
    }
    async fn stop(self) -> Result<()> {
        self.cmd.send(Command::Exit).await?;
        timeout(Duration::from_secs(4), self.job).await???;
        Ok(())
    }
}
async fn settle(clients: &mut [Client]) -> Result<()> {
    let n = clients.len() - 1;
    let outcome = timeout(Duration::from_secs(42), async {
        loop {
            for c in clients.iter_mut() {
                c.drain()?;
            }
            if clients.iter().all(|c| {
                c.online.peers.len() == n
                    && c.measured.len()
                        == c.online
                            .peers
                            .iter()
                            .filter(|p| c.online.wants(p.id))
                            .count()
            }) {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    if outcome.is_err() {
        eprintln!(
            "missing RTT samples by endpoint: {:?}",
            clients
                .iter()
                .map(|c| n.saturating_sub(c.measured.len()))
                .collect::<Vec<_>>()
        );
    }
    outcome??;
    eprintln!(
        "all {} clients measured {} directed RTTs",
        n + 1,
        clients.iter().map(|c| c.measured.len()).sum::<usize>()
    );
    Ok(())
}
async fn probe(pair: [u8; 2], direct: bool) -> Result<()> {
    let res = inspect(pair).await?;
    eprintln!("isolated path check {res}");
    let checks = res["checks"].as_array().context("checks")?;
    ensure!(checks.len() == 2);
    for r in checks {
        let a = &r["result"];
        ensure!(
            r["status"] == "ok"
                && r["control_ms"].is_number()
                && a["udp_ms"].is_number()
                && a["relay_connected"] == true
                && a["lan"] == "Ready"
                && a["virtual_ping_ms"].is_number()
        );
        let p = &a["path"];
        let sim = &p["tcp_open"];
        ensure!(sim["matched"]==3 && sim["bound"]==3 && sim["connected"]==3
            && sim["verified"]==3 && sim["echo_ms"].is_number(), "missing simultaneous open {sim}");
        ensure!(
            p["sent"] == 6
                && p["echoes"] == 6
                && p["direct_echo"] == direct
                && (direct || p["relay_echo"] == true)
        );
    }
    ensure!(inspect(pair).await?["error"] == "cooldown");
    Ok(())
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "Requires scripts/isolated-tests.py. Loopback only."]
async fn four_clients() -> Result<()> {
    let owner = net::isolated::require()?;
    let size = std::env::var("CONNECT_QA_CLIENTS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(4);
    ensure!((4..=connect_link::MAX_PEERS).contains(&size));
    let mut keys = vec![owner];
    for _ in 1..size {
        keys.push(SecretKey::generate());
    }
    let last = size - 1;
    let started = tokio::time::Instant::now();
    let mut clients = vec![Client::start(keys[0].clone(), true).await?];
    ensure!(inspect([0, 1]).await?["error"] == "invalid_pair");
    for k in &keys[1..] {
        clients.push(Client::start(k.clone(), true).await?);
        timeout(Duration::from_secs(5), async {
            loop {
                clients[0].drain()?;
                if clients[0].online.pending.iter().any(|p| p.id == k.public()) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        clients[0]
            .cmd
            .send(Command::Manage(k.public(), true))
            .await?;
    }
    settle(&mut clients).await.context("initial mesh")?;
    if size > connect_link::AUTO_GROUP {
        ensure!(
            clients.iter().map(|c| c.measured.len()).sum::<usize>()
                == connect_link::AUTO_GROUP * (connect_link::AUTO_GROUP - 1)
        );
        ensure!(clients[last].measured.is_empty());
        for k in &keys[..last] {
            clients[last]
                .cmd
                .send(Command::Pair(k.public(), true))
                .await?;
        }
        timeout(Duration::from_secs(40), async {
            let mut logged = 0;
            while clients[last].measured.len() != last {
                for c in &mut clients {
                    c.drain()?;
                }
                if logged % 100 == 0 {
                    eprintln!(
                        "all star spokes requested {:?} replies {}",
                        clients[last]
                            .online
                            .background
                            .as_ref()
                            .map(|ids| ids.len()),
                        clients[last].measured.len()
                    );
                }
                logged += 1;
                tokio::time::sleep(Duration::from_millis(35)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("star")??;
        settle(&mut clients).await?;
        ensure!(
            clients[..last]
                .iter()
                .all(|p| p.measured.contains(&keys[last].public()))
        );
    }
    let leases = |r: &Roster| {
        keys.iter()
            .map(|k| r.leases[&k.public()])
            .collect::<Vec<_>>()
    };
    let addresses = leases(&clients[0].online);
    ensure!(inspect([0, 0]).await?["devices"].as_array().unwrap().len() == size);
    clients.pop().unwrap().stop().await.context("depart last")?;
    settle(&mut clients).await.context("survivors")?;
    ensure!(inspect([addresses[last], 0]).await?["checks"][0]["status"] == "offline");
    clients.push(
        Client::start(keys[last].clone(), false)
            .await
            .context("relay-only re-login")?,
    );
    settle(&mut clients)
        .await
        .context("rejoin with blocked direct")?;
    if size > connect_link::AUTO_GROUP {
        ensure!(clients[last].measured.is_empty());
        clients[last]
            .cmd
            .send(Command::Pair(keys[2].public(), true))
            .await?;
        timeout(Duration::from_secs(18), async {
            while clients[last].measured.is_empty() {
                clients[last].drain()?;
                tokio::time::sleep(Duration::from_millis(35)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        settle(&mut clients).await?;
    }
    ensure!(addresses == leases(&clients[0].online));
    probe([addresses[0], addresses[1]], true).await?;
    probe([addresses[2], addresses[last]], false).await?;
    settle(&mut clients).await?;
    // The admin has already admitted up to 14 clients and handled a probe.
    // Keep bulk cleanup in a different 24-request/10-second rate window.
    if size > 9 {
        tokio::time::sleep_until(started + Duration::from_secs(11)).await;
    }
    for k in &keys[1..] {
        clients[0]
            .cmd
            .send(Command::Manage(k.public(), false))
            .await?;
    }
    timeout(Duration::from_secs(3), async {
        loop {
            clients[0].drain()?;
            if clients[0].online.peers.is_empty() && clients[0].online.offline.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    for c in clients.drain(1..) {
        c.job.abort();
    }
    clients
        .pop()
        .unwrap()
        .stop()
        .await
        .context("depart owner")?;
    eprintln!(
        "Verified {size} -> {last} -> {size}, stable leases, both paths, admission + cooldown"
    );
    Ok(())
}
