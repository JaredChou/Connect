//! Only foreground viewer window messages are forwarded. No keyboard hooks.
//! Desktop coordinates refer to the actual displayed content, never its bars.
use crate::model::{Access, Guard, Input};
use std::{collections::BTreeMap, mem::size_of, sync::atomic::Ordering};
use windows_sys::Win32::{
    Foundation::{HWND, POINT},
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};
pub const MARK: usize = 0x434e4354;
pub(crate) const MAX_INPUT_AGE: std::time::Duration = std::time::Duration::from_millis(300);
// Both action queues hold 256 entries. Let motion yield the last slots to
// keyboard, button, focus and permission changes under extreme backpressure.
pub(crate) const CONTROL_RESERVE: usize = 16;
// Leading edge is immediate. Desktop and reliable transport use a fixed
// interval. Cumulative game datagrams can borrow two slots after idle so
// scheduler jitter at 1000 Hz does not turn into a whole extra timer tick.
#[derive(Default)]
pub struct PointerBatch {
    due: Option<std::time::Instant>,
    tail: Option<(std::time::Instant, Input)>,
    direct_game: bool,
}
impl PointerBatch {
    pub fn direct_game(&mut self, enabled: bool) {
        if self.direct_game != enabled {
            self.direct_game = enabled;
            if self.tail.is_none() {
                self.due = None;
            }
        }
    }
    pub fn push(
        &mut self,
        at: std::time::Instant,
        event: Input,
        now: std::time::Instant,
    ) -> Option<(std::time::Instant, Input)> {
        if now.saturating_duration_since(at) > MAX_INPUT_AGE {
            return None;
        }
        // A delayed wake must not make an old displacement appear fresh
        // by combining it with the first sample after the pause.
        if let Some((previous_at, previous)) = self.tail.replace((at, event))
            && now.saturating_duration_since(previous_at) <= MAX_INPUT_AGE
        {
            match (previous, event) {
                (Input::Delta(x, y), Input::Delta(a, b)) => {
                    // Never clip either axis. Forward the entire older sample
                    // first and leave the new one at the original deadline.
                    let (Some(x), Some(y)) = (x.checked_add(a), y.checked_add(b)) else {
                        return Some((previous_at, previous));
                    };
                    if x == 0 && y == 0 {
                        self.tail = None;
                        return None;
                    }
                    self.tail = Some((at, Input::Delta(x, y)));
                }
                // Absolute reports describe a position, so the newest wins.
                (Input::Move(..), Input::Move(..)) => {}
                // A position must never replace an accumulated displacement.
                _ => return Some((previous_at, previous)),
            }
        }
        if self.due.is_none_or(|d| d <= now) {
            self.flush(now)
        } else {
            None
        }
    }
    pub fn flush(&mut self, now: std::time::Instant) -> Option<(std::time::Instant, Input)> {
        let item = self.tail.take()?;
        let base = if self.direct_game && matches!(item.1, Input::Delta(..)) {
            // The virtual send time never jumps ahead on a forced flush,
            // nor can an idle period accumulate an unbounded burst.
            let floor = now
                .checked_sub(std::time::Duration::from_millis(2))
                .unwrap_or(now);
            self.due.unwrap_or(floor).clamp(floor, now)
        } else {
            now
        };
        self.due = Some(base + std::time::Duration::from_millis(1));
        Some(item)
    }
    pub fn deadline(&self) -> Option<std::time::Instant> {
        self.tail.and(self.due)
    }
}
#[test]
fn pointer_batch_does_not_delay_a_stop_or_reorder_clicks() {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let mut batch = PointerBatch::default();
    for i in 0..8 {
        let at = start + Duration::from_micros(i * 125);
        let sent = batch.push(at, Input::Delta(1, -2), at);
        assert_eq!(sent.is_some(), i == 0);
        if i != 0 {
            assert_eq!(batch.deadline(), Some(start + Duration::from_millis(1)));
        }
    }
    assert_eq!(batch.flush(start).unwrap().1, Input::Delta(7, -14));
    assert!(batch.deadline().is_none());
    batch.push(start, Input::Move(1, 3), start);
    batch.push(start, Input::Move(8, 2), start);
    assert_eq!(batch.flush(start).unwrap().1, Input::Move(8, 2));
    assert!(batch.flush(start).is_none());
}
pub const SENSITIVITIES: &[u16] = &[25, 50, 75, 100, 125, 150, 200, 300, 400];
pub fn coordinates(
    window: (i32, i32),
    stream: (u32, u32),
    p: (i32, i32),
    clamp: bool,
) -> Option<(u16, u16)> {
    let (w, h) = (window.0 as i64, window.1 as i64);
    let (sw, sh) = (stream.0 as i64, stream.1 as i64);
    if w < 2 || h < 2 || sw < 2 || sh < 2 {
        return None;
    }
    let (rw, rh) = if w * sh > h * sw {
        ((h * sw + sh / 2) / sh, h)
    } else {
        (w, (w * sh + sw / 2) / sw)
    };
    let x = p.0 as i64 - (w - rw) / 2;
    let y = p.1 as i64 - (h - rh) / 2;
    if !clamp && (x < 0 || y < 0 || x >= rw || y >= rh) {
        return None;
    }
    fn convert(i: i64, n: i64) -> u16 {
        let span = (n - 1).max(1);
        ((i.clamp(0, span) * 65535 + span / 2) / span) as u16
    }
    Some((convert(x, rw), convert(y, rh)))
}
#[derive(Default)]
pub struct Motion {
    rx: i64,
    ry: i64,
}
impl Motion {
    pub fn adjust(&mut self, dx: i32, dy: i32, percent: u16) -> Option<Input> {
        if (dx, dy) == (0, 0) {
            return None;
        }
        if percent == 100 && self.rx == 0 && self.ry == 0 {
            return Some(Input::Delta(
                dx.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                dy.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            ));
        }
        fn scale(v: i32, s: u16, r: &mut i64) -> i16 {
            let raw = v as i64 * s.clamp(10, 800) as i64 + *r;
            *r = raw % 100;
            (raw / 100).clamp(i16::MIN as i64, i16::MAX as i64) as i16
        }
        let x = scale(dx, percent, &mut self.rx);
        let y = scale(dy, percent, &mut self.ry);
        if x == 0 && y == 0 {
            None
        } else {
            Some(Input::Delta(x, y))
        }
    }
}
fn belongs_to_us(hwnd: HWND) -> bool {
    if hwnd.is_null() {
        return false;
    }
    let mut pid = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    pid == std::process::id()
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Desktop,
    PointerOnly,
    Blocked,
}
pub fn focus(guard: &Guard) -> Focus {
    focus_at(guard, unsafe { GetForegroundWindow() })
}
pub(crate) fn focus_at(guard: &Guard, front: HWND) -> Focus {
    if guard.stopped() || guard.shield.load(Ordering::Acquire) {
        Focus::Blocked
    } else if guard.permits_pointer(front as isize) {
        Focus::PointerOnly
    } else if belongs_to_us(front) {
        Focus::Blocked
    } else {
        Focus::Desktop
    }
}
fn over_controls() -> bool {
    unsafe {
        let mut p = POINT::default();
        GetCursorPos(&mut p) == 0 || belongs_to_us(WindowFromPoint(p))
    }
}
fn send(input: INPUT) -> bool {
    unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) == 1 }
}
fn key(vk: u8, scan: u8, extended: bool, down: bool) -> bool {
    let physical = scan != 0 && vk as u16 != VK_PAUSE;
    let dw_flags = if physical { KEYEVENTF_SCANCODE } else { 0 }
        | if extended { KEYEVENTF_EXTENDEDKEY } else { 0 }
        | if down { 0 } else { KEYEVENTF_KEYUP };
    let ki = KEYBDINPUT {
        wVk: if physical { 0 } else { vk as u16 },
        wScan: scan as u16,
        dwFlags: dw_flags,
        time: 0,
        dwExtraInfo: MARK,
    };
    send(INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki },
    })
}
fn mouse(dx: i32, dy: i32, datum: u32, flags: u32) -> bool {
    let mi = MOUSEINPUT {
        dx,
        dy,
        mouseData: datum,
        dwFlags: flags,
        time: 0,
        dwExtraInfo: MARK,
    };
    send(INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi },
    })
}
fn button(id: u8, down: bool) -> bool {
    let (data, flag) = match id {
        0 => (
            0,
            if down {
                MOUSEEVENTF_LEFTDOWN
            } else {
                MOUSEEVENTF_LEFTUP
            },
        ),
        1 => (
            0,
            if down {
                MOUSEEVENTF_RIGHTDOWN
            } else {
                MOUSEEVENTF_RIGHTUP
            },
        ),
        2 => (
            0,
            if down {
                MOUSEEVENTF_MIDDLEDOWN
            } else {
                MOUSEEVENTF_MIDDLEUP
            },
        ),
        3 | 4 => (
            (id - 2) as u32,
            if down {
                MOUSEEVENTF_XDOWN
            } else {
                MOUSEEVENTF_XUP
            },
        ),
        _ => return false,
    };
    mouse(0, 0, data, flag)
}
#[derive(Default)]
pub struct Injector {
    keys: BTreeMap<(u8, bool, u8), ()>,
    buttons: [bool; 5],
    #[cfg(test)]
    pub simulate: bool,
    #[cfg(test)]
    pub simulated: Vec<(std::time::Instant, Input)>,
}
impl Injector {
    pub fn held(&self) -> bool {
        !self.keys.is_empty() || self.buttons.iter().any(|b| *b)
    }
    fn release_keys(&mut self) {
        #[cfg(test)]
        if self.simulate {
            self.keys.clear();
            return;
        }
        for &(vk, extended, scan) in self.keys.keys() {
            key(vk, scan, extended, false);
        }
        self.keys.clear();
    }
    pub fn release(&mut self) {
        self.release_keys();
        #[cfg(test)]
        if self.simulate {
            self.buttons = [false; 5];
            return;
        }
        for i in 0..self.buttons.len() {
            if self.buttons[i] {
                button(i as u8, false);
                self.buttons[i] = false;
            }
        }
    }
    pub fn restrict(&mut self, focus: Focus) {
        match focus {
            Focus::Desktop => (),
            Focus::PointerOnly => self.release_keys(),
            Focus::Blocked => self.release(),
        }
    }
    pub fn inject(&mut self, ev: Input, access: Access, focus: Focus) -> bool {
        if !ev.permitted(access) || matches!(ev, Input::Release) {
            self.release();
            return true;
        }
        self.restrict(focus);
        if focus == Focus::Blocked
            || (focus == Focus::PointerOnly && matches!(ev, Input::Key { .. }))
        {
            return true;
        }
        #[cfg(test)]
        if self.simulate {
            self.simulated.push((std::time::Instant::now(), ev));
            match ev {
                Input::Key {
                    vk,
                    scan,
                    extended,
                    down,
                } => {
                    if down {
                        self.keys.insert((vk, extended, scan), ());
                    } else {
                        self.keys.remove(&(vk, extended, scan));
                    }
                }
                Input::Button(i, down) if i < 5 => self.buttons[i as usize] = down,
                _ => {}
            }
            return true;
        }
        match ev {
            Input::Key {
                vk,
                scan,
                extended,
                down,
            } => {
                if vk < 8 || vk > 254 || scan > 127 {
                    return true;
                }
                let id = (vk, extended, scan);
                let reserved = vk as u16 == VK_F12
                    || scan == 0x58
                    || ((matches!(vk as u16, VK_RETURN | VK_TAB | VK_ESCAPE)
                        || matches!(scan, 0x1c | 0x0f | 0x01))
                        && self.keys.keys().any(|&(v, _, s)| {
                            s == 0x1d
                                || [VK_CONTROL, VK_RCONTROL, VK_LCONTROL].contains(&(v as u16))
                        }));
                if down && (reserved || self.keys.len() >= 64) {
                    return true;
                }
                if !down && !self.keys.contains_key(&id) {
                    return true;
                }
                if !key(vk, scan, extended, down) {
                    return false;
                }
                if down {
                    self.keys.insert(id, ());
                } else {
                    self.keys.remove(&id);
                }
                true
            }
            Input::Move(x, y) => mouse(
                x.into(),
                y.into(),
                0,
                MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
            ),
            Input::Delta(x, y) => mouse(
                x.into(),
                y.into(),
                0,
                MOUSEEVENTF_MOVE | MOUSEEVENTF_MOVE_NOCOALESCE,
            ),
            Input::Button(i, down) if i < 5 => {
                if (down && over_controls()) || self.buttons[i as usize] == down {
                    return true;
                }
                if !button(i, down) {
                    return false;
                }
                self.buttons[i as usize] = down;
                true
            }
            Input::Wheel(v, horizontal) => {
                over_controls()
                    || mouse(
                        0,
                        0,
                        v as i32 as u32,
                        if horizontal {
                            MOUSEEVENTF_HWHEEL
                        } else {
                            MOUSEEVENTF_WHEEL
                        },
                    )
            }
            _ => true,
        }
    }
}
impl Drop for Injector {
    fn drop(&mut self) {
        self.release();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    #[test]
    fn game_motion_absorbs_dispatch_jitter_without_a_timer() {
        let mut b = PointerBatch::default();
        b.direct_game(true);
        let start = Instant::now();
        for i in 0..3000 {
            let at = start + Duration::from_micros(i * 1000 + [0, 490, 70, 380][i as usize % 4]);
            let input = Input::Delta(1, -1);
            assert_eq!(b.push(at, input, at), Some((at, input)));
            assert_eq!(b.deadline(), None);
        }
    }
    #[test]
    fn direct_game_sustained_limits_and_click_boundaries() {
        for hz in [125, 500, 1000, 2000, 4000, 8000] {
            let mut b = PointerBatch::default();
            b.direct_game(true);
            let start = Instant::now();
            let (mut total, mut packets) = (0, 0);
            let mut record = |item| {
                if let Some((_, Input::Delta(x, y))) = item {
                    assert_eq!(x, -y);
                    total += i32::from(x);
                    packets += 1;
                }
            };
            for i in 0..hz {
                let at = start + Duration::from_nanos(i * 1_000_000_000 / hz);
                record(b.push(at, Input::Delta(1, -1), at));
                if let Some(due) = b.deadline() {
                    assert!(due <= at + Duration::from_millis(1));
                }
            }
            record(b.flush(start + Duration::from_secs(1)));
            assert_eq!(total, hz as i32);
            assert!(packets <= 1003, "hz={hz} packets={packets}");
            assert!(b.deadline().is_none());
            b.direct_game(false);
            let idle = start + Duration::from_secs(2);
            assert!(b.push(idle, Input::Move(2, 2), idle).is_some());
            assert!(b.push(idle, Input::Move(3, 4), idle).is_none());
            assert_eq!(b.flush(idle), Some((idle, Input::Move(3, 4))));
        }
    }
    #[test]
    fn overflow_and_mode_changes_keep_both_samples_in_order() {
        for (old, new) in [
            (Input::Delta(i16::MAX, -3), Input::Delta(1, 2)),
            (Input::Delta(3, i16::MIN), Input::Delta(-2, -1)),
            (Input::Move(20, 30), Input::Delta(5, -6)),
            (Input::Delta(7, 8), Input::Move(0, 65535)),
        ] {
            let start = Instant::now();
            let mut b = PointerBatch::default();
            assert_eq!(
                b.push(start, Input::Delta(1, 1), start),
                Some((start, Input::Delta(1, 1)))
            );
            let t1 = start + Duration::from_micros(125);
            let t2 = start + Duration::from_micros(250);
            assert_eq!(b.push(t1, old, t1), None);
            assert_eq!(b.push(t2, new, t2), Some((t1, old)));
            assert_eq!(b.deadline(), Some(start + Duration::from_millis(1)));
            assert_eq!(b.flush(t2), Some((t2, new)));
            assert!(b.flush(t2).is_none());
        }
    }
    #[test]
    fn fast_game_reports_keep_the_exact_displacement() {
        let start = Instant::now();
        for rate in [125, 500, 1000, 2000, 4000, 8000] {
            let mut b = PointerBatch::default();
            let mut m = Motion::default();
            let mut emitted = Vec::new();
            let mut expected = (0i64, 0i64);
            for i in 0..rate {
                let t = start + Duration::from_nanos((i * 1_000_000_000) / rate);
                let x = [32767, 135, -38, -21000, -32768, -17, 24021, -1][(i % 8) as usize];
                let y = if i % 2 == 0 { -24000 } else { 16500 };
                expected.0 += i64::from(x);
                expected.1 += i64::from(y);
                emitted.extend(b.push(t, m.adjust(x, y, 100).unwrap(), t));
            }
            emitted.extend(b.flush(start + Duration::from_secs(1)));
            let mut actual = (0i64, 0i64);
            let mut previous = start;
            for (at, event) in emitted {
                assert!(at >= previous);
                previous = at;
                let Input::Delta(x, y) = event else {
                    panic!("relative sample expected")
                };
                actual.0 += i64::from(x);
                actual.1 += i64::from(y);
            }
            assert_eq!(actual, expected, "polling rate {rate}");
        }
    }
    #[test]
    fn queued_motion_is_not_revived_by_the_first_fresh_sample() {
        let mut b = PointerBatch::default();
        let t = Instant::now();
        let fresh = t + MAX_INPUT_AGE + Duration::from_millis(1);
        assert!(b.push(t, Input::Delta(1, 2), t).is_some());
        assert!(b.push(t, Input::Delta(25, -31), t).is_none());
        assert_eq!(
            b.push(fresh, Input::Delta(2, 1), fresh),
            Some((fresh, Input::Delta(2, 1)))
        );
        assert!(b.push(fresh, Input::Delta(1, 2), fresh).is_none());
        assert!(b.push(t, Input::Move(57, 115), fresh).is_none());
        assert_eq!(b.flush(fresh), Some((fresh, Input::Delta(1, 2))));
        assert_eq!(b.deadline(), None);
    }
    #[test]
    fn zero_net_delta_does_not_delay_the_next_sample() {
        let mut b = PointerBatch::default();
        let t = Instant::now();
        assert!(b.push(t, Input::Delta(1, 0), t).is_some());
        assert!(b.push(t, Input::Delta(5, -3), t).is_none());
        assert!(b.push(t, Input::Delta(-5, 3), t).is_none());
        assert_eq!(b.deadline(), None);
        let next = t + Duration::from_millis(1);
        assert_eq!(
            b.push(next, Input::Delta(1, 0), next),
            Some((next, Input::Delta(1, 0)))
        );
    }
    #[test]
    fn maps_scaled_letterboxed_video() {
        assert_eq!(
            coordinates((1920, 1200), (3840, 2160), (0, 59), false),
            None
        );
        assert_eq!(
            coordinates((1920, 1200), (3840, 2160), (0, 60), false),
            Some((0, 0))
        );
        assert_eq!(
            coordinates((1920, 1200), (3840, 2160), (1919, 1139), false),
            Some((65535, 65535))
        );
        assert_eq!(
            coordinates((3440, 1440), (1920, 1080), (439, 100), false),
            None
        );
        let (x, y) = coordinates((3440, 1440), (1920, 1080), (1720, 720), true).unwrap();
        assert!(x.abs_diff(32768) < 24 && y.abs_diff(32768) < 24);
    }
    #[test]
    fn subpixel_motion_not_lost() {
        let mut motion = Motion::default();
        let mut total = (0, 0);
        for _ in 0..8000 {
            if let Some(Input::Delta(x, y)) = motion.adjust(1, -1, 25) {
                total.0 += x as i32;
                total.1 += y as i32;
            }
        }
        assert_eq!(total, (2000, -2000));
        assert_eq!(motion.adjust(2, -2, 150), Some(Input::Delta(3, -3)));
    }
    #[test]
    fn release_on_focus_and_revoke() {
        let mut i = Injector::default();
        i.simulate = true;
        let access = Access {
            keyboard: true,
            mouse: true,
            ..Default::default()
        };
        for block in [true, false] {
            i.inject(
                Input::Key {
                    vk: 87,
                    scan: 17,
                    extended: false,
                    down: true,
                },
                access,
                Focus::Desktop,
            );
            i.inject(Input::Button(0, true), access, Focus::Desktop);
            assert!(i.held());
            i.inject(
                Input::Move(1, 2),
                if block { access } else { Access::default() },
                if block {
                    Focus::Blocked
                } else {
                    Focus::Desktop
                },
            );
            assert!(!i.held());
        }
    }
    #[test]
    fn host_panels_release_keys_without_dropping_a_drag() {
        let mut i = Injector::default();
        i.simulate = true;
        let a = Access {
            mouse: true,
            keyboard: true,
            ..Default::default()
        };
        let k = Input::Key {
            vk: 87,
            scan: 17,
            extended: false,
            down: true,
        };
        i.inject(k, a, Focus::Desktop);
        i.inject(Input::Button(0, true), a, Focus::Desktop);
        i.inject(Input::Delta(14, -5), a, Focus::PointerOnly);
        i.inject(k, a, Focus::PointerOnly);
        assert!(i.keys.is_empty() && i.buttons[0]);
        i.inject(Input::Button(0, false), a, Focus::PointerOnly);
        assert!(!i.held());
        i.inject(Input::Button(1, true), a, Focus::PointerOnly);
        assert!(i.buttons[1]);
        i.restrict(Focus::Blocked);
        assert!(!i.held());
    }
}
