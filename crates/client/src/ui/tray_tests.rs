//! No real tray, credentials, persisted preferences or network worker.
use super::*;
use std::time::Duration;

#[derive(Default)]
pub(super) struct Shell {
    pub(super) accept: bool,
    pub(super) commands: Option<tokio::sync::mpsc::Receiver<Command>>,
}

#[test]
fn legacy_offline_and_mapping_switches_no_longer_change_policy() -> Result<()> {
    let initial = Prefs::default();
    ensure!(initial.minimize_to_tray);
    let missing: Prefs = serde_json::from_str(r#"{"name":"QA"}"#)?;
    ensure!(missing.minimize_to_tray);
    for online in [false, true] {
        let p: Prefs = serde_json::from_value(serde_json::json!({
            "name":"QA","tray_online":online,"tcp_mapping":online,"no_logs":true, "auto_lan":false
        }))?;
        ensure!(p.minimize_to_tray && p.no_logs && !p.auto_lan);
        let saved = serde_json::to_value(&p)?;
        ensure!(saved.get("tray_online").is_none() && saved.get("tcp_mapping").is_none());
        ensure!(
            p == Prefs {
                name: "QA".into(),
                no_logs: true,
                auto_lan: false,
                ..Prefs::default()
            }
        );
        for tray in [false, true] {
            let opt = Prefs {
                minimize_to_tray: tray,
                ..p.clone()
            };
            ensure!(serde_json::from_slice::<Prefs>(&serde_json::to_vec(&opt)?)? == opt);
        }
    }
    Ok(())
}

fn layout(v: &mut View) -> Result<()> {
    v.page = Page::Settings;
    v.status = Status::Online;
    v.roster.allowed = true;
    v.roster.admin = true;
    for (w, h) in [(W, H), (MIN_W, MIN_H)] {
        v.width = w;
        v.height = h;
        if h == H {
            ensure!(v.limit() == 0);
        }
        for scale in [1., 1.25, 1.5, 2.] {
            let frame =
                Buffer::new(null_mut(), px(w, scale), px(h, scale), scale).context("memory DIB")?;
            let mut found = [false; 7];
            for offset in [0, v.limit()] {
                v.offset = offset;
                let mut touch = Touch::default();
                Paint {
                    c: frame.canvas(),
                    t: &mut touch,
                    v,
                }
                .main();
                for (i, tap) in [
                    Tap::MinimizeToTray,
                    Tap::Members,
                    Tap::NodeSettings,
                    Tap::Name,
                    Tap::Physical,
                    Tap::AutoLan,
                    Tap::Drive,
                ]
                .iter()
                .enumerate()
                {
                    if let Some((r, _)) = touch.targets.iter().find(|(_, t)| t == tap) {
                        ensure!(
                            r.0 >= 0 && r.1 >= START && r.0 + r.2 <= w && r.1 + r.3 <= h,
                            "out of bounds {tap:?} {r:?}"
                        );
                        ensure!(touch.find(r.0 + r.2 / 2, r.1 + r.3 / 2) == Some(*tap));
                        found[i] = true;
                    }
                }
            }
            ensure!(
                found.iter().all(|x| *x),
                "missing setting at {w}x{h}: {found:?}"
            );
        }
    }
    v.page = Page::Home;
    v.offset = 0;
    v.width = W;
    v.height = H;
    Ok(())
}

fn pump() {
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(45) {
        let mut msg = MSG::default();
        if unsafe { PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) } != 0 {
            if msg.message == FLUSH {
                invalidate(msg.wParam as _);
                continue;
            }
            if !dispatch_ui(&msg) {
                unsafe {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
fn window_cases() -> Result<()> {
    let _graphics = Library::init()?;
    register(Some(procedure))?;
    let windows = Wins::new()?;
    let main = windows.main;
    ROOT.set(main);
    SURFACE.set(windows.player);
    let mut u = Ui::new(
        windows,
        Prefs::default(),
        iroh::SecretKey::generate().public(),
    );
    u.view.first = false;
    u.view.path = None;
    u.view.prefs.name = "QA".into();
    u.view.me.name = "QA".into();
    u.view.prefs.no_logs = true;
    let (engine, commands) = Background::capture_commands();
    u.tray.fixture = Some(Shell {
        accept: true,
        commands: Some(commands),
    });
    u.engine = Some(engine);
    u.animations = false;
    layout(&mut u.view)?;
    APP.with(|app| app.replace(Some(u)));
    unsafe {
        ShowWindow(main, SW_SHOW);
    }
    pump();
    let style = unsafe { GetWindowLongW(main, GWL_EXSTYLE) } as u32;
    ensure!(style & WS_EX_APPWINDOW != 0 && style & WS_EX_TOOLWINDOW == 0);
    for (step, (tray, accept)) in [
        (false, true),
        (false, true),
        (true, true),
        (true, true),
        (true, false),
        (false, true),
        (false, true),
    ]
    .into_iter()
    .enumerate()
    {
        access_ui(|u| {
            u.view.prefs.minimize_to_tray = tray;
            u.tray.fixture.as_mut().unwrap().accept = accept;
            u.view.status = Status::Online;
        });
        if step == 6 {
            unsafe {
                ShowWindow(main, SW_MINIMIZE);
            }
        } else if step % 2 == 0 {
            access_ui(|u| u.tap(Tap::Min));
        } else {
            unsafe {
                SendMessageW(main, WM_SYSCOMMAND, SC_MINIMIZE as _, 0);
            }
        }
        pump();
        let icon = tray && accept;
        let observed = access_ui(|u| {
            (
                u.tray.shown,
                u.tray.taskbar,
                u.view.status,
                u.engine.is_some(),
                u.minimized(),
            )
        });
        ensure!(
            observed == Some((icon, !icon, Status::Online, true, true)),
            "state {step}: {observed:?}"
        );
        ensure!(unsafe { IsWindowVisible(main) != 0 } != icon);
        if !icon {
            ensure!(unsafe { IsIconic(main) != 0 });
        }
        unsafe {
            if icon {
                SendMessageW(main, CALLBACK, 41, WM_LBUTTONUP as _);
            } else if step == 5 {
                PostMessageW(main, RESTORE, 0, 0);
            } else if step == 6 || step == 1 {
                ShowWindow(main, SW_RESTORE);
            } else {
                SendMessageW(main, WM_SYSCOMMAND, SC_RESTORE as _, 0);
            }
        }
        pump();
        ensure!(
            unsafe { IsIconic(main) == 0 && IsWindowVisible(main) != 0 },
            "restore {step}"
        );
        ensure!(
            access_ui(|u| {
                let rx = u.tray.fixture.as_mut().unwrap().commands.as_mut().unwrap();
                matches!(
                    rx.try_recv(),
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty)
                ) && !u.minimized()
                    && u.view.status == Status::Online
                    && u.engine.is_some()
            }) == Some(true),
            "wake {step}"
        );
    }
    // Neither placement may shut down the worker after the last peer leaves.
    for tray in [false, true] {
        access_ui(|u| {
            u.view.prefs.minimize_to_tray = tray;
            u.view.mesh.insert(
                iroh::SecretKey::generate().public(),
                crate::lan::Stage::Up(crate::net::Route::Lan, 1),
            );
            u.minimize();
        });
        pump();
        ensure!(access_ui(|u| u.engine.is_some() && u.minimized()) == Some(true));
        access_ui(|u| {
            u.view.mesh.clear();
            u.settle_tray();
        });
        ensure!(access_ui(|u| u.engine.is_some() && u.view.status == Status::Online) == Some(true));
        access_ui(Ui::resume);
        pump();
    }
    access_ui(|u| {
        u.view.prefs.minimize_to_tray = false;
        u.collapse(true);
    });
    ensure!(access_ui(|u| u.tray.shown && u.engine.is_some()) == Some(true));
    access_ui(Ui::resume);
    pump();
    animated_window_cases(main)?;
    drop(APP.with(|a| a.take()));
    ROOT.set(null_mut());
    SURFACE.set(null_mut());
    eprintln!(
        "7 placement/wake paths, active network retention, host hide, 8 layout/scale combinations"
    );
    Ok(())
}

fn current_rect(main: HWND) -> RECT {
    let mut r = RECT::default();
    assert_ne!(unsafe { GetWindowRect(main, &mut r) }, 0);
    r
}

fn pump_motion(main: HWND, change: Change) -> Result<()> {
    let start = Instant::now();
    let mut opacities = std::collections::BTreeSet::new();
    let mut moved = std::collections::BTreeSet::new();
    while access_ui(|u| u.window_motion.is_some()) == Some(true) {
        ensure!(
            start.elapsed() < Duration::from_secs(2),
            "window motion stuck {change:?}"
        );
        let mut alpha = 0;
        if unsafe { GetLayeredWindowAttributes(main, null_mut(), &mut alpha, null_mut()) } != 0 {
            opacities.insert(alpha);
            moved.insert(current_rect(main).top);
        }
        let mut msg = MSG::default();
        if unsafe { PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) } != 0 {
            if !dispatch_ui(&msg) {
                unsafe {
                    DispatchMessageW(&msg);
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    ensure!(
        opacities.len() >= 3 && moved.len() >= 2,
        "missing motion {change:?}: {opacities:?} {moved:?}"
    );
    ensure!(unsafe { GetWindowLongPtrW(main, GWL_EXSTYLE) as u32 & WS_EX_LAYERED } == 0);
    eprintln!(
        "{change:?}: {:?}, {} alpha steps, {} positions",
        start.elapsed(),
        opacities.len(),
        moved.len()
    );
    Ok(())
}

// Like User32's modal move loop, dispatch directly into the HWND procedure
// without running the application's outer message dispatcher. Hold the
// pointer still halfway through and require the timer path to keep painting.
fn drag_theme(main: HWND, dark: bool) -> Result<()> {
    let r = current_rect(main);
    access_ui(|u| u.apply_theme(dark));
    unsafe {
        SendMessageW(main, WM_ENTERSIZEMOVE, 0, 0);
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut held = std::collections::BTreeSet::new();
    let mut last = if dark { 255u32 } else { 0u32 };
    let start = Instant::now();
    let limit = if dark { 1000 } else { 2000 };
    let mut next = 0u128;
    let mut count = 0;
    while access_ui(|u| u.view.theme.moving()) == Some(true) {
        let ms = start.elapsed().as_millis();
        ensure!(ms < limit + 800, "theme stalled on move");
        let hold = ms >= limit / 3 && ms < limit * 2 / 3;
        if !hold && ms >= next {
            let x = r.left + ((ms / 18) % 12) as i32;
            unsafe {
                let mut pos = r;
                pos.left = x;
                pos.right = x + r.right - r.left;
                SendMessageW(main, WM_MOVING, 0, (&raw mut pos) as isize);
                SetWindowPos(
                    main,
                    null_mut(),
                    x,
                    r.top,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            next = ms + 18;
            count += 1;
        }
        let mut msg = MSG::default();
        if unsafe { PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) } != 0 {
            // Exercise the independent drag timer while DWM callbacks are delayed.
            if !hold || msg.message != motion::FRAME {
                unsafe {
                    DispatchMessageW(&msg);
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(2));
        }
        if let Some(Some(color)) = access_ui(|u| u.buffer.as_ref().map(Buffer::background_sample)) {
            ensure!(color != u32::MAX);
            let value = color & 255;
            ensure!(
                if dark { value <= last } else { value >= last },
                "color reversed {last} -> {value}"
            );
            last = value;
            seen.insert(value);
            if hold {
                held.insert(value);
            }
        }
    }
    unsafe {
        SendMessageW(main, WM_EXITSIZEMOVE, 0, 0);
        SetWindowPos(
            main,
            null_mut(),
            r.left,
            r.top,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    ensure!(start.elapsed().as_millis() >= limit);
    ensure!(
        seen.len() > 14 && held.len() > 4 && count > 4,
        "too few colors {} held {} moves {}",
        seen.len(),
        held.len(),
        count
    );
    eprintln!(
        "Theme dark={dark} elapsed={}ms changes={} during hold={} moves={count}",
        start.elapsed().as_millis(),
        seen.len(),
        held.len()
    );
    pump();
    ensure!(access_ui(|u| u.buffer.is_none()) == Some(true));
    Ok(())
}

fn animated_window_cases(main: HWND) -> Result<()> {
    let before = current_rect(main);
    unsafe {
        ShowWindow(main, SW_HIDE);
    }
    access_ui(|u| {
        u.animations = true;
        u.transition(Change::Launch);
    });
    unsafe {
        ShowWindow(main, SW_SHOW);
    }
    pump_motion(main, Change::Launch)?;
    pump();
    for dark in [true, false] {
        let pos = access_ui(|u| {
            let (b, _) = u
                .main
                .targets
                .iter()
                .find(|(_, tap)| *tap == Tap::Theme(dark))
                .unwrap();
            (
                px(b.0 + b.2 / 2, u.windows.scale),
                px(b.1 + b.3 / 2, u.windows.scale),
            )
        })
        .unwrap();
        let xy =
            (((before.top + pos.1) as u16 as u32) << 16) | ((before.left + pos.0) as u16 as u32);
        ensure!(unsafe { SendMessageW(main, WM_NCHITTEST, 0, xy as isize) } == HTCLIENT as isize);
        drag_theme(main, dark)?;
    }
    for tray in [true, false, true] {
        access_ui(|u| {
            u.view.prefs.minimize_to_tray = tray;
            u.minimize();
        });
        pump_motion(main, Change::Minimize)?;
        ensure!(
            access_ui(|u| u.minimized() && u.engine.is_some() && u.tray.shown == tray)
                == Some(true)
        );
        access_ui(Ui::resume);
        pump_motion(main, Change::Restore)?;
        pump();
        ensure!(access_ui(|u| !u.minimized() && u.engine.is_some()) == Some(true));
        let now = current_rect(main);
        ensure!(
            (now.left, now.top) == (before.left, before.top),
            "window drift"
        );
    }
    access_ui(Ui::minimize);
    pump();
    access_ui(Ui::resume);
    pump_motion(main, Change::Restore)?;
    ensure!(access_ui(|u| !u.minimized() && u.engine.is_some()) == Some(true));
    access_ui(Ui::quit);
    ensure!(
        access_ui(|u| matches!(
            u.tray
                .fixture
                .as_mut()
                .unwrap()
                .commands
                .as_mut()
                .unwrap()
                .try_recv(),
            Ok(Command::Exit)
        )) == Some(true)
    );
    pump_motion(main, Change::Exit)?;
    ensure!(unsafe { IsWindowVisible(main) == 0 });
    Ok(())
}

#[test]
#[ignore = "Private desktop only, no Explorer notifications or real accounts"]
fn taskbar_and_tray_private_desktop() -> Result<()> {
    super::super::preview::isolated_desktop(
        "ui::tray::tests::taskbar_and_tray_private_desktop",
        window_cases,
    )
}
