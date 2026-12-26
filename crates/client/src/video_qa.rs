//! Off-screen comparative codec test. No desktop, microphone, window or files.
use super::*;
use std::time::Instant;

unsafe extern "C" {
    fn cv_test_upscale(width: u32, height: u32, out: *mut f64, capacity: u32) -> i32;
    fn cv_test_quality(e: *mut c_void, d: *mut c_void, mse: *mut f64, count: u32) -> i32;
    fn cv_test_still(e: *mut c_void) -> i32;
}

#[test]
#[ignore = "Synthetic NV12 display interpolation only"]
fn display_scale() -> Result<()> {
    for (w, h) in [
        (1280, 720),
        (1920, 1080),
        (2560, 1440),
        (2880, 1620),
        (3840, 2160),
    ] {
        let mut values = [0.; 22];
        check(unsafe { cv_test_upscale(w, h, values.as_mut_ptr(), values.len() as u32) })?;
        let scores = values[..14].iter().copied().map(psnr).collect::<Vec<_>>();
        eprintln!(
            "DISPLAY {w}x{h} v41/new 2px, wave, ramp, 1px, grid, texture, diagonal dB {scores:.2?} draw us {:.1?}",
            &values[14..16]
        );
        eprintln!("COLOR {w}x{h} v41/new stroke, gradient, neutral field MSE {:.3?}",&values[16..]);
        if w>1920 {ensure!(values[17]<values[16]*0.70, "color edges at {w}");}
        ensure!(values[19]<=values[18]+0.10 && values[21]==values[20],"chroma drift at {w}");
        if w <= 1920 {
            for pair in values[..14].chunks_exact(2) {
                ensure!(pair[0] == pair[1]);
            }
        } else {
            for pair in scores.chunks_exact(2) {
                ensure!(pair[1] + 0.5 >= pair[0], "regression at {w}: {pair:?}");
            }
            ensure!(scores[7] > scores[6] + 1.0 && scores[9] > scores[8] + 1.0);
        }
    }
    Ok(())
}

#[test]
#[ignore = "Offline D3D11 and local AMD hardware required"]
fn amf_static_refresh() -> Result<()> {
    if !matches!(capabilities() >> 16, 0x1002 | 0x1022) {
        return Ok(());
    }
    let f = Format {
        width: 1920,
        height: 1080,
        fps: 60,
        kbps: 9500,
        encoding: HEVC,
        engine: 1,
    };
    let mut enc = Encoder::new(f, 6)?;
    let mut dec = Decoder::new(enc.format, 0, false)?;
    let mut keys = vec![];
    let mut track = vec![];
    let mut sizes = vec![];
    // Go past six seconds of submitted frames even if the encoder restarts
    // its periodic counter at the forced refresh.
    for i in 0..540 {
        check(unsafe { cv_test_still(enc.ptr) })?;
        let force = i == 0 || i == 168;
        let frame = enc
            .step(0, force, true)?
            .ok_or_else(|| anyhow::anyhow!("queued frame"))?;
        ensure!(frame.sequence == i && frame.submitted == i + 1);
        if frame.key {
            keys.push(i);
        }
        ensure!(!force || frame.key, "missed requested refresh");
        let flags = dec.frame(&frame.data)?;
        ensure!(flags & 9 == 9);
        sizes.push(frame.data.len());
        const SAMPLES: [u32; 26] = [
            0, 1, 2, 4, 8, 16, 24, 36, 60, 90, 119, 120, 122, 124, 128, 136, 144, 156, 167, 168,
            170, 172, 176, 184, 192, 204,
        ];
        if frame.key || SAMPLES.contains(&i) {
            let mut errors = [0.; 2];
            check(unsafe { cv_test_quality(enc.ptr, dec.ptr, errors.as_mut_ptr(), 2) })?;
            track.push((i, psnr(errors[0]), psnr(errors[1])));
        }
    }
    let total = |start| sizes[start..start + 40].iter().sum::<usize>();
    eprintln!(
        "STATIC keys={keys:?} bytes 40f stable={} periodic={} forced={} PSNR fine+grain {track:.2?}",
        total(80),
        total(120),
        total(168)
    );
    ensure!(
        keys.starts_with(&[0, 168]),
        "unexpected periodic IDR before the request"
    );
    ensure!(
        keys.iter().any(|i| (360..=528).contains(i)),
        "missing periodic refresh"
    );
    let fine = |n| track.iter().find(|p| p.0 == n).unwrap().1;
    ensure!(fine(120) + 1.0 >= fine(119), "static detail reset");
    Ok(())
}

fn psnr(mse: f64) -> f64 {
    10. * (255f64.powi(2) / mse.max(1e-9)).log10()
}

fn sweep(f: Format, source: u32) -> Result<()> {
    ensure!((6..=12).contains(&source));
    let mut enc = Encoder::new(f, source)?;
    let mut dec = Decoder::new(enc.format, 0, false)?;
    let mut us = Vec::with_capacity(120);
    let mut sizes = Vec::with_capacity(120);
    let mut decoded = 0;
    let mut mse = [[0.; 2]; 4];
    let mut counts = [0.; 4];
    for i in 0..120 {
        let t = Instant::now();
        let frame = enc
            .step(0, i == 0, true)?
            .ok_or_else(|| anyhow::anyhow!("queued frame"))?;
        if i >= 5 {
            us.push(t.elapsed().as_micros());
        }
        ensure!(frame.sequence == i && frame.submitted == i + 1);
        sizes.push(frame.data.len());
        let flags = dec.frame(&frame.data)?;
        ensure!(flags & 9 == 9);
        decoded += 1;
        let phase = match i {
            0 => 0,
            1..=4 => 1,
            8 | 15 | 22 | 29 | 36 => 2,
            37..=119 if i % 6 == 1 => 3,
            _ => continue,
        };
        let mut errors = [0.; 2];
        check(unsafe { cv_test_quality(enc.ptr, dec.ptr, errors.as_mut_ptr(), 2) })?;
        for (sum, v) in mse[phase].iter_mut().zip(errors) {
            ensure!(v.is_finite() && v >= 0.);
            *sum += v;
        }
        counts[phase] += 1.;
    }
    let metrics = std::array::from_fn::<_, 4, _>(|i| mse[i].map(|v| psnr(v / counts[i])));
    let kbps =
        |sizes: &[usize]| sizes.iter().sum::<usize>() * 8 * f.fps as usize / 1000 / sizes.len();
    let idle = kbps(&sizes[8..37]);
    let moving = kbps(&sizes[37..]);
    us.sort_unstable();
    sizes.sort_unstable();
    eprintln!(
        "SYNTH {}x{}@{} {} {} mode={source} target={} decoded={decoded} kbps idle={idle} pan={moving} frame_kB p95={} max={} encode_us med={} p95={} PSNR first/settle/still/pan fine+grain {:.2?}",
        f.width,
        f.height,
        f.fps,
        f.encoder(),
        f.codec(),
        f.kbps,
        sizes[sizes.len() * 95 / 100] / 1000,
        sizes.last().unwrap() / 1000,
        us[us.len() / 2],
        us[us.len() * 95 / 100],
        metrics
    );
    Ok(())
}

#[test]
#[ignore = "Generated 1080p HEVC via local hardware, 1440p offscreen comparison"]
fn hevc_stream_scale() -> Result<()> {
    for rate in [18_000, 22_000, 24_000, 31_500] {
        compare_stream_scale(rate)?;
    }
    Ok(())
}
fn compare_stream_scale(rate:u32) -> Result<()> {
    let f = Format {
        width: 1920,
        height: 1080,
        fps: 60,
        kbps: rate,
        encoding: HEVC,
        engine: 0,
    };
    let mut enc = Encoder::new(f, 6)?;
    let mut dec = Decoder::new(enc.format, 0, false)?;
    let mut sums = [[0.; 4]; 2];
    for i in 0..60 {
        let frame = enc
            .step(0, i == 0, true)?
            .ok_or_else(|| anyhow::anyhow!("no frame"))?;
        ensure!(frame.sequence == i && dec.frame(&frame.data)? & 11 == 11);
        if matches!(i, 6 | 15 | 24 | 33 | 39 | 45 | 52 | 59) {
            let mut mse = [0.; 4];
            check(unsafe { cv_test_quality(enc.ptr, dec.ptr, mse.as_mut_ptr(), 4) })?;
            for (sum, error) in sums[usize::from(i > 36)].iter_mut().zip(mse) {
                *sum += error / 4.;
            }
        }
        // Pace the encoder so the test never tries to saturate the GPU.
        std::thread::sleep(std::time::Duration::from_millis(17));
    }
    for (stage, errors) in ["still", "moving"].into_iter().zip(sums) {
        let scores = errors.map(psnr);
        eprintln!(
            "HEVC {} {rate} 1080p to 1440p {stage} strokes v41/new, texture v41/new dB {scores:.2?}",
            enc.format.encoder()
        );
        ensure!(scores[1] >= scores[0] - 0.25 && scores[3] >= scores[2] - 0.25);
    }
    Ok(())
}

#[test]
#[ignore = "Offline D3D11 and local AMD hardware required"]
fn amf_motion() -> Result<()> {
    if !matches!(capabilities() >> 16, 0x1002 | 0x1022) {
        eprintln!("AMD encoder not present");
        return Ok(());
    }
    for (width, height, kbps) in [(1920, 1080, 9_500), (2560, 1440, 20_000)] {
        for source in 7..=12 {
            sweep(
                Format {
                    width,
                    height,
                    fps: 60,
                    kbps,
                    encoding: HEVC,
                    engine: 1,
                },
                source,
            )?;
        }
    }
    Ok(())
}
