// Only synthetic frames, fake input and ephemeral loopback QUIC endpoints.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "Loopback, synthetic keyboard only. No real key or mouse event."]
async fn boundary_order_permissions_and_replay() -> Result<()> {
    use realtime::Edge;
    let (l, r, out, inc, proxy) = media::lab::game_pair(net::MEDIA4, 0).await?;
    let (mut hs, hr) = out.open_bi().await?;
    hs.write_all(&[1]).await?;
    let (_s, mut vr) = inc.accept_bi().await?;
    vr.read_exact(&mut [0]).await?;
    let mut wire = Wire::with_limit(tokio::io::join(hr, hs), 2060);
    let (hc, _) = test_call(
        1,
        Device {
            id: r.id(),
            name: "test".into(),
            computer: "test".into(),
        },
    );
    let media = Media::start(out.clone(), hc.guard.clone(), None, 0, Source::Bars, 144)?;
    let access = Access {
        keyboard: true,
        mouse: false,
        sound: false,
        pads: false,
    };
    let mut host = Ongoing::new(&hc, access, true, media);
    ensure!(host.input.simulate);
    tokio::time::sleep(Duration::from_millis(4)).await;
    let stamp = host.elapsed();
    let mut tx = mouse_lane::Sender::default();
    let key = |down| Input::Key {
        vk: b'W',
        scan: 17,
        extended: false,
        down,
    };
    tx.push(1, stamp, 100, 3, Instant::now());
    let press = Edge {
        stamp,
        mark: tx.checkpoint(true),
        action: key(true),
    };
    let up = Edge {
        stamp,
        mark: tx.checkpoint(true),
        action: key(false),
    };
    let event = |e: Edge| Signal::Pointer(1, e.stamp, e.mark, Some(e.action));
    for invalid in [
        up,
        Edge { stamp: 0, ..press },
        Edge {
            action: Input::Delta(1, 1),
            ..press
        },
        Edge {
            action: Input::Button(1, true),
            ..press
        },
        Edge {
            stamp: u64::MAX,
            ..press
        },
    ] {
        host.datagram(&out, invalid.packet(1, None).unwrap());
    }
    host.datagram(&out, press.packet(2, None).unwrap());
    ensure!(host.input.simulated.is_empty());
    // First copy dropped; a new edge with its predecessor arrives, then a
    // late duplicate and both reliable copies. The hidden delta is denied.
    host.datagram(&out, up.packet(1, Some(press)).unwrap());
    host.datagram(&out, press.packet(1, None).unwrap());
    host.signal(event(press), &out, &mut wire).await?;
    host.signal(event(up), &out, &mut wire).await?;
    ensure!(
        host.input.simulated.iter().map(|x| x.1).collect::<Vec<_>>() == [key(true), key(false)]
            && !host.input.held()
    );
    let again = Edge {
        mark: tx.checkpoint(true),
        ..press
    };
    host.signal(event(again), &out, &mut wire).await?;
    host.datagram(&out, again.packet(1, Some(up)).unwrap());
    ensure!(host.input.held() && host.input.simulated.len() == 3);
    host.change(
        Access {
            keyboard: false,
            ..access
        },
        2,
    );
    host.datagram(&out, press.packet(1, None).unwrap());
    host.datagram(&out, press.packet(2, None).unwrap());
    host.signal(event(press), &out, &mut wire).await?;
    ensure!(!host.input.held() && host.input.simulated.len() == 3);
    hc.guard.stop();
    drop((host, wire));
    out.close(0u32.into(), b"done");
    inc.close(0u32.into(), b"done");
    tokio::join!(l.close(), r.close());
    proxy.abort();
    Ok(())
}

async fn measure_game(alpn: &'static [u8], loss: u32, legacy: bool) -> Result<()> {
    measure_batch(alpn, loss, legacy, false).await
}
async fn measure_batch(
    alpn: &'static [u8],
    loss: u32,
    legacy: bool,
    old_batch: bool,
) -> Result<()> {
    measure_input(alpn, loss, legacy, old_batch, None, None).await
}
async fn measure_input(
    alpn: &'static [u8],
    loss: u32,
    legacy: bool,
    old_batch: bool,
    profile: Option<u32>,
    tcp: Option<(std::net::IpAddr, bool, media::lab::tcp::Condition)>,
) -> Result<()> {
    let native = alpn == net::MEDIA5;
    let (l, r, out, inc, proxy) = if let Some((ip, reverse, condition)) = tcp {
        media::lab::tcp::pair(ip, reverse, condition).await?
    } else if let Some(rtt) = profile {
        // Ordered control and fallback over a separate, slower route.
        media::lab::input_pair(alpn, loss, if native { rtt + 40 } else { rtt }).await?
    } else {
        media::lab::game_pair(alpn, loss).await?
    };
    let (mut hs, hr) = out.open_bi().await?;
    hs.set_priority(5)?;
    hs.write_all(&[42]).await?;
    let (vs, mut vr) = inc.accept_bi().await?;
    vs.set_priority(5)?;
    vr.read_exact(&mut [0]).await?;
    let mut hw = Wire::with_limit(tokio::io::join(hr, hs), 2060);
    let mut vw = Wire::with_limit(tokio::io::join(vr, vs), 2060);
    let (mut hc, he) = test_call(
        1,
        Device {
            id: r.id(),
            name: "test".into(),
            computer: "right".into(),
        },
    );
    let (mut vc, _) = test_call(
        2,
        Device {
            id: l.id(),
            name: "test".into(),
            computer: "left".into(),
        },
    );
    let measured_kbps = if native {
        let option = |key: &str, default| {
            std::env::var(key)
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(default)
        };
        let condition = tcp::lab::Condition {
            rtt: profile.unwrap(),
            mbps: option("CONNECT_TEST_TCP_MBPS", 42),
            dip: option("CONNECT_TEST_TCP_DIP", 0),
            stall: option("CONNECT_TEST_TCP_STALL", 0),
        };
        let (a, b) = tcp::lab::CONDITION
            .scope(condition, async {
                tokio::try_join!(
                    tcp::establish(&mut hw, true, &hc.guard, &out, &hc.events),
                    tcp::establish(&mut vw, false, &vc.guard, &inc, &vc.events)
                )
            })
            .await?;
        let (a, _) = a.context("TCP sender missing")?;
        let (b, kbps) = b.context("TCP viewer missing")?;
        eprintln!(
            "NATIVE probe={kbps} kbps, link={} Mbps, control={} ms, data={} ms",
            condition.mbps,
            condition.rtt + 40,
            condition.rtt
        );
        ensure!(hc.guard.attach_tcp(a) && vc.guard.attach_tcp(b));
        kbps
    } else {
        32000
    };
    for c in [&mut hc, &mut vc] {
        c.test_display.as_mut().unwrap().choice = Settings {
            height: if native && std::env::var_os("CONNECT_TEST_AUTO").is_some() {
                0
            } else {
                1440
            },
            fps: if native && std::env::var_os("CONNECT_TEST_AUTO").is_some() {
                0
            } else {
                60
            },
            ..Default::default()
        };
    }
    let access = Access {
        mouse: true,
        keyboard: true,
        sound: false,
        pads: true,
    };
    let policy = Policy {
        host: hc.display(),
        viewer: vc.display(),
        measured_kbps,
        relay: false,
    };
    let hm = Media::start(
        out.clone(),
        hc.guard.clone(),
        Some(policy),
        0,
        if native { Source::Motion } else { Source::Bars },
        144,
    )?;
    if legacy {
        ensure!(net::media_cc::legacy_viewer_for_test(&inc));
    }
    eprintln!("legacy upstream pacer={legacy}");
    let vm = Media::start(inc.clone(), vc.guard.clone(), None, 0, Source::Bars, 144)?;
    let mut host = Ongoing::new(&hc, access, true, hm);
    let mut viewer = Ongoing::new(&vc, access, false, vm);
    viewer.sync_stats.baseline_input = old_batch;
    ensure!(host.input.simulate);
    let (sender, pad_tx, _out) = pads::Worker::simulated();
    let (receiver, _keep, sink) = pads::Worker::simulated();
    host.pad = Some(receiver);
    viewer.pad = Some(sender);
    vc.guard.viewer_focused.store(true, Ordering::Release);
    let (_hs, mut hq) = mpsc::channel(256);
    let (vs, mut vq) = mpsc::channel(256);
    let handle = Handle {
        id: vc.id,
        peer: vc.peer.clone(),
        hosting: false,
        incoming: false,
        tx: vs,
        guard: vc.guard.clone(),
    };
    let cycles = std::env::var("CONNECT_TEST_CYCLES")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(1)
        .clamp(1, 2);
    let steps = if profile.is_some() {
        3600 * cycles
    } else {
        3000
    };
    let pad_period = if profile.is_some() { 90 } else { 300 };
    let click_period = if profile.is_some() { 100 } else { 400 };
    let drive = async {
        take(&he, |e| matches!(e,Event::Stats(_,m) if m.fps>3)).await?;
        if profile.is_some()
            && let Ok(delay) = std::env::var("CONNECT_TEST_IDLE")
        {
            tokio::time::sleep(Duration::from_millis(delay.parse::<u64>()?.min(20000))).await;
        }
        let monitor = inc.clone();
        let times = tokio::task::spawn_blocking(move || -> Result<_> {
            let submit_pad = |state: Pad| -> Result<()> {
                if let Some(fast) = handle.guard.realtime.get() {
                    ensure!(fast.pad(&handle.guard, 0, 27, Some(state)));
                } else {
                    pad_tx.try_send(pads::Packet::State(0, 27, Some(state)))?;
                }
                Ok(())
            };
            let mut times = Vec::new();
            let start = Instant::now();
            for i in 1..=steps {
                let due = start + Duration::from_micros(i * 1000);
                if let Some(d) = due.checked_duration_since(Instant::now()) {
                    std::thread::sleep(d);
                }
                let now = Instant::now();
                times.push(now);
                if profile.is_some() && (i == 1 || i % 400 == 0) {
                    let s = monitor.stats();
                    for p in monitor.paths().iter().filter(|p| p.is_selected()) {
                        let queue =
                            net::SEND_BUFFER.saturating_sub(monitor.datagram_send_buffer_space());
                        eprintln!(
                            "RETURN {i} cwnd={} queued={queue} sent={} lost={} pace={:?}",
                            p.stats().cwnd,
                            s.sent_packets,
                            s.lost_packets,
                            monitor
                                .congestion_state(p.id())
                                .and_then(|v| v.metrics().pacing_rate)
                        );
                    }
                }
                if i == 1 || i % 2 == 0 {
                    let state = Pad {
                        buttons: if (i / pad_period) % 2 == 1 && i < steps {
                            0x1000
                        } else {
                            0
                        },
                        axes: [i as i16, 0, 0, 0],
                        ..Default::default()
                    };
                    submit_pad(state)?;
                }
                ensure!(handle.issue(Action::Input(
                    now,
                    Input::Delta(1, if i % 2 == 0 { 1 } else { -1 }),
                )));
                if i % click_period == 0 {
                    ensure!(handle.issue(Action::Input(
                        now,
                        Input::Button(0, i % (click_period * 2) != 0)
                    )));
                }
                if profile.is_some() && i % 75 == 37 {
                    ensure!(handle.issue(Action::Input(
                        now,
                        Input::Key {
                            vk: b'W',
                            scan: 17,
                            extended: false,
                            down: i % 150 == 37
                        }
                    )));
                }
            }
            submit_pad(Pad::default())?;
            std::thread::sleep(Duration::from_millis(
                profile.map_or(350, |rtt| 350 + 4 * u64::from(rtt)),
            ));
            Ok((times, handle))
        })
        .await??;
        Ok::<_, anyhow::Error>(times)
    };
    let (times, _tx) = tokio::select! {
        a=host.serve(&out,&mut hw,&mut hq)=>bail!("host ended {a:?}"),
        b=viewer.serve(&inc,&mut vw,&mut vq)=>bail!("viewer ended {b:?}"),
        d=drive=>d?,
    };
    let (route, rtt) = tcp::path(&out, &hc.guard);
    if native {
        let frames = hc.guard.tcp.get().unwrap().sent[0].load(Ordering::Relaxed);
        let events = vc.guard.tcp.get().unwrap().sent[1].load(Ordering::Relaxed);
        for e in he.try_iter() {
            if let Event::Stats(_, m) = e {
                let Some(fmt) = m.format else { continue };
                let d = m.delivery.unwrap_or_default();
                eprintln!(
                    "NATIVE {:?} {}x{}p{} target={} real={} fps={} rtt={} queue={} stalled={} decode_us={}",
                    m.route,
                    fmt.width,
                    fmt.height,
                    fmt.fps,
                    fmt.kbps,
                    m.kbps,
                    m.fps,
                    m.rtt,
                    d.queue_ms,
                    d.stalls,
                    m.decode_us
                );
            }
        }
        eprintln!(
            "NATIVE frames={frames} events={events} decoded_fps={} decode_us={}",
            viewer.metrics.fps, viewer.metrics.decode_us
        );
        ensure!(
            route == Route::Tcp
                && viewer.metrics.route == Route::Tcp
                && frames > 20
                && events > 100
                && viewer.metrics.fps > 3
                && viewer.metrics.decode_us > 0,
            "TCP session did not deliver native video and inputs"
        );
    } else if tcp.is_some() {
        media::lab::tcp::only_tcp(&out, &inc)?;
        eprintln!(
            "TCP VIDEO send={} receive={} decode_us={} stalled={} queue_ms={}",
            host.metrics.fps,
            viewer.metrics.fps,
            viewer.metrics.decode_us,
            viewer.metrics.delivery.map_or(0, |p| p.stalls),
            viewer.metrics.delivery.map_or(0, |p| p.queue_ms)
        );
        ensure!(
            host.metrics.fps > 3 && viewer.metrics.fps > 3 && viewer.metrics.decode_us > 0,
            "missing test video"
        );
    } else {
        ensure!(rtt > 9, "route bypass");
    }
    hc.guard.stop();
    vc.guard.stop();
    proxy.abort();
    if let Some(target) = profile {
        let result = check_input_delivery(alpn, target, loss, rtt, &times, &host);
        drop((host, viewer));
        out.close(0u32.into(), b"done");
        inc.close(0u32.into(), b"done");
        tokio::join!(l.close(), r.close());
        return result;
    }
    let mut delays = Vec::new();
    let mut y = 0;
    let mut clicks = 0;
    for &(at, e) in &host.input.simulated {
        match e {
            Input::Delta(dx, dy) => {
                ensure!(dx >= 0);
                y += i32::from(dy);
                for _ in 0..dx {
                    delays.push(
                        at.saturating_duration_since(times[delays.len()])
                            .as_micros(),
                    );
                }
            }
            Input::Button(0, down) => {
                clicks += 1;
                ensure!(
                    delays.len() == clicks * 400 && down == (clicks % 2 == 1),
                    "click {clicks} at {}",
                    delays.len()
                );
            }
            _ => bail!("unexpected event"),
        }
    }
    ensure!(
        delays.len() == 3000 && y == 0 && clicks == 7,
        "lost movement {} y={y}",
        delays.len()
    );
    delays.sort_unstable();
    if net::fast_input(alpn) {
        if let Some(fast) = vc.guard.realtime.get() {
            let record = fast.take_timings();
            viewer.sync_stats.game_sent = record.motion;
            viewer.sync_stats.pad_sent = record.pad;
        }
        let mut pad_dispatch: Vec<_> = viewer
            .sync_stats
            .pad_sent
            .iter()
            .filter(|(_, x)| *x > 0)
            .map(|(at, x)| {
                at.saturating_duration_since(times[(*x - 1) as usize])
                    .as_micros()
            })
            .collect();
        pad_dispatch.sort_unstable();
        let n = pad_dispatch.len();
        ensure!(n == 1501);
        eprintln!(
            "DispatchPad old_batch={old_batch} loss={loss}‰ n={n} p50={} p95={} p99={} max={}us",
            pad_dispatch[n / 2],
            pad_dispatch[n * 95 / 100],
            pad_dispatch[n * 99 / 100],
            pad_dispatch[n - 1]
        );
        let mut local = Vec::with_capacity(times.len());
        for &(sent, dx) in &viewer.sync_stats.game_sent {
            ensure!(dx > 0);
            for _ in 0..dx {
                local.push(
                    sent.saturating_duration_since(times[local.len()])
                        .as_micros(),
                );
            }
        }
        ensure!(local.len() == times.len());
        local.sort_unstable();
        eprintln!(
            "Dispatch old_batch={old_batch} loss={loss}‰ datagrams={} p50={} p95={} p99={} max={}us",
            viewer.sync_stats.game_sent.len(),
            local[1500],
            local[2850],
            local[2970],
            local[2999]
        );
    }
    let mut pad_latency = Vec::new();
    let mut highest = 0usize;
    let mut presses = 0;
    let mut held = false;
    let mut centered = false;
    for &(at, index, state) in &host.sync_stats.pad_times {
        ensure!(index == 0 && state.is_some());
        let state = state.unwrap();
        let sample = state.axes[0] as usize;
        if sample == 0 {
            centered = true;
            continue;
        }
        ensure!(
            !centered && sample > highest && sample <= times.len(),
            "out of order controller"
        );
        highest = sample;
        let pressed = state.buttons != 0;
        if pressed != held {
            presses += 1;
            held = pressed;
        }
        pad_latency.push(at.saturating_duration_since(times[sample - 1]).as_micros());
    }
    ensure!(
        presses == 10 && !held && centered && highest >= 2998,
        "controller transitions={presses}, recentered={centered} final={highest}"
    );
    ensure!(
        sink.len() == host.sync_stats.pad_times.len(),
        "pad queue overflow"
    );
    pad_latency.sort_unstable();
    let n = pad_latency.len();
    eprintln!(
        "Pad {:?} loss={}‰ fresh={n}/1501 transitions={presses}/10 returned to neutral p50={} p95={} p99={} max={}us",
        std::str::from_utf8(alpn)?,
        loss,
        pad_latency[n / 2],
        pad_latency[n * 95 / 100],
        pad_latency[n * 99 / 100],
        pad_latency[n - 1]
    );
    eprintln!(
        "Game {:?} loss={}‰ rtt={}ms 3000/3000 samples 7/7 buttons p50={} p95={} p99={} max={}us, video={}fps",
        std::str::from_utf8(alpn)?,
        loss,
        rtt,
        delays[1500],
        delays[2850],
        delays[2970],
        delays[2999],
        host.metrics.fps
    );
    drop((host, viewer));
    out.close(0u32.into(), b"done");
    inc.close(0u32.into(), b"done");
    Ok(())
}

fn check_input_delivery(
    alpn: &[u8],
    target: u32,
    loss: u32,
    rtt: u32,
    times: &[Instant],
    host: &Ongoing<'_>,
) -> Result<()> {
    let mut motion = Vec::new();
    let mut keys = Vec::new();
    let mut mouse = Vec::new();
    let mut pad = Vec::new();
    let mut buttons = Vec::new();
    let mut wrong = 0;
    let mut y = 0;
    let us = |at: Instant, n: usize| at.saturating_duration_since(times[n - 1]).as_micros() as u64;
    for &(t, e) in &host.input.simulated {
        match e {
            Input::Delta(dx, dy) => {
                ensure!(dx > 0 && motion.len() + dx as usize <= times.len());
                y += i32::from(dy);
                for _ in 0..dx {
                    motion.push(us(t, motion.len() + 1));
                }
            }
            Input::Button(0, down) => {
                let expected = 100 * (mouse.len() + 1);
                ensure!(expected <= times.len());
                wrong += usize::from(motion.len() != expected || down != (mouse.len() % 2 == 0));
                mouse.push(us(t, expected));
            }
            Input::Key { vk: b'W', down, .. } => {
                let expected = 75 * keys.len() + 37;
                ensure!(expected <= times.len());
                wrong += usize::from(motion.len() != expected || down != (keys.len() % 2 == 0));
                keys.push(us(t, expected));
            }
            _ => bail!("unrequested simulated input"),
        }
    }
    let mut last = 0usize;
    let mut centered = false;
    let mut held = false;
    for &(t, i, state) in &host.sync_stats.pad_times {
        ensure!(i == 0);
        let p = state.context("pad detached")?;
        let n = p.axes[0] as usize;
        if n == 0 {
            centered = true;
        } else {
            ensure!(!centered && n > last && n <= times.len());
            pad.push(us(t, n));
            last = n;
        }
        if held != (p.buttons != 0) {
            held = !held;
            let expected = 90 * (buttons.len() + 1);
            ensure!(expected <= times.len());
            buttons.push(us(t, expected));
        }
    }
    let quantiles = |mut v: Vec<u64>| {
        if v.is_empty() {
            return [0; 4];
        }
        v.sort_unstable();
        [50, 95, 99, 100].map(|p| v[(v.len() * p).div_ceil(100) - 1])
    };
    let counts = [
        motion.len(),
        keys.len(),
        mouse.len(),
        pad.len(),
        buttons.len(),
    ];
    let ok = counts[0] == times.len()
        && counts[1] == times.len() / 75
        && counts[2] == times.len() / 100
        && counts[4] == times.len() / 90
        && !held
        && centered
        && !host.input.held()
        && y == 0
        && wrong == 0;
    eprintln!(
        "LANE {} {target} {loss} {rtt} {} {ok} {wrong} {counts:?} {:?} {:?} {:?} {:?} {:?}",
        std::str::from_utf8(alpn)?,
        host.metrics.fps,
        quantiles(motion),
        quantiles(keys),
        quantiles(mouse),
        quantiles(pad),
        quantiles(buttons)
    );
    ensure!(
        ok,
        "missing or unordered input at {target} ms / {loss} per mille"
    );
    Ok(())
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "Local delayed QUIC, synthetic video, mouse, keyboard and controller. No physical devices."]
async fn input_latency_sweep() -> Result<()> {
    let profiles = std::env::var("CONNECT_TEST_DELAYS").unwrap_or_else(|_| "20,80,130,200".into());
    let losses = std::env::var("CONNECT_TEST_LOSS").unwrap_or_else(|_| "0,10,30".into());
    let mut errors = 0;
    let mode = std::env::var("CONNECT_TEST_INPUT").unwrap_or_default();
    let protocol = if matches!(mode.as_str(), "bbr" | "old") {
        net::MEDIA3
    } else if mode == "native" {
        net::MEDIA5
    } else {
        net::MEDIA4
    };
    for t in profiles.split(',') {
        for loss in losses.split(',') {
            let rtt = t.parse::<u32>()?;
            let rate = loss.parse::<u32>()?;
            let result = timeout(
                Duration::from_secs(24),
                measure_input(protocol, rate, mode == "bbr", false, Some(rtt), None),
            )
            .await;
            if !matches!(result, Ok(Ok(()))) {
                errors += 1;
                eprintln!("FAULT {rtt} {rate} {result:?}");
            }
        }
    }
    ensure!(errors == 0, "{errors} failed profiles");
    Ok(())
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "Loopback TCP only. No real school network, discovery, UDP path, or relay."]
async fn campus_tcp_only() -> Result<()> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    for ip in [
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ] {
        for reverse in [false, true] {
            eprintln!(
                "TCP ONLY IPv{} listener={} UDP=off relay=off",
                if ip.is_ipv4() { 4 } else { 6 },
                if reverse { "viewer" } else { "host" }
            );
            timeout(
                Duration::from_secs(20),
                measure_input(
                    net::MEDIA4,
                    0,
                    false,
                    false,
                    Some(0),
                    Some((ip, reverse, media::lab::tcp::Condition::Local)),
                ),
            )
            .await??;
        }
    }
    Ok(())
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "Loopback TCP, synthetic 80ms RTT and deliberate delivery stalls."]
async fn campus_tcp_delivery() -> Result<()> {
    use media::lab::tcp::Condition;
    let ip = std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
    for condition in [
        Condition::Delayed,
        Condition::InputStall,
        Condition::VideoStall,
    ] {
        eprintln!("TCP CONDITION {condition:?}");
        timeout(
            Duration::from_secs(20),
            measure_input(
                net::MEDIA4,
                0,
                false,
                false,
                Some(condition.target()),
                Some((ip, true, condition)),
            ),
        )
        .await??;
    }
    Ok(())
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "Only simulated 1kHz mouse, pad and video, compares dispatch and delivery separately"]
async fn compare_game_batch() -> Result<()> {
    for loss in [0, 30, 80] {
        for old in [true, false] {
            timeout(
                Duration::from_secs(15),
                measure_batch(net::MEDIA3, loss, false, old),
            )
            .await??;
        }
    }
    Ok(())
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "Only synthetic mouse and video via delayed loopback"]
async fn game_lane() -> Result<()> {
    for loss in [0, 30, 80] {
        for alpn in [net::MEDIA3, net::MEDIA2] {
            timeout(Duration::from_secs(15), measure_game(alpn, loss, false)).await??;
        }
    }
    Ok(())
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "Synthetic simultaneous mouse and pad, previous/new feedback scheduling"]
async fn compare_return_path() -> Result<()> {
    for loss in [0, 30, 80] {
        for (alpn, legacy) in [(net::MEDIA2, true), (net::MEDIA3, false)] {
            timeout(Duration::from_secs(15), measure_game(alpn, loss, legacy)).await??;
        }
    }
    Ok(())
}
