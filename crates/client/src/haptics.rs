//! Subscribe to the local vendor diagnostic session, not physical USB traffic.
mod engine;

use crate::{model::Rumble, rules};
use bytes::{Buf, BufMut, Bytes, BytesMut};
pub use engine::Feed;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

const TAIL: usize = 80;
#[derive(Clone)]
struct Window {
    wave: [[i16; TAIL]; 4],
    len: usize,
}
impl Default for Window {
    fn default() -> Self {
        Self {
            wave: [[0; TAIL]; 4],
            len: 0,
        }
    }
}
impl Window {
    // Align overlapping 1 kHz histories. Don't replay a second of old effects
    // when the reader is paused, reconnects or misses a diagnostic update.
    fn delta(&self, previous: &Self) -> usize {
        let span = self.len.min(previous.len);
        if span < 16 {
            return self.len.min(32);
        }
        let overlap = |advance: usize| {
            let n = (span - advance).min(32);
            (0..4).all(|i| {
                previous.wave[i][TAIL - n..] == self.wave[i][TAIL - advance - n..TAIL - advance]
            })
        };
        if self.wave == previous.wave {
            return 0;
        }
        if span >= 48 && overlap(32) {
            return 32;
        }
        for n in [24, 40, 16, 48, 8] {
            if span >= n + 16 && overlap(n) {
                return n;
            }
        }
        32.min(self.len)
    }
    fn pulse(&self, prior: &Self) -> Pulse {
        self.timed(prior).0
    }
    fn timed(&self, prior: &Self) -> (Pulse, Duration) {
        let n = self.delta(prior);
        if n == 0 {
            return (Pulse::default(), Duration::ZERO);
        }
        let mut best = 0f32;
        let mut age = 0;
        // One short burst is perceptible even if its average over 32ms is
        // low. Preserve peaks and divide grip energy into slow/fast effects.
        let mut levels = [0.; 4];
        for (i, channel) in self.wave.iter().enumerate() {
            let mut prev = channel[TAIL - n] as f32;
            let (mut peak, mut sum, mut slope) = (0f32, 0f32, 0f32);
            for (i, &value) in channel[TAIL - n..].iter().enumerate() {
                let v = value as f32;
                peak = peak.max(v.abs());
                sum += v * v;
                if v.abs() >= best && v != 0. {
                    best = v.abs();
                    age = n - 1 - i;
                }
                slope += (v - prev) * (v - prev);
                prev = v;
            }
            let strength = (0.59 * peak + 0.41 * (sum / n as f32).sqrt()) / 32767.;
            if strength < 0.00095 {
                continue;
            }
            if i < 2 {
                let fast = (((slope / sum.max(1.)).sqrt() - 0.32) / 0.86).clamp(0., 1.);
                levels[0] = f32::max(levels[0], strength * (1. - 0.65 * fast));
                levels[1] = f32::max(levels[1], strength * (0.16 + 0.84 * fast));
            } else {
                levels[i] = strength;
            }
        }
        (
            Pulse(levels.map(|v| (v.sqrt() * 255.).round().clamp(0., 255.) as u8)),
            Duration::from_millis(age as u64),
        )
    }
}
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pulse(pub [u8; 4]);
impl Pulse {
    pub fn merge(self, b: Self) -> Self {
        Self(std::array::from_fn(|i| self.0[i].max(b.0[i])))
    }
    pub fn is_zero(self) -> bool {
        self.0 == [0; 4]
    }
    pub fn for_pad(self, trigger: bool, strength: Strength) -> Self {
        let gain = match strength {
            Strength::Soft => 78,
            Strength::Normal => 133,
            Strength::Strong => 182,
        };
        let [a, b, l, r] = self.0.map(|v| {
            if v < 7 {
                0
            } else {
                (19 + u32::from(v) * gain / 100).min(196) as u8
            }
        });
        if trigger {
            Self([a, b, l.min(140), r.min(140)])
        } else {
            Self([a, b, 0, 0])
        }
    }
}
#[derive(Default, Copy, Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Mode {
    Off,
    Standard,
    #[default]
    Auto,
}
#[derive(Default, Copy, Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Strength {
    Soft,
    #[default]
    Normal,
    Strong,
}
#[derive(Default, Copy, Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Drive {
    #[default]
    Auto,
    Rotor,
    Linear,
}
impl Drive {
    pub fn rotor(self, linear: bool) -> bool {
        match self {
            Self::Auto => !linear,
            Self::Rotor => true,
            Self::Linear => false,
        }
    }
}
#[derive(Default, Copy, Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Settings {
    pub mode: Mode,
    pub strength: Strength,
    pub no_share: bool,
    pub drive: Drive,
}
#[derive(Copy, Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Seat {
    pub index: u8,
    pub id: u32,
    pub period: u8,
    pub trigger: bool,
}
impl Seat {
    pub fn valid(self) -> bool {
        self.index < 4 && self.id != 0 && (4..=64).contains(&self.period)
    }
}

pub const GAME: u8 = 3;
pub const FLY: u8 = 4;
pub const TRIAL: u8 = 5;
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Feedback {
    pub index: u8,
    pub token: u32,
    pub official: bool,
    pub pulse: Pulse,
}
impl Feedback {
    pub fn standard(token: u32, r: Rumble) -> Self {
        Self {
            index: r.index,
            token,
            official: false,
            pulse: Pulse([r.large, r.small, 0, 0]),
        }
    }
    pub fn encode(self, epoch: u64, seq: u32, ms: u64) -> Bytes {
        self.packet(epoch, seq, ms, false)
    }
    pub fn packet(self, epoch: u64, seq: u32, ms: u64, trial: bool) -> Bytes {
        let mut b = BytesMut::with_capacity(30);
        b.put_u8(if trial {
            TRIAL
        } else if self.official {
            FLY
        } else {
            GAME
        });
        b.put_u64(epoch);
        b.put_u32(seq);
        b.put_u64(ms);
        b.put_u8(self.index);
        b.put_u32(self.token);
        b.put_slice(&self.pulse.0);
        b.freeze()
    }
}
// A beat from the host supplies a baseline independent of wall clocks or
// different system time zones. Reject duplicates and late motor updates.
#[derive(Default)]
pub struct OrderingGate {
    base: Option<i64>,
    last: [[Option<u32>; 4]; 2],
}
impl OrderingGate {
    fn offset(local: u64, remote: u64) -> Option<i64> {
        let difference = i64::try_from(local)
            .ok()?
            .checked_sub(i64::try_from(remote).ok()?)?;
        (difference.unsigned_abs() < 6000 && remote != 0).then_some(difference)
    }
    pub fn sync(&mut self, local: u64, remote: u64) {
        if let Some(diff) = Self::offset(local, remote) {
            self.base = Some(self.base.map_or(diff, |old| diff.min(old + 1)));
        }
    }
    pub fn accept(&mut self, b: &[u8], epoch: u64, now: u64) -> Option<Feedback> {
        self.timed(b, epoch, now).map(|(f, _)| f)
    }
    pub fn timed(&mut self, mut b: &[u8], epoch: u64, now: u64) -> Option<(Feedback, u64)> {
        if b.len() != 30 {
            return None;
        }
        let official = match b.get_u8() {
            GAME => false,
            FLY | TRIAL => true,
            _ => return None,
        };
        if b.get_u64() != epoch {
            return None;
        }
        let seq = b.get_u32();
        let stamp = b.get_u64();
        let diff = Self::offset(now, stamp)?;
        if diff > self.base.map_or(340, |base| base + 85) {
            return None;
        }
        let index = b.get_u8();
        let token = b.get_u32();
        if index >= 4 || token == 0 {
            return None;
        }
        let track = &mut self.last[official as usize][index as usize];
        if track.is_some_and(|old| !matches!(seq.wrapping_sub(old), 1..=0x7fff_ffff)) {
            return None;
        }
        let pulse = Pulse(b.try_into().ok()?);
        if !official && (pulse.0[2] != 0 || pulse.0[3] != 0) {
            return None;
        }
        *track = Some(seq);
        self.sync(now, stamp);
        Some((
            Feedback {
                index,
                token,
                official,
                pulse,
            },
            stamp,
        ))
    }
}

// The selected controller owns the shared effect until it disconnects.
// A replacement must be actively selected again and gets a fresh SDL id.
#[derive(Default)]
pub struct Selector {
    current: Option<Seat>,
    lost: bool,
}
impl Selector {
    pub fn choose(&mut self, seats: [Option<(Seat, bool)>; 4]) -> Option<Seat> {
        if let Some(held) = self.current {
            if let Some((seat, _)) = seats[held.index as usize].filter(|(s, _)| s.id == held.id) {
                self.current = Some(seat);
                return self.current;
            }
            self.current = None;
            self.lost = true;
        }
        let one = !self.lost && seats.iter().flatten().count() == 1;
        self.current = seats
            .into_iter()
            .flatten()
            .find(|(_, pressed)| one || *pressed)
            .map(|(s, _)| s);
        self.current
    }
}
// A rotor coasts after power is removed. Detect attacks at the source
// cadence, deliver one brief impulse and reserve a quiet coast interval.
struct Rotor {
    previous: u8,
    background: f32,
    last: Option<Instant>,
    next: Instant,
    valley: u8,
    crest: u8,
}
impl Rotor {
    fn new() -> Self {
        Self {
            previous: 0,
            background: 0.,
            last: None,
            next: Instant::now(),
            valley: 0,
            crest: 0,
        }
    }
    fn attack(&mut self, pulse: Pulse, now: Instant, power: Strength) -> Option<(Pulse, Duration)> {
        let [l, h, _, _] = pulse.0;
        let peak = l.max(h);
        let fresh = self
            .last
            .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(150));
        if fresh {
            self.previous = 0;
            self.background = 0.;
            self.valley = 0;
            self.crest = 0;
        }
        self.last = Some(now);
        let old = self.previous;
        let baseline = self.background;
        self.previous = peak;
        self.background += (peak as f32 - self.background)
            * if (peak as f32) > self.background {
                0.15
            } else {
                0.45
            };
        self.valley = self.valley.min(peak);
        // Slow swells can rise only 2-4 units per snapshot. Track accumulated
        // rise as well as per-snapshot attack. Do not retrigger a flat tone.
        let rise = peak.saturating_sub(self.valley);
        let onset = peak.saturating_sub(old);
        let accent = onset >= 8 && (peak as f32) >= baseline * 1.08 + 3.;
        let rising = peak >= 13 && peak <= 64 && peak >= self.crest.saturating_add(6) && onset > 0;
        let swell = rise >= 13 && onset >= 1 && (peak as f32) >= baseline + 4.;
        let boosting = now < self.next
            && self.next.saturating_duration_since(now) >= Duration::from_millis(78)
            && peak > self.crest.saturating_add(9);
        if peak < 11 {
            self.crest = 0;
        }
        if peak < 13 || (!boosting && (now < self.next || (!accent && !swell && !rising))) {
            return None;
        }
        let ratio = match power {
            Strength::Soft => 33,
            Strength::Normal => 50,
            Strength::Strong => 66,
        };
        let convert = |v: u8| {
            if v < 10 {
                return 0;
            }
            let old = (19 + u32::from(v) * 133 / 100).min(196);
            // A short, weak pulse may not overcome static friction. Add
            // start torque only below the midrange and taper it smoothly.
            let x = u32::from(v);
            let tactile = if x <= 48 {
                90 + x * 11 / 10
            } else if x < 102 {
                142 + (x - 48) / 4
            } else {
                old
            };
            (tactile.min(196) * ratio / 100) as u8
        };
        let hit = h;
        let large = (u16::from(convert(l.max(hit / 2))) * 4 / 5) as u8;
        let small = convert(peak);
        let duration = 51
            + u64::from(peak.saturating_sub(56)).min(72) * 5 / 72
            + u64::from(60u8.saturating_sub(peak)) * 16 / 47;
        self.valley = peak;
        self.crest = peak;
        if !boosting {
            self.next = now + Duration::from_millis(duration + 78);
        }
        let left = self
            .next
            .saturating_duration_since(now + Duration::from_millis(78));
        Some((Pulse([large, small, 0, 0]), left))
    }
}
#[derive(Clone, Copy)]
struct Scheduled {
    effect: Feedback,
    received: Instant,
    due: Instant,
}
pub struct Mixer {
    pending: [Option<Scheduled>; 2],
    triggers: [u8; 2],
    trigger_end: Instant,
    game: Pulse,
    fx: Pulse,
    game_end: Instant,
    fx_end: Instant,
    sent: Pulse,
    at: Instant,
    was_game: bool,
    period: u8,
    slow: u8,
    retry_at: Option<Instant>,
    rotor: Rotor,
    native_priority: Option<Instant>,
}
impl Mixer {
    pub fn new(period: u8) -> Self {
        let now = Instant::now();
        Self {
            pending: [None; 2],
            triggers: [0; 2],
            trigger_end: now,
            game: Pulse::default(),
            fx: Pulse::default(),
            game_end: now,
            fx_end: now,
            sent: Pulse::default(),
            at: now,
            was_game: false,
            period,
            slow: 0,
            retry_at: None,
            rotor: Rotor::new(),
            native_priority: None,
        }
    }
    pub fn period(&self) -> u8 {
        self.period
    }
    pub fn cost(&mut self, elapsed: Duration) {
        let us = elapsed.as_micros();
        if us > u128::from(self.period) * 700 {
            self.slow = self.slow.saturating_add(1);
            if self.slow >= 2 {
                self.period = (self.period * 2).min(64);
                self.slow = 0;
            }
        } else {
            self.slow = 0;
        }
    }
    // At most one outstanding value per source on each physical pad. A new
    // report supersedes the previous value but never postpones its deadline.
    pub fn schedule(&mut self, f: Feedback, received: Instant, delay: Duration, rotor: bool) {
        let slot = f.official as usize;
        let lead = if rotor && f.official {
            u64::from(self.period.min(10))
        } else {
            0
        };
        let delay = delay.saturating_sub(Duration::from_millis(lead));
        let mut due = if f.pulse.is_zero() {
            received
        } else {
            received + delay
        };
        if let Some(old) = self.pending[slot] {
            due = due.min(old.due);
        }
        if !f.official && !f.pulse.is_zero() {
            self.pending[1] = None;
        }
        self.pending[slot] = Some(Scheduled {
            effect: f,
            received,
            due,
        });
    }
    pub fn cancel(&mut self) {
        self.retry_at = None;
        self.pending = [None; 2];
        self.triggers = [0; 2];
        self.game = Pulse::default();
        self.fx = Pulse::default();
        self.native_priority = None;
        self.was_game = false;
        self.rotor = Rotor::new();
    }
    pub fn drain(
        &mut self,
        now: Instant,
        enabled: bool,
        enhanced: bool,
        trigger: bool,
        rotor: bool,
        power: Strength,
    ) -> Option<Duration> {
        let mut wait = None;
        for slot in 0..2 {
            let Some(p) = self.pending[slot] else {
                continue;
            };
            if !enabled
                || slot == 1
                    && (!enhanced || self.pending[0].is_some_and(|v| !v.effect.pulse.is_zero()))
            {
                self.pending[slot] = None;
                continue;
            }
            if p.due > now {
                wait = Some(wait.map_or(p.due - now, |t: Duration| t.min(p.due - now)));
                continue;
            }
            self.pending[slot] = None;
            if p.effect.official {
                self.enhanced(p.effect, now, p.received, trigger, rotor, power);
            } else {
                self.submit(p.effect, now, p.received);
            }
        }
        wait
    }
    pub fn enhanced(
        &mut self,
        f: Feedback,
        now: Instant,
        stamp: Instant,
        trigger: bool,
        rotor: bool,
        power: Strength,
    ) {
        if now.saturating_duration_since(stamp) > Duration::from_millis(55)
            || self.native_priority.is_some_and(|t| now < t)
        {
            return;
        }
        if rotor {
            let mut input = f.pulse;
            // Trigger-capable pads can still have eccentric grip motors.
            // Keep both trigger channels independent of the grip envelope.
            if trigger {
                let levels = input.for_pad(true, power);
                self.triggers = [levels.0[2], levels.0[3]];
                self.trigger_end = stamp + Duration::from_millis(88);
                input.0[2..].fill(0);
            }
            if let Some((pulse, duration)) = self.rotor.attack(input, now, power) {
                self.fx = pulse;
                self.fx_end = now + duration;
            }
        } else {
            self.submit(
                Feedback {
                    pulse: f.pulse.for_pad(trigger, power),
                    ..f
                },
                now,
                stamp,
            );
        }
    }
    pub fn submit(&mut self, f: Feedback, now: Instant, stamp: Instant) {
        if now.saturating_duration_since(stamp) > Duration::from_millis(55) {
            return;
        }
        if f.official {
            self.fx = f.pulse;
            self.fx_end = stamp + Duration::from_millis(88);
        } else {
            self.game = f.pulse;
            self.game_end = stamp + Duration::from_millis(115);
            if !self.game.is_zero() {
                self.fx = Pulse::default();
                self.triggers = [0; 2];
                self.native_priority = Some(stamp + Duration::from_millis(160));
            }
        }
    }
    pub fn failed(&mut self, now: Instant) {
        // A transient backend error is not a successful motor write.
        // Retry the current value only, never replay an expired effect.
        self.retry_at = Some(now + Duration::from_millis(u64::from(self.period.clamp(6, 24))));
    }
    pub fn next(&mut self, now: Instant, enabled: bool, enhanced: bool) -> Option<Pulse> {
        if !enabled || now >= self.game_end {
            self.game = Pulse::default();
        }
        if !enabled || !enhanced || now >= self.fx_end {
            self.fx = Pulse::default();
        }
        if !enabled || !enhanced || now >= self.trigger_end {
            self.triggers = [0; 2];
        }
        let mut next = if self.game.is_zero() {
            self.fx
        } else {
            self.game
        };
        if self.game.is_zero() && self.triggers != [0; 2] {
            next.0[2..].copy_from_slice(&self.triggers);
        }
        let elapsed = now.saturating_duration_since(self.at);
        if let Some(at) = self.retry_at
            && next == self.sent
            && now < at
        {
            return None;
        }
        if self.retry_at.is_none()
            && next == self.sent
            && (next.is_zero() || elapsed < Duration::from_millis(54))
        {
            return None;
        }
        let native = !self.game.is_zero();
        if enabled
            && !next.is_zero()
            && !self.sent.is_zero()
            && (!native || self.was_game)
            && elapsed < Duration::from_millis(self.period as u64)
        {
            return None;
        }
        self.was_game = native;
        self.retry_at = None;
        self.at = now;
        self.sent = next;
        Some(next)
    }
}

pub fn permitted(access: crate::model::Access, settings: Settings, seat: Option<Seat>) -> bool {
    rules::effects_allowed(
        access.sound,
        access.pads,
        !settings.no_share,
        seat.is_some_and(Seat::valid),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn seat(i: u8, id: u32) -> Seat {
        Seat {
            index: i,
            id,
            period: 5,
            trigger: false,
        }
    }
    fn event(x: u8) -> Feedback {
        Feedback {
            index: 1,
            token: 17,
            official: true,
            pulse: Pulse([x, 0, 0, 0]),
        }
    }
    #[test]
    fn failed_motor_writes_retry_current_value_and_never_revive_on_focus_loss() {
        let t = Instant::now();
        let mut m = Mixer::new(5);
        let mut native = event(100);
        native.official = false;
        m.submit(native, t, t);
        assert_eq!(m.next(t, true, false), Some(native.pulse));
        m.failed(t);
        assert_eq!(m.next(t + Duration::from_millis(1), true, false), None);
        assert_eq!(
            m.next(t + Duration::from_millis(8), true, false),
            Some(native.pulse)
        );
        m.failed(t + Duration::from_millis(8));
        assert_eq!(
            m.next(t + Duration::from_millis(9), false, false),
            Some(Pulse::default())
        );
        assert_eq!(m.next(t + Duration::from_millis(16), true, false), None);
    }
    #[test]
    fn feedback_freshness_order_and_permissions() {
        let mut gate = OrderingGate::default();
        let f = event(54);
        gate.sync(120, 100);
        let p = f.encode(5, 2, 101);
        assert_eq!(p.len(), 30);
        for i in 0..p.len() {
            assert!(gate.accept(&p[..i], 5, 130).is_none())
        }
        assert!(gate.accept(&p, 6, 128).is_none());
        assert_eq!(gate.accept(&p, 5, 126), Some(f));
        assert!(gate.accept(&p, 5, 130).is_none());
        assert!(gate.accept(&f.encode(5, 1, 102), 5, 132).is_none());
        assert!(gate.accept(&f.encode(5, 3, 102), 5, 230).is_none());
        assert_eq!(gate.accept(&f.encode(5, 4, 220), 5, 240), Some(f));
        let a = crate::model::Access {
            sound: true,
            pads: true,
            ..Default::default()
        };
        assert!(permitted(a, Default::default(), Some(seat(1, 4))));
        assert!(!permitted(
            a,
            Settings {
                no_share: true,
                ..Default::default()
            },
            Some(seat(1, 4))
        ));
        assert!(!permitted(a, Default::default(), None));
        assert!(!permitted(
            crate::model::Access { sound: false, ..a },
            Default::default(),
            Some(seat(1, 4))
        ));
        assert!(!permitted(
            crate::model::Access { pads: false, ..a },
            Default::default(),
            Some(seat(1, 4))
        ));
    }
    #[test]
    fn select_only_one_avoid_hotplug() {
        let a = seat(0, 1);
        let b = seat(1, 2);
        let c = seat(1, 3);
        let mut s = Selector::default();
        let q = |a, b| [Some(a), Some(b), None, None];
        assert_eq!(s.choose(q((a, false), (b, false))), None);
        assert_eq!(s.choose(q((a, false), (b, true))), Some(b));
        assert_eq!(s.choose(q((a, true), (b, false))), Some(b));
        assert_eq!(s.choose(q((a, false), (c, false))), None);
        assert_eq!(s.choose(q((a, false), (c, true))), Some(c));
        assert!(!rules::motor_allowed(true, true, b.id, c.id));
    }
    #[test]
    fn gate_release_and_driver_limits() {
        let mut m = Mixer::new(5);
        let t = Instant::now();
        m.submit(event(88), t, t);
        assert_eq!(m.next(t, true, true), Some(Pulse([88, 0, 0, 0])));
        m.submit(event(190), t, t);
        assert!(m.next(t, true, true).is_none());
        assert_eq!(
            m.next(t + Duration::from_millis(6), true, true),
            Some(Pulse([190, 0, 0, 0]))
        );
        assert_eq!(
            m.next(t + Duration::from_millis(7), false, false),
            Some(Pulse::default())
        );
        m.submit(event(176), t, t);
        assert!(m.next(t + Duration::from_millis(135), true, true).is_none());
        for _ in 0..20 {
            m.cost(Duration::from_millis(70));
        }
        assert_eq!(m.period(), 64);
        let t = Pulse([0, 0, 95, 110]);
        assert_eq!(t.for_pad(false, Strength::Soft).0[2..], [0, 0]);
        assert!(t.for_pad(false, Strength::Normal).is_zero());
        assert!(t.for_pad(true, Strength::Normal).0[2] > 0);
        assert_eq!(t.for_pad(true, Strength::Normal).0[0], 0);
    }
    #[test]
    fn scheduled_trigger_channels_revoke_and_priority() {
        let mut m = Mixer::new(5);
        let t = Instant::now();
        let ms = Duration::from_millis;
        let trigger = Feedback {
            pulse: Pulse([0, 0, 22, 84]),
            ..event(0)
        };
        m.schedule(trigger, t, ms(18), true);
        assert_eq!(
            m.drain(t, true, true, true, true, Strength::Normal),
            Some(ms(13))
        );
        assert!(m.next(t, true, true).is_none());
        let t = t + ms(13);
        m.drain(t, true, true, true, true, Strength::Normal);
        let v = m.next(t, true, true).unwrap();
        assert_eq!(v.0[..2], [0, 0]);
        assert!(v.0[2] > 0 && v.0[2] < v.0[3]);
        let native = Feedback {
            official: false,
            ..event(212)
        };
        m.schedule(native, t, ms(0), true);
        m.drain(t, true, true, true, true, Strength::Normal);
        assert_eq!(m.next(t, true, true), Some(native.pulse));
        m.schedule(
            Feedback {
                official: false,
                ..event(0)
            },
            t,
            ms(20),
            true,
        );
        m.drain(t, true, true, true, true, Strength::Normal);
        assert_eq!(m.next(t, true, true), Some(Pulse::default()));
        m.schedule(trigger, t + ms(200), ms(16), false);
        m.drain(t + ms(201), false, false, true, false, Strength::Normal);
        m.drain(t + ms(220), true, true, true, false, Strength::Normal);
        assert!(m.next(t + ms(220), true, true).is_none());
    }
    #[test]
    fn controlled_rotor_duty_and_native_priority() {
        let mut m = Mixer::new(5);
        let base = Instant::now();
        for raw in 0..=255 {
            let mut gate = Rotor::new();
            let p = event(raw).pulse;
            if let Some((v, d)) = gate.attack(p, Instant::now(), Strength::Normal) {
                let legacy = p.for_pad(false, Strength::Normal);
                let force = v.0[0].max(v.0[1]);
                assert!(force <= 98);
                if raw >= 102 {
                    assert!(force <= legacy.0[0].max(legacy.0[1]) / 2);
                }
                assert!(d <= Duration::from_millis(67));
            }
            let _ = gate.attack(p, Instant::now(), Strength::Strong);
        }
        let mut vibration = 0;
        let mut writes = 0;
        for ms in 0..1500 {
            let t = base + Duration::from_millis(ms);
            if ms % 32 == 0 {
                m.enhanced(event(100), t, t, false, true, Strength::Normal);
            }
            if m.next(t, true, true).is_some() {
                writes += 1;
            }
            vibration += usize::from(!m.sent.is_zero());
        }
        assert!(vibration <= 56 && writes == 2);
        let hit = base + Duration::from_secs(3);
        let native = Feedback {
            official: false,
            ..event(222)
        };
        m.submit(native, hit, hit);
        m.enhanced(event(244), hit, hit, false, true, Strength::Normal);
        assert_eq!(m.next(hit, true, true), Some(native.pulse));
        let stop = hit + Duration::from_millis(18);
        m.submit(
            Feedback {
                official: false,
                ..event(0)
            },
            stop,
            stop,
        );
        assert_eq!(m.next(stop, true, true), Some(Pulse::default()));
    }
    #[test]
    fn short_impact_survives_history() {
        let mut a = Window::default();
        a.len = TAIL;
        let mut b = a.clone();
        b.wave[0][TAIL - 20] = 19000;
        assert!(!b.pulse(&a).is_zero());
        assert_eq!(b.timed(&a).1, Duration::from_millis(19));
        let mut c = a.clone();
        c.wave[0][TAIL - 52] = 19000;
        assert!(c.pulse(&b).is_zero());
        assert!(c.pulse(&c).is_zero());
        assert!(a.pulse(&c).is_zero());
    }
}

#[cfg(test)]
pub(crate) fn engine_ready() -> bool {
    engine::engine_present()
}
