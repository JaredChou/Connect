use super::*;
use crossbeam_channel::{Sender, TrySendError, bounded};
use std::time::Duration;
pub(super) const FRAME: u32 = WM_APP + 17;
#[derive(Default)]
pub(super) struct FrameClock {
    worker: RefCell<Option<Sender<()>>>,
}
impl FrameClock {
    pub(super) fn request(&self, root: HWND) {
        let mut worker = self.worker.borrow_mut();
        if let Some(tx) = worker.as_ref() {
            if !matches!(tx.try_send(()), Err(TrySendError::Disconnected(_))) {
                return;
            }
        }
        let (tx, rx) = bounded::<()>(1);
        let window = root as isize;
        // Wait for composition outside the UI and media threads. Only one
        // frame may be outstanding. A quiet window has no animation timer.
        let ok = std::thread::Builder::new()
            .name("Connect frame".into())
            .spawn(move || {
                while rx.recv_timeout(Duration::from_millis(700)).is_ok() {
                    let before = Instant::now();
                    let ok = unsafe { windows_sys::Win32::Graphics::Dwm::DwmFlush() } >= 0;
                    let took = before.elapsed();
                    if !ok || took < Duration::from_millis(2) {
                        std::thread::sleep(Duration::from_millis(8).saturating_sub(took));
                    }
                    if unsafe { PostMessageW(window as HWND, FRAME, 0, 0) } == 0 {
                        break;
                    }
                }
            })
            .is_ok();
        if ok && tx.try_send(()).is_ok() {
            *worker = Some(tx);
        } else {
            unsafe {
                SetTimer(root, TIMER_MOTION, 15, None);
            }
        }
    }
}
impl Ui {
    pub(super) fn wake_animation(&self) {
        self.frames.request(self.windows.main);
    }
    pub(super) fn scroll(&mut self, target: i32, animate: bool) {
        let target = target.clamp(0, self.view.limit());
        self.main.key = None;
        if self.animations && animate && self.view.offset != target {
            self.scroll_to = Some((self.view.offset, target, Instant::now()));
            self.wake_animation();
        } else {
            self.scroll_to = None;
            self.view.offset = target;
            invalidate(self.windows.main);
        }
    }
    pub(super) fn animate(&mut self) {
        let mut busy = self.windows.slide();
        busy |= self.step_window(false);
        busy |= self.advance_theme(false);
        busy |= self.bubbles.tick(self.windows.main, self.animations);
        if let Some((start, end, at)) = self.chat_scroll {
            let t = smooth(at, 140);
            self.view.chat.scroll =
                (start + ((end - start) as f32 * t).round() as i32).clamp(0, self.scroll_max);
            if t >= 1. {
                self.chat_scroll = None;
                if self.view.chat.scroll == 0 {
                    self.view.chat.unread = 0;
                }
            } else {
                busy = true
            }
            invalidate(self.windows.chat);
        }
        if let Some((start, end, at)) = self.scroll_to {
            let t = smooth(at, 140);
            self.view.offset =
                (start + ((end - start) as f32 * t).round() as i32).clamp(0, self.view.limit());
            if t >= 1. {
                self.scroll_to = None
            } else {
                busy = true
            }
            self.main.hover = None;
            invalidate(self.windows.main);
        }
        for (target, hwnd) in [
            (&mut self.main, self.windows.main),
            (&mut self.chat, self.windows.chat),
            (&mut self.quick, self.windows.quick),
        ] {
            if target.action.is_none()
                && target.transitioning.is_none()
                && target.hover_at.is_none()
            {
                continue;
            }
            if target.motion() {
                busy = true;
            } else {
                target.action = None;
                target.hover_at = None;
                target.transitioning = None;
            }
            invalidate(hwnd);
        }
        if busy {
            self.wake_animation();
        } else {
            unsafe {
                KillTimer(self.windows.main, TIMER_MOTION);
            }
        }
    }
    pub(super) fn drag_scroll(&mut self, x: i32, y: i32, m: u32) -> bool {
        if m == WM_LBUTTONUP && self.scroll_drag.take().is_some() {
            unsafe {
                ReleaseCapture();
            }
            return true;
        }
        if self.view.page != Page::Settings || self.view.dialog() || self.view.limit() == 0 {
            self.scroll_drag = None;
            return false;
        }
        let (a, b) = render::scrollbar(&self.view);
        if m == WM_LBUTTONDOWN && x >= self.view.width - 23 && y > START {
            self.scroll_drag = Some(if (a..a + b).contains(&y) {
                y - a
            } else {
                b / 2
            });
            unsafe {
                SetCapture(self.windows.main);
            }
        }
        if let Some(off) = self.scroll_drag {
            let extent = self.view.height - START - 14 - b;
            self.scroll(
                (y - off - START - 7) * self.view.limit() / extent.max(1),
                false,
            );
            return true;
        }
        false
    }
    pub(super) fn navigate(&mut self, vk: u16, first: bool) -> bool {
        if vk == VK_TAB && !self.main.targets.is_empty() {
            let tabs = &self.main.targets;
            let reverse = unsafe { GetKeyState(VK_SHIFT as i32) < 0 };
            let i = self
                .main
                .key
                .and_then(|k| tabs.iter().position(|(_, t)| *t == k));
            let n = tabs.len();
            let idx = if reverse {
                (i.unwrap_or(0) + n - 1) % n
            } else {
                i.map_or(0, |i| (i + 1) % n)
            };
            self.main.key = Some(tabs[idx].1);
            invalidate(self.windows.main);
            return true;
        }
        if matches!(vk, VK_SPACE | VK_RETURN) && first {
            if let Some(t) = self
                .main
                .key
                .take()
                .filter(|t| self.main.targets.iter().any(|(_, k)| t == k))
            {
                self.tap(t);
                return true;
            }
        }
        if !self.view.dialog() && self.view.page == Page::Settings {
            let y = self.scroll_to.map_or(self.view.offset, |(_, y, _)| y);
            match vk {
                VK_ESCAPE => self.tap(Tap::Go(Page::Home)),
                VK_HOME => self.scroll(0, true),
                VK_END => self.scroll(self.view.limit(), true),
                VK_DOWN => self.scroll(y + 75, true),
                VK_UP => self.scroll(y - 75, true),
                VK_NEXT => self.scroll(y + self.view.height - START - 40, true),
                VK_PRIOR => self.scroll(y - self.view.height + START + 40, true),
                _ => return false,
            }
            return true;
        }
        false
    }
    pub(super) fn join_network(&mut self, peer: Device) {
        if self.view.tunnel.is_some()
            || self.queued
            || self.view.status != Status::Online
            || self.view.update.progress.is_some()
            || self
                .view
                .session
                .as_ref()
                .is_some_and(|s| s.link.peer.id != peer.id)
        {
            self.note("请先结束当前连接");
            return;
        }
        self.queued = self.send(Command::Lan(peer));
        if !self.queued {
            self.note("暂时不能组网，请重新连接节点");
        }
    }
    pub(super) fn disconnect_lan(&mut self) {
        if let Some(t) = &self.view.tunnel {
            t.link.stop();
        }
    }
}
