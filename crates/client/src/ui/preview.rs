use super::{canvas::*, render::Paint, state::*};
use crate::{install, model::*, net::Route, video::Format};
use anyhow::{Result, ensure};
use connect_link::{Device, Id};
use std::{ptr::null_mut, sync::Arc, time::Instant};
use windows_sys::Win32::Graphics::Gdi::*;
fn id(seed: u8) -> Id {
    iroh::SecretKey::from_bytes(&[seed; 32]).public()
}
fn peer(seed: u8, name: &str, computer: &str) -> Device {
    Device {
        id: id(seed),
        name: name.into(),
        computer: computer.into(),
    }
}
fn paint(v: &View, label: &str, kind: i32) -> Result<()> {
    let (w, h) = match kind {
        1 => v.chat.popup.size(),
        2 | 3 => {
            let entry = v
                .chat
                .entries
                .iter()
                .rev()
                .find(|e| e.from_me == (kind == 3))
                .unwrap();
            super::bubbles::measure(&mut entry.text.clone(), 1.)
        }
        _ if v.first => (FIRST_W, FIRST_H),
        _ => (v.width, v.height),
    };
    let mut touch = Touch::default();
    let raw = unsafe {
        let dc = CreateCompatibleDC(null_mut());
        let mut info = BITMAPINFO::default();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        };
        let mut bits = null_mut();
        let bmp = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        ensure!(!bmp.is_null());
        let prev = SelectObject(dc, bmp);
        {
            let c = Canvas::new(dc, 1.).unwrap();
            let mut p = Paint {
                c: &c,
                t: &mut touch,
                v,
            };
            match kind {
                1 => {
                    p.chat(v.chat.popup);
                }
                2 | 3 => {
                    let entry = v
                        .chat
                        .entries
                        .iter()
                        .rev()
                        .find(|e| e.from_me == (kind == 3))
                        .unwrap();
                    p.toast(&entry.text, entry.from_me, w, h);
                }
                _ => p.main(),
            }
        }
        GdiFlush();
        let data = std::slice::from_raw_parts(bits as *const u8, (4 * w * h) as usize).to_vec();
        SelectObject(dc, prev);
        DeleteObject(bmp);
        DeleteDC(dc);
        data
    };
    for (r, t) in &touch.targets {
        ensure!(
            r.0 >= 0 && r.1 >= 0 && r.0 + r.2 <= w && r.1 + r.3 <= h,
            "target {t:?} out of bounds {r:?}"
        );
    }
    let rgb = raw
        .chunks_exact(4)
        .flat_map(|p| [p[2], p[1], p[0]])
        .collect::<Vec<_>>();
    let mut dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../build/shots");
    if std::env::var_os("CONNECT_QA_NEARBY_PREVIEW").is_some(){
        if !matches!(label,"nearby42"|"incoming42"|"small42"|"nearby-dark42"){return Ok(());}
        dir=std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../build/tmp");
    }
    std::fs::create_dir_all(&dir)?;
    let f = std::fs::File::create(dir.join(format!("{label}.png")))?;
    let mut enc = png::Encoder::new(f, w as u32, h as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header()?.write_image_data(&rgb)?;
    Ok(())
}
#[test]
#[ignore = "Render node settings in a memory canvas without starting a network client"]
fn preview_node_policy() -> Result<()> {
    use super::policy::Setting;
    use connect_link::{NodePolicy, PolicyResult};
    let _library = Library::init()?;
    let mut v = View::new(Prefs::default(), id(1));
    v.first = false;
    v.me = peer(1, "工作室", "STUDIO");
    v.prefs.name = v.me.name.clone();
    v.path = None;
    v.status = Status::Online;
    v.roster.admin = true;
    v.roster.allowed = true;
    v.roster.leases.insert(v.me.id, 7);
    v.ping = Some(18);
    paint(&v, "node-home", 0)?;
    v.page = Page::Settings;
    paint(&v, "node-general", 0)?;
    v.modal = Some(Modal::NodeSettings);
    let read = v.policy.begin(false).unwrap();
    let current = NodePolicy { allow_join: true, relay: true, rendezvous: true, reports: false };
    v.policy.complete(read.ticket, Some((current, PolicyResult::Read)));
    v.policy.toggle(Setting::Join);
    paint(&v, "node-settings", 0)?;
    v.theme = super::theme::Theme::new(true);
    v.width = MIN_W;
    v.height = MIN_H;
    let save = v.policy.begin(true).unwrap();
    v.policy.complete(save.ticket, Some((current, PolicyResult::Conflict)));
    paint(&v, "node-settings-dark", 0)
}
#[test]
#[ignore = "Render generated device names in a memory canvas"]
fn preview_members() -> Result<()> {
    let _library = Library::init()?;
    let mut v = View::new(Prefs::default(), id(1));
    v.first = false;
    v.me = peer(1, "本机", "STUDIO");
    // Preview images may be published. Never render the current working directory.
    v.path = None;
    v.prefs.name = v.me.name.clone();
    v.status = Status::Online;
    v.roster.admin = true;
    v.roster.allowed = true;
    v.roster.leases.insert(v.me.id, 7);
    let live = peer(5, "小鱼", "LAPTOP-CHEN");
    v.roster.leases.insert(live.id, 19);
    v.roster.peers.push(live);
    for n in 8..=13 {
        let member = connect_link::Member {
            id: id(n),
            host: Some(n),
            device: (n != 10).then(|| {
                peer(
                    n,
                    if n == 8 { "风渡" } else { "小鱼" },
                    if n == 8 {
                        "DESKTOP-BLUE"
                    } else {
                        "NOTEBOOK-WITH-A-LONG-NAME-TO-TRUNCATE"
                    },
                )
            }),
        };
        v.roster.offline.push(member.id);
        v.roster.offline_details.push(member);
    }
    ensure!(v.roster.valid_members(v.me.id));
    paint(&v, "day38", 0)?;
    v.theme = super::theme::Theme::new(true);
    paint(&v, "night38", 0)?;
    v.page = Page::Settings;
    paint(&v, "night38-general", 0)?;
    v.modal = Some(Modal::Members);
    paint(&v, "night38-members", 0)?;
    v.modal = None;
    v.theme = super::theme::Theme::new(false);
    paint(&v, "general38", 0)?;
    v.modal = Some(Modal::Members);
    paint(&v, "members37", 0)?;
    v.width = MIN_W;
    v.height = MIN_H;
    paint(&v, "members37-small", 0)?;
    v.page_no = 1;
    paint(&v, "members37-next", 0)?;
    v.modal = Some(Modal::ConfirmForget(v.roster.member(id(8)).unwrap()));
    paint(&v, "members37-confirm", 0)?;
    v.modal = None;
    v.offset = v.limit();
    paint(&v, "general38-small", 0)?;
    Ok(())
}
#[test]
#[ignore = "Render isolated samples, never capture the desktop"]
fn preview_pages() -> Result<()> {
    let _library = Library::init()?;
    let mut v = View::new(Prefs::default(), id(1));
    v.me = peer(1, "鹿鸣", "STUDIO-PC");
    v.prefs.name = v.me.name.clone();
    v.path = Some("D:\\ConnectOpenData".into());
    paint(&v, "start", 0)?;
    v.first = false;
    v.status = Status::Online;
    v.roster.admin = true;
    v.roster.allowed = true;
    v.roster.leases.insert(v.me.id, 7);
    v.ping = Some(18);
    paint(&v, "empty", 0)?;
    v.logs = LogState::Ready;
    let p = peer(3, "小鱼", "LAPTOP-CHEN");
    v.roster.peers.push(p.clone());
    v.roster.leases.insert(p.id, 12);
    v.mesh.insert(p.id, crate::lan::Stage::Up(Route::V6, 32));
    paint(&v, "friends", 0)?;
    let one = peer(9, "风铃", "DESKTOP-01");
    v.roster.peers.push(one.clone());
    v.roster.leases.insert(one.id, 21);
    v.delays.insert(one.id, Some((Route::Relay, 58)));
    paint(&v, "links", 0)?;
    v.logs = LogState::Sent;
    paint(&v, "uploaded", 0)?;
    v.logs = LogState::Ready;
    v.roster.peers.pop();
    v.roster.leases.remove(&one.id);
    v.delays.clear();
    v.roster.pending.push(peer(2, "风渡", "DESKTOP-2026"));
    v.mode = "2560 × 1440    ·    144 Hz    ·    125% 缩放    ·    SDR".into();
    v.driver = true;
    v.flip = true;
    paint(&v, "home", 0)?;
    v.width = MIN_W;
    v.height = MIN_H;
    paint(&v, "compact", 0)?;
    v.width = W;
    v.height = H;
    v.modal = Some(Modal::Upgrade);
    paint(&v, "update", 0)?;
    v.update.failure = Some(install::UpdateFailure {
        stage: install::UpdateStage::Backup,
        win32: 32,
    });
    paint(&v, "update-error", 0)?;
    v.update.failure = None;
    v.modal = Some(Modal::Connect(p.clone()));
    paint(&v, "connect", 0)?;
    v.nearby=true;
    paint(&v,"nearby42",0)?;
    v.width=MIN_W;v.height=MIN_H;
    paint(&v,"small42",0)?;
    v.width=W;v.height=H;
    v.nearby=false;
    v.modal = None;
    v.page = Page::Settings;
    for (j, label) in ["settings", "video", "sound", "input", "access", "about"]
        .into_iter()
        .enumerate()
    {
        v.show_tab(j);
        paint(&v, label, 0)?;
        v.width = MIN_W;
        v.height = MIN_H;
        v.offset = v.limit();
        paint(&v, &format!("small-{label}"), 0)?;
        v.width = W;
        v.height = H;
        v.offset = 0;
    }
    v.page = Page::Home;
    let link = Handle {
        id: 1,
        peer: p,
        hosting: true,
        incoming: true,
        tx: tokio::sync::mpsc::channel(1).0,
        guard: Arc::new(Default::default()),
    };
    v.session = Some(Session {
        link,
        phase: Phase::Ringing,
        metrics: Default::default(),
        access: v.prefs.access,
        since: Instant::now(),
    });
    paint(&v, "call", 0)?;
    v.session.as_ref().unwrap().link.guard.nearby_requested.store(true,std::sync::atomic::Ordering::Release);
    v.nearby=true;
    paint(&v,"incoming42",0)?;
    v.nearby=false;
    let m = Metrics {
        pad_status: 0,
        delivery: None,
        audio: SoundMetrics {
            mode: "send",
            io_active: 100,
            ok: 200,
            ..Default::default()
        },
        route: Route::V4,
        rtt: 22,
        loss: 2,
        kbps: 27600,
        format: Some(Format {
            width: 2560,
            height: 1440,
            fps: 90,
            kbps: 30000,
            encoding: 1,
            engine: 1,
        }),
        encode_us: 3100,
        decode_us: 1740,
        hardware: true,
        hdr: false,
        pads: 2,
        effect: true,
        fps: 89,
    };
    let s = v.session.as_mut().unwrap();
    s.phase = Phase::Running;
    s.metrics = m;
    s.access.pads = true;
    paint(&v, "playing", 0)?;
    v.width = MIN_W;
    v.height = MIN_H;
    paint(&v, "small-live", 0)?;
    v.width = W;
    v.height = H;
    for (i, msg) in [
        "画面看得到吗？",
        "看到了！声音和画面都很清楚。",
        "我把手柄接上了，可以一起玩了。",
        "好，我来开一局。",
        "这次换我开车，等我一下。",
    ]
    .into_iter()
    .enumerate()
    {
        v.chat.push(msg.into(), i % 2 == 1);
        v.chat.entries.back_mut().unwrap().time = "19:38".into();
    }
    v.chat.open = true;
    v.chat.typing = true;
    paint(&v, "chat", 1)?;
    v.chat.typing = false;
    paint(&v, "toast", 2)?;
    paint(&v, "toast-self", 3)?;
    v.chat.popup = Popup::Quick;
    paint(&v, "quick-host", 1)?;
    let s = v.session.as_mut().unwrap();
    s.link.hosting = false;
    s.access.mouse = true;
    v.page = Page::Settings;
    paint(&v, "quick", 1)?;
    v.chat.popup = Popup::Disconnect;
    paint(&v, "disconnect", 1)?;
    Ok(())
}

#[test]
#[ignore = "Offscreen repeated settings redraw benchmark"]
fn measure_motion() -> Result<()> {
    let _library = Library::init()?;
    let mut v = View::new(
        Prefs {
            name: "设备".into(),
            ..Default::default()
        },
        id(2),
    );
    v.page = Page::Settings;
    v.show_tab(3);
    let mut touch = Touch::default();
    unsafe {
        let desktop = GetDC(null_mut());
        let dc = CreateCompatibleDC(desktop);
        let mut info = BITMAPINFO::default();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: 1125,
            biHeight: -763,
            biBitCount: 32,
            biPlanes: 1,
            biCompression: BI_RGB,
            ..Default::default()
        };
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        ensure!(!bitmap.is_null());
        let prev = SelectObject(dc, bitmap);
        for cache in [false, true] {
            let stored = cache.then(|| Canvas::new(dc, 1.25).unwrap());
            let mut latencies = Vec::new();
            for i in 0..90 {
                let start = Instant::now();
                v.theme.level = i as f32 / 89.;
                let temporary = (!cache).then(|| Canvas::new(dc, 1.25).unwrap());
                let c = temporary.as_ref().or(stored.as_ref()).unwrap();
                touch.action = Some((
                    Tap::Scale(100),
                    start - std::time::Duration::from_millis(i * 4 % 170),
                ));
                Paint {
                    c,
                    t: &mut touch,
                    v: &v,
                }
                .main();
                drop(temporary);
                GdiFlush();
                if i >= 10 {
                    latencies.push(start.elapsed().as_micros());
                }
            }
            latencies.sort_unstable();
            eprintln!(
                "125% settings theme draw cache={cache} median={}us p95={}us",
                latencies[40], latencies[76]
            );
        }
        SelectObject(dc, prev);
        DeleteObject(bitmap);
        DeleteDC(dc);
        ReleaseDC(null_mut(), desktop);
    }
    Ok(())
}

#[test]
#[ignore = "Native overlay integration on a private non-interactive desktop"]
fn isolated_popups() -> Result<()> {
    popup_desktop(true)
}
#[test]
#[ignore = "Private desktop, synthetic shortcut messages while a live session owns the chord"]
fn isolated_panel_routing() -> Result<()> {
    popup_desktop(false)
}
fn popup_desktop(check_registration: bool) -> Result<()> {
    let case = if check_registration {
        "ui::preview::isolated_popups"
    } else {
        "ui::preview::isolated_panel_routing"
    };
    isolated_desktop(case, move || run_popups(check_registration))
}
pub(super) fn isolated_desktop(
    test: &'static str,
    run: impl FnOnce() -> Result<()> + Send + 'static,
) -> Result<()> {
    use std::ptr::null;
    use std::{
        os::windows::process::CommandExt,
        process::{Command, Stdio},
    };
    use windows_sys::Win32::System::StationsAndDesktops::*;
    // Process-wide Windows services initialized by a previous network test
    // can outlive its desktop. Start with the same cold UI-first lifetime as
    // the actual client and create the real loopback pair inside it.
    const CHILD: &str = "CONNECT_DESKTOP_QA_CHILD";
    if std::env::var(CHILD).as_deref() != Ok(test) {
        let mut child = Command::new(std::env::current_exe()?)
            .args([
                test,
                "--exact",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, test)
            .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let start = Instant::now();
        while child.try_wait()?.is_none() {
            let limit = if test == "ui::preview::isolated_gpu_sessions" { 360 } else { 55 };
            if start.elapsed().as_secs() >= limit {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!("isolated desktop did not shut down");
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let result = child.wait_with_output()?;
        let report = String::from_utf8_lossy(&result.stdout);
        ensure!(
            result.status.success() && report.contains("1 passed; 0 failed"),
            "{report}"
        );
        return Ok(());
    }
    let name = utf16(&format!("ConnectPrivateTest-{}", std::process::id()));
    let desktop = unsafe { CreateDesktopW(name.as_ptr(), null(), null(), 0, 0x1ff, null()) };
    ensure!(!desktop.is_null());
    let number = desktop as usize;
    let result = std::thread::spawn(move || -> Result<()> {
        ensure!(unsafe { SetThreadDesktop(number as HDESK) } != 0);
        run()
    })
    .join();
    unsafe {
        CloseDesktop(desktop);
    }
    result.unwrap()
}

#[test]
#[ignore = "Windowed QUIC, synthetic GPU motion only, private Win32 desktop"]
fn isolated_gpu_sessions() -> Result<()> {
    use std::time::Duration;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    isolated_desktop("ui::preview::isolated_gpu_sessions", || {
        // A visible HWND on an inactive test desktop exercises DXGI flip
        // presentation. Do not activate that desktop, capture it or send input.
        let window = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                utf16("STATIC").as_ptr(),
                utf16("Connect GPU test").as_ptr(),
                WS_POPUP | WS_VISIBLE,
                0, 0, 2560, 1440,
                null_mut(), null_mut(), null_mut(), std::ptr::null(),
            )
        };
        ensure!(!window.is_null(), "{}", std::io::Error::last_os_error());
        let id = window as isize;
        let worker = std::thread::spawn(move || -> Result<()> {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .enable_all()
                .build()?;
            rt.block_on(async {
                use crate::media::lab::repeat_sessions;
                repeat_sessions(id, 100, Duration::ZERO).await?;
                repeat_sessions(id, 1, Duration::from_secs(180)).await?;
                repeat_sessions(id, 10, Duration::ZERO).await
            })
        });
        // D3D can synchronously query the window from the decoder thread.
        // Keep the owner thread servicing those messages even at shutdown.
        unsafe {
            let mut msg = MSG::default();
            while !worker.is_finished() {
                while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                MsgWaitForMultipleObjectsEx(0, std::ptr::null(), 20, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            }
            DestroyWindow(window);
        }
        worker.join().unwrap()
    })
}

fn run_popups(check_registration: bool) -> Result<()> {
    use super::{platform::*, *};
    use std::time::Duration;
    fn pump(ms: u64) -> usize {
        let start = Instant::now();
        let mut frames = 0;
        while start.elapsed() < Duration::from_millis(ms) {
            let mut msg = MSG::default();
            if unsafe { PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) } != 0 {
                if msg.message == motion::FRAME {
                    frames += 1;
                }
                if msg.message == FLUSH {
                    invalidate(msg.wParam as HWND);
                    continue;
                }
                if dispatch_ui(&msg) {
                    continue;
                }
                unsafe {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        frames
    }
    // Match the desktop client's OLE apartment on the UI thread before
    // GDI+, EDIT, TSF or any worker-thread WinRT activity is initialized.
    let _apartment = Apartment::enter()?;
    let _graphics = Library::init()?;
    register(Some(procedure))?;
    let mut win = Wins::new()?;
    win.ensure_line()?;
    let (main, chat, line) = (win.main, win.chat, win.line);
    ROOT.set(main);
    SURFACE.set(win.player);
    let mut ui = Ui::new(
        win,
        Prefs {
            name: "测试".into(),
            no_logs: true,
            ..Default::default()
        },
        id(2),
    );
    ui.view.first = false;
    ui.view.status = Status::Online;
    ui.animations = true;
    let (tx, mut rx) = tokio::sync::mpsc::channel(128);
    let link = Handle {
        id: 58,
        peer: peer(4, "朋友", "TEST-PC"),
        hosting: false,
        incoming: true,
        tx,
        guard: Default::default(),
    };
    let guard = link.guard.clone();
    // This fixture bypasses the network handshake and starts mid-stream.
    guard.input_ready.store(true, Ordering::Release);
    ui.view.session = Some(Session {
        link,
        phase: Phase::Running,
        metrics: Default::default(),
        access: ui.view.prefs.access,
        since: Instant::now(),
    });
    APP.with(|a| a.replace(Some(ui)));
    focus(main);
    pump(120);
    let network_pair = if check_registration {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()?;
        let link = runtime.block_on(crate::media::lab::game_pair(crate::net::MEDIA3, 0))?;
        Some((runtime, link))
    } else {
        None
    };
    // Simulate Explorer on a private desktop without installing an icon in
    // the user's notification area. Direct delivery never visits GetMessage.
    for (i, message) in [
        WM_LBUTTONUP,
        WM_LBUTTONDBLCLK,
        WM_USER,
        WM_USER + 1,
        (41 << 16) | WM_LBUTTONUP,
        0,
        WM_LBUTTONUP,
    ]
    .into_iter()
    .enumerate()
    {
        access_ui(|u| u.tray.shown = true);
        unsafe {
            ShowWindow(main, SW_HIDE);
            if message == 0 {
                PostMessageW(main, tray::RESTORE, 0, 0);
            } else if i == 6 {
                PostMessageW(main, tray::CALLBACK, 41, message as isize);
            } else {
                SendMessageW(main, tray::CALLBACK, 41, message as isize);
            }
        }
        pump(85);
        ensure!(unsafe { IsWindowVisible(main) != 0 && IsIconic(main) == 0 });
        ensure!(access_ui(|u| !u.tray.shown) == Some(true));
    }
    eprintln!("Tray activation 7/7: sent, posted, mouse, keyboard and second launch");
    // Register against the actual Windows API on this private desktop. The
    // test never sends input to the user's desktop or changes system hotkeys.
    if check_registration {
        let registered = access_ui(|u| {
            u.windows.host = true;
            u.windows.hotkeys(true, false);
            let ok = u.windows.ctrl_hotkey;
            u.windows.host = false;
            ok
        })
        .unwrap();
        eprintln!("Ctrl+Enter registered on the host={registered}");
        ensure!(registered);
    }
    let shortcut = |key: i32| {
        unsafe {
            PostMessageW(main, WM_HOTKEY, key as usize, 0);
        }
        pump(210)
    };
    let received = |n: usize| {
        access_ui(|u| u.event(Event::Chat(58, format!("消息 {n}"))));
    };
    for active in [true, false] {
        access_ui(|u| u.event(Event::Typing(58, active)));
        ensure!(access_ui(|u| !u.view.chat.open && u.view.chat.typing == active).unwrap());
    }
    for n in 1..=8 {
        received(n);
        pump(18);
    }
    let n = pump(250);
    let stack = access_ui(|u| u.bubbles.snapshot()).unwrap();
    ensure!(access_ui(|u| !u.view.chat.open).unwrap());
    ensure!(unsafe { IsWindowVisible(chat) == 0 && IsWindowVisible(line) == 0 });
    eprintln!("stack {:?} last animation frames {n}", stack);
    ensure!(
        stack.len() == 5
            && stack[0].0 == "消息 8"
            && stack[4].0 == "消息 4"
            && stack[..4].iter().all(|v| v.1 == 0)
            && stack[4].1 > 0
            && stack.iter().all(|v| v.2 == 255)
    );
    ensure!(access_ui(|u| u.bubbles.ignores_clicks()).unwrap());
    ensure!(unsafe { GetForegroundWindow() } != chat);
    let frames = shortcut(CHAT_KEY);
    ensure!(guard.shield.load(Ordering::Acquire) && unsafe { IsWindowVisible(line) } != 0);
    ensure!(
        access_ui(|u| u.view.chat.entries.len() == 8 && u.bubbles.snapshot().is_empty()).unwrap()
    );
    platform::text(line, "在吗");
    unsafe {
        PostMessageW(
            line,
            WM_KEYUP,
            VK_RETURN as usize,
            (3 << 30u32) as u32 as isize,
        );
        PostMessageW(line, WM_KEYDOWN, VK_RETURN as usize, 1);
        PostMessageW(line, WM_KEYDOWN, VK_RETURN as usize, (1 << 30) | 1);
        PostMessageW(
            line,
            WM_KEYUP,
            VK_RETURN as usize,
            (3 << 30u32) as u32 as isize,
        );
    }
    pump(45);
    let mut sent = 0;
    while let Ok(a) = rx.try_recv() {
        if let Action::Chat(s) = a {
            ensure!(s == "在吗");
            sent += 1;
        }
    }
    ensure!(sent == 1, "chat delivery");
    ensure!(
        access_ui(|u| u.bubbles.snapshot().is_empty()
            && u.view
                .chat
                .entries
                .back()
                .is_some_and(|e| e.from_me && e.text == "在吗"))
        .unwrap()
    );
    shortcut(CHAT_KEY);
    ensure!(
        access_ui(|u| !u.view.chat.open
            && u.bubbles.newest_is_mine()
            && u.bubbles.snapshot()[0].0 == "在吗")
        .unwrap(),
        "missing local echo"
    );
    shortcut(CHAT_KEY);
    ensure!(access_ui(|u| u.bubbles.snapshot().is_empty()).unwrap());
    platform::text(line, "未发送");
    // Exercise the fallback when another program owns the system chord.
    // SetKeyboardState affects only this thread's private input queue.
    access_ui(|u| u.windows.hotkeys(false, false));
    let local_key = |key: u16, ctrl: bool, alt: bool, down: bool, repeat: bool| {
        let mut state = [0u8; 256];
        state[VK_CONTROL as usize] = if ctrl { 128 } else { 0 };
        state[VK_MENU as usize] = if alt { 128 } else { 0 };
        unsafe {
            assert_ne!(SetKeyboardState(state.as_ptr()), 0);
        }
        let handled = dispatch_ui(&MSG {
            hwnd: if unsafe { IsWindowVisible(line) } != 0 {
                line
            } else {
                main
            },
            message: if down { WM_KEYDOWN } else { WM_KEYUP },
            wParam: key as usize,
            lParam: if repeat { (1 << 30) | 1 } else { 1 },
            ..Default::default()
        });
        state.fill(0);
        unsafe {
            assert_ne!(SetKeyboardState(state.as_ptr()), 0);
        }
        handled
    };
    let mut timing = Vec::new();
    for _ in 0..12 {
        let open = access_ui(|u| u.view.chat.open).unwrap();
        let start = Instant::now();
        ensure!(local_key(VK_RETURN, true, false, true, false));
        timing.push(start.elapsed().as_micros());
        ensure!(local_key(VK_RETURN, false, false, true, true));
        ensure!(local_key(VK_RETURN, false, false, false, false));
        ensure!(access_ui(|u| u.view.chat.open != open).unwrap());
    }
    timing.sort_unstable();
    eprintln!(
        "Ctrl+Enter fallback 12/12 transitions CPU wall time median {}us max {}us",
        timing[6], timing[11]
    );
    local_key(VK_SPACE, true, false, true, false);
    local_key(VK_MENU, true, true, true, false);
    ensure!(access_ui(|u| u.view.chat.chatting()).unwrap());
    ensure!(
        read_text(line) == "未发送",
        "toggle must preserve the draft"
    );
    while let Ok(a) = rx.try_recv() {
        ensure!(
            !matches!(a, Action::Chat(_) | Action::Input(_, Input::Key { .. })),
            "shortcut leaked into game or sent draft"
        );
    }
    let quick = access_ui(|u| u.windows.quick).unwrap();
    let player = access_ui(|u| u.windows.player).unwrap();
    shortcut(QUICK_KEY);
    ensure!(
        access_ui(|u| u.bubbles.snapshot().is_empty()).unwrap(),
        "sent notice resurrected"
    );
    ensure!(unsafe {
        IsWindowVisible(line) != 0 && IsWindowVisible(quick) != 0 && GetFocus() == line
    });
    ensure!(read_text(line) == "未发送" && guard.shield.load(Ordering::Acquire));
    let mut c = RECT::default();
    let mut q = RECT::default();
    unsafe {
        GetWindowRect(chat, &mut c);
        GetWindowRect(quick, &mut q);
    }
    ensure!(q.right <= c.left || q.bottom <= c.top, "panels overlap");
    let (scale, targets) = access_ui(|u| (u.windows.overlay, u.quick.targets.clone())).unwrap();
    let click = |tap: Tap| {
        let hwnd = if tap == Tap::CloseChat { chat } else { quick };
        let rect = access_ui(|u| {
            u.touch(hwnd)
                .targets
                .iter()
                .find(|(_, t)| *t == tap)
                .map(|p| p.0)
        })
        .flatten()
        .unwrap();
        let pos = px(rect.0 + rect.2 / 2, scale) + (px(rect.1 + rect.3 / 2, scale) << 16);
        unsafe {
            PostMessageW(hwnd, WM_LBUTTONDOWN, 1, pos as isize);
            PostMessageW(hwnd, WM_LBUTTONUP, 0, pos as isize);
        }
        pump(190);
    };
    ensure!(targets.iter().any(|(_, t)| *t == Tap::Pointer));
    for &rate in crate::quality::RATES {
        ensure!(targets.iter().any(|(_, t)| *t == Tap::Rate(rate)));
    }
    click(Tap::Pointer);
    ensure!(!access_ui(|u| u.player.relative).unwrap());
    let isolated = || -> Result<()> {
        ensure!(
            guard.shield.load(Ordering::Acquire) && !guard.viewer_focused.load(Ordering::Acquire)
        );
        for m in [WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_LBUTTONUP] {
            dispatch_ui(&MSG {
                hwnd: player,
                message: m,
                wParam: 120 << 16,
                lParam: 177 + (128 << 16),
                ..Default::default()
            });
        }
        Ok(())
    };
    isolated()?;
    shortcut(CHAT_KEY);
    ensure!(unsafe { IsWindowVisible(line) == 0 && IsWindowVisible(quick) != 0 });
    isolated()?;
    shortcut(CHAT_KEY);
    shortcut(QUICK_KEY);
    ensure!(unsafe { IsWindowVisible(line) != 0 && IsWindowVisible(quick) == 0 });
    isolated()?;
    // The previous close legitimately sent a stop for the old composition.
    // Start measuring just the new editing interval.
    while let Ok(a) = rx.try_recv() {
        ensure!(!matches!(
            a,
            Action::Chat(_) | Action::Input(..) | Action::PauseControl(false)
        ));
    }
    platform::text(line, "更新草稿");
    pump(60);
    access_ui(|u| u.event(Event::Typing(58, true)));
    ensure!(access_ui(|u| u.view.chat.typing).unwrap());
    platform::text(line, "");
    pump(60);
    ensure!(access_ui(|u| u.typing_until.is_some()).unwrap());
    platform::text(line, "继续输入");
    pump(750);
    let mut on = 0;
    while let Ok(a) = rx.try_recv() {
        match a {
            Action::Typing(true) => on += 1,
            Action::Typing(false) => anyhow::bail!("premature composing stop"),
            Action::Chat(_) | Action::Input(..) | Action::PauseControl(false) => {
                anyhow::bail!("input escaped")
            }
            _ => {}
        }
    }
    ensure!(on >= 2, "no typing renewal");
    platform::text(line, "");
    pump(710);
    let mut typing = [false, true];
    while let Ok(a) = rx.try_recv() {
        if let Action::Typing(on) = a {
            typing[on as usize] = true;
        }
        ensure!(
            !matches!(
                a,
                Action::Chat(_) | Action::Input(..) | Action::PauseControl(false)
            ),
            "mouse or text leaked"
        );
    }
    ensure!(typing == [true, true], "typing signal {typing:?}");
    eprintln!("Both panels, independent toggles, real focus, draft, typing, local-only mouse OK");
    shortcut(DISCONNECT_KEY);
    ensure!(!guard.stopped());
    click(Tap::CloseChat);
    ensure!(!guard.stopped() && !guard.shield.load(Ordering::Acquire));
    // Same HWND for chat and disconnect. Only the former can admit a
    // pointer. Exercise both roles on the private Windows desktop.
    let game = create("STATIC", "Connect isolated game", WS_POPUP, 0, null_mut())?;
    let activate = |hwnd| unsafe {
        SetWindowPos(hwnd, HWND_TOP, 0, 0, 160, 120, SWP_SHOWWINDOW);
        SetActiveWindow(hwnd);
        SetFocus(hwnd);
        pump(30);
    };
    activate(game);
    ensure!(unsafe { GetActiveWindow() == game && GetFocus() == game });
    access_ui(|u| {
        u.view.session.as_mut().unwrap().link.hosting = true;
        u.windows.host = true;
    });
    use crate::input::{self, Focus};
    let allowed = |chat_visible: bool, quick_visible: bool| -> Result<()> {
        eprintln!(
            "Host overlay expected chat={chat_visible} quick={quick_visible}, actual {:?}",
            access_ui(|u| (
                u.view.chat.chatting(),
                u.view.chat.quick(),
                u.view.note.clone(),
                u.host_edit.is_some(),
                unsafe { GetActiveWindow() == chat },
                unsafe { GetForegroundWindow() == chat }
            ))
        );
        ensure!(!guard.shield.load(Ordering::Acquire));
        ensure!(guard.permits_pointer(chat as isize) == chat_visible);
        ensure!(guard.permits_pointer(quick as isize) == quick_visible);
        ensure!(!guard.permits_pointer(main as isize) && !guard.permits_pointer(0));
        let active = unsafe { GetActiveWindow() };
        let foreground = unsafe { GetForegroundWindow() };
        if chat_visible {
            ensure!(
                active == game
                    && (foreground.is_null() || foreground == game)
                    && unsafe { GetFocus() == game },
                "host chat stole the game focus"
            );
            ensure!(
                unsafe { IsWindowVisible(line) == 0 },
                "native IME active on host"
            );
            let style = unsafe { GetWindowLongPtrW(chat, GWL_EXSTYLE) } as u32;
            let mask = WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_LAYERED;
            ensure!(style & mask == mask);
            let mut affinity = 0;
            ensure!(
                unsafe { GetWindowDisplayAffinity(chat, &mut affinity) != 0 }
                    && matches!(affinity, WDA_EXCLUDEFROMCAPTURE | WDA_MONITOR)
            );
        }
        ensure!(
            input::focus_at(&guard, main) == Focus::Blocked,
            "main window unlocked"
        );
        ensure!(
            input::focus_at(&guard, if chat_visible { chat } else { quick }) == Focus::PointerOnly
        );
        ensure!(foreground != chat || !chat_visible);
        eprintln!(
            "Private desktop foreground available={} focus={:?}",
            !foreground.is_null(),
            input::focus(&guard)
        );
        Ok(())
    };
    let mut guest = input::Injector::default();
    guest.simulate = true;
    let access = access_ui(|u| u.view.session.as_ref().unwrap().access).unwrap();
    let guest_event = |g: &mut input::Injector, ev: Input| {
        // Our mock runs in the same process; a real game has a foreign window.
        let focus = input::focus_at(&guard, null_mut());
        assert_eq!(focus, Focus::Desktop);
        assert!(g.inject(ev, access, focus));
    };
    let walking = |down| Input::Key {
        vk: b'W',
        scan: 0x11,
        extended: false,
        down,
    };
    guest_event(&mut guest, walking(true));
    shortcut(CHAT_KEY);
    allowed(true, false)?;
    ensure!(guest.held());
    let type_pinyin = |s: &str| {
        for c in s.bytes() {
            assert!(host_chat::test_press(c.to_ascii_uppercase().into(), false));
            assert!(!host_chat::test_press(VK_RETURN, true));
        }
    };
    let wait_until = |ok: fn(&Ui) -> bool| {
        for _ in 0..150 {
            if access_ui(|u| ok(u)) == Some(true) {
                return true;
            }
            pump(20);
        }
        false
    };
    while rx.try_recv().is_ok() {}
    type_pinyin("nihao");
    for _ in 0..128 {
        guest_event(&mut guest, Input::Delta(3, -2));
        guest_event(&mut guest, Input::Button(0, true));
        guest_event(&mut guest, Input::Button(0, false));
        ensure!(guest.held());
    }
    ensure!(
        wait_until(|u| u.view.chat.draft.words.first().is_some_and(|w| w == "你好")),
        "Windows pinyin didn't resolve nihao"
    );
    shortcut(QUICK_KEY);
    allowed(true, true)?;
    ensure!(access_ui(|u| u.view.chat.draft.spelling == "nihao") == Some(true));
    let other = create("STATIC", "Isolated switch target", WS_POPUP, 0, null_mut())?;
    activate(other);
    access_ui(|u| u.sync_host_edit());
    ensure!(!host_chat::test_press(VK_X, false));
    ensure!(
        access_ui(|u| u.view.chat.draft.paused && u.view.chat.draft.spelling == "nihao")
            == Some(true)
    );
    activate(game);
    unsafe {
        DestroyWindow(other);
    }
    ensure!(host_chat::test_press(VK_SPACE, false));
    type_pinyin("ceshi");
    ensure!(host_chat::test_press(VK_SPACE, false));
    ensure!(host_chat::test_press(VK_RETURN, false));
    ensure!(
        wait_until(|u| !u.view.chat.draft.writing()),
        "deferred pinyin didn't send"
    );
    let mut sent = vec![];
    while let Ok(a) = rx.try_recv() {
        match a {
            Action::Chat(text) => sent.push(text),
            Action::PauseControl(true) | Action::Input(..) => {
                anyhow::bail!("host chat interrupted remote control")
            }
            _ => {}
        }
    }
    ensure!(sent == ["你好测试"], "unexpected committed text");
    if let Some((runtime, (_, _, source, dest, _))) = &network_pair {
        let text = sent[0].as_bytes();
        runtime.block_on(async {
            source.send_datagram(text.to_vec().into())?;
            let received =
                tokio::time::timeout(Duration::from_secs(2), dest.read_datagram()).await??;
            ensure!(&received[..] == text);
            anyhow::Ok(())
        })?;
    }
    allowed(true, true)?;
    guest_event(&mut guest, walking(false));
    ensure!(!guest.held() && guest.simulated.len() == 386);
    eprintln!(
        "Host + guest focus, Windows pinyin, 386 game inputs, focus switch, deferred space and enter OK"
    );
    shortcut(CHAT_KEY);
    ensure!(!host_chat::test_press(VK_X, false));
    allowed(false, true)?;
    shortcut(DISCONNECT_KEY);
    ensure!(guard.shield.load(Ordering::Acquire) && input::focus(&guard) == Focus::Blocked);
    ensure!(!guard.permits_pointer(chat as isize) && !guard.permits_pointer(quick as isize));
    shortcut(QUICK_KEY);
    allowed(false, true)?;
    shortcut(QUICK_KEY);
    ensure!(!guard.permits_pointer(quick as isize) && !guard.shield.load(Ordering::Acquire));
    unsafe {
        DestroyWindow(game);
    }
    access_ui(|u| {
        u.view.session.as_mut().unwrap().link.hosting = false;
        u.windows.host = false;
    });
    eprintln!("Host chat, quick, both retain pointer, disconnect locked, close clears exceptions");
    received(9);
    pump(1100);
    received(10);
    pump(4100);
    let live = access_ui(|u| u.bubbles.snapshot()).unwrap();
    ensure!(
        live.len() == 1 && live[0].0 == "消息 10",
        "independent expiry {live:?}"
    );
    pump(1100);
    ensure!(access_ui(|u| u.bubbles.snapshot().is_empty()).unwrap());
    ensure!(pump(130) == 0, "animation failed to settle");
    received(11);
    pump(240);
    let fresh = access_ui(|u| u.bubbles.snapshot()).unwrap();
    ensure!(fresh.len() == 1 && fresh[0].0 == "消息 11" && fresh[0].1 == 0);
    access_ui(|u| u.animations = false);
    for n in 12..=40 {
        received(n);
    }
    let instant = access_ui(|u| u.bubbles.snapshot()).unwrap();
    ensure!(instant.len() == 5 && instant[0].0 == "消息 40" && instant[4].0 == "消息 36");
    ensure!(instant[4].1 > 0 && instant[..4].iter().all(|v| v.1 == 0 && v.2 == 255));
    access_ui(|u| u.animations = true);
    shortcut(DISCONNECT_KEY);
    ensure!(!guard.stopped());
    shortcut(DISCONNECT_KEY);
    ensure!(guard.stopped());
    if let Some((runtime, (a, b, tx, rx, task))) = network_pair {
        drop((tx, rx));
        runtime.block_on(async {
            tokio::join!(a.close(), b.close());
            task.abort();
            let _ = task.await;
        });
        runtime.shutdown_timeout(Duration::from_millis(1200));
    }
    // Use only the command capture channel and an isolated log directory.
    let tmp = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../build/tmp")
        .canonicalize()?;
    let logs = tempfile::tempdir_in(tmp)?;
    let (bg, mut commands) = Background::capture_commands();
    access_ui(|u| {
        u.engine = Some(bg);
        u.view.session = None;
        u.view.roster.allowed = true;
        u.view.roster.accept_reports = true;
        u.view.path = Some(logs.path().to_owned());
        u.view.prefs.no_logs = false;
        u.view.modal = None;
        u.view.page = Page::Home;
        u.scan_logs();
        invalidate(main);
    });
    let wait_for_upload = || {
        for _ in 0..40 {
            pump(20);
            if let Ok(Command::UploadLogs(dir)) = commands.try_recv() {
                return dir == logs.path();
            }
        }
        false
    };
    let mut wait_for_upload = wait_for_upload;
    pump(80);
    access_ui(|u| {
        u.view.status = Status::Online;
        u.event(Event::LanEnd(59, "结束".into()));
    });
    ensure!(wait_for_upload());
    access_ui(|u| {
        u.event(Event::LogUpload(UploadResult::Failed));
        assert!(u.view.logs == LogState::Ready && u.view.logs_after.is_some());
        u.view.logs_after = None;
        u.auto_logs();
    });
    ensure!(wait_for_upload());
    drop(wait_for_upload);
    let package = crate::diagnostics::prepare(logs.path())?.unwrap();
    crate::diagnostics::acknowledge(logs.path(), &package)?;
    access_ui(|u| u.event(Event::LogUpload(UploadResult::Stored)));
    pump(60);
    access_ui(|u| {
        u.trace.stop();
        u.scan_logs();
        u.event(Event::Reachability {
            ipv6: true, udp: true, varies: false,
        });
    });
    pump(100);
    ensure!(commands.try_recv().is_err());
    let test_key = iroh::SecretKey::generate();
    let pkg =
        connect_link::Update::for_binary(build() + 2, "test".into(), b"MZnew").sign(&test_key)?;
    access_ui(|u| {
        u.view.status = Status::Online;
        u.event(Event::Update(pkg));
        u.auto_update();
        assert!(u.view.modal == Some(Modal::Upgrade));
        u.tap(Tap::Confirm);
        assert!(u.view.modal == Some(Modal::Downloading));
    });
    ensure!(matches!(
        commands.try_recv(),
        Ok(Command::DownloadManual(_))
    ));
    let failure = install::UpdateFailure {
        stage: install::UpdateStage::Backup,
        win32: 32,
    };
    access_ui(|u| {
        u.event(Event::UpdateError(failure));
        assert!(u.view.modal == Some(Modal::Upgrade));
        assert_eq!(u.view.update.failure, Some(failure));
        assert!(u.view.update.progress.is_none());
        u.tap(Tap::Cancel);
        u.auto_update();
        assert!(u.view.modal.is_none());
    });
    pump(180);
    access_ui(|u| {
        u.view.logs_after = None;
        u.auto_logs();
    });
    ensure!(matches!(commands.try_recv(), Ok(Command::UploadLogs(_))));
    let batch = crate::diagnostics::prepare(logs.path())?.unwrap();
    crate::diagnostics::acknowledge(logs.path(), &batch)?;
    access_ui(|u| u.event(Event::LogUpload(UploadResult::Stored)));
    pump(120);
    ensure!(commands.try_recv().is_err());
    eprintln!("Automatic logging: end, retry, receipt, restart, update failure passed");
    let closed = APP.with(|slot| slot.take());
    drop(closed);
    drop(_graphics);
    drop(_apartment);
    eprintln!(
        "chat frames={frames}, 40 messages, capped at 4.5, click-through, independent expiry, no resurfacing, reduced motion, send, mouse switch, cancel, double hotkey passed"
    );
    Ok(())
}
