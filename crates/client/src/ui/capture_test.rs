use super::*;

unsafe extern "C" {
    fn cv_test_tile(tile: HWND, color: *mut u32, session: *mut usize) -> i32;
}

unsafe fn sample(tile: HWND, panel: HWND, label: &str, session: &mut usize) -> Result<u32> {
    paint(tile, 0x00ff00);
    if panel != tile {
        paint(panel, 0xff00ff);
    }
    GdiFlush();
    DwmFlush();
    DwmFlush();
    let mut affinity = 0;
    let got = GetWindowDisplayAffinity(panel, &mut affinity);
    let mut color = 0;
    let hr = cv_test_tile(tile, &mut color, session);
    ensure!(hr == 0, "capture failed {hr:x}");
    eprintln!("{label}: queried={got} flags={affinity} sampled={color} (1=background, 2=panel)");
    Ok(color)
}
unsafe fn paint(hwnd: HWND, color: u32) {
    let dc = GetDC(hwnd);
    let brush = CreateSolidBrush(color);
    FillRect(
        dc,
        &RECT {
            left: 0,
            top: 0,
            right: 96,
            bottom: 96,
        },
        brush,
    );
    DeleteObject(brush);
    ReleaseDC(hwnd, dc);
}

#[test]
#[ignore = "Interactive desktop, brief 96px test tile. Run alone with consent."]
fn private_overlays() -> Result<()> {
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        register(Some(DefWindowProcW))?;
        let mut win = Wins::new()?;
        win.ensure_line()?;
        let style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let tile = create(CLASS, "", WS_POPUP, style, null_mut())?;
        SetWindowPos(
            tile,
            HWND_TOPMOST,
            32,
            32,
            96,
            96,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        paint(tile, 0x00ff00);
        let bubble = create(
            "Connect.Open.Popup",
            "",
            WS_POPUP,
            style | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            null_mut(),
        )?;
        ensure!(protect_window(win.main));
        ensure!(!protect_window(win.line));
        SetLayeredWindowAttributes(bubble, 0, 0, LWA_ALPHA);
        let mut result = Vec::new();
        let mut session = 0;
        ensure!(sample(tile, tile, "baseline", &mut session)? == 1);
        ensure!(chat_surface(win.chat, true));
        for (label, h) in [("chat", win.chat), ("quick", win.quick), ("bubble", bubble)] {
            SetWindowPos(h, HWND_TOPMOST, 32, 32, 96, 96, SWP_NOACTIVATE);
            SetWindowRgn(h, CreateRoundRectRgn(0, 0, 97, 97, 32, 32), 1);
            ensure!(protect_window(h), "pre-show protection {label}");
            ShowWindow(h, SW_SHOWNOACTIVATE);
            if h == bubble {
                SetLayeredWindowAttributes(h, 0, 255, LWA_ALPHA);
            }
            paint(h, 0xff00ff);
            result.push(sample(tile, h, label, &mut session)?);
            SetWindowPos(h, HWND_TOPMOST, 32, 36, 96, 96, SWP_NOACTIVATE);
            ensure!(protect_window(h));
            result.push(sample(tile, h, "reapplied", &mut session)?);
            SetWindowDisplayAffinity(h, WDA_NONE);
            result.push(sample(tile, h, "unprotected", &mut session)?);
            ShowWindow(h, SW_HIDE);
            ensure!(sample(tile, tile, "hidden", &mut session)? == 1);
        }
        cv_test_tile(null_mut(), null_mut(), &mut session);
        DestroyWindow(bubble);
        DestroyWindow(tile);
        ensure!(
            result == [1, 1, 2, 1, 1, 2, 1, 1, 2],
            "unexpected capture {result:?}"
        );
    }
    Ok(())
}
