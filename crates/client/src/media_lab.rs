//! Repeatable two-endpoint network experiment. Only loopback sockets and
//! synthetic colour bars are used; nothing is sent to the directory or relay.
#[path = "../checks/campus_tcp.rs"]
pub(crate) mod tcp;
use super::*;
use crate::quality::Display;
use iroh::{Endpoint, EndpointAddr, RelayMode, endpoint::presets};
use std::{
    collections::VecDeque,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};
use tokio::{
    net::UdpSocket,
    time::{Instant as Time, interval, sleep_until},
};

use iroh::endpoint::transports::{FourTuple, PathSelection, PathSelectionContext, PathSelector};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    Steady,
    Burst,
    Capacity,
    Game,
    GameV6,
}
impl Shape {
    fn motion(self) -> bool {
        matches!(self, Self::Game | Self::GameV6)
    }
}
use std::sync::atomic::AtomicU64;
#[derive(Debug)]
struct Emulated(SocketAddr);
impl PathSelector for Emulated {
    fn select(&self, ctx: &PathSelectionContext<'_>) -> PathSelection {
        let mut selected = PathSelection::none();
        for candidate in ctx.paths() {
            if matches!(candidate.network_path(),FourTuple::Ip{remote,..} if remote.port()==self.0.port() && remote.ip()==self.0.ip())
            {
                selected.set(&candidate);
                break;
            }
        }
        selected
    }
}
async fn node(bbr: bool, addr: SocketAddr) -> Result<Endpoint> {
    let config = net::transport(bbr);
    Ok(Endpoint::builder(presets::Minimal)
        .clear_ip_transports()
        .bind_addr((addr.ip(), 0))?
        .relay_mode(RelayMode::Disabled)
        .path_selector(Arc::new(Emulated(addr)))
        .transport_config(config)
        .alpns(vec![
            connect_link::SESSION.to_vec(),
            net::MEDIA2.to_vec(),
            net::MEDIA3.to_vec(),
            net::MEDIA4.to_vec(),
            net::MEDIA5.to_vec(),
            net::MEDIA8.to_vec(),
        ])
        .bind()
        .await?)
}

fn process_counts(label: &str) {
    use windows_sys::Win32::System::{
        ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
        Threading::{GetCurrentProcess, GetProcessHandleCount},
    };
    unsafe {
        let mut info = PROCESS_MEMORY_COUNTERS_EX::default();
        info.cb = std::mem::size_of_val(&info) as u32;
        let mut handles = 0;
        let process = GetCurrentProcess();
        if GetProcessMemoryInfo(process, (&raw mut info).cast(), info.cb) != 0
            && GetProcessHandleCount(process, &mut handles) != 0
        {
            eprintln!("RESOURCE {label} private_kib={} working_kib={} handles={handles}",
                info.PrivateUsage / 1024, info.WorkingSetSize / 1024);
        }
    }
}

// Reconnect through the real QUIC, encoder and decoder. The only pixels
// originate in the synthetic motion shader. The sink may be offscreen.
pub(crate) async fn repeat_sessions(window: isize, cycles: u32, duration: Duration) -> Result<()> {
    let addr = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0);
    let endpoint = || async {
        Ok::<_,anyhow::Error>(Endpoint::builder(presets::Minimal).clear_ip_transports()
            .bind_addr(addr)?.relay_mode(RelayMode::Disabled).transport_config(net::transport(true))
            .alpns(vec![net::MEDIA8.to_vec()]).bind().await?)
    };
    let (l,r)=tokio::try_join!(endpoint(),endpoint())?;
    let d = Display{width:1920,height:1080,hz:60,dpi:96,hdr:false,hevc:true,main10:false,h264:true,
        choice: Settings{height:1080,fps:60,mbps:20,..Default::default()}};
    let policy=Policy{host:d,viewer:d,measured_kbps:30_000,relay:false};
    let mut close_ms=Vec::new();
    let mut decoded=0u64;
    let mut present=0u64;
    let mut hardware=0u64;
    let mut expired=0;
    process_counts("baseline");
    for i in 0..cycles {
        let target=EndpointAddr::new(r.id()).with_ip_addr(r.bound_sockets()[0]);
        let (x,y)=timeout(Duration::from_secs(5),async {
            tokio::try_join!(
                async{Ok::<_,anyhow::Error>(l.connect(target,net::MEDIA8).await?)},
                async{Ok::<_,anyhow::Error>(r.accept().await.context("closed")?.await?)}
            )
        }).await??;
        let g=Arc::new(Guard::default());
        let weak=Arc::downgrade(&g);
        let (mut host,tx)=Media::start_tracked(x.clone(),g.clone(),Some(policy),0,Source::Motion,60)?;
        let (mut view,rx)=Media::start_tracked(y.clone(),g.clone(),None,window,Source::Bars,60)?;
        let start=Instant::now();
        let mut next_sample=Duration::from_secs(15);
        let mut last=0;
        let mut frames=0;
        let mut deadline=Time::now()+Duration::from_secs(8);
        loop {
            tokio::select!{
                packet=x.read_datagram()=>{
                    let b=packet?;
                    if !host.packet(&b) && let Some(ack)=Receipt::parse(&b) {
                        host.receipt(&b,1);
                        if ack.seq<=last || ack.flags & 8==0 {continue}
                        last=ack.seq;
                        frames+=1;
                        decoded+=1;
                        present+=u64::from(ack.flags&1!=0);
                        hardware+=u64::from(ack.flags&2!=0);
                        deadline=Time::now()+Duration::from_secs(5);
                        if start.elapsed()>=next_sample {
                            eprintln!("CYCLE elapsed={:?} frames={} present={} hw={}",start.elapsed(),frames,present,hardware);
                            process_counts("stream");
                            next_sample+=Duration::from_secs(15);
                        }
                        if frames>=3 && start.elapsed()>=duration {break}
                    }
                }
                packet=y.read_datagram()=>{ensure!(view.packet(&packet?));}
                result=&mut host.task=>{ result??; bail!("early capture end"); }
                result=&mut view.task=>{ result??; bail!("early display end"); }
                _=sleep_until(deadline)=>bail!("stalled at {i} frame {last}"),
            }
        }
        let closing=Instant::now();
        g.stop();
        drop((host,view,g));
        x.close(0u32.into(),b"end");y.close(0u32.into(),b"end");
        let (tx_ok,rx_ok)=tokio::join!(retire(tx),retire(rx));
        if !tx_ok || !rx_ok {expired+=1;}
        close_ms.push(closing.elapsed().as_millis());
        timeout(Duration::from_secs(3),async {
            while weak.upgrade().is_some(){tokio::time::sleep(Duration::from_millis(1)).await;}
        }).await.context("old worker still retained")?;
        if i%10==9{
            eprintln!("CYCLE completed={} expired={} decoded={} hw={} presented={}",i+1,expired,decoded,hardware,present);
            process_counts("retired");
        }
    }
    tokio::join!(l.close(),r.close());
    close_ms.sort_unstable();
    eprintln!("CYCLE n={cycles} frames={decoded} present={present} hw={hardware} median_ms={} p95_ms={} max_ms={} expired={expired}",
        close_ms[close_ms.len()/2],close_ms[(close_ms.len()*95).div_ceil(100)-1],close_ms.last().unwrap());
    ensure!(expired==0);
    if window != 0 {
        ensure!(present > 0, "no successful DXGI presentation on the private desktop");
    }
    process_counts("closed");
    Ok(())
}

#[tokio::test(flavor="multi_thread",worker_threads=4)]
#[ignore = "Real GPU and loopback, no capture or sound"]
async fn repeated_gpu_sessions()->Result<()> {
    repeat_sessions(0,100,Duration::ZERO).await
}

async fn network(
    socket: UdpSocket,
    addresses: [SocketAddr; 2],
    loss: [u32; 2],
    mbps: u64,
    shape: Shape,
    second: Arc<AtomicU64>,
    one_way_us: u64,
) -> Result<()> {
    let start = Time::now();
    let mut rng = [0x12345678u32, 0x34567890u32];
    let mut buffer = [0u8; 65536];
    let mut fifo: [VecDeque<(Time, Vec<u8>)>; 2] = [VecDeque::new(), VecDeque::new()];
    let mut free = [start; 2];
    let mut packet_index = 0usize;
    let overhead = if addresses[0].is_ipv6() { 48 } else { 28 };
    loop {
        let next = fifo
            .iter()
            .enumerate()
            .filter_map(|(i, q)| q.front().map(|f| (f.0, i)))
            .min();
        let (due, index) = next.unwrap_or((Time::now() + Duration::from_secs(10), 0));
        tokio::select! {
            biased;
            _=sleep_until(due),if next.is_some()=>{
                let mut budget=128;
                while budget>0 && fifo[index].front().is_some_and(|v|v.0<=Time::now()){
                    let (_,data)=fifo[index].pop_front().unwrap();
                    socket.send_to(&data,addresses[1-index]).await?;
                    budget-=1;
                }
            }
            result=socket.recv_from(&mut buffer)=>{
                let (n,addr)=result?;
                let Some(i)=addresses.iter().position(|a| *a==addr) else {continue};
                let now=Time::now();
                let mut v=rng[i];v^=v<<13;v^=v>>17;v^=v<<5;rng[i]=v;
                let epoch=second.load(Ordering::Relaxed);
                let rate=if shape==Shape::Capacity && (4..12).contains(&epoch){2}else{mbps};
                let burst=if shape==Shape::Burst&&i==0&&epoch>0{
                    packet_index+=1;
                    // Every 191 forward packets, lose a train of six.
                    packet_index%191<6
                }else{false};
                let random_loss=now.duration_since(start)>Duration::from_millis(330) && v%1000<loss[i];
                if random_loss&&shape==Shape::Steady{continue}
                if free[i].saturating_duration_since(now)>Duration::from_millis(55) || fifo[i].len()>2000 {continue}
                free[i]=free[i].max(now)+Duration::from_nanos((n as u64+overhead)*8000/rate);
                if random_loss||burst{continue}
                fifo[i].push_back((free[i]+Duration::from_micros(one_way_us),buffer[..n].to_vec()));
            }
        }
    }
}
type SimulatedPair = (
    Endpoint,
    Endpoint,
    Connection,
    Connection,
    JoinHandle<Result<()>>,
);
pub(crate) async fn game_pair(alpn: &'static [u8], loss: u32) -> Result<SimulatedPair> {
    simulated_pair(alpn, loss, true, 6400, Ipv4Addr::LOCALHOST.into()).await
}
pub(crate) async fn input_pair(alpn: &'static [u8], loss: u32, rtt: u32) -> Result<SimulatedPair> {
    ensure!((10..=350).contains(&rtt) && loss <= 150);
    simulated_pair(
        alpn,
        loss,
        true,
        u64::from(rtt) * 500,
        Ipv4Addr::LOCALHOST.into(),
    )
    .await
}
async fn simulated_pair(
    alpn: &'static [u8],
    loss: u32,
    bbr: bool,
    delay_us: u64,
    ip: IpAddr,
) -> Result<SimulatedPair> {
    ensure!(ip.is_loopback());
    let socket = UdpSocket::bind((ip, 0)).await?;
    let addr = socket.local_addr()?;
    let (l, r) = tokio::try_join!(node(bbr, addr), node(bbr, addr))?;
    let proxy = tokio::spawn(network(
        socket,
        [l.bound_sockets()[0], r.bound_sockets()[0]],
        [0, loss],
        60,
        Shape::Steady,
        Arc::new(AtomicU64::new(0)),
        delay_us,
    ));
    let target = EndpointAddr::new(r.id()).with_ip_addr(addr);
    let (x, y) = tokio::try_join!(
        async { Ok::<_, anyhow::Error>(l.connect(target, alpn).await?) },
        async { Ok::<_, anyhow::Error>(r.accept().await.context("accept")?.await?) }
    )?;
    Ok((l, r, x, y, proxy))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Payload {
    Sparse,
    Resume,
}

const IDLE_SECS: u64 = 5;
const ACTIVE_SECS: usize = 8;

// Count complete video payloads by actual arrival time. No audio, repairs,
// headers, idle carry-over or drain time belongs in the active bitrate.
#[derive(Default)]
struct MotionDelivery {
    idle_bytes: u64,
    idle_ages: Vec<u64>,
    submitted: u64,
    delivered: u64,
    bytes: [u64; ACTIVE_SECS],
    frames: [usize; ACTIVE_SECS],
    first_ms: u64,
    ages: Vec<u64>,
    queue: Vec<u32>,
}
impl MotionDelivery {
    fn receive(&mut self, f: &Frame, now: u64) {
        let size = f.bytes.len() as u64;
        let age = (now - f.stamp) / 1000;
        if f.stamp < IDLE_SECS * 1_000_000 {
            // Exclude the initial connection and first IDR from the idle reference.
            if f.stamp >= 1_000_000 && now < IDLE_SECS * 1_000_000 {
                self.idle_bytes += size;
                self.idle_ages.push(age);
            }
            return;
        }
        self.delivered += size;
        if self.ages.is_empty() {
            self.first_ms = now / 1000 - IDLE_SECS * 1000;
        }
        self.ages.push(age);
        let index = (now / 1_000_000 - IDLE_SECS) as usize;
        if index < ACTIVE_SECS {
            self.bytes[index] += size;
            self.frames[index] += 1;
        }
    }
    fn verify(mut self) -> Result<()> {
        ensure!(!self.ages.is_empty() && !self.idle_ages.is_empty());
        let onset = self.first_ms;
        self.ages.sort_unstable();
        self.idle_ages.sort_unstable();
        let idle_p95 = self.idle_ages[self.idle_ages.len() * 95 / 100];
        let p95 = self.ages[self.ages.len() * 95 / 100];
        let kbps = self.bytes.map(|n| n * 8 / 1000);
        let steady = self.bytes[1..].iter().sum::<u64>() * 8 / 1000 / (ACTIVE_SECS - 1) as u64;
        eprintln!(
            "RX idle={}kbps idle-p95={idle_p95}ms onset={onset}ms first={}kbps sustained={steady}kbps per-sec={kbps:?} fps={:?}",
            self.idle_bytes * 8 / 1000 / (IDLE_SECS - 1),
            kbps[0],
            self.frames
        );
        eprintln!(
            "RX active={}/{} bytes n={} p95={p95}ms max={}ms queue-ms={:?}",
            self.delivered,
            self.submitted,
            self.ages.len(),
            self.ages.last().unwrap(),
            self.queue,
        );
        ensure!(
            self.delivered == self.submitted,
            "motion backlog after drain"
        );
        ensure!(
            kbps.iter().all(|n| *n >= 15_000),
            "below 15 Mbps in a motion second"
        );
        ensure!(
            steady >= 18_000 && self.ages.len() >= 57 * ACTIVE_SECS,
            "sustained throughput"
        );
        ensure!(onset < 200 && p95 < 60, "motion latency");
        ensure!(
            self.queue.len() == ACTIVE_SECS && self.queue.iter().all(|&q| q < 40),
            "motion queue"
        );
        Ok(())
    }
}

// Exercise the production sender, FEC, reassembly and acknowledgements without
// a capture device, display, audio device or codec. Keep the payload schedule
// independent of network feedback so both transports receive the same demand.
async fn payload_pass(bbr: bool, traffic: Payload, ip: IpAddr) -> Result<()> {
    let (_l, _r, x, y, proxy) = simulated_pair(net::MEDIA3, 0, bbr, 4600, ip).await?;
    tokio::time::sleep(Duration::from_millis(350)).await;
    let (_, measured) = tokio::try_join!(probe(&x, true), probe(&y, false))?;
    net::media_cc::viewer(&y);
    let guard = Arc::new(Guard::default());
    let shared = Arc::new(Flow {
        protected: true,
        ..Default::default()
    });
    let (port, repairs) = fast::Port::open(true);
    let (guest, packets) = fast::Port::open(false);
    let (frames, input) = mpsc::channel(1);
    let (output, mut decoded) = mpsc::channel(2);
    let (ack, rx) = watch::channel(Receipt::default());
    let (adjust, _changes) = crossbeam_channel::bounded(16);
    let clock = Clock::new(60);
    let start = clock.start();
    let stats = x.stats();
    let mut host = Media {
        direct_lane: None,
        viewer: false,
        task: tokio::spawn(fast::send(
            x.clone(),
            input,
            rx,
            shared.clone(),
            guard.clone(),
            repairs,
        )),
        clock,
        refresh_requested: shared.refresh.clone(),
        shared,
        port: Some(port),
        ack,
        start,
        adjust,
        prev: (stats.sent_packets, stats.lost_packets),
        last: start,
    };
    let mut receiver = tokio::spawn(fast::receive(y.clone(), output, guard.clone(), packets));
    let resume = traffic == Payload::Resume;
    let (hz, kbps, seconds) = if resume {
        (60, 19_200, IDLE_SECS + ACTIVE_SECS as u64)
    } else {
        (50, 15_225, 12)
    };
    let mut capture = interval(Duration::from_nanos(1_000_000_000u64.div_ceil(hz)));
    let mut audio = interval(Duration::from_millis(5));
    for ticker in [&mut capture, &mut audio] {
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    }
    let mut beat = interval(BEAT);
    beat.tick().await;
    let mut route = net::path(&x);
    let mut seq = 0u64;
    let mut got = 0;
    let mut ages = Vec::new();
    let mut sound = Vec::new();
    let schedule: &[(u128, usize)] = if resume {
        &[(0, 115_000), (IDLE_SECS as u128 * 1000, 120_000)]
    } else {
        &[
            (0, 115_000),
            (6000, 115_000),
            (7000, 80_000),
            (8000, 80_000),
        ]
    };
    let mut keys = schedule.iter().copied().peekable();
    let mut active = 0;
    let mut motion = MotionDelivery::default();
    let mut ticks = 0;
    let mut received_keys = 0;
    let mut peak = 0;
    let mut last = start;
    eprintln!("{traffic:?} ip={ip} bbr={bbr} probe={measured}kbps");
    loop {
        tokio::select! {
            _ = capture.tick(), if seq < seconds * hz => {
                let stamp = start.elapsed().as_micros() as u64;
                let ms = u128::from(stamp / 1000);
                if stamp >= seconds * 1_000_000 { continue; }
                if let Ok(slot) = frames.try_reserve() {
                    seq += 1;
                    let key = keys.next_if(|&(due, _)| due <= ms);
                    let n = if let Some((_, len)) = key {
                        len
                    } else if resume && active > 0 {
                        // IDR + five smaller inter pictures average 40 kB.
                        // Alternate 30/50 kB thereafter for 19.2 Mbps at 60 Hz.
                        if active <= 5 { 24_000 } else if active % 2 == 0 { 30_000 } else { 50_000 }
                    } else if !resume && (9000..11_000).contains(&ms) {
                        16_000
                    } else {
                        200 + (seq as usize * 113 % 501)
                    };
                    if resume && stamp >= IDLE_SECS * 1_000_000 {
                        active += 1;
                        motion.submitted += n as u64;
                    }
                    slot.send(Ok(Frame {
                        format: Format {
                            width: 1920, height: 1080, fps: 60,
                            kbps, engine: 2, encoding: video::HEVC,
                        },
                        sequence: seq,
                        stamp,
                        encode_us: 1750,
                        key: key.is_some(),
                        bytes: vec![seq as u8; n].into(),
                    }));
                }
            }
            _ = audio.tick() => {
                let mut b = BytesMut::with_capacity(141);
                b.put_u8(254);
                b.put_u64(start.elapsed().as_micros() as u64);
                b.resize(141, 0);
                x.send_datagram(b.freeze())?;
            }
            packet = x.read_datagram() => {
                let b = packet?;
                if !host.packet(&b) { host.receipt(&b, route.1); }
            }
            packet = y.read_datagram() => {
                let b = packet?;
                if b.first() == Some(&254) {
                    sound.push((start.elapsed().as_micros() as u64 - (&b[1..]).get_u64()) / 1000);
                } else { ensure!(guest.packet(&b)); }
            }
            frame = decoded.recv() => {
                let f = frame.context("incomplete frame")?;
                ensure!(f.sequence == got + 1);
                got = f.sequence;
                let now = start.elapsed().as_micros() as u64;
                let age = (now - f.stamp) / 1000;
                y.send_datagram(Receipt {
                    seq: got, stamp: f.stamp, decode_us: 0, flags: 11,
                }.encode())?;
                if resume { motion.receive(&f, now); }
                if f.key {
                    received_keys += 1;
                    eprintln!("  key seq={got} bytes={} age={age}ms", f.bytes.len());
                }
                ages.push(age);
                peak = peak.max(last.elapsed().as_millis());
                last = Instant::now();
            }
            _ = beat.tick() => {
                ticks += 1;
                route = net::path(&x);
                ensure!(route.1 >= 9, "test link bypassed {route:?}");
                for p in x.paths().iter().filter(|p| p.is_selected()) {
                    let pace = x.congestion_state(p.id()).and_then(|s| s.metrics().pacing_rate);
                    eprint!("{:2}s cwnd={} pace_kbps={:?} ",
                        start.elapsed().as_secs(), p.stats().cwnd, pace.map(|rate| rate * 8 / 1000));
                }
                let m = host.snapshot(&x, route.0, route.1);
                let d = m.delivery.unwrap();
                if resume && ticks > IDLE_SECS && ticks <= seconds {
                    motion.queue.push(d.queue_ms);
                }
                eprintln!("rtt={} loss={} wire={} q={} stalls={} fps={} pending={}",
                    route.1, m.loss, d.wire_kbps, d.queue_ms, d.stalls, d.present_fps, seq - got);
                if ticks > seconds { break; }
            }
            task = &mut host.task => { task??; bail!("sender stopped"); }
            task = &mut receiver => { task??; bail!("receiver stopped"); }
        }
    }
    guard.stop();
    receiver.abort();
    x.close(0u32.into(), b"done");
    proxy.abort();
    if seq > got {
        peak = peak.max(last.elapsed().as_millis());
    }
    for (kind, mut samples) in [("video", ages), ("audio", sound)] {
        ensure!(!samples.is_empty());
        samples.sort_unstable();
        let p95 = samples[samples.len() * 95 / 100];
        eprintln!(
            "{traffic:?} bbr={bbr} {kind} n={} p95={p95}ms max={}ms peak-arrival-gap={peak}ms",
            samples.len(),
            samples.last().unwrap()
        );
        if kind == "audio" {
            ensure!(
                samples.len() >= seconds as usize * 200 && p95 < 60,
                "audio starvation"
            );
        }
    }
    if resume {
        motion.verify()?;
    }
    ensure!(
        received_keys == schedule.len() && got == seq,
        "undelivered keyframe or video backlog"
    );
    ensure!(
        got >= seconds * hz * 95 / 100 && peak < 250,
        "clean-path frame starvation"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "Loopback only, sparse payload and keyframes, no hardware"]
async fn sparse_stream() -> Result<()> {
    payload_pair(Payload::Sparse).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "Loopback only, idle menu to 19.2 Mbps 60 Hz for eight seconds, no hardware"]
async fn resume_motion_stream() -> Result<()> {
    payload_pair(Payload::Resume).await
}

async fn payload_pair(traffic: Payload) -> Result<()> {
    // Match the timer precision of native/common.hpp's streaming Apartment
    // without initializing a graphics, capture or sound device.
    #[cfg(windows)]
    let _period = {
        #[link(name = "winmm")]
        unsafe extern "system" {
            fn timeBeginPeriod(period: u32) -> u32;
            fn timeEndPeriod(period: u32) -> u32;
        }
        struct Timer;
        impl Drop for Timer {
            fn drop(&mut self) {
                unsafe {
                    timeEndPeriod(1);
                }
            }
        }
        ensure!(unsafe { timeBeginPeriod(1) } == 0);
        Timer
    };
    // Use the same production controller on both IP families for the
    // recovery comparison. Retain stock CUBIC as the sparse regression control.
    let first = payload_pass(true, traffic, Ipv4Addr::LOCALHOST.into()).await;
    let second = match traffic {
        Payload::Resume => payload_pass(true, traffic, Ipv6Addr::LOCALHOST.into()).await,
        Payload::Sparse => payload_pass(false, traffic, Ipv4Addr::LOCALHOST.into()).await,
    };
    first.and(second)
}

async fn compare(
    bbr: bool,
    fast: bool,
    loss: [u32; 2],
    mbps: u64,
    secs: u64,
    shape: Shape,
) -> Result<()> {
    let ip = if shape == Shape::GameV6 {
        IpAddr::V6(Ipv6Addr::LOCALHOST)
    } else {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    };
    let socket = UdpSocket::bind((ip, 0)).await?;
    let addr = socket.local_addr()?;
    let (l, r) = tokio::try_join!(node(bbr, addr), node(bbr, addr))?;
    let second = Arc::new(AtomicU64::new(0));
    let proxy = tokio::spawn(network(
        socket,
        [l.bound_sockets()[0], r.bound_sockets()[0]],
        loss,
        mbps,
        shape,
        second.clone(),
        if shape.motion() { 6400 } else { 26500 },
    ));
    let (x, y) = timeout(Duration::from_secs(7), async {
        let target = EndpointAddr::new(r.id()).with_ip_addr(addr);
        let inbound = async { Ok::<_, anyhow::Error>(r.accept().await.context("accept")?.await?) };
        let dial = async {
            Ok::<_, anyhow::Error>(
                l.connect(
                    target,
                    if fast {
                        net::MEDIA2
                    } else {
                        connect_link::SESSION
                    },
                )
                .await?,
            )
        };
        tokio::try_join!(dial, inbound)
    })
    .await??;
    ensure!((x.alpn() == net::MEDIA2) == fast && x.alpn() == y.alpn());
    tokio::time::sleep(Duration::from_millis(350)).await;
    let (_, measured) = tokio::try_join!(probe(&x, true), probe(&y, false))?;
    let d = Display {
        width: 2560,
        height: 1440,
        hz: 144,
        dpi: 120,
        hdr: false,
        hevc: true,
        main10: true,
        h264: true,
        choice: if shape.motion() {
            Settings {
                height: 1440,
                fps: 60,
                ..Default::default()
            }
        } else {
            Default::default()
        },
    };
    let policy = Policy {
        host: d,
        viewer: d,
        // Keep the same starting quality for both IP families and both
        // congestion controllers. Still measure and report the real probe.
        measured_kbps: if shape.motion() { 29_000 } else { measured },
        relay: false,
    };
    let guard = Arc::new(Guard::default());
    let mut host = Media::start(
        x.clone(),
        guard.clone(),
        Some(policy),
        0,
        if shape.motion() {
            Source::Motion
        } else {
            Source::Bars
        },
        d.hz,
    )?;
    let mut guest = Media::start(y.clone(), guard.clone(), None, 0, Source::Bars, d.hz)?;
    let started = Instant::now();
    let mut times = Vec::new();
    let mut gap = Vec::new();
    let mut last = Instant::now();
    let mut count = 0;
    let mut observed = 0;
    let mut clock = interval(BEAT);
    clock.tick().await;
    let mut n = 0;
    let mut route = net::path(&x);
    let mut total_wire = 0u64;
    let mut total_video = 0u64;
    let mut presented = 0u64;
    let mut total_repairs = 0u32;
    let mut traffic = interval(Duration::from_millis(20));
    traffic.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut audio_delays = Vec::new();
    let mut input_delays = Vec::new();
    let mut cold = None;
    let mut worst = (0, 0);
    let mut first_pressure = None;
    eprintln!(
        "Test bbr={bbr} fec={fast} shape={shape:?} imposed loss={loss:?}/1000 link={mbps}Mbps probe={measured}kbps initial-estimate={}kbps",
        policy.measured_kbps
    );
    loop {
        tokio::select! {
            _=traffic.tick(),if shape!=Shape::Steady=>{
                let ts=started.elapsed().as_micros() as u64;
                for (c,size) in [(&x,320),(&y,84)]{
                    let mut p=BytesMut::with_capacity(size);
                    p.put_u8(254);p.put_u64(ts);p.resize(size,0);
                    c.send_datagram(p.freeze())?;
                }
            }
            packet=x.read_datagram()=>{
                let b=packet?;
                if b.first()==Some(&254){
                    input_delays.push((started.elapsed().as_micros() as u64).saturating_sub((&b[1..]).get_u64())/1000);
                }else if host.packet(&b){}else if let Some(a)=Receipt::parse(&b){
                    times.push((host.start.elapsed().as_micros() as u64).saturating_sub(a.stamp)/1000);
                    host.receipt(&b,route.1);
                    if first_pressure.is_none() && host.shared.counts.lock().unwrap().flight.limited() {
                        first_pressure = Some(started.elapsed().as_millis());
                    }
                }
            }
            packet=y.read_datagram(),if fast=>{
                let b=packet?;
                if b.first()==Some(&254){
                    audio_delays.push((started.elapsed().as_micros() as u64).saturating_sub((&b[1..]).get_u64())/1000);
                }else{ensure!(guest.packet(&b),"unexpected guest datagram");}
            }
            _=clock.tick()=>{
                route=net::path(&x);
                ensure!(route.1>=if shape.motion(){10}else{40},"test link bypassed {:?}",route);
                for p in x.paths().iter().filter(|p|p.is_selected()){
                    ensure!(matches!(p.remote_addr(),iroh_base::TransportAddr::Ip(a) if a == &addr),"incorrect test route");
                    let stats=p.stats();
                    eprint!("cwnd={} bw={}kbps dgram_pending={} ",stats.cwnd,stats.bandwidth_estimate.unwrap_or(0)/1000,(96*1024usize).saturating_sub(x.datagram_send_buffer_space()));
                }
                let (q,wire,repairs)={
                    let mut c=host.shared.counts.lock().unwrap();
                    (c.pressure(fast),c.wire,c.repairs)
                };
                total_wire+=wire;
                total_repairs+=repairs;
                let sent=host.snapshot(&x,route.0,route.1);
                let got=guest.snapshot(&y,route.0,route.1);
                total_video += u64::from(got.kbps);
                presented += u64::from(got.delivery.map_or(0, |s| s.present_fps));
                observed=0;
                count+=got.fps;
                n+=1;
                second.store(n,Ordering::Relaxed);
                worst.0=worst.0.max(got.fps);
                if n>=secs-2{worst.1=worst.1.max(got.fps);}
                eprintln!("{n}s {:?} received {} fps {}kbps wire={}kbps rtt={}ms loss={}‰ queue={}ms repairs={repairs}",sent.format.map(|f|(f.height,f.fps,f.kbps)),got.fps,got.kbps,wire*8/1000,route.1,sent.loss,q);
                if n>=secs{break}
            }
            result=&mut host.task=>{result??;bail!("sender exited")}
            result=&mut guest.task=>{result??;bail!("receiver exited")}
            _=tokio::time::sleep(Duration::from_millis(4))=>{}
        }
        let current = guest.shared.counts.lock().unwrap().frames;
        if current > 0 && current != observed {
            observed = current;
            let delay = last.elapsed().as_millis() as u64;
            if cold.is_none() {
                cold = Some(delay);
            } else {
                gap.push(delay);
            }
            last = Instant::now();
        }
    }
    guard.stop();
    drop(host);
    drop(guest);
    x.close(0u32.into(), b"done");
    proxy.abort();
    ensure!(!times.is_empty());
    times.sort_unstable();
    gap.sort_unstable();
    for (kind, samples) in [
        ("audio-path", &mut audio_delays),
        ("input-path", &mut input_delays),
        ("display-gap", &mut gap),
    ] {
        samples.sort_unstable();
        if !samples.is_empty() {
            eprintln!(
                "{kind} n={} p50={}ms p95={}ms max={}ms",
                samples.len(),
                samples[samples.len() / 2],
                samples[samples.len() * 95 / 100],
                samples[samples.len() - 1]
            );
        }
    }
    eprintln!(
        "First display={cold:?}ms peak fps={} final 3s peak={}",
        worst.0, worst.1
    );
    eprintln!("Flight guard first activation={first_pressure:?}ms");
    eprintln!(
        "Payload {shape:?} mean video={}kbps submitted={:.1}fps",
        total_video / secs,
        presented as f64 / secs as f64
    );
    eprintln!(
        "Summary bbr={bbr} fec={fast}, elapsed {:.1}s mean {:.1}fps encode-to-display-ack p50={}ms p95={}ms gaps={:?} wire={}kbps repairs={total_repairs}",
        started.elapsed().as_secs_f32(),
        count as f32 / secs as f32,
        times[times.len() / 2],
        times[times.len() * 95 / 100],
        gap.last(),
        total_wire * 8 / (secs * 1000)
    );
    if shape.motion() {
        ensure!(
            first_pressure.is_none(),
            "clean motion triggered early backpressure"
        );
        ensure!(
            total_video >= 8000 * secs,
            "high-motion video did not use the available capacity"
        );
        ensure!(
            presented >= 45 * secs,
            "low presentation rate on a clean path"
        );
    }
    Ok(())
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "loopback only: real QUIC endpoints with a delayed, lossy network"]
async fn impaired_stream() -> Result<()> {
    for (bbr, fast) in [(false, false), (true, false), (true, true)] {
        compare(bbr, fast, [86, 66], 12, 10, Shape::Steady).await?;
    }
    Ok(())
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "local only, synthetic frames and shaped QUIC"]
async fn protected_stream() -> Result<()> {
    compare(true, true, [86, 66], 12, 14, Shape::Steady).await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "local only, synthetic frames and shaped QUIC"]
async fn healthy_stream() -> Result<()> {
    compare(true, true, [0, 0], 60, 9, Shape::Steady).await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "Loopback 1440p desktop and fast motion on a short path"]
async fn game_stream() -> Result<()> {
    compare(true, true, [0, 0], 60, 20, Shape::Game).await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "Same short path with stock transport congestion control"]
async fn stock_stream() -> Result<()> {
    compare(false, true, [0, 0], 60, 20, Shape::Game).await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "Synthetic 1440p60 with loopback IPv4 and IPv6 and a fixed initial budget"]
async fn dual_stack_stream() -> Result<()> {
    for shape in [Shape::Game, Shape::GameV6] {
        compare(true, true, [0, 0], 60, 12, shape).await?;
    }
    Ok(())
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "synthetic loopback media with independent loss and six-packet bursts"]
async fn burst_stream() -> Result<()> {
    compare(true, true, [42, 40], 12, 16, Shape::Burst).await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "synthetic loopback media with a 16 to 2 to 16 Mbps bottleneck"]
async fn recovery_stream() -> Result<()> {
    compare(true, true, [8, 6], 16, 32, Shape::Capacity).await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "local only, constrained link with random loss"]
async fn narrow_stream() -> Result<()> {
    compare(true, true, [15, 12], 2, 13, Shape::Steady).await?;
    compare(true, true, [86, 66], 1, 13, Shape::Steady).await
}
