//! A short-lived stack of independent, non-activating windows. Only the
//! latest live notices exist here. Conversation history is kept separately.
use super::*;
use std::{collections::VecDeque, time::Duration};
const HOLD: u64 = 4900;
const FADE: u64 = 180;
const RISE: u64 = 195;
const GAP: i32 = 14;
const MIN_H: i32 = 54;
const MIN_W: i32 = 59;
const PAD_W: i32 = 2 * TOAST_INSET + 4;
const PAD_H: i32 = 20;
const RIGHT: i32 = 20;
const MIDPOINT: i32 = MIN_H / 2 + 2;
const TOP: i32 = 8;
// Four complete notices and the bottom half of the previous one. The outgoing
// top edge stays alive just until it has scrolled entirely past the clip.
const MAX: usize = 5;

fn notice_scale(width: i32, height: i32, dpi: u32) -> f32 {
    // The newest short notice is visually centered at mid-height. Fit four
    // and a half short notices above it, reserving a few pixels for rounding.
    // Long messages use the existing top clip instead of shrinking all text.
    let short_stack = (MAX as i32 - 1) * (MIN_H + GAP) + MIN_H / 2;
    (dpi.max(96) as f32 / 96.)
        .min((width - 10) as f32 / (TW + RIGHT) as f32)
        .min((height / 2 - 5) as f32 / (short_stack + TOP - MIDPOINT) as f32)
        .clamp(0.5, 4.)
}

fn monitor_dpi(anchor: HWND) -> u32 {
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
    // A foreground game may report 96 DPI even on a scaled monitor.
    unsafe {
        let monitor = MonitorFromWindow(anchor, MONITOR_DEFAULTTOPRIMARY);
        let (mut x, mut y) = (0, 0);
        if !monitor.is_null()
            && GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y) == 0
            && x > 0
        {
            x
        } else {
            GetDpiForWindow(anchor)
        }
    }
}
// The popup is sized once, when the message arrives. The full text is
// retained in the chat even when only the first three lines fit on screen.
pub(super) fn measure(text: &mut String, scale: f32) -> (i32, i32) {
    let dc = unsafe { CreateCompatibleDC(null_mut()) };
    if dc.is_null() {
        return (TW, TH);
    }
    let size = Canvas::new(dc, scale)
        .map(|c| {
            let measure = |s: &str| c.measure(s, TOAST_FONT, TW - PAD_W);
            let (mut w, mut h) = measure(text);
            if h + PAD_H > TH {
                let mut bounds: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
                bounds.push(text.len());
                let i = bounds
                    .partition_point(|b| measure(&format!("{}…", &text[..*b])).1 + PAD_H <= TH);
                text.truncate(bounds[i.saturating_sub(1)]);
                text.push('…');
                (w, h) = measure(text);
            }
            if h > TOAST_FONT * 19 / 10 {
                w = bubble_text(&c, text, TW - PAD_W, TOAST_FONT).0;
            }
            ((w + PAD_W).clamp(MIN_W, TW), (h + PAD_H).clamp(MIN_H, TH))
        })
        .unwrap_or((TW, TH));
    unsafe {
        DeleteDC(dc);
    }
    size
}
fn visible_height(heights: impl Iterator<Item = i32>, gap: i32) -> i32 {
    heights
        .take(MAX)
        .enumerate()
        .map(|(i, h)| if i == MAX - 1 { h / 2 } else { h + gap })
        .sum()
}
fn lifespan(age: u64, animate: bool) -> (f32, i32) {
    if !animate {
        return (if age < HOLD { 1. } else { 0. }, 0);
    }
    let t = (age as f32 / RISE as f32).clamp(0., 1.);
    let leave = (age.saturating_sub(HOLD) as f32 / FADE as f32).clamp(0., 1.);
    let opacity = (t * 1.65).min(1.) * (1. - leave * leave * (3. - 2. * leave));
    let offset = ((1. - t).powi(3) * 34. - 12. * leave * leave).round() as i32;
    (opacity, offset)
}
fn crop(y: i32, limit: &mut i32, height: i32, gap: i32) -> i32 {
    let clipped = (y - *limit).max(0);
    *limit = (*limit).min(y - height - gap);
    clipped
}
struct Notice {
    hwnd: HWND,
    text: String,
    w: i32,
    h: i32,
    ceiling: i32,
    mine: bool,
    at: Instant,
    entered: Instant,
    moved: Instant,
    from: i32,
    to: i32,
    x: i32,
    bottom: i32,
    scale: f32,
    cropped: i32,
    end: i32,
    alpha: u8,
}
impl Notice {
    fn pos(&self) -> i32 {
        self.from + ((self.to - self.from) as f32 * smooth(self.moved, RISE)).round() as i32
    }
    fn region(&mut self, top: i32, end: i32) {
        if top == self.cropped && end == self.end {
            return;
        }
        let scale = self.scale;
        let w = px(self.w, scale);
        let h = px(self.h, scale);
        let d = px(2 * TOAST_RADIUS, scale);
        unsafe {
            let region = CreateRoundRectRgn(0, 0, w + 1, h + 1, d, d);
            if region.is_null() {
                return;
            }
            if top > 0 || end < h {
                let box2 = CreateRectRgn(0, top, w, end);
                if box2.is_null() {
                    DeleteObject(region);
                    return;
                }
                CombineRgn(region, region, box2, RGN_AND);
                DeleteObject(box2);
            }
            let reveal = top < self.cropped || end > self.end;
            if SetWindowRgn(self.hwnd, region, i32::from(reveal)) == 0 {
                DeleteObject(region);
            } else {
                self.cropped = top;
                self.end = end;
            }
        }
    }
}
impl Drop for Notice {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.hwnd);
        }
    }
}
#[derive(Default)]
pub(super) struct Bubbles {
    pub(super) host: bool,
    stack: VecDeque<Notice>,
    sent: VecDeque<(Instant, String)>,
    hint: Option<Notice>,
}
impl Bubbles {
    #[cfg(test)]
    pub(super) fn snapshot(&self) -> Vec<(String, i32, u8)> {
        self.stack
            .iter()
            .rev()
            .map(|n| (n.text.clone(), n.cropped, n.alpha))
            .collect()
    }
    #[cfg(test)]
    pub(super) fn ignores_clicks(&self) -> bool {
        let mask = WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_NOACTIVATE;
        !self.stack.is_empty()
            && self
                .stack
                .iter()
                .all(|n| unsafe { (GetWindowLongPtrW(n.hwnd, GWL_EXSTYLE) as u32 & mask) == mask })
    }
    #[cfg(test)]
    pub(super) fn newest_is_mine(&self) -> bool {
        self.stack.back().is_some_and(|n| n.mine)
    }
    pub(super) fn clear(&mut self, root: HWND) {
        self.stack.clear();
        self.hint = None;
        self.sent.clear();
        unsafe {
            KillTimer(root, TIMER_TOAST);
        }
    }
    pub(super) fn get(&self, hwnd: HWND) -> Option<(&str, f32, bool, i32, i32)> {
        self.stack
            .iter()
            .chain(self.hint.iter())
            .find(|n| n.hwnd == hwnd)
            .map(|n| (n.text.as_str(), n.scale, n.mine, n.w, n.h))
    }
    pub(super) fn has(&self, hwnd: HWND) -> bool {
        self.get(hwnd).is_some()
    }
    // A sent line is already visible in the editor. On closing, only show
    // what is still live, exactly once, without restarting the send clock.
    pub(super) fn sent(&mut self, text: String) {
        if self.sent.len() == MAX {
            self.sent.pop_front();
        }
        self.sent.push_back((Instant::now(), text));
    }
    pub(super) fn reveal_sent(&mut self, root: HWND, animate: bool) -> bool {
        let mut moving = false;
        while let Some((at, text)) = self.sent.pop_front() {
            if at.elapsed() < Duration::from_millis(HOLD) {
                moving |= self.insert(root, text, true, at, animate, false);
            }
        }
        moving
    }
    pub(super) fn push(&mut self, root: HWND, text: String, animate: bool) -> bool {
        self.insert(root, text, false, Instant::now(), animate, false)
    }
    pub(super) fn typing(&mut self, root: HWND, active: bool, animate: bool) -> bool {
        if !active {
            self.hint = None;
            return false;
        }
        if self.hint.is_none() {
            return self.insert(
                root,
                "对方正在输入…".into(),
                false,
                Instant::now(),
                animate,
                true,
            );
        }
        false
    }
    fn insert(
        &mut self,
        root: HWND,
        mut text: String,
        mine: bool,
        at: Instant,
        animate: bool,
        hint: bool,
    ) -> bool {
        let anchor = unsafe { GetForegroundWindow() };
        let r = work_area(anchor).rcWork;
        let scale = notice_scale(r.right - r.left, r.bottom - r.top, monitor_dpi(anchor));
        let (width, height) = measure(&mut text, scale);
        let right = r.right - px(RIGHT, scale);
        let x = right - px(width, scale);
        // Keep the newest message at the right-hand midpoint, leaving
        // the lower corner free. The typing indicator sits below the stack.
        let bottom = r.top + (r.bottom - r.top) / 2 + px(MIDPOINT, scale);
        if self.stack.front().is_some_and(|n| {
            n.x + px(n.w, n.scale) != right || n.bottom != bottom || n.scale != scale
        }) {
            self.clear(root);
        }
        let Ok(hwnd) = platform::create(
            "Connect.Open.Popup",
            "Connect · 消息",
            WS_POPUP,
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            null_mut(),
        ) else {
            return false;
        };
        let now = Instant::now();
        self.stack
            .retain(|n| n.at.elapsed().as_millis() < u128::from(HOLD + FADE));
        // Reserve one transient window while the oldest half slides off.
        // Never queue a backlog of animations during a burst.
        while !hint && self.stack.len() >= MAX + usize::from(animate) {
            self.stack.pop_front();
        }
        let h = px(height, scale);
        let mut new = Notice {
            hwnd,
            text,
            w: width,
            h: height,
            ceiling: bottom - r.top - px(TOP, scale),
            mine,
            at,
            entered: now,
            moved: now,
            from: h,
            to: h,
            x,
            bottom,
            scale,
            cropped: -1,
            end: h,
            alpha: 0,
        };
        unsafe {
            SetLayeredWindowAttributes(hwnd, 0, 0, LWA_ALPHA);
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                x,
                bottom - h,
                px(width, scale),
                h,
                SWP_NOACTIVATE,
            );
            new.region(0, h);
            if self.host && !platform::protect_window(hwnd) {
                return false;
            }
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        if hint {
            new.bottom += h + px(GAP, scale);
            self.hint = Some(new);
        } else {
            self.stack.push_back(new);
            let mut to = 0;
            for n in self.stack.iter_mut().rev() {
                to += px(n.h, scale);
                n.from = if animate { n.pos() } else { to };
                n.to = to;
                n.moved = now;
                to += px(GAP, scale);
            }
        }
        invalidate(hwnd);
        self.tick(root, animate)
    }
    pub(super) fn tick(&mut self, root: HWND, animate: bool) -> bool {
        let Some(first) = self.stack.front().or(self.hint.as_ref()) else {
            return false;
        };
        let gap = px(GAP, first.scale);
        let edge = visible_height(self.stack.iter().rev().map(|n| px(n.h, n.scale)), gap)
            .min(first.ceiling);
        let mut limit = edge;
        let mut hint_limit = i32::MAX;
        let now = Instant::now();
        let mut moving = false;
        let mut wake = u64::MAX;
        let mut render = |n: &mut Notice, hint: bool| {
            let age = now.saturating_duration_since(n.at).as_millis() as u64;
            if !hint && age >= HOLD + if animate { FADE } else { 0 } {
                return false;
            }
            let entering = now.saturating_duration_since(n.entered).as_millis() as u64;
            let (mut opacity, mut dy) =
                lifespan(if hint { age.min(HOLD - 1) } else { age }, animate);
            if animate && entering < RISE {
                let (intro, offset) = lifespan(entering, true);
                opacity = opacity.min(intro);
                dy = offset + if age >= HOLD { dy } else { 0 };
            }
            let y = n.pos() - px(dy, n.scale);
            let height = px(n.h, n.scale);
            if !hint && y >= edge + height {
                return false;
            }
            let clipped = crop(
                y,
                if hint { &mut hint_limit } else { &mut limit },
                height,
                gap,
            );
            let end = height.min(y);
            let alpha = if clipped >= end {
                0
            } else {
                (opacity * 255.).round() as u8
            };
            if alpha != 0 {
                n.region(clipped, end);
            }
            unsafe {
                SetWindowPos(
                    n.hwnd,
                    null_mut(),
                    n.x,
                    n.bottom - y,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
                );
                if alpha != n.alpha {
                    SetLayeredWindowAttributes(n.hwnd, 0, alpha, LWA_ALPHA);
                    n.alpha = alpha;
                }
            }
            if animate
                && (entering < RISE
                    || !hint && age >= HOLD
                    || now.saturating_duration_since(n.moved) < Duration::from_millis(RISE))
            {
                moving = true;
            }
            if !hint && age < HOLD {
                wake = wake.min(HOLD - age);
            }
            true
        };
        self.stack.retain_mut(|n| render(n, false));
        if let Some(n) = self.hint.as_mut() {
            render(n, true);
        }
        unsafe {
            if moving || wake == u64::MAX {
                KillTimer(root, TIMER_TOAST);
            } else {
                SetTimer(root, TIMER_TOAST, wake.max(1) as u32, None);
            }
        }
        moving
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn right_edge_midpoint_and_short_stack_fit_at_fractional_dpi() {
        for (width, height, dpi) in [
            (800, 552, 96),
            (1280, 672, 120),
            (1366, 720, 120),
            (1920, 1032, 96),
            (1920, 1008, 144),
            (2560, 1356, 168),
            (3840, 2064, 192),
            (3840, 2016, 288),
            (7680, 4128, 384),
        ] {
            let scale = notice_scale(width, height, dpi);
            let center = height / 2;
            let bottom = center + px(MIDPOINT, scale);
            let row = px(MIN_H, scale);
            let edge = visible_height(std::iter::repeat_n(row, 6), px(GAP, scale));
            assert!(
                bottom - edge >= px(TOP, scale),
                "{height}@{dpi} cropped short stack"
            );
            assert!((bottom - row / 2 - center - px(2, scale)).abs() <= 1);
            assert!(px(TW, scale) + px(RIGHT, scale) < width);
            assert!(bottom + px(GAP + MIN_H, scale) < height);
            if height >= 560 * dpi as i32 / 96 {
                assert_eq!(scale, dpi as f32 / 96.);
            }
        }
    }

    // GDI+ measurement uses a private memory DC only. No window, display
    // capture, real desktop, input, user settings or on-disk snapshots.
    #[test]
    fn measure_notifications_without_growing_the_dialog() -> Result<()> {
        let _lib = Library::init()?;
        let dc = unsafe { CreateCompatibleDC(null_mut()) };
        ensure!(!dc.is_null());
        for scale in [1., 1.25, 1.5, 1.75, 2., 2.5, 3., 4.] {
            let c = Canvas::new(dc, scale).context("memory canvas")?;
            let short = "在吗";
            let (old_w, old_h) = c.measure(short, CHAT_FONT, 274);
            let old = (
                px((old_w + 30).clamp(46, 304), scale),
                px((old_h + 16).clamp(42, 102), scale),
            );
            let (w, h) = measure(&mut short.to_owned(), scale);
            eprintln!(
                "{}%: edge font {} -> {} px; short {}x{} -> {}x{} px; max {}x{} px",
                (scale * 100.) as u32,
                px(CHAT_FONT, scale),
                px(TOAST_FONT, scale),
                old.0,
                old.1,
                px(w, scale),
                px(h, scale),
                px(TW, scale),
                px(TH, scale)
            );
            ensure!(
                CHAT_FONT == 18
                    && w < 110
                    && h <= MIN_H + 3
                    && px(w, scale) > old.0
                    && px(h, scale) > old.1
            );
            for text in [
                "好".to_string(),
                "对方正在输入…".to_string(),
                "等一下我调整分辨率，别急，马上就好！".to_string(),
                "1920×1080 / 144 Hz • 再开一局吗？".to_string(),
                "很长的消息😃.aB123 需要稳定换行。".repeat(12),
                "W".repeat(200),
                "1\n2\n3\n4\n5".to_string(),
            ] {
                let mut notice = text.clone();
                let (w, h) = measure(&mut notice, scale);
                ensure!((MIN_W..=TW).contains(&w) && (MIN_H..=TH).contains(&h));
                let (tw, th) = c.measure(&notice, TOAST_FONT, w - TOAST_INSET * 2);
                ensure!(
                    th <= h - 8 && tw <= w - TOAST_INSET * 2 + 1,
                    "layout overflow at {scale}: {tw}x{th} in {w}x{h} for {notice:?}"
                );
                if notice != text {
                    ensure!(
                        notice.ends_with('…')
                            && text.starts_with(notice.strip_suffix('…').unwrap())
                    );
                }
                if text.len() > 180 {
                    ensure!(notice.ends_with('…'));
                }
            }
        }
        unsafe {
            DeleteDC(dc);
        }
        Ok(())
    }

    #[test]
    fn four_and_a_half_independent_messages() {
        for scale in [0.75, 1., 1.25, 1.5, 1.75, 2., 3., 4.] {
            let heights = [55, 89, TH, MIN_H, 95, 70].map(|h| px(h, scale));
            let gap = px(GAP, scale);
            let mut limit = visible_height(heights.iter().copied(), gap);
            let mut y = 0;
            let mut tops = [0; 6];
            for (i, h) in heights.iter().enumerate() {
                y += h;
                tops[i] = y;
                y += gap;
            }
            for i in (0..6).rev() {
                let pixels = crop(tops[i], &mut limit, heights[i], gap);
                if i < 4 {
                    assert_eq!(pixels, 0);
                } else if i == 4 {
                    assert_eq!(pixels, heights[i] - heights[i] / 2);
                } else {
                    assert!(pixels >= heights[i]);
                }
            }
        }
        assert_eq!(lifespan(HOLD - 1, true), (1., 0));
        assert!(lifespan(HOLD + 90, true).0 < 0.6);
        assert_eq!(lifespan(HOLD + FADE, true).0, 0.);
        assert_eq!(lifespan(0, false), (1., 0));
    }
}
