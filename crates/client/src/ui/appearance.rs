//! Only the main window gets a temporary composited layer. No capture,
//! per-frame desktop copies or changes to the stream and popup HWNDs.
use super::*;
use std::time::Duration;
pub(super) const FINISH_WINDOW: usize = 71;
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Change {
    Launch,
    Restore,
    Minimize,
    Exit,
}
impl Change {
    fn millis(self) -> u64 {
        match self {
            Self::Launch => 215,
            Self::Restore => 176,
            Self::Minimize => 145,
            Self::Exit => 125,
        }
    }
    fn entering(self) -> bool {
        matches!(self, Self::Launch | Self::Restore)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pose {
    x: i32,
    y: i32,
    opacity: u8,
}
const OPEN: Pose = Pose {
    x: 0,
    y: 0,
    opacity: 255,
};
impl Pose {
    fn between(self, to: Self, t: f32) -> Self {
        let blend = |a: i32, b: i32| a + ((b - a) as f32 * t).round() as i32;
        Self {
            x: blend(self.x, to.x),
            y: blend(self.y, to.y),
            opacity: blend(self.opacity.into(), to.opacity.into()).clamp(0, 255) as u8,
        }
    }
}
pub(super) struct WindowMotion {
    kind: Change,
    origin: (i32, i32),
    from: Pose,
    to: Pose,
    last: Pose,
    start: Instant,
    length: Duration,
}
impl WindowMotion {
    fn sample(&self, at: Instant) -> (Pose, bool) {
        let passed = at.saturating_duration_since(self.start);
        if passed >= self.length {
            return (self.to, true);
        }
        let t = passed.as_secs_f32() / self.length.as_secs_f32();
        let progress = if self.kind.entering() {
            1. - (1. - t).powi(3)
        } else {
            t * t * (1.68 - 0.68 * t)
        };
        (self.from.between(self.to, progress), false)
    }
    fn draw(&mut self, h: HWND, p: Pose) -> bool {
        if p.opacity != self.last.opacity
            && unsafe { SetLayeredWindowAttributes(h, 0, p.opacity, LWA_ALPHA) } == 0
        {
            return false;
        }
        if (p.x, p.y) != (self.last.x, self.last.y) {
            unsafe {
                if IsIconic(h) == 0
                    && SetWindowPos(
                        h,
                        null_mut(),
                        self.origin.0 + p.x,
                        self.origin.1 + p.y,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                    ) == 0
                {
                    return false;
                }
            }
        }
        self.last = p;
        true
    }
}

impl Ui {
    pub(super) fn folding(&self) -> bool {
        self.window_motion
            .as_ref()
            .is_some_and(|a| a.kind == Change::Minimize)
    }
    // Do not move a placement captured on a previous monitor or restore
    // stale coordinates after the user starts dragging the window.
    pub(super) fn interrupt_window(&mut self, keep_position: bool) {
        if let Some(mut motion) = self.window_motion.take() {
            if !keep_position {
                let _ = motion.draw(self.windows.main, OPEN);
            }
            self.remove_layer();
            if motion.kind == Change::Exit {
                unsafe {
                    PostQuitMessage(0);
                }
            }
        }
    }
    fn remove_layer(&self) {
        let h = self.windows.main;
        unsafe {
            KillTimer(h, FINISH_WINDOW);
            SetLayeredWindowAttributes(h, 0, 255, LWA_ALPHA);
            let style = GetWindowLongPtrW(h, GWL_EXSTYLE);
            SetWindowLongPtrW(h, GWL_EXSTYLE, style & !(WS_EX_LAYERED as isize));
            if IsWindowVisible(h) != 0 && IsIconic(h) == 0 {
                invalidate(h);
            }
        }
    }
    pub(super) fn transition(&mut self, kind: Change) -> bool {
        let h = self.windows.main;
        if !self.animations
            || self.view.active()
            || unsafe { IsIconic(h) != 0 }
            || (!kind.entering() && unsafe { IsWindowVisible(h) == 0 })
        {
            self.interrupt_window(false);
            return false;
        }
        if let Some(old) = &self.window_motion {
            if old.kind == kind || old.kind == Change::Exit {
                return true;
            }
        }
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(h, &mut rect) } == 0 {
            self.interrupt_window(false);
            return false;
        }
        let d = |n| px(n, self.windows.scale);
        let (ox, oy) = match kind {
            Change::Launch => (0, d(12)),
            Change::Exit => (0, d(6)),
            _ => {
                let screen = work_area(h);
                let work = screen.rcWork;
                let full = screen.rcMonitor;
                if work.left > full.left {
                    (-d(17), d(7))
                } else if work.right < full.right {
                    (d(17), d(7))
                } else {
                    (
                        if self.view.prefs.minimize_to_tray {
                            d(10)
                        } else {
                            0
                        },
                        if work.top > full.top { -d(16) } else { d(16) },
                    )
                }
            }
        };
        let hidden = Pose {
            x: ox,
            y: oy,
            opacity: 0,
        };
        let (origin, from, initial) = if let Some(old) = self.window_motion.take() {
            (old.origin, old.last, old.last)
        } else {
            unsafe {
                let style = GetWindowLongPtrW(h, GWL_EXSTYLE);
                if style as u32 & WS_EX_LAYERED != 0 {
                    return false;
                }
                SetWindowLongPtrW(h, GWL_EXSTYLE, style | WS_EX_LAYERED as isize);
                if GetWindowLongPtrW(h, GWL_EXSTYLE) as u32 & WS_EX_LAYERED == 0 {
                    return false;
                }
            }
            (
                (rect.left, rect.top),
                if kind.entering() { hidden } else { OPEN },
                OPEN,
            )
        };
        let to = if kind.entering() { OPEN } else { hidden };
        let mut animation = WindowMotion {
            kind,
            origin,
            from,
            to,
            last: initial,
            start: Instant::now(),
            length: Duration::from_millis(kind.millis()),
        };
        // Even a compositor reset must not strand an invisible app.
        if unsafe { SetTimer(h, FINISH_WINDOW, kind.millis() as u32 + 200, None) } == 0
            || !animation.draw(h, from)
        {
            self.remove_layer();
            return false;
        }
        if initial == OPEN
            && from == OPEN
            && unsafe { SetLayeredWindowAttributes(h, 0, 255, LWA_ALPHA) } == 0
        {
            self.remove_layer();
            return false;
        }
        self.window_motion = Some(animation);
        self.wake_animation();
        true
    }
    pub(super) fn step_window(&mut self, watchdog: bool) -> bool {
        let Some(mut a) = self.window_motion.take() else {
            return false;
        };
        let h = self.windows.main;
        let (point, done) = a.sample(Instant::now());
        // A queued timeout from an earlier, interrupted motion must not
        // force a newer animation to jump ahead.
        if watchdog && !done {
            unsafe {
                SetTimer(h, FINISH_WINDOW, 100, None);
            }
        }
        if a.draw(h, point) && !done {
            self.window_motion = Some(a);
            return true;
        }
        if a.kind.entering() {
            let _ = a.draw(h, OPEN);
        } else {
            // Restore geometry while transparent, before ShowWindow records
            // a minimized placement. Repeated restores must never drift.
            let _ = a.draw(
                h,
                Pose {
                    x: 0,
                    y: 0,
                    opacity: 0,
                },
            );
            match a.kind {
                Change::Minimize => self.finish_minimize(),
                Change::Exit => unsafe {
                    ShowWindow(h, SW_HIDE);
                    PostQuitMessage(0);
                },
                _ => {}
            }
        }
        self.remove_layer();
        false
    }
}
