// Loopback only. Exercise the real admission, relay, pacing, codec and receipt paths.
// A shaper on each TLS leg preserves ordering and never reads the encrypted content.
use super::*;
use std::net::Ipv4Addr;
use std::sync::atomic::AtomicU64;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
#[derive(Clone)]
struct Shape {
    epoch: Arc<AtomicU64>,
    mbps: u64,
    slow: u64,
    jitter: u64,
    start: u64,
    secs: u64,
}
impl Shape {
    async fn forward(
        &self,
        mut from: tokio::net::tcp::OwnedReadHalf,
        mut to: tokio::net::tcp::OwnedWriteHalf,
    ) -> Result<()> {
        let (tx, mut rx) = mpsc::channel::<(Instant, Vec<u8>)>(40);
        let read = async move {
            let mut free = Instant::now();
            let start = free;
            let mut buf = [0u8; 8192];
            loop {
                let n = from.read(&mut buf).await?;
                if n == 0 {
                    return Ok::<_, anyhow::Error>(());
                }
                let t = self.epoch.load(Ordering::Relaxed);
                let rate = if self.slow > 0 && (7..14).contains(&t) {
                    self.slow
                } else {
                    self.mbps
                };
                let now = Instant::now();
                free = free.max(now) + Duration::from_nanos(n as u64 * 8000 / rate);
                let jitter = if t > 0 && self.jitter > 0 {
                    self.jitter
                        .saturating_sub(start.elapsed().as_millis() as u64 % 1827)
                } else {
                    0
                };
                let due = free + Duration::from_micros(10800 + 1000 * jitter);
                tx.send((due, buf[..n].to_vec())).await?;
            }
        };
        let write = async {
            while let Some((due, buf)) = rx.recv().await {
                if due > Instant::now() {
                    tokio::time::sleep_until(due.into()).await;
                }
                to.write_all(&buf).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        // The TLS peer can send FIN immediately after the last HTTP response.
        // Drain the simulated link before forwarding that FIN.
        tokio::try_join!(read, write)?;
        Ok(())
    }
    async fn install(&self) -> Result<()> {
        let server = net::address();
        ensure!(server.ip().is_loopback() && server.port() != connect_link::PORT);
        let port = std::env::var("CONNECT_QA_DELAY_PORT")?.parse::<u16>()?;
        ensure!(
            port >= 1024
                && port != connect_link::PORT
                && net::isolated::RELAY_LAB.set(port).is_ok()
        );
        let shape = self.clone();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
        tokio::spawn(async move {
            while let Ok((socket, peer)) = listener.accept().await {
                if !peer.ip().is_loopback() {
                    continue;
                }
                let pipe = shape.clone();
                tokio::spawn(async move {
                    let remote = TcpStream::connect(server).await?;
                    remote.set_nodelay(true)?;
                    socket.set_nodelay(true)?;
                    let (a, b) = socket.into_split();
                    let (c, d) = remote.into_split();
                    tokio::select! {r=pipe.forward(a,d)=>r,r=pipe.forward(c,b)=>r}
                });
            }
        });
        Ok(())
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 5)]
#[ignore = "requires isolated loopback node with CONNECT_QA_RELAY=Mbps,dipMbps,jitter_ms,initial_kbps,seconds"]
async fn campus_video() -> Result<()> {
    let owner = net::isolated::require()?;
    let numbers = std::env::var("CONNECT_QA_RELAY")?
        .split(',')
        .map(str::parse::<u64>)
        .collect::<Result<Vec<_>, _>>()?;
    ensure!(numbers.len() == 5);
    let s = Shape {
        epoch: Default::default(),
        mbps: numbers[0],
        slow: numbers[1],
        jitter: numbers[2],
        start: numbers[3],
        secs: numbers[4],
    };
    ensure!(
        (1..=200).contains(&s.mbps)
            && s.slow <= 200
            && s.jitter <= 2000
            && s.start <= 200000
            && (5..=150).contains(&s.secs)
    );
    if std::env::var_os("CONNECT_QA_DELAY_PORT").is_some() {
        s.install().await?;
    }
    let guest = SecretKey::generate();
    let mut ow = net::login(device(&owner, "甲"), &owner, u64::MAX).await?;
    expect(&mut ow, |l| l.admin && l.allowed)
        .await
        .context("test owner")?;
    let mut gu = net::login(device(&guest, "乙"), &guest, u64::MAX).await?;
    expect(&mut ow, |l| {
        l.pending.iter().any(|d| d.id == guest.public())
    })
    .await
    .context("test guest pending")?;
    ow.send(&Request::Admit(guest.public())).await?;
    expect(&mut gu, |l| l.allowed)
        .await
        .context("test guest allowed")?;
    let (l, r) = tokio::try_join!(
        net::bind(owner.clone(), false),
        net::bind(guest.clone(), false)
    )?;
    timeout(Duration::from_secs(9), async {
        tokio::join!(l.online(), r.online());
    })
    .await
    .map_err(|e| {
        use iroh::Watcher;
        eprintln!("TEST {:?}", l.home_relay_status().get());
        e
    })
    .context("local relay registration")?;
    let (out, inc) = tokio::try_join!(net::dial(&l, guest.public()), async {
        Ok::<_, anyhow::Error>(r.accept().await.context("peer")?.await?)
    })?;
    ensure!(net::path(&out).0 == Route::Relay && net::path(&inc).0 == Route::Relay);
    let (_, rate) = tokio::try_join!(media::probe(&out, true), media::probe(&inc, false))?;
    let (hc, _) = test_call(1, device(&guest, "乙"));
    let (vc, _) = test_call(2, device(&owner, "甲"));
    let mut display = hc.display();
    display.choice = Settings {
        height: 1080,
        fps: 60,
        ..Default::default()
    };
    let policy = Policy {
        host: display,
        viewer: display,
        measured_kbps: if s.start > 0 { s.start as u32 } else { rate },
        relay: true,
    };
    eprintln!(
        "RELAY raw probe={rate}kbps initial measure={}kbps cap={}Mbps",
        policy.measured_kbps, s.mbps
    );
    let mut h = Media::start(
        out.clone(),
        hc.guard.clone(),
        Some(policy),
        0,
        Source::Motion,
        144,
    )?;
    let mut v = Media::start(inc.clone(), vc.guard.clone(), None, 0, Source::Bars, 144)?;
    let mut beat = interval(Duration::from_secs(1));
    beat.tick().await;
    let mut input = interval(Duration::from_millis(20));
    input.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let start = Instant::now();
    let mut delays = Vec::new();
    let mut targets = Vec::new();
    let mut actual = Vec::new();
    let mut fps = Vec::new();
    let mut rtt = net::path(&out).1;
    loop {
        tokio::select! {
            _=input.tick()=>{
                let mut b=BytesMut::with_capacity(112);b.put_u8(255);b.put_u64(start.elapsed().as_millis() as u64);b.resize(112,0);
                inc.send_datagram(b.freeze())?;
                out.send_datagram(Bytes::from_static(&[255;320]))?;
            }
            data=out.read_datagram()=>{
                let b=data?;
                if b.first()==Some(&255){delays.push((start.elapsed().as_millis() as u64).saturating_sub((&b[1..]).get_u64()))}
                else if !h.packet(&b){h.receipt(&b,rtt);}
            }
            data=inc.read_datagram()=>{let b=data?;if b.first()!=Some(&255){ensure!(v.packet(&b))}}
            _=beat.tick()=>{
                let i=s.epoch.fetch_add(1,Ordering::Relaxed)+1;
                let path=net::path(&out);
                ensure!(path.0==Route::Relay);
                rtt=path.1;
                let m=h.snapshot(&out,path.0,rtt);
                let g=v.snapshot(&inc,net::path(&inc).0,net::path(&inc).1);
                let q=m.delivery.unwrap();
                let target=m.format.map_or(0,|f|f.kbps);
                ensure!(m.format.is_none_or(|f|f.height==1080 && f.fps==60));
                eprintln!("RL {i} target={target} actual={} show={} rtt={rtt} q={} stalls={} wire={} loss={}",g.kbps,g.fps,q.queue_ms,q.stalls,q.wire_kbps,m.loss);
                targets.push(target);actual.push(g.kbps);fps.push(g.fps);
                if i>=s.secs{break}
            }
            v=&mut h.task=>{v??;bail!("sender stopped")}
            v=&mut v.task=>{v??;bail!("decoder stopped")}
        }
    }
    hc.guard.stop();
    vc.guard.stop();
    drop((h, v));
    out.close(0u32.into(), b"done");
    tokio::join!(l.close(), r.close());
    let avg = |v: &[u32]| v.iter().rev().take(5).sum::<u32>() / 5;
    ensure!(!delays.is_empty() && avg(&fps) > 0);
    delays.sort_unstable();
    eprintln!(
        "RELAY last5 target={} actual={} fps={} input_p95={}ms",
        avg(&targets),
        avg(&actual),
        avg(&fps),
        delays[delays.len() * 95 / 100]
    );
    Ok(())
}
