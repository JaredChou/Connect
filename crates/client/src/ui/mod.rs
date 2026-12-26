mod actions;
mod appearance;
mod art;
mod bubbles;
mod canvas;
mod host_chat;
mod motion;
mod overlay;
mod platform;
mod player;
mod policy;
#[cfg(test)]
mod preview;
mod render;
mod shortcut;
pub(crate) mod state;
mod theme;
mod tray;
use crate::{audio, engine::Background, install, model::*, pads, quality};
use anyhow::{Context, Result, ensure};
use appearance::Change;
use canvas::*;
use connect_link::{Device, Id};
use platform::*;
use player::Player;
use render::Paint;
use state::*;
use std::{
    cell::RefCell,
    ptr::{null, null_mut},
    sync::atomic::Ordering,
    time::Instant,
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    UI::{Controls::WM_MOUSELEAVE, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

thread_local! {static APP:RefCell<Option<Ui>>=const{RefCell::new(None)};}
struct Ui {
    view: View,
    main: Touch,
    chat: Touch,
    host_edit: Option<host_chat::HostEdit>,
    quick: Touch,
    typing_until: Option<Instant>,
    peer_until: Option<Instant>,
    last_chime: Option<Instant>,
    toast: Touch,
    player: Player,
    engine: Option<Background>,
    rx: crossbeam_channel::Receiver<Event>,
    events: Events,
    panel: Option<pads::Tester>,
    switch: Option<(Device, bool, Access)>,
    scroll_max: i32,
    queued: bool,
    quit: bool,
    animations: bool,
    window_motion: Option<appearance::WindowMotion>,
    scroll_to: Option<(i32, i32, Instant)>,
    scroll_drag: Option<i32>,
    buffer: Option<canvas::Buffer>,
    bubbles: bubbles::Bubbles,
    frames: motion::FrameClock,
    chat_scroll: Option<(i32, i32, Instant)>,
    paint_overlay: bool,
    prepare_ime: bool,
    enter_claimed: bool,
    tray: tray::Tray,
    windows: Wins,
    trace: crate::diagnostics::Trace,
}
impl Ui {
    fn new(windows: Wins, prefs: Prefs, id: Id) -> Self {
        let mut view = View::new(prefs, id);
        let (_, width, height) = main_layout(null_mut());
        view.width = width;
        view.height = height;
        let (tx, rx) = crossbeam_channel::bounded(256);
        let events = Events {
            tx,
            hwnd: windows.main as isize,
        };
        let player = Player::new(windows.player);
        Self {
            buffer: None,
            frames: Default::default(),
            bubbles: Default::default(),
            chat_scroll: None,
            paint_overlay: false,
            prepare_ime: false,
            enter_claimed: false,
            trace: Default::default(),
            tray: Default::default(),
            windows,
            view,
            animations: animations_allowed(),
            window_motion: None,
            scroll_to: None,
            scroll_drag: None,
            events,
            rx,
            engine: None,
            player,
            main: Default::default(),
            chat: Default::default(),
            host_edit: None,
            quick: Default::default(),
            typing_until: None,
            peer_until: None,
            last_chime: None,
            toast: Default::default(),
            panel: None,
            switch: None,
            scroll_max: 0,
            queued: false,
            quit: false,
        }
    }
    fn start(&mut self, key: iroh::SecretKey) -> Result<()> {
        self.engine = Some(Background::open(key, self.events.clone())?);
        if !self.view.first {
            self.send(Command::GoOnline(self.view.prefs.clone()));
        }
        if self.view.first {
            locate(
                self.windows.main,
                null_mut(),
                FIRST_W,
                FIRST_H,
                self.windows.scale,
                true,
            );
        }
        self.sync_colors();
        self.transition(Change::Launch);
        unsafe {
            ShowWindow(self.windows.main, SW_SHOWDEFAULT);
        }
        install::cleanup_on_success();
        if !self.view.first {
            if let Some(base) = self.view.destination() {
                self.trace.clean_start(base);
            }
            self.scan_logs();
        }
        crate::lan::adapter::cleanup_stale();
        tray::RESTART.set(unsafe { RegisterWindowMessageW(utf16("TaskbarCreated").as_ptr()) });
        if !self.view.first {
            self.reclaim_later(2450);
        }
        Ok(())
    }
    fn local_hardware(&self) {
        let output = self.events.clone();
        let _ = std::thread::Builder::new()
            .name("Connect devices".into())
            .spawn(move || {
                let caps = crate::video::capabilities();
                let display = quality::Display::with_caps(Default::default(), caps);
                let mode = format!(
                    "{} × {}    ·    {} Hz    ·    {}% 缩放    ·    {}",
                    display.width,
                    display.height,
                    display.hz,
                    display.dpi * 100 / 96,
                    if display.hdr { "HDR" } else { "SDR" }
                );
                let vendor = caps >> 16;
                let hw = match vendor {
                    0x1002 | 0x1022 => "AMD AMF",
                    0x10de => "NVIDIA NVENC",
                    0x8086 => "Intel Quick Sync",
                    _ => "自动编码",
                };
                let decode = if display.main10 {
                    "HEVC 10 位硬解"
                } else if display.hevc {
                    "HEVC 硬解"
                } else if display.h264 {
                    "H.264 硬解"
                } else {
                    "软件解码"
                };
                let cpu = std::thread::available_parallelism()
                    .map(usize::from)
                    .unwrap_or(2);
                let gpu = format!("{hw}     ·     {decode}     ·     {cpu} 个逻辑处理器");
                output.send(Event::Hardware(gpu, mode, pads::available()));
            });
    }
    fn send(&self, cmd: Command) -> bool {
        self.engine.as_ref().is_some_and(|b| b.send(cmd))
    }
    fn note(&mut self, s: &str) {
        self.view.note = s.into();
        unsafe {
            SetTimer(self.windows.main, TIMER_HINT, 4300, None);
        }
        invalidate(self.windows.main);
    }
    fn stop(&mut self) {
        if let Some(session) = &mut self.view.session {
            session.link.issue(Action::End);
            session.phase = Phase::Ending;
        }
        self.hide_chat(false);
        self.player.focus_change(&self.view, false);
        self.windows.hotkeys(false, self.view.lan_active());
    }
    fn quit(&mut self) {
        if self.quit {
            return;
        }
        self.quit = true;
        self.disconnect_lan();
        self.stop();
        self.send(Command::Exit);
        if !self.transition(Change::Exit) {
            unsafe {
                PostQuitMessage(0);
            }
        }
    }
    fn close(&mut self, hwnd: HWND) {
        if hwnd == self.windows.quick && self.view.chat.quick() {
            self.popup(Popup::Quick);
        } else if hwnd == self.windows.chat && self.view.chat.together {
            self.popup(Popup::Chat);
        } else if hwnd == self.windows.chat {
            self.hide_chat(true);
        } else if self.bubbles.has(hwnd) {
            self.bubbles.clear(self.windows.main);
        } else if hwnd == self.windows.player {
            if self.view.active() {
                if !(self.view.chat.open && self.view.chat.popup == Popup::Disconnect) {
                    self.popup(Popup::Disconnect);
                }
            } else {
                self.stop();
            }
        } else if self.view.active() || self.view.tunnel.is_some() {
            self.dismiss();
            self.view.modal = Some(Modal::Exit);
            if self.minimized() {
                self.resume();
            }
        } else {
            self.quit();
        }
        invalidate(self.windows.main);
    }
    fn touch(&self, hwnd: HWND) -> &Touch {
        if hwnd == self.windows.chat {
            &self.chat
        } else if hwnd == self.windows.quick {
            &self.quick
        } else if self.bubbles.has(hwnd) {
            &self.toast
        } else {
            &self.main
        }
    }
    fn touch_mut(&mut self, hwnd: HWND) -> &mut Touch {
        if hwnd == self.windows.chat {
            &mut self.chat
        } else if hwnd == self.windows.quick {
            &mut self.quick
        } else if self.bubbles.has(hwnd) {
            &mut self.toast
        } else {
            &mut self.main
        }
    }
    fn draw(&mut self, hwnd: HWND, dc: HDC, w: i32, h: i32) {
        let edit = hwnd == self.windows.main;
        let notice = self.bubbles.get(hwnd);
        let scale = if edit {
            self.windows.scale
        } else {
            notice.map_or(self.windows.overlay, |(_, s, ..)| s)
        };
        let reuse =
            edit && (self.main.motion() || self.scroll_to.is_some() || self.view.theme.moving());
        let old = if edit { self.buffer.take() } else { None };
        let Some(frame) = old
            .filter(|b| b.matches(w, h, scale))
            .or_else(|| canvas::Buffer::new(dc, w, h, scale))
        else {
            return;
        };
        let c = frame.canvas();
        if edit {
            Paint {
                c,
                t: &mut self.main,
                v: &self.view,
            }
            .main();
        } else if hwnd == self.windows.chat {
            self.scroll_max = Paint {
                c,
                t: &mut self.chat,
                v: &self.view,
            }
            .chat(self.view.chat.popup);
        } else if hwnd == self.windows.quick {
            Paint {
                c,
                t: &mut self.quick,
                v: &self.view,
            }
            .chat(Popup::Quick);
        } else if let Some((msg, _, mine, tw, th)) = notice {
            Paint {
                c,
                t: &mut self.toast,
                v: &self.view,
            }
            .toast(msg, mine, tw, th);
        }
        frame.show(dc);
        if reuse {
            self.buffer = Some(frame);
        }
    }
    fn activate(&mut self, hwnd: HWND, active: bool) {
        if self.view.active() {
            self.windows.hotkeys(true, self.view.lan_active());
        }
        if hwnd == self.windows.player {
            self.player.focus_change(&self.view, active);
        } else if active
            && hwnd == self.windows.chat
            && !self.view.host()
            && self.view.chat.chatting()
            && unsafe { GetForegroundWindow() } == hwnd
        {
            unsafe {
                SetFocus(self.windows.line);
            }
        }
    }
    fn do_dpi(&mut self, hwnd: HWND) {
        if hwnd == self.windows.main {
            let (scale, w, h) = main_layout(hwnd);
            self.windows.scale = scale;
            self.view.width = w;
            self.view.height = h;
            self.view.offset = self.view.offset.min(self.view.limit());
            self.scroll_to = None;
            let mut rect = RECT::default();
            unsafe {
                GetWindowRect(hwnd, &mut rect);
                let (width, height) = if self.view.first {
                    (FIRST_W, FIRST_H)
                } else {
                    (w, h)
                };
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    rect.left,
                    rect.top,
                    px(width, scale),
                    px(height, scale),
                    SWP_NOACTIVATE | SWP_NOZORDER,
                );
            }
            self.windows.set_fonts();
            if self.view.modal == Some(Modal::Rename) {
                self.windows.show_name(&read_text(self.windows.name));
            }
        } else if hwnd == self.windows.player {
            self.player.resize(&self.view);
        }
        invalidate(hwnd);
    }
    fn timer(&mut self, w: usize) {
        let hwnd = self.windows.main;
        unsafe {
            if w == theme::DRAG_TICK {
                if !self.advance_theme(true) {
                    KillTimer(hwnd, w);
                }
                return;
            }
            if w != TIMER_PADS && w != TIMER_DEVICE && w != TIMER_MOTION {
                KillTimer(hwnd, w);
            }
            match w {
                appearance::FINISH_WINDOW => {
                    self.step_window(true);
                    return;
                }
                tray::TRAY_TIMER => {
                    self.tray_message(tray::RECLAIM, 0);
                    return;
                }
                TIMER_MOTION => {
                    self.animate();
                    return;
                }
                TIMER_HINT => self.view.note.clear(),
                TIMER_TOAST => {
                    if self.bubbles.tick(hwnd, self.animations) {
                        self.wake_animation();
                    }
                    return;
                }
                TIMER_INSTALL => self.auto_update(),
                TIMER_POLICY => self.policy_timeout(),
                TIMER_LOGS => {
                    self.auto_logs();
                    return;
                }
                TIMER_TYPING => {
                    if let Some(left) = self
                        .peer_until
                        .and_then(|t| t.checked_duration_since(Instant::now()))
                    {
                        SetTimer(hwnd, TIMER_TYPING, (left.as_millis() as u32).max(10), None);
                        return;
                    }
                    self.peer_typing(false);
                    return;
                }
                TIMER_TYPING_SEND => {
                    self.typing_tick();
                    return;
                }
                TIMER_DEVICE => {
                    if self.view.page == Page::Settings
                        && !self.view.audio_testing
                        && IsWindowVisible(hwnd) != 0
                        && IsIconic(hwnd) == 0
                    {
                        let d = audio::default_device().ok();
                        if self.view.device != d {
                            self.view.flip = d.as_deref().is_some_and(audio::calibrated);
                            self.view.device = d;
                        } else {
                            return;
                        }
                    } else {
                        return;
                    }
                }
                TIMER_PADS => {
                    if let Some(snapshot) = self.panel.as_ref().and_then(pads::Tester::latest) {
                        self.view.pads = snapshot;
                    } else {
                        return;
                    }
                }
                _ => return,
            }
        }
        invalidate(hwnd);
    }
    fn key(&mut self, h: HWND, msg: u32, w: usize, l: isize) -> bool {
        let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let ctrl = unsafe { GetKeyState(VK_CONTROL as i32) < 0 };
        let alt = unsafe { GetKeyState(VK_MENU as i32) < 0 };
        let first = down && (l & (1 << 30) == 0);
        let vk = w as u16;
        if vk == VK_RETURN && self.view.active() {
            // Own the key until release, even if the popup moved focus back
            // to the stream and Ctrl was released before Enter.
            if self.enter_claimed && !first {
                self.enter_claimed = down;
                return true;
            }
            self.enter_claimed = false;
            if ctrl && !alt && unsafe { GetKeyState(VK_SHIFT as i32) } >= 0 {
                self.enter_claimed = down;
                // Registered shortcuts arrive via WM_HOTKEY. Local fallback
                // still handles a conflict before the edit or game sees it.
                if first && !self.windows.ctrl_hotkey {
                    self.popup(Popup::Chat);
                }
                return true;
            }
            if self.view.chat.chatting() {
                if h == self.windows.line && composing(h) {
                    return false;
                }
                if first {
                    self.enter_claimed = !ctrl && !alt;
                    self.send_chat(actions::SendSource::Key {
                        enter: vk == VK_RETURN,
                        modifier: ctrl || alt,
                    });
                }
                return true;
            }
        }
        if vk == VK_F12 && ctrl && alt && (self.view.active() || self.view.lan_active()) {
            if first {
                self.emergency_stop();
            }
            return true;
        }
        if ctrl && !alt && unsafe { GetKeyState(VK_SHIFT as i32) } >= 0 && self.view.active() {
            let panel = match vk {
                VK_TAB => Some((Popup::Quick, self.windows.quick_key)),
                VK_ESCAPE => Some((Popup::Disconnect, false)),
                _ => None,
            };
            if let Some((kind, registered)) = panel {
                if first && !registered {
                    self.popup(kind);
                }
                return true;
            }
        }
        if !down {
            return false;
        }
        if h == self.windows.main && self.navigate(vk, first) {
            return true;
        }
        if self.view.first && first && vk == VK_RETURN {
            self.tap(Tap::Done);
            return true;
        }
        if h == self.windows.line || h == self.windows.name {
            if composing(h) {
                return false;
            }
            if vk == VK_RETURN {
                if first {
                    if h == self.windows.name {
                        self.tap(Tap::Done);
                    }
                }
                return true;
            }
        }
        if first && vk == VK_ESCAPE {
            if self.view.chat.open {
                self.hide_chat(true);
                return true;
            }
            if self.view.dialog() {
                self.tap(Tap::Cancel);
                return true;
            }
        }
        false
    }
    fn route(&mut self, msg: &MSG) -> bool {
        let (hwnd, m, w, l) = (msg.hwnd, msg.message, msg.wParam, msg.lParam);
        // A target window can move under the cursor between hit-testing
        // and dispatch. Tagged remote inputs must never operate Connect.
        if (matches!(m, WM_MOUSEFIRST..=WM_MOUSELAST | WM_KEYFIRST..=WM_KEYLAST)
            || (WM_NCMOUSEMOVE..=WM_NCXBUTTONDBLCLK).contains(&m))
            && unsafe { GetMessageExtraInfo() } as usize == crate::input::MARK
        {
            return true;
        }
        if matches!(m, WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP)
            && self.key(hwnd, m, w, l)
        {
            return true;
        }
        if hwnd == self.windows.player && self.player.receive(&self.view, m, w, l) {
            return true;
        }
        if hwnd != self.windows.main
            && hwnd != self.windows.chat
            && hwnd != self.windows.quick
            && !self.bubbles.has(hwnd)
        {
            return false;
        }
        let m = if m == WM_TIMER && w == WAKE as usize && hwnd == self.windows.main {
            WAKE
        } else {
            m
        };
        match m {
            tray::CALLBACK
            | tray::DISPATCH
            | tray::RESTORE
            | tray::SHOW
            | tray::MINIMIZE
            | tray::HIDE_HOST
            | tray::SYNC_WINDOW
            | tray::RECREATE => {
                self.tray_message(m, l);
                true
            }
            host_chat::LOCAL_EDIT | host_chat::LOOKUP_DONE if hwnd == self.windows.main => {
                self.edit_message(m);
                true
            }
            COMPOSE if hwnd == self.windows.chat && l as HWND == self.windows.line => {
                if self.view.chat.chatting() {
                    self.edited(
                        composing(self.windows.line)
                            || unsafe { GetWindowTextLengthW(self.windows.line) } > 0,
                    );
                }
                true
            }
            WAKE => {
                unsafe { KillTimer(self.windows.main, WAKE as usize); }
                let mut refresh = false;
                while let Ok(e) = self.rx.try_recv() {
                    let repaint = match &e {
                        Event::Stats(..) => self.view.page == Page::Home && !self.view.dialog(),
                        Event::Chat(_, _) | Event::Typing(..) => false,
                        Event::NodeRtt(ms) => {
                            self.view.ping != Some(*ms)
                                && self.view.page == Page::Home
                                && self.view.session.is_none()
                        }
                        Event::Hardware(..) => self.view.page == Page::Settings,
                        _ => true,
                    };
                    self.event(e);
                    refresh |= repaint;
                }
                // Drain first: the matching Offer may itself be in the queue.
                if let Some(s) = &self.view.session
                    && let Some(reason) = s.link.guard.missed_end.take()
                {
                    self.event(Event::End(s.link.id, reason));
                    refresh = true;
                }
                if let Some(t) = &self.view.tunnel
                    && let Some(reason) = t.link.missed_end.take()
                {
                    self.event(Event::LanEnd(t.link.id, reason));
                    refresh = true;
                }
                self.settle_tray();
                if refresh && !self.minimized() {
                    invalidate(self.windows.main);
                }
                true
            }
            CLOSE => {
                self.close(w as _);
                true
            }
            DISMISS_POPUP => {
                self.hide_chat(true);
                true
            }
            ACTIVATE => {
                self.activate(w as _, l != 0);
                true
            }
            RESIZE => {
                self.player.resize(&self.view);
                true
            }
            DPI => {
                self.do_dpi(w as _);
                true
            }
            motion::FRAME => {
                self.animate();
                true
            }
            WM_TIMER => {
                self.timer(w);
                true
            }
            WM_HOTKEY => {
                if w == CHAT_KEY as usize && self.view.active() {
                    self.enter_claimed = true;
                    self.popup(Popup::Chat);
                }
                if w == QUICK_KEY as usize {
                    self.popup(Popup::Quick);
                }
                if w == DISCONNECT_KEY as usize {
                    self.popup(Popup::Disconnect);
                }
                if w == STOP_KEY as usize {
                    self.emergency_stop();
                }
                true
            }
            WM_MOUSELEAVE => {
                self.touch_mut(hwnd).hover = None;
                invalidate(hwnd);
                true
            }
            WM_MOUSEWHEEL
                if hwnd == self.windows.main && !self.view.dialog() && !self.view.first =>
            {
                let delta = (w >> 16) as i16 as i32;
                if self.view.page == Page::Settings {
                    if self.view.limit() == 0 {
                        return true;
                    }
                    self.scroll(
                        self.scroll_to.map_or(self.view.offset, |(_, y, _)| y) - delta * 96 / 120,
                        true,
                    );
                } else if self.view.session.is_none() {
                    let max = (self.view.roster.peers.len() + self.view.roster.pending.len())
                        .saturating_sub(1)
                        / self.view.capacity();
                    self.view.page_no = self
                        .view
                        .page_no
                        .saturating_add_signed(-delta.signum() as isize)
                        .min(max);
                    invalidate(hwnd);
                }
                true
            }
            WM_MOUSEWHEEL if hwnd == self.windows.chat && self.view.chat.chatting() => {
                let delta = (w >> 16) as i16 as i32;
                let from = self.view.chat.scroll;
                let to = (self.chat_scroll.map_or(from, |(_, t, _)| t) + delta * 72 / 120)
                    .clamp(0, self.scroll_max);
                if self.animations && from != to {
                    self.chat_scroll = Some((from, to, Instant::now()));
                    self.wake_animation();
                } else {
                    self.chat_scroll = None;
                    self.view.chat.scroll = to;
                    if to == 0 {
                        self.view.chat.unread = 0;
                    }
                    invalidate(hwnd);
                }
                true
            }
            WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP => {
                let scale = if hwnd == self.windows.main {
                    self.windows.scale
                } else {
                    self.windows.overlay
                };
                let x = (l as i16 as f32 / scale) as i32;
                let y = ((l >> 16) as i16 as f32 / scale) as i32;
                if hwnd == self.windows.main && self.drag_scroll(x, y, m) {
                    return true;
                }
                let selected = self.touch(hwnd).find(x, y);
                match m {
                    WM_MOUSEMOVE => {
                        let effects = self.animations && !self.bubbles.has(hwnd);
                        let target = self.touch_mut(hwnd);
                        if target.hover != selected {
                            target.hover = selected;
                            target.key = None;
                            if effects && selected.is_some() {
                                target.hover_at = Some(Instant::now());
                                self.wake_animation();
                            }
                            unsafe {
                                let mut info = TRACKMOUSEEVENT {
                                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                                    dwFlags: TME_LEAVE,
                                    hwndTrack: hwnd,
                                    ..Default::default()
                                };
                                TrackMouseEvent(&mut info);
                            }
                            invalidate(hwnd);
                        }
                        unsafe {
                            SetCursor(LoadCursorW(
                                null_mut(),
                                if selected.is_some() {
                                    IDC_HAND
                                } else {
                                    IDC_ARROW
                                },
                            ));
                        }
                    }
                    WM_LBUTTONDOWN => {
                        if selected.is_some() {
                            self.touch_mut(hwnd).down = selected;
                            if !(self.host_edit.is_some() && hwnd == self.windows.chat) {
                                unsafe {
                                    SetCapture(hwnd);
                                }
                            }
                            invalidate(hwnd);
                        } else if hwnd == self.windows.chat
                            && self.view.chat.chatting()
                            && !self.view.host()
                        {
                            unsafe {
                                SetFocus(self.windows.line);
                            }
                        }
                    }
                    _ => {
                        let down = self.touch_mut(hwnd).down.take();
                        unsafe {
                            if GetCapture() == hwnd {
                                ReleaseCapture();
                            }
                        }
                        if let Some(tap) = selected.filter(|p| Some(*p) == down) {
                            self.tap(tap);
                        }
                        invalidate(hwnd);
                    }
                }
                true
            }
            _ => false,
        }
    }
}

thread_local! {
    static ROOT:std::cell::Cell<HWND>=const{std::cell::Cell::new(null_mut())};
    static SURFACE:std::cell::Cell<HWND>=const{std::cell::Cell::new(null_mut())};
}
fn access_ui<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    APP.try_with(|app| app.try_borrow_mut().ok()?.as_mut().map(f))
        .ok()
        .flatten()
}
// Paint before returning to the message queue. Calling UpdateWindow inside
// Ui::route would re-enter a borrowed Ui and defer painting to a later frame.
fn dispatch_ui(msg: &MSG) -> bool {
    let Some((handled, redraw, prepare, chat, quick)) = access_ui(|u| {
        let handled = u.route(msg);
        (
            handled,
            std::mem::take(&mut u.paint_overlay),
            std::mem::take(&mut u.prepare_ime),
            u.windows.chat,
            u.windows.quick,
        )
    }) else {
        return false;
    };
    if redraw {
        unsafe {
            if IsWindowVisible(chat) != 0 {
                UpdateWindow(chat);
            }
            if IsWindowVisible(quick) != 0 {
                UpdateWindow(quick);
            }
        }
    }
    if prepare {
        access_ui(|u| {
            if u.view.chat.chatting() && !u.view.host() {
                u.windows.ime.prefer_chinese(u.windows.line);
            }
        });
    }
    handled
}
#[allow(unsafe_op_in_unsafe_fn)]
unsafe extern "system" fn procedure(hwnd: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let root = ROOT.get();
    let player = hwnd == SURFACE.get();
    if hwnd == root && m != 0 && m == tray::RESTART.get() {
        PostMessageW(root, tray::RECREATE, 0, 0);
        return 0;
    }
    match m {
        // Explorer can send the notification directly to this procedure,
        // bypassing GetMessage. Defer state changes until no Ui borrow or
        // native popup menu is active. Posted callbacks go through route().
        tray::CALLBACK if hwnd == root && tray::is_action(l) => {
            PostMessageW(root, tray::DISPATCH, w, l);
            return 0;
        }
        WM_NCLBUTTONDOWN if hwnd == root && w == HTCAPTION as usize => {
            access_ui(|u| u.interrupt_window(false));
        }
        WM_ENTERSIZEMOVE | WM_EXITSIZEMOVE | WM_MOVING if hwnd == root => {
            if m == WM_ENTERSIZEMOVE {
                access_ui(|u| u.interrupt_window(false));
            }
            theme::drag(root, m);
        }
        motion::FRAME if hwnd == root => {
            // Dispatch during User32 native move/menu loops too.
            if access_ui(|u| u.animate()).is_some() {
                UpdateWindow(hwnd);
            }
            return 0;
        }
        WM_TIMER if hwnd == root && w == appearance::FINISH_WINDOW => {
            access_ui(|u| u.timer(w));
            return 0;
        }
        WM_TIMER if hwnd == root && w == theme::DRAG_TICK => {
            theme::drag(root, m);
            return 0;
        }
        tray::RESTORE if hwnd == root => {
            PostMessageW(root, tray::SHOW, 0, 0);
            return 0;
        }
        WM_SYSCOMMAND if hwnd == root && (w as u32 & 0xfff0) == SC_RESTORE => {
            PostMessageW(root, tray::SHOW, 0, 0);
            return 0;
        }
        WM_SYSCOMMAND if hwnd == root && (w as u32 & 0xfff0) == SC_MINIMIZE => {
            PostMessageW(root, tray::MINIMIZE, 0, 0);
            return 0;
        }
        WM_COMMAND if l != 0 && ((w >> 16) as u32 & 0xffff) == EN_CHANGE => {
            PostMessageW(hwnd, COMPOSE, 0, l);
            return 0;
        }
        WM_MOUSEACTIVATE
            if access_ui(|u| {
                hwnd == u.windows.quick && (u.view.chat.together || u.view.host())
            })
            .unwrap_or(false) =>
        {
            return MA_NOACTIVATE as isize;
        }
        WM_ERASEBKGND => return 1,
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => {
            let dc = w as HDC;
            if hwnd != root {
                SetBkColor(dc, overlay::EDIT_RGB);
                SetTextColor(dc, 0xffffff);
                SetDCBrushColor(dc, overlay::EDIT_RGB);
                return GetStockObject(DC_BRUSH) as isize;
            }
            let (bg, fg) = theme::edit_colors();
            SetBkColor(dc, bg);
            SetTextColor(dc, fg);
            SetDCBrushColor(dc, bg);
            return GetStockObject(DC_BRUSH) as isize;
        }
        WM_MOUSEACTIVATE if GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_NOACTIVATE != 0 => {
            return MA_NOACTIVATE as isize;
        }
        WM_MOUSEACTIVATE
            if player && access_ui(|u| !u.view.host() && u.view.chat.open).unwrap_or(false) =>
        {
            PostMessageW(root, DISMISS_POPUP, 0, 0);
            return MA_NOACTIVATEANDEAT as isize;
        }
        WM_NCHITTEST if hwnd == root => {
            let mut p = POINT {
                x: l as i16 as i32,
                y: (l >> 16) as i16 as i32,
            };
            ScreenToClient(hwnd, &mut p);
            let drag = access_ui(|u| {
                let scale = u.windows.scale;
                !u.view.dialog()
                    && p.x
                        < px(
                            if u.view.first {
                                FIRST_W - 95
                            } else {
                                u.view.width - 95
                            },
                            scale,
                        )
                    && p.y < px(53, scale)
                    && u.main
                        .find((p.x as f32 / scale) as i32, (p.y as f32 / scale) as i32)
                        .is_none()
            })
            .unwrap_or(false);
            return (if drag { HTCAPTION } else { HTCLIENT }) as isize;
        }
        WM_SETCURSOR if l as u16 == HTCLIENT as u16 => {
            if player {
                let hide = access_ui(|u| u.player.hide_cursor(&u.view)).unwrap_or(false);
                SetCursor(if hide {
                    null_mut()
                } else {
                    LoadCursorW(null_mut(), IDC_ARROW)
                });
                return 1;
            } else if hwnd == w as _ {
                let mut p = POINT::default();
                GetCursorPos(&mut p);
                ScreenToClient(hwnd, &mut p);
                let hand = access_ui(|u| {
                    let s = if hwnd == root {
                        u.windows.scale
                    } else {
                        u.windows.overlay
                    };
                    u.touch(hwnd)
                        .find((p.x as f32 / s) as i32, (p.y as f32 / s) as i32)
                        .is_some()
                })
                .unwrap_or(false);
                SetCursor(LoadCursorW(
                    null_mut(),
                    if hand { IDC_HAND } else { IDC_ARROW },
                ));
                return 1;
            }
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            if !dc.is_null() && IsIconic(hwnd) == 0 {
                let mut r = RECT::default();
                GetClientRect(hwnd, &mut r);
                if player {
                    if !access_ui(|u| {
                        u.view
                            .session
                            .as_ref()
                            .is_some_and(|s| s.metrics.format.is_some())
                    })
                    .unwrap_or(true)
                    {
                        FillRect(dc, &r, GetStockObject(BLACK_BRUSH));
                    }
                } else if r.right > 0 && r.bottom > 0 {
                    if access_ui(|u| u.draw(hwnd, dc, r.right, r.bottom)).is_none() {
                        PostMessageW(root, FLUSH, hwnd as _, 0);
                    }
                }
            }
            EndPaint(hwnd, &ps);
            return 0;
        }
        WM_CLOSE => {
            PostMessageW(root, CLOSE, hwnd as _, 0);
            return 0;
        }
        WM_DPICHANGED => {
            if hwnd == root {
                access_ui(|u| u.interrupt_window(true));
            }
            if l != 0 && !player {
                let suggested = *(l as *const RECT);
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            if !root.is_null() {
                PostMessageW(root, DPI, hwnd as _, 0);
            }
            return 0;
        }
        WM_SIZE | WM_MOVE if player && !root.is_null() => {
            PostMessageW(root, RESIZE, 0, 0);
        }
        WM_SIZE if hwnd == root && !root.is_null() => {
            // Explorer and Win+D may change placement without SC_RESTORE.
            // React asynchronously, after any ShowWindow borrow has ended.
            PostMessageW(root, tray::SYNC_WINDOW, 0, 0);
        }
        WM_ACTIVATE if !root.is_null() => {
            PostMessageW(
                root,
                ACTIVATE,
                hwnd as _,
                (w as u16 != WA_INACTIVE as u16) as isize,
            );
        }
        WM_QUERYENDSESSION => return 1,
        WM_ENDSESSION if w != 0 => {
            let _ = access_ui(Ui::quit);
            return 0;
        }
        _ => {}
    }
    DefWindowProcW(hwnd, m, w, l)
}
pub fn run(key: iroh::SecretKey) -> Result<()> {
    let _apartment = Apartment::enter()?;
    let _library = Library::init()?;
    register(Some(procedure))?;
    let windows = Wins::new()?;
    ROOT.set(windows.main);
    SURFACE.set(windows.player);
    let prefs = install::load().unwrap_or_default();
    let ui = Ui::new(windows, prefs, key.public());
    APP.with(|slot| slot.replace(Some(ui)));
    access_ui(|u| u.start(key)).context("初始化窗口失败")??;
    let mut msg = MSG::default();
    loop {
        let got = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
        if got <= 0 {
            break;
        }
        if msg.message == FLUSH {
            if let Some(h) = access_ui(|u| {
                let h = msg.wParam as HWND;
                (u.windows.main == h
                    || u.windows.chat == h
                    || u.windows.quick == h
                    || u.bubbles.has(h))
                .then_some(h)
            })
            .flatten()
            {
                invalidate(h);
            }
            continue;
        }
        if dispatch_ui(&msg) {
            continue;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    let app = APP.with(|slot| slot.take());
    drop(app);
    crate::lan::adapter::drain();
    Ok(())
}
pub fn start() -> Result<()> {
    use windows_sys::Win32::System::LibraryLoader::{
        LOAD_LIBRARY_SEARCH_SYSTEM32, LOAD_LIBRARY_SEARCH_USER_DIRS, SetDefaultDllDirectories,
    };
    use windows_sys::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
    init_dpi();
    unsafe {
        SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32 | LOAD_LIBRARY_SEARCH_USER_DIRS);
    }
    let exists =
        unsafe { CreateMutexW(null(), 0, utf16("Local\\Connect.Open.Windows").as_ptr()) };
    ensure!(!exists.is_null(), "无法初始化实例锁");
    let restarting = crate::site_start::restarting();
    let wait = unsafe { WaitForSingleObject(exists, if restarting { 8000 } else { 0 }) };
    if wait == WAIT_TIMEOUT {
        if restarting {
            unsafe { CloseHandle(exists); }
            anyhow::bail!("等待旧客户端退出超时");
        }
        let old = unsafe { FindWindowW(utf16(CLASS).as_ptr(), null()) };
        if !old.is_null() {
            unsafe {
                let mut process = 0;
                GetWindowThreadProcessId(old, &mut process);
                if process != 0 {
                    AllowSetForegroundWindow(process);
                }
                PostMessageW(old, tray::RESTORE, 0, 0);
            }
        }
        unsafe {
            CloseHandle(exists);
        }
        return Ok(());
    }
    ensure!(
        wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED,
        "已有一个程序正在启动"
    );
    let result = crate::site_start::prepare(restarting)
        .and_then(|key| key.map_or(Ok(()), run));
    unsafe {
        ReleaseMutex(exists);
        CloseHandle(exists);
    }
    result
}
pub fn fatal(s: &str) {
    platform::error(s)
}
