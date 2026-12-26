//! Keyboard routing exists only for a visible host conversation opened
//! by the user. Ignore all injected inputs and every other foreground
//! window. A mouse click on the transparent panel is actionable only if
//! it is local. Nothing is installed outside the lifetime of Scope.
use super::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;

#[derive(Clone, Copy)]
struct Surface {
    root: HWND,
    panel: HWND,
    game: HWND,
    thread: u32,
}
impl Surface {
    fn current(self) -> bool {
        unsafe {
            !self.game.is_null()
                && self.thread != 0
                && game_window() == self.game
                && GetWindowThreadProcessId(self.game, null_mut()) == self.thread
                && IsWindowVisible(self.panel) != 0
                && IsIconic(self.panel) == 0
        }
    }
}
#[derive(Default)]
struct Modifiers {
    shift: bool,
    tap: bool,
    ctrl: bool,
    alt: bool,
    win: bool,
    enter: bool,
    escape: bool,
    // A release belongs to the same recipient as its press. In particular,
    // opening chat while walking must not eat the game's original key-up.
    owned: [u64; 4],
}
struct Gate {
    surface: Surface,
    modifiers: Modifiers,
    tx: Sender<Key>,
    click: bool,
}
thread_local! {static GATE:RefCell<Option<Gate>>=const{RefCell::new(None)};}
pub(super) struct Scope {
    surface: Surface,
    keyboard: HHOOK,
    mouse: HHOOK,
}
impl Scope {
    pub(super) fn open(root: HWND, panel: HWND, game: HWND, tx: Sender<Key>) -> Result<Self> {
        ensure!(GATE.with(|g| g.borrow().is_none()));
        unsafe {
            let surface = Surface {
                root,
                panel,
                game,
                thread: if game.is_null() {
                    0
                } else {
                    GetWindowThreadProcessId(game, null_mut())
                },
            };
            let mut scope = Self {
                surface,
                keyboard: null_mut(),
                mouse: null_mut(),
            };
            ensure!(surface.current(), "无法绑定原来的游戏窗口");
            let module = GetModuleHandleW(null());
            scope.keyboard = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard), module, 0);
            ensure!(!scope.keyboard.is_null(), "无法启用独立聊天输入");
            scope.mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse), module, 0);
            ensure!(!scope.mouse.is_null(), "无法启用本地聊天按钮");
            GATE.with(|g| {
                g.replace(Some(Gate {
                    surface,
                    modifiers: Modifiers {
                        enter: GetAsyncKeyState(VK_RETURN as i32) < 0,
                        ctrl: GetAsyncKeyState(VK_CONTROL as i32) < 0,
                        ..Default::default()
                    },
                    tx,
                    click: false,
                }))
            });
            Ok(scope)
        }
    }
    pub(super) fn current(&self) -> bool {
        self.surface.current()
    }
}
impl Drop for Scope {
    fn drop(&mut self) {
        let _ = GATE.try_with(|g| g.take());
        unsafe {
            for hook in [self.keyboard, self.mouse] {
                if !hook.is_null() {
                    UnhookWindowsHookEx(hook);
                }
            }
        }
    }
}
fn printable(vk: u16, shift: bool, caps: bool) -> Option<char> {
    let b = u8::try_from(vk).ok()?;
    match b {
        b'A'..=b'Z' => Some(if shift ^ caps {
            b
        } else {
            b.to_ascii_lowercase()
        } as char),
        b'0'..=b'9' => Some(if shift {
            b")!@#$%^&*("[(b - b'0') as usize]
        } else {
            b
        } as char),
        0x60..=0x69 => Some((b'0' + b - 0x60) as char),
        _ => {
            let (plain, upper) = match vk {
                VK_OEM_1 => (';', ':'),
                VK_OEM_PLUS => ('=', '+'),
                VK_OEM_COMMA => (',', '<'),
                VK_OEM_MINUS => ('-', '_'),
                VK_OEM_PERIOD => ('.', '>'),
                VK_OEM_2 => ('/', '?'),
                VK_OEM_3 => ('`', '~'),
                VK_OEM_4 => ('[', '{'),
                VK_OEM_5 => ('\\', '|'),
                VK_OEM_6 => (']', '}'),
                VK_OEM_7 => ('\'', '"'),
                VK_DECIMAL => ('.', '.'),
                VK_ADD => ('+', '+'),
                VK_SUBTRACT => ('-', '-'),
                VK_MULTIPLY => ('*', '*'),
                VK_DIVIDE => ('/', '/'),
                _ => return None,
            };
            Some(if shift { upper } else { plain })
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
enum Route {
    Pass,
    Consume,
    Edit(Key),
}
impl Modifiers {
    fn route(&mut self, vk: u16, down: bool, caps: bool) -> Route {
        if vk >= 256 {
            return Route::Pass;
        }
        let i = usize::from(vk / 64);
        let mask = 1u64 << (vk % 64);
        let owned = self.owned[i] & mask != 0;
        let action = self.translate(vk, down, caps);
        if down {
            if action != Route::Pass {
                self.owned[i] |= mask;
            } else if owned {
                return Route::Consume;
            }
        } else {
            self.owned[i] &= !mask;
            if !owned {
                return Route::Pass;
            }
            if action == Route::Pass {
                return Route::Consume;
            }
        }
        action
    }
    fn translate(&mut self, vk: u16, down: bool, caps: bool) -> Route {
        use Route::*;
        match vk {
            VK_CONTROL | VK_LCONTROL | VK_RCONTROL => {
                self.ctrl = down;
                self.tap = false;
                return Pass;
            }
            VK_MENU | VK_LMENU | VK_RMENU => {
                self.alt = down;
                self.tap = false;
                return Pass;
            }
            VK_LWIN | VK_RWIN => {
                self.win = down;
                self.tap = false;
                return Pass;
            }
            VK_SHIFT | VK_LSHIFT | VK_RSHIFT => {
                if self.alt || self.win || self.ctrl {
                    self.tap = false;
                    self.shift = down;
                    return Pass;
                }
                if down && !self.shift {
                    self.tap = true;
                }
                self.shift = down;
                if !down && std::mem::take(&mut self.tap) {
                    return Edit(Key::Toggle);
                }
                return Consume;
            }
            _ => {}
        }
        if down {
            self.tap = false
        }
        if !down && vk == VK_RETURN {
            self.enter = false;
        }
        if !down && vk == VK_ESCAPE {
            self.escape = false;
        }
        if self.win || self.alt {
            return Pass;
        }
        if self.ctrl {
            return match vk {
                VK_ESCAPE if !self.shift && down && !std::mem::replace(&mut self.escape, true) => {
                    Edit(Key::Disconnect)
                }
                VK_ESCAPE if !self.shift => Consume,
                VK_A if down => Edit(Key::SelectAll),
                VK_V if down => Edit(Key::Paste),
                VK_A | VK_V => Consume,
                _ => Pass, // Ctrl+Enter / Tab / Esc and emergency stop retain their handlers.
            };
        }
        let key = match vk {
            VK_RETURN => {
                if !down || std::mem::replace(&mut self.enter, true) {
                    return Consume;
                }
                Key::Enter
            }
            VK_ESCAPE => {
                if !down || std::mem::replace(&mut self.escape, true) {
                    return Consume;
                }
                Key::Escape
            }
            VK_SPACE => Key::Space,
            VK_BACK => Key::Back,
            VK_DELETE => Key::Del,
            VK_LEFT => Key::Left,
            VK_RIGHT => Key::Right,
            VK_HOME => Key::Home,
            VK_END => Key::End,
            VK_PRIOR | VK_UP => Key::Prev,
            VK_NEXT | VK_DOWN => Key::Next,
            _ => match printable(vk, self.shift, caps) {
                Some(c) => Key::Char(c),
                None => return Pass,
            },
        };
        if down { Edit(key) } else { Consume }
    }
}
fn local_key(flags: u32, extra: usize) -> bool {
    flags & (LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED) == 0 && extra != crate::input::MARK
}
fn handle_keyboard(e: &KBDLLHOOKSTRUCT, down: bool, caps: impl FnOnce() -> bool) -> bool {
    local_key(e.flags, e.dwExtraInfo)
        && GATE.with(|cell| {
            let Ok(mut value) = cell.try_borrow_mut() else {
                return false;
            };
            let Some(g) = value.as_mut() else {
                return false;
            };
            if !g.surface.current() {
                g.modifiers = Default::default();
                return false;
            }

            match g.modifiers.route(e.vkCode as u16, down, caps()) {
                Route::Pass => false,
                Route::Consume => true,
                Route::Edit(k) => {
                    if g.tx.try_send(k).is_ok() {
                        unsafe {
                            PostMessageW(g.surface.root, LOCAL_EDIT, 0, 0);
                        }
                    }
                    true
                }
            }
        })
}
#[cfg(test)]
pub(in crate::ui) fn test_press(vk: u16, guest: bool) -> bool {
    let event = KBDLLHOOKSTRUCT {
        vkCode: vk.into(),
        flags: if guest { LLKHF_INJECTED } else { 0 },
        dwExtraInfo: if guest { crate::input::MARK } else { 0 },
        ..Default::default()
    };
    let down = handle_keyboard(&event, true, || false);
    let up = handle_keyboard(&event, false, || false);
    assert_eq!(down, up);
    down
}
unsafe extern "system" fn keyboard(code: i32, msg: WPARAM, param: LPARAM) -> LRESULT {
    unsafe {
        if code == HC_ACTION as i32 && param != 0 {
            let e = &*(param as *const KBDLLHOOKSTRUCT);
            if handle_keyboard(e, matches!(msg as u32, WM_KEYDOWN | WM_SYSKEYDOWN), || {
                GetKeyState(VK_CAPITAL as i32) & 1 != 0
            }) {
                return 1;
            }
        }
        CallNextHookEx(null_mut(), code, msg, param)
    }
}
unsafe extern "system" fn mouse(code: i32, msg: WPARAM, param: LPARAM) -> LRESULT {
    unsafe {
        let m = msg as u32;
        // No cursor tracking, movement capture or work on the game input path.
        if code == HC_ACTION as i32
            && param != 0
            && matches!(m, WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MOUSEWHEEL)
        {
            let e = &*(param as *const MSLLHOOKSTRUCT);
            if e.flags & LLMHF_INJECTED == 0
                && e.dwExtraInfo != crate::input::MARK
                && GATE.with(|cell| {
                    let Ok(mut value) = cell.try_borrow_mut() else {
                        return false;
                    };
                    let Some(g) = value.as_mut() else {
                        return false;
                    };
                    if !g.surface.current() {
                        g.click = false;
                        return false;
                    }
                    let mut p = e.pt;
                    let panel = g.surface.panel;
                    let mut r = RECT::default();
                    if GetClientRect(panel, &mut r) == 0 || ScreenToClient(panel, &mut p) == 0 {
                        return false;
                    }
                    let inside = p.x >= 0 && p.x < r.right && p.y >= 0 && p.y < r.bottom;
                    if m == WM_LBUTTONUP {
                        if !std::mem::take(&mut g.click) {
                            return false;
                        }
                    } else if !inside {
                        return false;
                    }
                    if m == WM_LBUTTONDOWN {
                        g.click = true
                    }
                    let pos = p.x as u16 as u32 | ((p.y as u16 as u32) << 16);
                    let w = if m == WM_MOUSEWHEEL {
                        e.mouseData as usize
                    } else {
                        usize::from(g.click)
                    };
                    PostMessageW(panel, m, w, pos as isize) != 0
                })
            {
                return 1;
            }
        }
        CallNextHookEx(null_mut(), code, msg, param)
    }
}
// Invoked only by a physical Ctrl+V while the protected panel is active.
pub(super) fn paste(root: HWND) -> Option<String> {
    use windows_sys::Win32::System::{DataExchange::*, Memory::*};
    unsafe {
        if OpenClipboard(root) == 0 {
            return None;
        }
        let h = GetClipboardData(13);
        let text = if !h.is_null() {
            let ptr = GlobalLock(h) as *const u16;
            if ptr.is_null() {
                None
            } else {
                let buf = std::slice::from_raw_parts(ptr, (GlobalSize(h) / 2).min(MAX_MESSAGE * 2));
                let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                let s = clean_message(&String::from_utf16_lossy(&buf[..n]));
                GlobalUnlock(h);
                (!s.is_empty()).then_some(s)
            }
        } else {
            None
        };
        CloseClipboard();
        text
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use Route::*;
    #[test]
    fn injected_guest_events_and_game_keyup_bypass_chat() {
        assert!(!local_key(LLKHF_INJECTED, 0));
        assert!(!local_key(LLKHF_LOWER_IL_INJECTED, 0));
        assert!(!local_key(0, crate::input::MARK));
        assert!(local_key(0, 0));
        let mut m = Modifiers::default();
        assert_eq!(m.route(VK_W, false, false), Pass);
        assert_eq!(m.route(VK_W, true, false), Edit(Key::Char('w')));
        assert_eq!(m.route(VK_W, false, false), Consume);
        assert_eq!(m.route(VK_LSHIFT, false, false), Pass);
        assert_eq!(m.route(VK_RETURN, true, false), Edit(Key::Enter));
        assert_eq!(m.route(VK_RETURN, true, false), Consume);
        assert_eq!(m.route(VK_RETURN, false, false), Consume);
        assert_eq!(m.route(VK_RETURN, true, false), Edit(Key::Enter));
    }
    #[test]
    fn shift_toggle_caps_and_system_chords() {
        let mut m = Modifiers::default();
        assert_eq!(m.route(VK_LSHIFT, true, false), Consume);
        assert_eq!(m.route(VK_LSHIFT, false, false), Edit(Key::Toggle));
        m.route(VK_LSHIFT, true, false);
        assert_eq!(m.route(VK_A, true, false), Edit(Key::Char('A')));
        m.route(VK_A, false, false);
        m.route(VK_LCONTROL, true, false);
        assert_eq!(m.route(VK_LSHIFT, false, false), Consume);
        assert_eq!(m.route(VK_TAB, true, false), Pass);
        assert_eq!(m.route(VK_RETURN, true, false), Pass);
        assert_eq!(m.route(VK_ESCAPE, true, false), Edit(Key::Disconnect));
        assert_eq!(m.route(VK_ESCAPE, true, false), Consume);
        assert_eq!(m.route(VK_V, true, false), Edit(Key::Paste));
        m.route(VK_LCONTROL, false, false);
        assert_eq!(m.route(VK_V, false, false), Consume);
        assert_eq!(m.route(VK_A, true, true), Edit(Key::Char('A')));
        assert_eq!(m.route(VK_A, false, true), Consume);
        m.route(VK_LMENU, true, false);
        assert_eq!(m.route(VK_TAB, true, false), Pass);
    }
}
