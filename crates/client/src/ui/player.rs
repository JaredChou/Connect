use super::{platform, state::View};
use crate::{input, model::*};
use std::{
    mem::size_of,
    ptr::{null, null_mut},
    sync::atomic::Ordering,
    time::Instant,
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    UI::{
        Input::{self as win, KeyboardAndMouse::*},
        WindowsAndMessaging::*,
    },
};

pub struct Player {
    pub hwnd: HWND,
    fullscreen: bool,
    pub relative: bool,
    focused: bool,
    saved_pointer: Option<POINT>,
    resume_at: Option<POINT>,
    previous: RECT,
    locked: bool,
    buttons: u8,
    motion: input::Motion,
}
fn focus(h: HWND) -> bool {
    unsafe { GetForegroundWindow() == h }
}
fn key_down(vk: u16) -> bool {
    unsafe { GetKeyState(vk as i32) < 0 }
}
fn relative_report(
    motion: &mut input::Motion,
    raw: &win::RAWMOUSE,
    sensitivity: u16,
) -> Option<Input> {
    if raw.usFlags & win::MOUSE_MOVE_ABSOLUTE != 0 || raw.ulExtraInformation as usize == input::MARK
    {
        return None;
    }
    motion.adjust(raw.lLastX, raw.lLastY, sensitivity)
}
impl Player {
    pub fn new(hwnd: HWND) -> Self {
        Self {
            hwnd,
            fullscreen: false,
            relative: true,
            focused: false,
            saved_pointer: None,
            resume_at: None,
            previous: Default::default(),
            locked: false,
            buttons: 0,
            motion: Default::default(),
        }
    }
    pub fn open(&mut self, v: &View) {
        self.relative = true;
        self.motion = Default::default();
        self.title(v);
        unsafe {
            let area = platform::work_area(null_mut()).rcWork;
            let width = (area.right - area.left) * 9 / 10;
            let height = (area.bottom - area.top) * 9 / 10;
            let x = area.left + (area.right - area.left - width) / 2;
            let y = area.top + (area.bottom - area.top - height) / 2;
            SetWindowPos(
                self.hwnd,
                null_mut(),
                x,
                y,
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            if !self.fullscreen {
                self.toggle_fullscreen();
            }
            platform::focus(self.hwnd);
            SetFocus(self.hwnd);
        }
        self.focus_change(v, true);
    }
    pub fn title(&self, v: &View) {
        let Some(s) = &v.session else { return };
        let pointer = if s.access.mouse {
            if self.relative {
                "游戏鼠标"
            } else {
                "桌面鼠标"
            }
        } else {
            "仅观看"
        };
        let t = format!(
            "{}    ·    Connect     |     F11 全屏     F8 {}     Ctrl + Enter 聊天     Ctrl + Tab 菜单     Ctrl + Esc 断开",
            s.link.peer.name, pointer
        );
        platform::text(self.hwnd, &t);
    }
    pub fn close(&mut self, v: &View) {
        self.focus_change(v, false);
        self.relative = true;
        unsafe {
            ShowWindow(self.hwnd, SW_HIDE);
            if self.fullscreen {
                self.fullscreen = false;
                SetWindowLongPtrW(
                    self.hwnd,
                    GWL_STYLE,
                    (WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN) as isize,
                );
                SetWindowPos(
                    self.hwnd,
                    null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_FRAMECHANGED | SWP_NOSIZE | SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }
    pub(super) fn toggle_fullscreen(&mut self) {
        unsafe {
            let (rect, style) = if self.fullscreen {
                (
                    self.previous,
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE | WS_CLIPCHILDREN,
                )
            } else {
                GetWindowRect(self.hwnd, &mut self.previous);
                (
                    platform::work_area(self.hwnd).rcMonitor,
                    WS_POPUP | WS_VISIBLE | WS_CLIPCHILDREN,
                )
            };
            self.fullscreen = !self.fullscreen;
            SetWindowLongPtrW(self.hwnd, GWL_STYLE, style as isize);
            SetWindowPos(
                self.hwnd,
                HWND_TOP,
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                SWP_FRAMECHANGED | SWP_SHOWWINDOW | SWP_NOACTIVATE,
            );
            self.clip();
        }
    }
    pub(super) fn fullscreen(&self) -> bool {
        self.fullscreen
    }
    pub(super) fn switch_mouse(&mut self, v: &View) {
        if !v.active() || v.host() || !v.session.as_ref().is_some_and(|s| s.access.mouse) {
            return;
        }
        self.relative = !self.relative;
        self.motion = Default::default();
        self.buttons = 0;
        unsafe {
            if GetCapture() == self.hwnd {
                ReleaseCapture();
            }
        }
        self.lock(self.relative && self.focused && !v.chat.open);
        self.title(v);
        self.forward(v, Input::Release);
    }
    fn lock(&mut self, on: bool) {
        if on == self.locked {
            return;
        }
        unsafe {
            let request = win::RAWINPUTDEVICE {
                usUsagePage: 1,
                usUsage: 2,
                dwFlags: if on { 0 } else { win::RIDEV_REMOVE },
                hwndTarget: if on { self.hwnd } else { null_mut() },
            };
            let ok =
                win::RegisterRawInputDevices(&request, 1, size_of::<win::RAWINPUTDEVICE>() as u32)
                    != 0;
            if on && !ok {
                self.relative = false;
                return;
            }
            self.locked = on;
            if on {
                self.clip();
            } else {
                ClipCursor(null());
            }
        }
    }
    fn clip(&self) {
        if !self.locked || !focus(self.hwnd) {
            return;
        }
        unsafe {
            let mut rect = RECT::default();
            if GetClientRect(self.hwnd, &mut rect) == 0 || rect.right < 2 || rect.bottom < 2 {
                return;
            }
            let mut p = POINT {
                x: rect.right / 2,
                y: rect.bottom / 2,
            };
            ClientToScreen(self.hwnd, &mut p);
            let rect = RECT {
                left: p.x,
                top: p.y,
                right: p.x + 1,
                bottom: p.y + 1,
            };
            ClipCursor(&rect);
        }
    }
    pub fn begin_overlay(&mut self, v: &View) {
        self.resume_at = None;
        self.saved_pointer = None;
        if v.host() || !self.focused || !focus(self.hwnd) {
            return;
        }
        let mut p = POINT::default();
        if unsafe { GetCursorPos(&mut p) } != 0 {
            self.saved_pointer = Some(p);
        }
    }
    pub fn finish_overlay(&mut self, v: &View, restore: bool) {
        let Some(mut p) = self.saved_pointer.take() else {
            return;
        };
        if !restore || v.host() || self.relative {
            return;
        }
        // The pointer used in the panels belongs to the viewer. Restore it
        // while input is still blocked and eat the synthetic WM_MOUSEMOVE.
        unsafe {
            if SetCursorPos(p.x, p.y) != 0 && ScreenToClient(self.hwnd, &mut p) != 0 {
                self.resume_at = Some(p);
            }
        }
    }
    pub fn focus_change(&mut self, v: &View, yes: bool) {
        let active = yes && self.foreground(v);
        let mouse = v.session.as_ref().is_some_and(|s| s.access.mouse);
        self.lock(active && self.relative && mouse);
        if !active {
            self.buttons = 0;
            self.motion = input::Motion::default();
            unsafe {
                if GetCapture() == self.hwnd {
                    ReleaseCapture();
                }
            }
        }
        if self.focused != active {
            self.focused = active;
            if let Some(s) = &v.session {
                if !s.link.hosting {
                    s.link.issue(Action::RemoteFocus(active));
                }
            }
        }
    }
    fn foreground(&self, v: &View) -> bool {
        v.active()
            && !v.host()
            && !v.chat.open
            && focus(self.hwnd)
            && unsafe { IsIconic(self.hwnd) == 0 && IsWindowVisible(self.hwnd) != 0 }
    }
    pub(super) fn reconcile(&mut self, v: &View) {
        let active = self.foreground(v);
        if active != self.focused {
            self.focus_change(v, active);
        } else if let Some(s) = &v.session
            && !s.link.hosting
            && s.link.guard.viewer_focused.load(Ordering::Acquire) != active
        {
            s.link.issue(Action::RemoteFocus(active));
        }
    }
    fn area(&self) -> (i32, i32) {
        unsafe {
            let mut r = RECT::default();
            GetClientRect(self.hwnd, &mut r);
            (r.right, r.bottom)
        }
    }
    pub fn hide_cursor(&self, v: &View) -> bool {
        self.focused && !v.chat.open && v.session.as_ref().is_some_and(|s| s.access.mouse)
    }
    pub fn resize(&self, v: &View) {
        self.clip();
        v.issue(Action::Redraw);
    }
    fn forward(&self, v: &View, e: Input) {
        if self.focused && focus(self.hwnd) && !v.chat.open {
            v.issue(Action::Input(Instant::now(), e));
        }
    }
    pub fn receive(&mut self, v: &View, msg: u32, w: WPARAM, l: LPARAM) -> bool {
        if !v.active() || v.host() || v.chat.open {
            return false;
        }
        let Some(session) = &v.session else {
            return false;
        };
        if !self.focused && focus(self.hwnd) {
            self.focus_change(v, true);
        }
        let access = session.access;
        let x = l as i16 as i32;
        let y = (l >> 16) as i16 as i32;
        if !self.focused {
            return false;
        }
        match msg {
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
                let vk = w as u16;
                let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
                let first = down && (l & (1 << 30) == 0);
                if vk == VK_F4 && key_down(VK_MENU) {
                    return false;
                }
                if vk == VK_F11 {
                    if first {
                        self.toggle_fullscreen();
                    }
                    return true;
                }
                if vk == VK_F8 {
                    if first && access.mouse {
                        self.switch_mouse(v);
                    }
                    return true;
                }
                if matches!(vk, VK_RETURN | VK_TAB | VK_ESCAPE) && key_down(VK_CONTROL)
                    || vk == VK_F12
                    || vk == VK_LWIN
                    || vk == VK_RWIN
                {
                    return true;
                }
                if access.keyboard && vk < 255 {
                    self.forward(
                        v,
                        Input::Key {
                            vk: vk as u8,
                            scan: ((l >> 16) & 0xff) as u8,
                            extended: l & (1 << 24) != 0,
                            down,
                        },
                    );
                }
                true
            }
            WM_INPUT if self.locked && access.mouse && w == RIM_INPUT as usize => {
                // Recheck the foreground at the boundary, before changing the
                // fractional accumulator. WM_ACTIVATE is delivered separately.
                if !focus(self.hwnd) {
                    return false;
                }
                unsafe {
                    let mut raw = win::RAWINPUT::default();
                    let mut size = size_of::<win::RAWINPUT>() as u32;
                    let read = win::GetRawInputData(
                        l as _,
                        win::RID_INPUT,
                        (&mut raw as *mut win::RAWINPUT).cast(),
                        &mut size,
                        size_of::<win::RAWINPUTHEADER>() as u32,
                    );
                    if read == size_of::<win::RAWINPUT>() as u32
                        && raw.header.dwType == win::RIM_TYPEMOUSE
                        && let Some(delta) = relative_report(
                            &mut self.motion,
                            &raw.data.mouse,
                            v.prefs.sensitivity.unwrap_or(100),
                        )
                    {
                        session.link.issue(Action::Input(Instant::now(), delta));
                    }
                }
                false // DefWindowProc must free the raw input buffer.
            }
            WM_MOUSEMOVE if !self.relative && access.mouse => {
                if self.resume_at.is_some_and(|p| p.x == x && p.y == y) {
                    return true;
                }
                self.resume_at = None;
                if let Some(f) = session.metrics.format {
                    if let Some((x, y)) = input::coordinates(
                        self.area(),
                        (f.width, f.height),
                        (x, y),
                        self.buttons != 0,
                    ) {
                        self.forward(v, Input::Move(x, y));
                    }
                }
                true
            }
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN | WM_LBUTTONUP
            | WM_RBUTTONUP | WM_MBUTTONUP | WM_XBUTTONUP
                if access.mouse =>
            {
                let down = matches!(
                    msg,
                    WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
                );
                let id = match msg {
                    WM_LBUTTONDOWN | WM_LBUTTONUP => 0,
                    WM_RBUTTONDOWN | WM_RBUTTONUP => 1,
                    WM_MBUTTONDOWN | WM_MBUTTONUP => 2,
                    _ => {
                        if w >> 16 == 1 {
                            3
                        } else {
                            4
                        }
                    }
                };
                if !self.relative {
                    if let Some(f) = session.metrics.format {
                        if let Some((x, y)) =
                            input::coordinates(self.area(), (f.width, f.height), (x, y), !down)
                        {
                            self.forward(v, Input::Move(x, y));
                        } else if down {
                            return true;
                        }
                    } else {
                        return true;
                    }
                }
                if down {
                    self.buttons |= 1 << id;
                    unsafe {
                        SetCapture(self.hwnd);
                    }
                } else {
                    self.buttons &= !(1 << id);
                    if self.buttons == 0 {
                        unsafe {
                            ReleaseCapture();
                        }
                    }
                }
                self.forward(v, Input::Button(id, down));
                true
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL if access.mouse => {
                self.forward(v, Input::Wheel((w >> 16) as i16, msg == WM_MOUSEHWHEEL));
                true
            }
            _ => false,
        }
    }
}
impl Drop for Player {
    fn drop(&mut self) {
        self.lock(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_motion_rejects_absolute_and_tagged_samples_before_scaling() {
        let mut motion = input::Motion::default();
        let mut raw = win::RAWMOUSE {
            lLastX: 1,
            lLastY: -1,
            ..Default::default()
        };
        assert_eq!(relative_report(&mut motion, &raw, 50), None);
        raw.ulExtraInformation = input::MARK as u32;
        assert_eq!(relative_report(&mut motion, &raw, 50), None);
        raw.ulExtraInformation = 0;
        raw.usFlags = win::MOUSE_MOVE_ABSOLUTE;
        assert_eq!(relative_report(&mut motion, &raw, 50), None);
        raw.usFlags = 0;
        assert_eq!(
            relative_report(&mut motion, &raw, 50),
            Some(Input::Delta(1, -1))
        );
        assert_eq!(
            relative_report(&mut motion, &raw, 100),
            Some(Input::Delta(1, -1))
        );
    }
}
