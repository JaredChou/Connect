//! Colour changes are scoped to the main window. Game frames, chat and
//! controller overlays have their own surfaces and palettes.
use super::canvas::SUCCESS;
use super::*;
use std::{cell::Cell, time::Duration};

const TO_DARK_MS: u64 = 1000;
const TO_LIGHT_MS: u64 = 2000;
pub(super) const DRAG_TICK: usize = 70;
#[derive(Clone, Copy)]
struct Fade {
    from: f32,
    to: f32,
    start: Instant,
    length: Duration,
}
pub(super) struct Theme {
    pub(super) level: f32,
    chosen: Option<bool>,
    fade: Option<Fade>,
    last_frame: Option<Instant>,
}
fn target(dark: bool) -> f32 {
    if dark { 1. } else { 0. }
}
impl Theme {
    pub(super) fn new(dark: bool) -> Self {
        Self {
            level: target(dark),
            chosen: None,
            fade: None,
            last_frame: None,
        }
    }
    pub(super) fn chosen(&self) -> Option<bool> {
        self.chosen
    }
    pub(super) fn choose(&mut self, dark: bool) {
        self.chosen = Some(dark);
    }
    pub(super) fn moving(&self) -> bool {
        self.fade.is_some()
    }
    fn set(&mut self, dark: bool, animate: bool, now: Instant) {
        let to = target(dark);
        if !animate {
            self.level = to;
            self.fade = None;
            return;
        }
        if self.fade.is_some_and(|f| f.to == to) {
            return;
        }
        self.advance(now);
        if self.level == to {
            self.fade = None;
            return;
        }
        let duration = if dark { TO_DARK_MS } else { TO_LIGHT_MS };
        self.fade = Some(Fade {
            from: self.level,
            to,
            start: now,
            length: Duration::from_millis(duration),
        });
    }
    fn advance(&mut self, now: Instant) {
        let Some(f) = self.fade else {
            return;
        };
        let t = now.saturating_duration_since(f.start).as_secs_f32() / f.length.as_secs_f32();
        self.last_frame = Some(now);
        if t >= 1. {
            self.level = f.to;
            self.fade = None;
        } else {
            // Peak speed at one third. A small linear component keeps the
            // last shades moving even on an 8-bit desktop.
            let ease = t * (0.14 + 0.86 * t * (6. - 8. * t + 3. * t * t));
            self.level = (f.from + (f.to - f.from) * ease).clamp(0., 1.);
        }
    }
}

// Surfaces remain neutral. Accent fills have a separate role from text to
// keep white button labels legible even when link text becomes pale purple.
pub(super) fn color(light: u32, t: f32) -> u32 {
    if t <= 0. {
        return light;
    }
    let dark = match light {
        BG => 0xff191919,
        WHITE => 0xff242424,
        LINE => 0xff393939,
        SOFT => 0xff323232,
        INK => 0xfff4f4f4,
        MUTED => 0xffbcbcbc,
        FADE => 0xffa7a7aa,
        DARK => 0xff454549,
        ACCENT => 0xffb39aff,
        TINT => 0xff382f50,
        MINT => 0xffd7ccff,
        AMBER => 0xffffbd68,
        SUCCESS => 0xff3dd79a,
        RED => 0xffff909a,
        CORAL => 0xff47292f,
        0xff3044d1 => 0xff865cf0,
        0xff363a60 => 0xff515155,
        0xffdce4ff | 0xffe0e5ff => 0xff473768,
        0xfff9dfe1 => 0xff56333a,
        0xffadb3c9 => 0xff646468,
        0xffc5cad9 => 0xff56565a,
        0xff3547da => 0xff9169fa,
        0xffe0e4ec => 0xff4d4d4d,
        0x90ffffff => 0x903e3e3e,
        0xff989eae => 0xff909092,
        0xffb7bcd0 => 0xff818185,
        0xffa5acbf => 0xff929297,
        0xfff7f8ff => 0xff302c39,
        0xffebedf5 => 0xff303030,
        0xffb9c0d2 => 0xff5b5b60,
        0xffe2e7f4 => 0xff525258,
        0xff5279cc => 0xffadbeff,
        0x050f1436 => 0x10000000,
        0x64151c36 => 0x99000000,
        0xf720263e => 0xfa3a3a3a,
        0x150f153a => 0x30000000,
        0x17052529 => 0x42000000,
        0x25061c40 => 0x55000000,
        0xff3349ef => 0xff986fff,
        0xff738fff => 0xffd3beff,
        0xff323a57 | 0xff353956 => 0xff909096,
        _ => return light,
    };
    // Keep the foreground's contrast reversal short. A long mid-grey
    // interval makes every label disappear in the middle of the fade.
    let t = if matches!(light, INK | MUTED | FADE | AMBER | RED | ACCENT) {
        let x = ((t - 0.45) / 0.21).clamp(0., 1.);
        0.16 * t + 0.84 * x * x * (3. - 2. * x)
    } else {
        t
    };
    mix(light, dark, t)
}
pub(super) fn fill(light: u32, t: f32) -> u32 {
    if light == ACCENT {
        mix(ACCENT, 0xff7651dc, t)
    } else {
        color(light, t)
    }
}

fn rgb(color: u32) -> u32 {
    (color & 0xff00) | ((color & 255) << 16) | ((color >> 16) & 255)
}
thread_local! {
    static EDIT:Cell<(u32,u32)>=const{Cell::new((0xffffff,0x281b17))};
}
pub(super) fn edit_colors() -> (u32, u32) {
    EDIT.get()
}
impl Ui {
    pub(super) fn finish_theme(&mut self) {
        if let Some(f) = self.view.theme.fade.take() {
            self.view.theme.level = f.to;
            unsafe {
                KillTimer(self.windows.main, DRAG_TICK);
            }
            self.sync_colors();
        }
    }
    pub(super) fn apply_theme(&mut self, dark: bool) {
        self.view.theme.set(dark, self.animations, Instant::now());
        self.sync_colors();
        if self.view.theme.moving() {
            self.wake_animation();
        }
    }
    pub(super) fn sync_colors(&self) {
        let t = self.view.theme.level;
        EDIT.set((rgb(color(WHITE, t)), rgb(color(INK, t))));
        platform::border_color(self.windows.main, rgb(mix(0xffd8dce6, 0xff414141, t)));
        invalidate(self.windows.main);
        if !self.windows.name.is_null() {
            invalidate(self.windows.name);
        }
    }
    pub(super) fn advance_theme(&mut self, dragging: bool) -> bool {
        if !self.view.theme.moving() {
            return false;
        }
        let now = Instant::now();
        if dragging
            && self
                .view
                .theme
                .last_frame
                .is_some_and(|a| now.saturating_duration_since(a) < Duration::from_millis(6))
        {
            return true;
        }
        self.view.theme.advance(now);
        self.sync_colors();
        if !self.view.theme.moving() {
            unsafe {
                KillTimer(self.windows.main, DRAG_TICK);
            }
        }
        self.view.theme.moving()
    }
}

// User32 runs a nested dispatcher while dragging the caption. Our outer
// GetMessage loop is suspended, even if the pointer stops mid-drag.
pub(super) fn drag(hwnd: HWND, msg: u32) {
    let repaint = access_ui(|u| {
        if msg == WM_EXITSIZEMOVE {
            unsafe {
                KillTimer(hwnd, DRAG_TICK);
            }
        }
        if !u.view.theme.moving() {
            return false;
        }
        if msg == WM_ENTERSIZEMOVE {
            unsafe {
                SetTimer(hwnd, DRAG_TICK, 15, None);
            }
        }
        let more = u.advance_theme(true);
        if more && msg == WM_EXITSIZEMOVE {
            u.wake_animation();
        }
        true
    })
    .unwrap_or(false);
    // Never synchronously reenter a borrowed Ui from WM_PAINT.
    if repaint {
        unsafe {
            UpdateWindow(hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn opposite_click_is_continuous_and_light_takes_longer() {
        let now = Instant::now();
        let mut a = Theme::new(false);
        let mut b = Theme::new(true);
        a.set(true, true, now);
        b.set(false, true, now);
        let mut last = (0., 1.);
        for i in 1..=100 {
            let at = now + Duration::from_millis(i * 10);
            a.advance(at);
            b.advance(at);
            assert!(a.level >= last.0 && b.level <= last.1);
            last = (a.level, b.level);
        }
        assert!(!a.moving() && a.level == 1. && b.moving());
        let at = now + Duration::from_millis(1000);
        b.set(true, true, at);
        assert!((b.level - last.1).abs() < 0.0001);
        b.advance(at + Duration::from_millis(1000));
        assert_eq!(b.level, 1.);
        b.set(false, false, at);
        assert_eq!(b.level, 0.);
        assert!(!b.moving());
        for role in [BG, WHITE, SOFT, LINE] {
            let c = color(role, 1.);
            assert_eq!(c & 255, c >> 8 & 255);
            assert_eq!(c & 255, c >> 16 & 255);
        }
    }
    #[test]
    fn brighter_surface_eases_through_the_second_half() {
        for (dark, duration) in [(true, 1000), (false, 2000)] {
            let now = Instant::now();
            let mut a = Theme::new(!dark);
            a.set(dark, true, now);
            let mut last = a.level;
            let mut step = 1.;
            for tenth in 1..=10 {
                a.advance(now + Duration::from_millis(tenth * duration / 10));
                let delta = (a.level - last).abs();
                assert!(delta > 0.);
                if tenth > 5 {
                    assert!(delta < step);
                }
                step = delta;
                last = a.level;
                assert_eq!(a.moving(), tenth < 10);
            }
            assert_eq!(a.level, target(dark));
        }
    }
}
