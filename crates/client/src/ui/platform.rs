//! User32 window scaffolding. Rendering is event driven. Only the focused
//! native edit control has an IME; the game surface never receives text input.
#![allow(unsafe_op_in_unsafe_fn)]
use super::{
    canvas::*,
    render::{CHAT_FIELD, EDIT_FIELD},
    state::*,
};
use anyhow::{Result, ensure};
use std::{
    cell::Cell,
    mem::size_of,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::*, Gdi::*},
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Controls::{EM_LIMITTEXT, EM_SETCUEBANNER, EM_SETSEL},
        HiDpi::*,
        Input::{Ime::*, KeyboardAndMouse::*},
        Shell::{DefSubclassProc, SetWindowSubclass},
        WindowsAndMessaging::*,
    },
};
pub const CLASS: &str = "Connect.Open.Main.1";
#[cfg(all(test, feature = "diagnostics"))]
#[path = "capture_test.rs"]
mod capture_test;
pub const CLOSE: u32 = WM_APP + 11;
pub const ACTIVATE: u32 = WM_APP + 12;
pub const RESIZE: u32 = WM_APP + 13;
pub const DPI: u32 = WM_APP + 14;
pub const FLUSH: u32 = WM_APP + 15;
pub const DISMISS_POPUP: u32 = WM_APP + 16;
pub const CHAT_KEY: i32 = 31;
pub const QUICK_KEY: i32 = 33;
pub const DISCONNECT_KEY: i32 = 34;
pub const STOP_KEY: i32 = 32;
pub const TIMER_HINT: usize = 61;
pub const TIMER_TOAST: usize = 62;
pub const TIMER_PADS: usize = 63;
pub const TIMER_INSTALL: usize = 64;
pub const TIMER_TYPING_SEND: usize = 65;
pub const TIMER_DEVICE: usize = 66;
pub const TIMER_MOTION: usize = 67;
pub const TIMER_TYPING: usize = 69;
pub const TIMER_LOGS: usize = 278;
pub const TIMER_POLICY: usize = 279;
pub const COMPOSE: u32 = WM_APP + 28;

pub fn alert(text: &str) {
    unsafe {
        MessageBoxW(
            null_mut(),
            utf16(text).as_ptr(),
            utf16("Connect").as_ptr(),
            MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND,
        );
    }
}
pub fn error(text: &str) {
    unsafe {
        MessageBoxW(
            null_mut(),
            utf16(text).as_ptr(),
            utf16("Connect").as_ptr(),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}
pub fn focus(hwnd: HWND) {
    unsafe {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        } else {
            ShowWindow(hwnd, SW_SHOW);
        }
        SetForegroundWindow(hwnd);
    }
}
pub fn invalidate(hwnd: HWND) {
    if !hwnd.is_null() {
        unsafe {
            InvalidateRect(hwnd, null(), 0);
        }
    }
}
// Check the actual top-level window after sizing/shaping and before its
// first visible frame. The host preedit and candidates are drawn directly
// on this surface. Nothing in the rest of the shared desktop is masked.
// Older Windows builds may report MONITOR (opaque in the capture).
pub(super) fn protect_window(hwnd: HWND) -> bool {
    unsafe {
        let mut state = WDA_NONE;
        if GetWindowDisplayAffinity(hwnd, &mut state) != 0 && state == WDA_EXCLUDEFROMCAPTURE {
            return true;
        }
        for flag in [WDA_EXCLUDEFROMCAPTURE, WDA_MONITOR] {
            if SetWindowDisplayAffinity(hwnd, flag) != 0
                && GetWindowDisplayAffinity(hwnd, &mut state) != 0
                && matches!(state, WDA_EXCLUDEFROMCAPTURE | WDA_MONITOR)
            {
                return true;
            }
        }
        false
    }
}
pub fn resize(hwnd: HWND, rect: Box2, scale: f32) {
    let [x, y, w, h] = [rect.0, rect.1, rect.2, rect.3].map(|n| px(n, scale));
    unsafe {
        SetWindowPos(hwnd, null_mut(), x, y, w, h, SWP_NOACTIVATE | SWP_NOZORDER);
    }
}
pub fn px(n: i32, scale: f32) -> i32 {
    (n as f32 * scale).round() as i32
}
pub fn work_area(anchor: HWND) -> MONITORINFO {
    unsafe {
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let monitor = if anchor.is_null() {
            MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
        } else {
            MonitorFromWindow(anchor, MONITOR_DEFAULTTOPRIMARY)
        };
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            SystemParametersInfoW(
                SPI_GETWORKAREA,
                0,
                (&mut info.rcWork as *mut RECT).cast(),
                0,
            );
            info.rcMonitor = info.rcWork;
        }
        info
    }
}
pub fn layout(width: i32, height: i32, dpi: u32) -> (f32, i32, i32) {
    let (x, y) = ((width - 22).max(1), (height - 22).max(1));
    let scale = (dpi.max(96) as f32 / 96.)
        .min(x as f32 / MIN_W as f32)
        .min(y as f32 / MIN_H as f32)
        .clamp(0.5, 5.);
    (
        scale,
        (x as f32 / scale).floor().min(W as f32) as i32,
        (y as f32 / scale).floor().min(H as f32) as i32,
    )
}
pub fn main_layout(anchor: HWND) -> (f32, i32, i32) {
    let area = work_area(anchor).rcWork;
    let dpi = unsafe {
        if anchor.is_null() {
            GetDpiForSystem()
        } else {
            GetDpiForWindow(anchor)
        }
    };
    layout(area.right - area.left, area.bottom - area.top, dpi)
}
pub fn locate(hwnd: HWND, anchor: HWND, w: i32, h: i32, scale: f32, center: bool) {
    let r = work_area(anchor).rcWork;
    let (ww, hh) = (px(w, scale), px(h, scale));
    let (x, y) = if center {
        ((r.left + r.right - ww) / 2, (r.top + r.bottom - hh) / 2)
    } else {
        (r.right - ww - px(18, scale), r.bottom - hh - px(16, scale))
    };
    unsafe {
        SetWindowPos(
            hwnd,
            null_mut(),
            x.max(r.left),
            y.max(r.top),
            ww,
            hh,
            SWP_NOACTIVATE | SWP_NOZORDER,
        );
    }
}
pub fn read_text(hwnd: HWND) -> String {
    let mut buf = [0u16; 1025];
    unsafe {
        let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }
}
pub fn text(hwnd: HWND, s: &str) {
    unsafe {
        SetWindowTextW(hwnd, utf16(s).as_ptr());
    }
}
pub fn animations_allowed() -> bool {
    unsafe {
        let mut yes = 0i32;
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            (&mut yes as *mut i32).cast(),
            0,
        ) != 0
            && yes != 0
    }
}
pub fn init_dpi() {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}
pub fn register(proc: WNDPROC) -> Result<()> {
    unsafe {
        let instance = GetModuleHandleW(null());
        let icon = LoadIconW(instance, 101usize as _);
        let icon = if icon.is_null() {
            LoadIconW(null_mut(), IDI_APPLICATION)
        } else {
            icon
        };
        for class in [CLASS, "Connect.Open.Surface", "Connect.Open.Popup"] {
            let name = utf16(class);
            let cls = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: if class == "Connect.Open.Popup" {
                    CS_DROPSHADOW
                } else {
                    0
                },
                lpfnWndProc: proc,
                hInstance: instance,
                hIcon: icon,
                hIconSm: icon,
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                lpszClassName: name.as_ptr(),
                ..Default::default()
            };
            ensure!(
                RegisterClassExW(&cls) != 0 || GetLastError() == ERROR_CLASS_ALREADY_EXISTS,
                "窗口初始化失败"
            );
        }
        Ok(())
    }
}
pub(super) fn create(class: &str, title: &str, style: u32, ext: u32, parent: HWND) -> Result<HWND> {
    unsafe {
        let hwnd = CreateWindowExW(
            ext,
            utf16(class).as_ptr(),
            utf16(title).as_ptr(),
            style,
            0,
            0,
            16,
            16,
            parent,
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        ensure!(!hwnd.is_null(), "创建窗口失败");
        Ok(hwnd)
    }
}
pub fn corners(hwnd: HWND) {
    unsafe {
        let round = DWMWCP_ROUND;
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            (&round as *const i32).cast(),
            4,
        );
        border_color(hwnd, 0x00e6dcd8);
    }
}
pub fn border_color(hwnd: HWND, border: u32) {
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR as u32,
            (&border as *const u32).cast(),
            4,
        );
    }
}
thread_local! {
    static COMPOSING:Cell<bool>=const{Cell::new(false)};
    static IME_LINE:Cell<HWND>=const{Cell::new(null_mut())};
}
unsafe extern "system" fn edit_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    match msg {
        WM_IME_STARTCOMPOSITION => {
            COMPOSING.set(true);
            IME_LINE.set(hwnd);
        }
        WM_IME_ENDCOMPOSITION | WM_KILLFOCUS => {
            COMPOSING.set(false);
            IME_LINE.set(null_mut());
        }
        _ => {}
    }
    if matches!(
        msg,
        WM_IME_COMPOSITION | WM_IME_STARTCOMPOSITION | WM_IME_ENDCOMPOSITION
    ) {
        PostMessageW(GetParent(hwnd), COMPOSE, 0, hwnd as isize);
    }
    DefSubclassProc(hwnd, msg, w, l)
}
pub fn composing(line: HWND) -> bool {
    if COMPOSING.get() && IME_LINE.get() == line {
        return true;
    }
    unsafe {
        let im = ImmGetContext(line);
        if im.is_null() {
            return false;
        }
        let active = ImmGetCompositionStringW(im, GCS_COMPSTR, null_mut(), 0) > 0;
        ImmReleaseContext(line, im);
        active
    }
}
#[derive(Default)]
pub struct ImeState {
    layout: HKL,
    previous: Option<(i32, u32, u32)>,
}
impl ImeState {
    pub fn prefer_chinese(&mut self, line: HWND) {
        unsafe {
            self.layout = GetKeyboardLayout(0);
            let mut layouts = [null_mut(); 64];
            let n = GetKeyboardLayoutList(64, layouts.as_mut_ptr()).clamp(0, 64) as usize;
            let available = &layouts[..n];
            let chinese = available
                .iter()
                .find(|&&l| l as usize & 0xffff == 0x0804)
                .or_else(|| available.iter().find(|&&l| l as usize & 1023 == 4))
                .copied();
            if let Some(layout) = chinese {
                if layout != self.layout {
                    ActivateKeyboardLayout(layout, 0);
                }
                let im = ImmGetContext(line);
                if !im.is_null() {
                    let (mut conversion, mut sentence) = (0, 0);
                    if ImmGetConversionStatus(im, &mut conversion, &mut sentence) != 0 {
                        self.previous = Some((ImmGetOpenStatus(im), conversion, sentence));
                    }
                    if ImmGetOpenStatus(im) == 0 {
                        ImmSetOpenStatus(im, 1);
                    }
                    if conversion & IME_CMODE_NATIVE == 0 {
                        ImmSetConversionStatus(im, conversion | IME_CMODE_NATIVE, sentence);
                    }
                    ImmReleaseContext(line, im);
                }
            }
        }
    }
    pub fn restore(&mut self, line: HWND) {
        unsafe {
            if let Some((opened, conversion, sentence)) = self.previous.take() {
                let im = ImmGetContext(line);
                if !im.is_null() {
                    ImmSetConversionStatus(im, conversion, sentence);
                    ImmSetOpenStatus(im, opened);
                    ImmReleaseContext(line, im);
                }
            }
            if !self.layout.is_null() {
                if GetKeyboardLayout(0) != self.layout {
                    ActivateKeyboardLayout(self.layout, 0);
                }
                self.layout = null_mut();
            }
        }
    }
}
fn edit(parent: HWND, placeholder: &str, limit: usize) -> Result<HWND> {
    let line = create(
        "EDIT",
        "",
        WS_CHILD | WS_TABSTOP | ES_AUTOHSCROLL as u32,
        0,
        parent,
    )?;
    unsafe {
        SendMessageW(line, EM_LIMITTEXT, limit, 0);
        SendMessageW(
            line,
            EM_SETCUEBANNER,
            1,
            utf16(placeholder).as_ptr() as isize,
        );
        SetWindowSubclass(line, Some(edit_proc), 1, 0);
    }
    Ok(line)
}
fn font(scale: f32, size: i32) -> HFONT {
    unsafe {
        CreateFontW(
            -px(size, scale),
            0,
            0,
            0,
            FW_NORMAL as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            0,
            utf16("Microsoft YaHei UI").as_ptr(),
        )
    }
}
#[derive(Copy, Clone)]
struct Slide {
    start: std::time::Instant,
    x: i32,
    y: i32,
    dy: i32,
}
pub struct Wins {
    pub main: HWND,
    pub name: HWND,
    pub player: HWND,
    pub chat: HWND,
    pub quick: HWND,
    pub line: HWND,
    pub scale: f32,
    pub overlay: f32,
    namefont: HFONT,
    chatfont: HFONT,
    pub ime: ImeState,
    pub previous: HWND,
    pub ctrl_hotkey: bool,
    pub quick_key: bool,
    pub emergency: bool,
    escape: super::shortcut::EscapeGuard,
    pub escape_ok: bool,
    pub host: bool,
    moving: [Option<Slide>; 2],
}
impl Wins {
    pub fn new() -> Result<Self> {
        let main = create(
            CLASS,
            "Connect",
            WS_POPUP | WS_MINIMIZEBOX | WS_SYSMENU | WS_CLIPCHILDREN,
            WS_EX_APPWINDOW,
            null_mut(),
        )?;
        corners(main);
        let (scale, w, h) = main_layout(null_mut());
        locate(main, null_mut(), w, h, scale, true);
        // Creating an EDIT eagerly also initializes its text services.
        // An online device-list-only session needs neither text field.
        let name = null_mut();
        let player = create(
            "Connect.Open.Surface",
            "Connect · 串流",
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            WS_EX_APPWINDOW,
            null_mut(),
        )?;
        let chat = create(
            "Connect.Open.Popup",
            "Connect · 聊天",
            WS_POPUP | WS_CLIPCHILDREN,
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            null_mut(),
        )?;
        let quick = create(
            "Connect.Open.Popup",
            "Connect · 快捷菜单",
            WS_POPUP | WS_CLIPCHILDREN,
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            null_mut(),
        )?;
        let line = null_mut();
        unsafe {
            ImmAssociateContextEx(player, null_mut(), 0);
        }
        Ok(Self {
            main,
            name,
            player,
            chat,
            quick,
            line,
            scale,
            overlay: scale,
            namefont: null_mut(),
            chatfont: null_mut(),
            ime: Default::default(),
            previous: null_mut(),
            ctrl_hotkey: false,
            quick_key: false,
            emergency: false,
            escape: Default::default(),
            escape_ok: true,
            host: false,
            moving: [None; 2],
        })
    }
    pub(super) fn ensure_line(&mut self) -> Result<()> {
        if self.line.is_null() {
            self.line = edit(self.chat, "输入消息", 600)?;
            self.set_fonts();
        }
        Ok(())
    }
    pub(super) fn release_line(&mut self) {
        if !self.line.is_null() {
            unsafe {
                DestroyWindow(self.line);
                DeleteObject(self.chatfont);
            }
            self.line = null_mut();
            self.chatfont = null_mut();
        }
    }
    pub(super) fn release_name(&mut self) {
        if !self.name.is_null() {
            unsafe {
                DestroyWindow(self.name);
                DeleteObject(self.namefont);
            }
            self.name = null_mut();
            self.namefont = null_mut();
        }
    }
    pub fn set_fonts(&mut self) {
        unsafe {
            for (hwnd, handle, scale, size) in [
                (self.name, &mut self.namefont, self.scale, 16),
                (self.line, &mut self.chatfont, self.overlay, CHAT_FONT),
            ] {
                if !hwnd.is_null() {
                    let next = font(scale, size);
                    SendMessageW(hwnd, WM_SETFONT, next as _, 1);
                    if !handle.is_null() {
                        DeleteObject(*handle);
                    }
                    *handle = next;
                }
            }
        }
    }
    pub fn show_name(&mut self, current: &str) -> bool {
        if self.name.is_null() {
            let Ok(name) = edit(self.main, "输入 1 至 16 个字符", 32) else {
                return false;
            };
            self.name = name;
            self.set_fonts();
        }
        let mut rect = RECT::default();
        unsafe {
            GetClientRect(self.main, &mut rect);
        }
        let r = EDIT_FIELD.offset(
            ((rect.right as f32 / self.scale).round() as i32 - W) / 2,
            ((rect.bottom as f32 / self.scale).round() as i32 - H) / 2,
        );
        resize(
            self.name,
            Box2(r.0 + 13, r.1 + 12, r.2 - 26, 25),
            self.scale,
        );
        text(self.name, current);
        unsafe {
            ShowWindow(self.name, SW_SHOW);
            SetFocus(self.name);
            SendMessageW(self.name, EM_SETSEL, 0, -1);
        }
        true
    }
    fn place(&mut self, r: RECT, popup: Popup, alongside: bool, animate: bool) {
        let quick = popup == Popup::Quick;
        let hwnd = if quick { self.quick } else { self.chat };
        let scale = self.overlay;
        let (w, h) = popup.size();
        let (ww, hh) = (px(w, scale), px(h, scale));
        let x = if popup == Popup::Disconnect {
            (r.left + r.right - ww) / 2
        } else {
            r.right - ww - px(if quick && alongside { CW + 32 } else { 18 }, scale)
        }
        .max(r.left);
        let y = match popup {
            Popup::Disconnect => (r.top + r.bottom - hh) / 2,
            Popup::Quick => r.top + px(16, scale),
            Popup::Chat => r.bottom - hh - px(16, scale),
        }
        .max(r.top);
        let dy = if !animate {
            0
        } else {
            px(if quick { -12 } else { 12 }, scale)
        };
        self.moving[quick as usize] = (dy != 0).then(|| Slide {
            start: std::time::Instant::now(),
            x,
            y,
            dy,
        });
        unsafe {
            SetWindowPos(hwnd, HWND_TOPMOST, x, y + dy, ww, hh, SWP_NOACTIVATE);
            let d = px(32, scale);
            let region = CreateRoundRectRgn(0, 0, ww + 1, hh + 1, d, d);
            if !region.is_null() && SetWindowRgn(hwnd, region, 1) == 0 {
                DeleteObject(region);
            }
        }
        invalidate(hwnd);
    }
    pub fn slide(&mut self) -> bool {
        for (anim, hwnd) in self.moving.iter_mut().zip([self.chat, self.quick]) {
            let Some(m) = *anim else { continue };
            let dy = (m.dy as f32 * (1. - smooth(m.start, 160))).round() as i32;
            unsafe {
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    m.x,
                    m.y + dy,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            if dy == 0 {
                *anim = None;
            }
        }
        self.moving.iter().any(Option::is_some)
    }
    #[must_use]
    pub fn popup(&mut self, popup: Popup, both: bool, first: bool, animate: bool) -> bool {
        let anchor = unsafe { GetForegroundWindow() };
        if first {
            self.previous = anchor;
        }
        let r = work_area(anchor).rcWork;
        let dpi = unsafe { GetDpiForWindow(anchor) }.max(96);
        let mut scale = (dpi as f32 / 96.)
            .min((r.right - r.left - 8) as f32 / (CW + 20) as f32)
            .min((r.bottom - r.top - 8) as f32 / (CH + 20) as f32)
            .clamp(0.5, 4.);
        let side = both && px(CH + QH + 48, scale) > r.bottom - r.top;
        if side {
            scale = scale
                .min((r.right - r.left) as f32 / (CW + QW + 52) as f32)
                .max(0.4);
        }
        if (self.overlay - scale).abs() > 0.01 {
            self.overlay = scale;
            self.set_fonts();
        }
        let chat = popup == Popup::Chat;
        let quick = both || popup == Popup::Quick;
        if chat && !self.host && self.ensure_line().is_err() {
            return false;
        }
        unsafe {
            if [self.chat, self.quick].contains(&GetCapture()) {
                ReleaseCapture();
            }
            let private_chat = self.host && chat;
            let had_chat = if self.host {
                IsWindowVisible(self.chat) != 0
                    && GetWindowLongPtrW(self.chat, GWL_EXSTYLE) as u32 & WS_EX_NOACTIVATE != 0
            } else {
                !self.line.is_null() && IsWindowVisible(self.line) != 0
            };
            if !chat && had_chat && !self.host {
                self.ime.restore(self.line);
                ShowWindow(self.line, SW_HIDE);
            }
            if quick {
                self.place(
                    r,
                    Popup::Quick,
                    side,
                    animate && IsWindowVisible(self.quick) == 0,
                );
                if self.host && !protect_window(self.quick) {
                    return false;
                }
                ShowWindow(self.quick, SW_SHOWNOACTIVATE);
            } else {
                self.moving[1] = None;
                ShowWindow(self.quick, SW_HIDE);
            }
            if popup == Popup::Quick {
                self.moving[0] = None;
                ShowWindow(self.chat, SW_HIDE);
                // A host's quick controls work without activating the panel.
                // Keep the game in front for mouse input. A viewer explicitly
                // leaves the captured player until the last panel is closed.
                if self.host {
                    if anchor == self.chat && IsWindow(self.previous) != 0 {
                        SetForegroundWindow(self.previous);
                    }
                } else {
                    focus(self.quick);
                    SetFocus(self.quick);
                }
                return true;
            }
            // For host chat the physical keyboard belongs to the visible
            // draft, but the foreground, cursor and injected input remain in
            // the game. Reset these bits before reusing the HWND for a prompt.
            if !chat_surface(self.chat, private_chat) {
                return false;
            }
            self.place(
                r,
                popup,
                false,
                animate && (IsWindowVisible(self.chat) == 0 || had_chat != chat),
            );
            text(
                self.chat,
                if chat {
                    "Connect · 聊天"
                } else {
                    "Connect · 断开串流"
                },
            );
            if self.host && !protect_window(self.chat) {
                return false;
            }
            if private_chat {
                ShowWindow(self.chat, SW_SHOWNOACTIVATE);
                return true;
            }
            if chat {
                resize(
                    self.line,
                    Box2(CHAT_FIELD.0 + 14, CHAT_FIELD.1 + 10, CHAT_FIELD.2 - 66, 29),
                    self.overlay,
                );
                ShowWindow(self.line, SW_SHOWNA);
            }
            focus(self.chat);
            SetFocus(if chat { self.line } else { self.chat });
        }
        true
    }
    pub fn hide_chat(&mut self, restore: bool) {
        self.moving = [None; 2];
        self.ime.restore(self.line);
        unsafe {
            let active = [self.chat, self.quick].contains(&GetForegroundWindow());
            if [self.chat, self.quick].contains(&GetCapture()) {
                ReleaseCapture();
            }
            ShowWindow(self.line, SW_HIDE);
            ShowWindow(self.quick, SW_HIDE);
            ShowWindow(self.chat, SW_HIDE);
            if restore && active && IsWindow(self.previous) != 0 {
                SetForegroundWindow(self.previous);
            }
        }
        self.previous = null_mut();
    }
    pub fn hotkeys(&mut self, stream: bool, lan: bool) {
        let windows = [self.main, self.player, self.chat, self.quick];
        self.escape_ok = self.escape.update(stream, windows);
        unsafe {
            let want = stream && (self.host || windows.contains(&GetForegroundWindow()));
            for (slot, id, key) in [
                (&mut self.ctrl_hotkey, CHAT_KEY, VK_RETURN),
                (&mut self.quick_key, QUICK_KEY, VK_TAB),
            ] {
                if *slot && !want {
                    UnregisterHotKey(self.main, id);
                    *slot = false;
                }
                if want && !*slot {
                    *slot =
                        RegisterHotKey(self.main, id, MOD_CONTROL | MOD_NOREPEAT, key as u32) != 0;
                }
            }
            if self.emergency && !stream && !lan {
                UnregisterHotKey(self.main, STOP_KEY);
                self.emergency = false;
            }
            if (stream || lan) && !self.emergency {
                self.emergency = RegisterHotKey(
                    self.main,
                    STOP_KEY,
                    MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
                    VK_F12 as u32,
                ) != 0;
            }
        }
    }
}
impl Drop for Wins {
    fn drop(&mut self) {
        self.hotkeys(false, false);
        self.hide_chat(false);
        unsafe {
            for w in [self.quick, self.chat, self.player, self.main] {
                if IsWindow(w) != 0 {
                    DestroyWindow(w);
                }
            }
            DeleteObject(self.namefont);
            DeleteObject(self.chatfont);
        }
    }
}

fn chat_surface(chat: HWND, private_chat: bool) -> bool {
    unsafe {
        let flags = WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT;
        let before = GetWindowLongPtrW(chat, GWL_EXSTYLE) as u32;
        let after = if private_chat {
            before | flags
        } else {
            before & !flags
        };
        if before != after {
            ShowWindow(chat, SW_HIDE);
            SetWindowLongPtrW(chat, GWL_EXSTYLE, after as isize);
            if GetWindowLongPtrW(chat, GWL_EXSTYLE) as u32 & flags != after & flags {
                return false;
            }
        }
        !private_chat || SetLayeredWindowAttributes(chat, 0, 255, LWA_ALPHA) != 0
    }
}

pub struct Apartment;
impl Apartment {
    pub fn enter() -> Result<Self> {
        ensure!(
            unsafe { windows_sys::Win32::System::Ole::OleInitialize(null()) } >= 0,
            "系统文件夹对话框初始化失败"
        );
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::System::Ole::OleUninitialize();
        }
    }
}
pub fn choose_folder(
    hwnd: HWND,
    initial: Option<&std::path::Path>,
) -> Result<Option<std::path::PathBuf>> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    unsafe extern "C" {
        fn cv_folder(owner: HWND, initial: *const u16, dest: *mut u16, n: u32) -> i32;
    }
    let dir = initial
        .and_then(|s| s.ancestors().find(|d| d.is_dir()))
        .map(|p| p.as_os_str())
        .unwrap_or_default();
    let input: Vec<_> = dir.encode_wide().chain(Some(0)).collect();
    let mut buf = vec![0u16; 32768];
    let n = unsafe { cv_folder(hwnd, input.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    ensure!(n >= 0, "无法打开文件夹选择器");
    Ok((n > 0).then(|| std::ffi::OsString::from_wide(&buf[..n as usize]).into()))
}
pub fn copy_address(hwnd: HWND, ip: std::net::Ipv4Addr) -> bool {
    use windows_sys::Win32::System::{DataExchange::*, Memory::*};
    let text = utf16(&ip.to_string());
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return false;
        }
        let memory = GlobalAlloc(GMEM_MOVEABLE, text.len() * 2);
        let ok = if memory.is_null() {
            false
        } else {
            let ptr = GlobalLock(memory);
            if ptr.is_null() {
                false
            } else {
                std::ptr::copy_nonoverlapping(text.as_ptr(), ptr.cast(), text.len());
                GlobalUnlock(memory);
                EmptyClipboard() != 0 && !SetClipboardData(13, memory).is_null()
            }
        };
        if !ok && !memory.is_null() {
            GlobalFree(memory);
        }
        CloseClipboard();
        ok
    }
}
