//! A minimized window can remain on the taskbar or hide behind a tray
//! icon. Placement never changes the lifetime of the network worker.
use super::*;
#[cfg(test)]
#[path = "tray_tests.rs"]
mod tests;
use windows_sys::Win32::{
    System::{
        LibraryLoader::GetModuleHandleW,
        Memory::{HeapOptimizeResources, HeapSetInformation},
        ProcessStatus::K32EmptyWorkingSet,
        SystemServices::{
            HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION, HEAP_OPTIMIZE_RESOURCES_INFORMATION,
        },
        Threading::GetCurrentProcess,
    },
    UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
        Shell_NotifyIconW,
    },
};
pub const CALLBACK: u32 = WM_APP + 21;
pub const RESTORE: u32 = WM_APP + 22;
pub const MINIMIZE: u32 = WM_APP + 23;
pub const RECREATE: u32 = WM_APP + 24;
pub const RECLAIM: u32 = WM_APP + 25;
pub const DISPATCH: u32 = WM_APP + 26;
pub const SHOW: u32 = WM_APP + 27;
pub const HIDE_HOST: u32 = WM_APP + 29;
pub const SYNC_WINDOW: u32 = WM_APP + 30;
pub const TRAY_TIMER: usize = 68;
const SELECT: u32 = windows_sys::Win32::UI::Shell::NIN_SELECT;
const KEY_SELECT: u32 = SELECT + 1;
pub(super) fn is_action(l: isize) -> bool {
    matches!(
        l as u32 & 0xffff,
        WM_LBUTTONUP | WM_LBUTTONDBLCLK | WM_RBUTTONUP | WM_CONTEXTMENU | SELECT | KEY_SELECT
    )
}
thread_local! {pub static RESTART:std::cell::Cell<u32>=const{std::cell::Cell::new(0)};}
#[derive(Default)]
pub(super) struct Tray {
    pub(super) shown: bool,
    taskbar: bool,
    #[cfg(test)]
    fixture: Option<tests::Shell>,
    last_tip: &'static str,
    owner: HWND,
}
impl Tray {
    fn data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.owner,
            uID: 41,
            ..Default::default()
        }
    }
    fn add(&mut self, h: HWND, tip: &'static str) -> bool {
        self.last_tip = tip;
        #[cfg(test)]
        if let Some(shell) = &self.fixture {
            self.shown = shell.accept;
            return self.shown;
        }
        self.owner = h;
        let mut data = self.data();
        unsafe {
            data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
            data.uCallbackMessage = CALLBACK;
            data.hIcon = LoadIconW(GetModuleHandleW(null()), 101usize as _);
            if data.hIcon.is_null() {
                data.hIcon = LoadIconW(null_mut(), IDI_APPLICATION);
            }
            let wide = utf16(tip);
            data.szTip[..wide.len()].copy_from_slice(&wide);
            self.shown = Shell_NotifyIconW(NIM_ADD, &data) != 0;
        }
        self.shown
    }
    pub(super) fn remove(&mut self) {
        #[cfg(test)]
        if self.fixture.is_some() {
            self.shown = false;
            return;
        }
        if self.shown {
            unsafe {
                Shell_NotifyIconW(NIM_DELETE, &self.data());
            }
            self.shown = false;
        }
    }
    fn tooltip(&mut self, tip: &'static str) {
        if !self.shown || tip == self.last_tip {
            return;
        }
        self.last_tip = tip;
        #[cfg(test)]
        if self.fixture.is_some() {
            return;
        }
        if self.shown {
            let mut data = self.data();
            data.uFlags = NIF_TIP;
            let text = utf16(tip);
            data.szTip[..text.len()].copy_from_slice(&text);
            unsafe {
                Shell_NotifyIconW(NIM_MODIFY, &data);
            }
        }
    }
    fn menu(&self) -> u32 {
        unsafe {
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return 0;
            }
            AppendMenuW(menu, MF_STRING, 1, utf16("打开 Connect").as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, MF_STRING, 2, utf16("退出").as_ptr());
            let mut p = POINT::default();
            GetCursorPos(&mut p);
            SetForegroundWindow(self.owner);
            let action = TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                p.x,
                p.y,
                0,
                self.owner,
                null(),
            ) as u32;
            PostMessageW(self.owner, WM_NULL, 0, 0);
            DestroyMenu(menu);
            action
        }
    }
}
impl Drop for Tray {
    fn drop(&mut self) {
        self.remove();
    }
}
impl Ui {
    // Only after a lifecycle transition. No repeating idle timer, working-set
    // cap, or reclamation on the stream / per-peer heartbeat path.
    pub(super) fn reclaim_later(&self, delay: u32) {
        unsafe {
            SetTimer(self.windows.main, TRAY_TIMER, delay, None);
        }
    }
    fn reclaim_idle(&mut self) {
        if self.quit
            || self.view.busy()
            || self.view.dialog()
            || self.queued
            || self.panel.is_some()
            || self.view.chat.open
            || self.main.motion()
            || self.main.down.is_some()
            || self.scroll_to.is_some()
            || self.scroll_drag.is_some()
        {
            return;
        }
        self.buffer = None;
        if self.minimized() {
            self.main = Touch::default();
        }
        let hints = HEAP_OPTIMIZE_RESOURCES_INFORMATION {
            Version: HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION,
            Flags: 0,
        };
        unsafe {
            // Ask the process heaps to decommit unused pages before allowing
            // Windows to reclaim cold startup, codec or GDI pages.
            HeapSetInformation(
                null_mut(),
                HeapOptimizeResources,
                (&raw const hints).cast(),
                std::mem::size_of_val(&hints),
            );
            K32EmptyWorkingSet(GetCurrentProcess());
        }
    }
    fn tray_label(&self) -> &'static str {
        if self.view.active() {
            return "Connect · 正在串流";
        }
        match self.view.status {
            Status::Online => "Connect · 在线",
            Status::Starting => "Connect · 正在连接",
            Status::Waiting => "Connect · 等待设备确认",
            Status::Offline => "Connect · 正在重新连接",
        }
    }
    pub(super) fn minimized(&self) -> bool {
        self.tray.shown || self.tray.taskbar || unsafe { IsIconic(self.windows.main) != 0 }
    }
    pub(super) fn minimize(&mut self) {
        if self.quit || self.tray.shown || self.tray.taskbar {
            return;
        }
        if !self.transition(Change::Minimize) {
            self.finish_minimize();
        }
    }
    pub(super) fn finish_minimize(&mut self) {
        self.collapse(false);
    }
    fn collapse(&mut self, hide_host: bool) {
        let h = self.windows.main;
        if self.tray.shown || (self.tray.taskbar && !hide_host) {
            return;
        }
        if hide_host {
            self.interrupt_window(false);
        }
        self.finish_theme();
        // A sharing host is hidden independently of the ordinary minimize
        // preference. A failed Explorer notification always falls back to
        // a real minimized window with its WS_EX_APPWINDOW button intact.
        let hide = (hide_host || self.view.prefs.minimize_to_tray)
            && !self.view.first
            && !self.view.dialog()
            && self.tray.add(h, self.tray_label());
        unsafe {
            if hide {
                self.tray.taskbar = false;
                ShowWindow(h, SW_HIDE);
            } else {
                if IsIconic(h) == 0 {
                    ShowWindow(h, SW_MINIMIZE);
                }
                if IsIconic(h) == 0 {
                    return;
                }
                self.tray.taskbar = true;
            }
            for id in [TIMER_DEVICE, TIMER_HINT, TIMER_MOTION] {
                KillTimer(h, id);
            }
        }
        self.view.note.clear();
        self.main = Touch::default();
        self.scroll_to = None;
        self.scroll_drag = None;
        self.buffer = None;
        if !self.view.busy() {
            self.reclaim_later(950);
        }
    }
    pub(super) fn settle_tray(&mut self) {
        if self.tray.shown {
            self.tray.tooltip(self.tray_label());
        }
    }
    pub(super) fn resume(&mut self) {
        self.wake_window(true);
    }
    fn wake_window(&mut self, focus: bool) {
        if self.quit {
            return;
        }
        let h = self.windows.main;
        let reveal =
            self.tray.shown || self.tray.taskbar || self.folding() || unsafe { IsIconic(h) != 0 };
        let iconic = unsafe { IsIconic(h) != 0 };
        if reveal && !iconic {
            self.transition(Change::Restore);
        }
        self.tray.taskbar = false;
        self.tray.remove();
        unsafe {
            KillTimer(h, TRAY_TIMER);
        }
        if self.view.page == Page::Settings {
            unsafe {
                SetTimer(h, TIMER_DEVICE, 10000, None);
            }
        }
        if focus {
            platform::focus(h);
        }
        if reveal && iconic {
            self.transition(Change::Restore);
        }
        invalidate(h);
        self.auto_update();
    }
    fn sync_placement(&mut self) {
        if self.tray.shown || self.quit {
            return;
        }
        let iconic = unsafe { IsIconic(self.windows.main) != 0 };
        if iconic && !self.tray.taskbar {
            self.minimize();
        } else if !iconic && self.tray.taskbar {
            // Already restored by the shell. Do not steal focus on Win+D.
            self.wake_window(false);
        }
    }
    pub(super) fn tray_message(&mut self, m: u32, l: isize) {
        match m {
            MINIMIZE => self.minimize(),
            HIDE_HOST if self.view.active() && self.view.host() => self.collapse(true),
            SYNC_WINDOW => self.sync_placement(),
            RESTORE | SHOW => self.resume(),
            RECREATE if self.tray.shown => {
                if !self.tray.add(self.windows.main, self.tray_label()) {
                    self.resume();
                }
            }
            CALLBACK | DISPATCH if self.tray.shown => match l as u32 & 0xffff {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK | SELECT | KEY_SELECT => self.resume(),
                WM_RBUTTONUP | WM_CONTEXTMENU => match self.tray.menu() {
                    1 => self.resume(),
                    2 => {
                        if self.view.busy() {
                            self.resume();
                        }
                        self.close(self.windows.main);
                    }
                    _ => {}
                },
                _ => {}
            },
            RECLAIM => self.reclaim_idle(),
            _ => {}
        }
    }
}
