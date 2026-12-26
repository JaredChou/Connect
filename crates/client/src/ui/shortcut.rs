//! Windows reserves Ctrl+Esc for Start (RegisterHotKey can return 1409).
//! Only handle that chord while a Connect streaming window is foreground.
//! No text, scan codes, or other keystrokes are stored or sent to the app.
use super::{platform::DISCONNECT_KEY, *};
use std::cell::Cell;
thread_local! {
    static OWNER:Cell<[HWND;4]>=const{Cell::new([null_mut();4])};
    static HELD:Cell<bool>=const{Cell::new(false)};
}
// The physical Ctrl+Esc that opened the confirmation from a host draft
// must not confirm it again on key repeat.
pub(super) fn claim_escape() {
    HELD.set(true);
}
#[derive(Default)]
pub(super) struct EscapeGuard {
    hook: HHOOK,
}
#[derive(PartialEq, Eq, Debug)]
enum Decision {
    Pass,
    Consume,
    Prompt,
}
fn escape(active: bool, down: bool, held: bool, ctrl_only: bool) -> Decision {
    if !active {
        return Decision::Pass;
    }
    if held {
        return Decision::Consume;
    }
    if down && ctrl_only {
        Decision::Prompt
    } else {
        Decision::Pass
    }
}
unsafe extern "system" fn reserved(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if code == HC_ACTION as i32 && l != 0 {
            let key = &*(l as *const KBDLLHOOKSTRUCT);
            if key.vkCode == VK_ESCAPE as u32 && key.flags & LLKHF_INJECTED == 0 {
                let windows = OWNER.get();
                let fg = GetForegroundWindow();
                let active = !fg.is_null() && windows.contains(&fg);
                let down = matches!(w as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
                let pressed = |vk: u16| GetAsyncKeyState(vk as i32) < 0;
                let ctrl = pressed(VK_CONTROL)
                    && !pressed(VK_MENU)
                    && !pressed(VK_SHIFT)
                    && !pressed(VK_LWIN)
                    && !pressed(VK_RWIN);
                let decision = escape(active, down, HELD.get(), ctrl);
                if !down || !active {
                    HELD.set(false);
                }
                match decision {
                    Decision::Consume => return 1,
                    Decision::Prompt => {
                        if PostMessageW(windows[0], WM_HOTKEY, DISCONNECT_KEY as usize, 0) != 0 {
                            HELD.set(true);
                            return 1;
                        }
                    }
                    Decision::Pass => {}
                }
            }
        }
        CallNextHookEx(null_mut(), code, w, l)
    }
}
impl EscapeGuard {
    pub(super) fn update(&mut self, stream: bool, windows: [HWND; 4]) -> bool {
        unsafe {
            let foreground = GetForegroundWindow();
            if !stream || foreground.is_null() || !windows.contains(&foreground) {
                self.clear();
                return true;
            }
            if self.hook.is_null() {
                OWNER.set(windows);
                self.hook = SetWindowsHookExW(
                    WH_KEYBOARD_LL,
                    Some(reserved),
                    windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(null()),
                    0,
                );
            }
        }
        !self.hook.is_null()
    }
    fn clear(&mut self) {
        if !self.hook.is_null() {
            unsafe {
                UnhookWindowsHookEx(self.hook);
            }
            self.hook = null_mut();
        }
        HELD.set(false);
        OWNER.set([null_mut(); 4]);
    }
}
impl Drop for EscapeGuard {
    fn drop(&mut self) {
        self.clear();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn release_required_before_confirm() {
        assert_eq!(escape(true, true, false, true), Decision::Prompt);
        assert_eq!(escape(true, true, true, true), Decision::Consume);
        assert_eq!(escape(true, false, true, false), Decision::Consume);
        assert_eq!(escape(true, true, false, false), Decision::Pass);
        assert_eq!(escape(false, true, true, true), Decision::Pass);
        assert_eq!(escape(false, true, false, true), Decision::Pass);
    }
}
