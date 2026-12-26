//! Host monotonic sample times -> guest playout estimates. Timestamps have
//! a common origin per session. No wall clocks or clock setting required.
use crate::rules;
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Default)]
struct Offset(AtomicU64);
impl Offset {
    // A single atomic snapshot for the audio callback and display thread.
    // Use a wrapping age counter so long sessions work across a u32 rollover.
    fn read(&self, now: u64, ttl: u32) -> Option<i64> {
        let v = self.0.load(Ordering::Relaxed);
        let age = (now as u32).wrapping_sub((v >> 32) as u32);
        if v == 0 || age > ttl {
            return None;
        }
        Some(v as u32 as i32 as i64)
    }
    fn write(&self, host: u64, local: u64, lead: u32) {
        if host == 0 || host.abs_diff(local) > 6000 {
            return;
        }
        let new = local as i64 - host as i64 + i64::from(lead.min(120));
        let avg = if let Some(old) = self.read(local, 480) {
            // An isolated decoder stall must not hold up later effects.
            let diff = (new - old).clamp(-40, 24);
            old + (diff + diff.signum() * 2) / 4
        } else {
            new
        };
        self.0.store(
            (local << 32) | u64::from(avg as i32 as u32),
            Ordering::Relaxed,
        );
    }
}
struct Times {
    start: Instant,
    screen: Offset,
    audio: Offset,
    scan: u32,
}
#[derive(Clone)]
pub struct Clock(Arc<Times>);
impl Clock {
    pub fn new(hz: u32) -> Self {
        Self(Arc::new(Times {
            start: Instant::now(),
            screen: Offset::default(),
            audio: Offset::default(),
            scan: (500 / hz.clamp(30, 360)).min(12),
        }))
    }
    pub fn start(&self) -> Instant {
        self.0.start
    }
    pub fn ms(&self, t: Instant) -> u64 {
        t.saturating_duration_since(self.start()).as_millis() as u64 + 1
    }
    pub fn now(&self) -> u64 {
        self.ms(Instant::now())
    }
    pub fn presented(&self, encoded_us: u64, encode_us: u32) {
        // stamp is set after encoding, not when the image was acquired.
        let capture = encoded_us.saturating_sub(u64::from(encode_us)) / 1000 + 1;
        self.0.screen.write(capture, self.now(), self.0.scan);
    }
    pub fn played(&self, captured: u64, now: u64, device_ms: u32) {
        self.0.audio.write(captured, now, device_ms);
    }
    #[cfg(test)]
    pub fn readings(&self, now: u64) -> Option<(i64, i64)> {
        Some((self.0.screen.read(now, 500)?, self.0.audio.read(now, 140)?))
    }
    pub fn clear_audio(&self) {
        self.0.audio.0.store(0, Ordering::Relaxed);
    }
    pub fn video_wait(&self, stamp: u64, now: u64) -> Option<i64> {
        self.0
            .screen
            .read(now, 500)
            .map(|offset| stamp as i64 - now as i64 + offset)
    }
    // Target the screen for native game events and sound for effects derived
    // from sound. A slow audio device cannot indefinitely delay a game hit.
    pub fn effect_wait(
        &self,
        stamp: u64,
        now: u64,
        official: bool,
        zero: bool,
    ) -> Option<Duration> {
        let requested = if zero {
            0
        } else {
            self.effect_budget(stamp, now, official)?
        };
        let ms = rules::effect_hold(requested, official, zero);
        Some(Duration::from_millis(ms.into()))
    }
    fn effect_budget(&self, stamp: u64, now: u64, official: bool) -> Option<u32> {
        if stamp == 0 || stamp.abs_diff(now) > 6000 {
            return None;
        }
        let screen = self.0.screen.read(now, 500);
        let sound = self.0.audio.read(now, 140);
        let delta = match (screen, sound) {
            (Some(v), Some(a)) if official => a.clamp(v - 8, v + 18),
            (Some(v), _) => v,
            (_, Some(a)) if official => a,
            _ => return Some(0),
        };
        let left = stamp as i64 - now as i64 + delta;
        if left < -48 {
            return None;
        }
        Some(left.max(0) as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sync_handles_receiver_clock_offset_delay_and_gaps() {
        for offset in [-700i64, 0, 1670] {
            let c = Clock::new(120);
            let host = 2000;
            let here = (host as i64 + offset) as u64;
            c.0.screen.write(host, here + 22, 4);
            c.played(host, here + 25, 8);
            assert_eq!(
                c.effect_wait(host + 25, here + 35, false, false),
                Some(Duration::from_millis(12))
            );
            assert_eq!(
                c.effect_wait(host + 25, here + 35, true, false),
                Some(Duration::from_millis(23))
            );
            assert_eq!(
                c.effect_wait(host + 25, here + 35, false, true),
                Some(Duration::ZERO)
            );
            assert_eq!(c.effect_wait(host + 25, here + 149, true, false), None);
            assert_eq!(
                c.effect_wait(host + 25, here + 149, true, true),
                Some(Duration::ZERO)
            );
            assert_eq!(
                c.effect_wait(host + 600, here + 601, true, false),
                Some(Duration::ZERO)
            );
        }
    }
    #[test]
    fn steady_and_jittered_delivery() {
        for (name, transport, noise) in [("local", 1, 1), ("internet", 18, 5), ("relay", 35, 12)] {
            let c = Clock::new(144);
            let mut aligned = Vec::new();
            let mut immediate = Vec::new();
            let mut stale = 0;
            for i in 0..500u64 {
                let src = 2500 + 40 * i;
                let arrival = src + transport + 257;
                let jitter = i.wrapping_mul(71) % noise;
                c.0.screen.write(src, arrival + 7 + jitter, 3);
                c.played(src, arrival + 13 + jitter, 7);
                let extra = if i % 71 == 0 { 100 } else { 0 };
                let now = arrival + 14 + i.wrapping_mul(11) % noise + extra;
                if let Some(wait) = c.effect_wait(src, now, true, false) {
                    assert!(wait <= Duration::from_millis(26));
                    let output = now + wait.as_millis() as u64;
                    let target = arrival + 20 + jitter;
                    aligned.push(output.abs_diff(target));
                    immediate.push(now.abs_diff(target));
                } else {
                    stale += 1
                }
            }
            assert_eq!(stale, 8);
            assert!(aligned.iter().sum::<u64>() < immediate.iter().sum::<u64>());
            aligned.sort_unstable();
            immediate.sort_unstable();
            eprintln!(
                "{name}: synthetic dispatch difference median {} -> {} ms, p95 {} -> {} ms, expired {stale}",
                immediate[246], aligned[246], immediate[467], aligned[467]
            );
        }
    }
}
