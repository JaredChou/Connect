//! Local two-controller trial shared by the QA harness and the standalone player.
use super::*;
pub(super) async fn loop_transport() -> Result<(
    iroh::Endpoint,
    iroh::Endpoint,
    iroh::endpoint::Connection,
    iroh::endpoint::Connection,
)> {
    use iroh::{Endpoint, EndpointAddr, RelayMode, endpoint::presets};
    let build = || async {
        let ep = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![connect_link::SESSION.to_vec()])
            .clear_ip_transports()
            .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))?
            .bind()
            .await?;
        Ok::<_, anyhow::Error>(ep)
    };
    let (a, b) = tokio::try_join!(build(), build())?;
    let socket = b
        .bound_sockets()
        .into_iter()
        .find(|s| s.ip().is_loopback())
        .context("loopback")?;
    let dest = EndpointAddr::new(b.id()).with_ip_addr(socket);
    let (left, right) = tokio::time::timeout(Duration::from_secs(6), async {
        tokio::join!(a.connect(dest, connect_link::SESSION), async {
            b.accept()
                .await
                .context("no incoming")?
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await?;
    Ok((a, b, left?, right?))
}
pub(super) fn apex_pair(pads: &Physical) -> Result<[u32; 2]> {
    ensure!(
        pads.0.iter().flatten().count() == 2,
        "请只连接八爪鱼 6 Pro 和八爪鱼 4，暂时断开其他手柄"
    );
    let find = |vendor, pid| {
        pads.0
            .iter()
            .flatten()
            .find(|p| unsafe {
                SDL_GetGamepadVendor(p.ptr) == vendor && SDL_GetGamepadProduct(p.ptr) == pid
            })
            .map(|p| p.id)
    };
    let ids = [
        find(0x37d7, 0x2502).context("未识别到 6 Pro，请检查接收器并唤醒手柄")?,
        find(0x045e, 0x028e).context("未找到八爪鱼 4，请使用本次验证的 Xbox 模式")?,
    ];
    ensure!(ids[0] != ids[1]);
    Ok(ids)
}

pub(crate) async fn run(extended: bool, brief: bool, check_only: bool) -> Result<()> {
    use crate::haptics::{Feed, OrderingGate, Strength};
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use tokio::time::timeout;
    let (a, b, tx, rx) = loop_transport().await?;
    let mut pads = Physical::open()?;
    for _ in 0..8 {
        pads.update(true);
        thread::sleep(Duration::from_millis(32));
    }
    let ids = apex_pair(&pads)?;
    let index = pads
        .0
        .iter()
        .position(|p| p.as_ref().is_some_and(|p| p.id == ids[1]))
        .unwrap();
    let seat = Seat {
        index: index as u8,
        id: ids[1],
        period: 5,
        trigger: false,
    };
    ensure!(
        pads.0[index].as_ref().is_some_and(|p| p.grip && !p.linear),
        "未检测到支持双马达的客机手柄"
    );
    ensure!(
        crate::haptics::engine_ready(),
        "请配置并启动本机震动适配器，再重新测试"
    );
    let mut feed = Feed::start(seat);
    let mut gate = OrderingGate::default();
    let dev = cpal::default_host()
        .default_output_device()
        .context("当前没有声音输出设备")?;
    let config = cpal::StreamConfig {
        channels: 2,
        sample_rate: 48000,
        buffer_size: cpal::BufferSize::Default,
    };
    let end_ms = if extended {
        92_500
    } else if brief {
        22_400
    } else {
        5200
    };
    let mut pattern = crate::pattern::Pattern::make(extended, brief);
    let stream = dev.build_output_stream(
        config,
        move |s: &mut [f32], _| pattern.fill(s),
        |_| {},
        None,
    )?;
    if check_only {
        eprintln!("设备、本机适配器、声音输出、加密回环检查通过，本次未播放声音。");
        drop(feed);
        drop(stream);
        drop(pads);
        tokio::join!(a.close(), b.close());
        return Ok(());
    }
    eprintln!("已找到 6 Pro 和通用 Xbox 模式手柄。请保持 6 Pro 唤醒。");
    eprintln!("开始播放测试音。随时按住 Esc 可结束。");
    let begin = Instant::now();
    stream.play()?;
    let mut delays = Vec::new();
    let mut hits = 0;
    let mut last = None;
    let mut sent = 0;
    let mut actuations = 0;
    let mut high = 0;
    let tick = || begin.elapsed().as_millis() as u64 + 1;
    let mut nonzero_since = None;
    let mut duty_us = 0u128;
    let mut longest_us = 0u128;
    let mut levels = Vec::new();
    let mut ramp = [(0u8, 0u8); 36];
    let mut stats = [(0u8, 0u8, 0u16); 22];
    let mut section = [0; 9];
    let mut next_status = 10u64;
    while begin.elapsed() < Duration::from_millis(end_ms) {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE};
        if unsafe { GetAsyncKeyState(VK_ESCAPE as i32) } < 0 {
            eprintln!("已按 Esc 停止");
            return Ok(());
        }
        if extended && tick() >= next_status * 1000 {
            eprintln!(
                "  {:>2} / 90 秒    八爪鱼 4 已收到 {} 次震动指令",
                next_status, actuations
            );
            next_status += 10;
        }
        let mut item = None;
        if let Ok(Some((at, pulse))) = timeout(Duration::from_millis(5), feed.next()).await {
            if begin.elapsed() >= Duration::from_millis(1130)
                && begin.elapsed() < Duration::from_millis(end_ms - 500)
            {
                sent += 1;
                let f = Feedback {
                    index: seat.index,
                    token: seat.id,
                    official: true,
                    pulse,
                };
                tx.send_datagram(f.encode(9, sent, tick()))?;
                let b = timeout(Duration::from_millis(160), rx.read_datagram()).await??;
                if let Some(value) = gate.accept(&b, 9, tick()) {
                    ensure!(value.official && value.index == seat.index && value.token == seat.id);
                    item = Some((at, value));
                }
            }
        }
        pads.update(false);
        ensure!(
            pads.0.iter().flatten().any(|p| p.id == ids[0]),
            "6 Pro 已断开"
        );
        if extended && tick() > 8500 && actuations == 0 {
            anyhow::bail!("未收到本机适配器的震动信号，请检查本机适配器配置");
        }
        let p = pads.0[index].as_mut().context("八爪鱼 4 已断开")?;
        ensure!(rules::motor_allowed(true, true, seat.id, p.id) && p.id != ids[0] && p.grip);
        let now = Instant::now();
        let segment = tick().saturating_sub(14200) / 100;
        let bin = &mut stats[((tick() / 1000) as usize).min(21)];
        if let Some((at, value)) = item {
            let raw = value.pulse.0.into_iter().max().unwrap();
            bin.0 = bin.0.max(raw);
            if brief && tick() >= 14200 && segment < 36 {
                let r = &mut ramp[segment as usize];
                r.0 = r.0.max(raw);
            }
            p.mix
                .enhanced(value, now, at, p.triggers, !p.linear, Strength::Normal);
        }
        if let Some(output) = p.mix.next(now, true, true) {
            p.actuate(output);
            if let Some(t) = nonzero_since.take() {
                let duration = now.saturating_duration_since(t).as_micros();
                duty_us += duration;
                longest_us = longest_us.max(duration);
            }
            if !output.is_zero() {
                let force = output.0[0].max(output.0[1]);
                bin.1 = bin.1.max(force);
                bin.2 += 1;
                if brief && tick() >= 14200 && segment < 36 {
                    let r = &mut ramp[segment as usize];
                    r.1 = r.1.max(force);
                }
                nonzero_since = Some(now);
                levels.push(output.0[0].max(output.0[1]));
                actuations += 1;
                section[((tick().saturating_sub(1200) / 10000) as usize).min(8)] += 1;
                high = high.max(output.0[0].max(output.0[1]));
                if last.is_none_or(|t: Instant| now.duration_since(t) > Duration::from_millis(360))
                {
                    hits += 1;
                    if !extended {
                        eprintln!("guest pulse {} at {}ms", hits, tick());
                    }
                }
                last = Some(now);
            }
            if let Some((at, _)) = item {
                delays.push(at.elapsed().as_micros());
            }
        }
    }
    drop(feed);
    drop(stream);
    drop(pads);
    tokio::join!(a.close(), b.close());
    delays.sort_unstable();
    if !extended {
        eprintln!(
            "official to guest: {sent} packets, groups={hits}, active commands={actuations}, max={high}/255"
        );
    }
    ensure!(!delays.is_empty() && actuations > 0);
    eprintln!(
        "本机收到适配器信号到提交震动指令的耗时中位数 {} 微秒，95% 在 {} 微秒内",
        delays[delays.len() / 2],
        delays[delays.len() * 95 / 100]
    );
    levels.sort_unstable();
    eprintln!(
        "驱动占比 {:.1}%    最长 {} 毫秒    最小 / 中位 / 最大力度  {} / {} / {}",
        duty_us as f32 / (end_ms as f32 * 10.),
        longest_us / 1000,
        levels[0],
        levels[levels.len() / 2],
        high
    );
    if brief {
        eprintln!("swell (in,out) {ramp:?}");
        eprintln!("per second (in,out,writes) {stats:?}");
        ensure!(hits >= 5 && high <= 98 && duty_us < 6_000_000);
    } else if extended {
        ensure!(
            section.iter().all(|n| *n > 0),
            "部分时段缺少信号，请确认本机震动适配器运行正常"
        );
        eprintln!("90 秒已完成，全部 9 个时段都有输出。");
    } else {
        ensure!(hits == 4);
    }
    Ok(())
}
