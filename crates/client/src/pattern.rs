//! User-initiated local check only. No microphone, telemetry or stored audio.
#[derive(Clone, Copy)]
struct Note {
    at: f32,
    gain: f32,
    kind: u8,
    pan: f32,
}
pub struct Pattern {
    notes: Vec<Note>,
    frame: u32,
    start: usize,
    rng: u32,
}
const RATE: f32 = 48000.;
use std::f32::consts::TAU;
impl Pattern {
    pub fn make(extended: bool, brief: bool) -> Self {
        let mut notes = Vec::new();
        let mut put = |at, gain, kind, pan| {
            notes.push(Note {
                at,
                gain,
                kind,
                pan,
            })
        };
        if brief {
            for i in 0..6 {
                put(i as f32 * 1.08, [0.34, 0.65, 1.08][i % 3], 0, 0.);
            }
            for i in 0..4 {
                let p = 6.8 + i as f32 * 1.45;
                for j in 0..4 {
                    put(
                        p + j as f32 * 0.155,
                        if j == 0 || j == 3 { 1.1 } else { 0.64 },
                        2,
                        0.,
                    );
                }
            }
            for i in 0..3 {
                put(13. + 1.20 * i as f32, 0.75 + i as f32 * 0.12, 3, 0.);
            }
            for i in 0..6 {
                put(
                    17. + 0.53 * i as f32,
                    if i % 2 == 0 { 0.43 } else { 1.01 },
                    0,
                    0.,
                );
            }
        } else if extended {
            // Spaced, dynamically accented strikes.
            for i in 0..10 {
                put(
                    i as f32 * 1.05,
                    [0.36, 0.64, 1., 0.5, 1.13][i % 5],
                    (i % 2) as u8,
                    0.,
                );
            }
            // Shuffle, build and double-time.
            for i in 0..16 {
                let t = 11. + i as f32 * 0.72;
                put(t, if i % 4 == 0 { 1.04 } else { 0.73 }, 0, 0.);
                put(t + 0.41, 0.48, 1, if i % 2 == 0 { -0.64 } else { 0.64 });
                if i % 2 == 1 {
                    put(t + 0.57, 0.39, 2, 0.);
                }
            }
            let mut t = 23.;
            while t < 36. {
                let p = (t - 23.) / 13.;
                put(
                    t,
                    0.44 + p * 0.5,
                    if (t * 7.) as i32 % 3 == 1 { 1 } else { 0 },
                    0.,
                );
                t += 0.095 + 0.56 * (1. - p) * (1. - p);
            }
            // Fast stop/start and short groups separated by silence.
            for i in 0..6 {
                let t = 38. + 1.87 * i as f32;
                for j in 0..(3 + i % 4) {
                    put(t + j as f32 * 0.125, if j == 0 { 1.1 } else { 0.59 }, 2, 0.);
                }
                put(t + 0.97, 0.83, 0, 0.);
            }
            // Short swells with smooth releases, never sustained at full scale.
            for i in 0..11 {
                put(50. + i as f32 * 1.05, 0.52 + 0.28 * (i % 3) as f32, 3, 0.);
            }
            for i in 0..28 {
                let pan = if i % 2 == 0 { -0.96 } else { 0.96 };
                put(
                    62. + i as f32 * 0.425,
                    if i % 4 < 2 { 0.76 } else { 1.03 },
                    if i % 3 == 2 { 1 } else { 0 },
                    pan,
                );
            }
            // Rapid syncopation, then slow to a quiet ending.
            for i in 0..8 {
                for (dt, gain, k) in [
                    (0., 1.03, 0),
                    (0.22, 0.61, 1),
                    (0.37, 0.4, 2),
                    (0.50, 0.97, 0),
                    (0.77, 0.69, 2),
                ] {
                    put(74.5 + i as f32 + dt, gain, k, 0.);
                }
            }
            for (i, t) in [
                83., 83.22, 83.5, 83.83, 84.2, 84.66, 85.25, 86.0, 86.95, 88.14, 89.52,
            ]
            .into_iter()
            .enumerate()
            {
                put(t, 1.13 - i as f32 * 0.074, 0, 0.);
            }
        } else {
            for i in 0..4 {
                put(i as f32 * 0.8, 1., 0, 0.);
            }
        }
        notes.sort_by(|a, b| a.at.total_cmp(&b.at));
        Self {
            notes,
            frame: 0,
            start: 0,
            rng: 726391,
        }
    }
    pub fn fill(&mut self, s: &mut [f32]) {
        for pair in s.chunks_exact_mut(2) {
            let now = self.frame as f32 / RATE - 1.2;
            self.frame = self.frame.saturating_add(1);
            pair.fill(0.);
            while self.start < self.notes.len() && now - self.notes[self.start].at >= 1. {
                self.start += 1;
            }
            for note in &self.notes[self.start..] {
                let t = now - note.at;
                if t < 0. {
                    break;
                }
                self.rng = self.rng.wrapping_mul(1664525).wrapping_add(1013904223);
                let noise = (self.rng as i32) as f32 / (i32::MAX as f32);
                let attack = (t * 510.).min(1.);
                let value = match note.kind {
                    0 => {
                        0.19 * (TAU * (68. * t + 4.55 * (1. - (-29. * t).exp()))).sin()
                            * (-9. * t).exp()
                            + noise * 0.065 * (-33. * t).exp()
                            + 0.045 * (TAU * 415. * t).sin() * (-17. * t).exp()
                    }
                    1 => {
                        (0.132 * (TAU * (141. * t + 2.6 * (1. - (-37. * t).exp()))).sin()
                            + 0.094 * noise)
                            * (-17. * t).exp()
                    }
                    2 => {
                        (0.163 * (TAU * 95. * t).sin()
                            + 0.087 * noise
                            + 0.049 * (TAU * 1520. * t).sin())
                            * (-24. * t).exp()
                    }
                    _ => {
                        (0.157 * (TAU * (55. * t + 70. * t * t)).sin() + 0.031 * noise)
                            * (t * std::f32::consts::PI).sin().powi(2)
                            * (0.74 + 0.26 * (TAU * 9. * t).sin())
                    }
                } * attack
                    * note.gain;
                pair[0] += value * (1. - note.pan.max(0.));
                pair[1] += value * (1. + note.pan.min(0.));
            }
            for v in pair {
                *v = v.clamp(-0.30, 0.30);
            }
        }
    }
}
#[test]
fn bounded_impact_sequence() {
    let mut p = Pattern::make(true, false);
    let mut b = [0.; 960];
    let mut loud = 0.;
    for _ in 0..9300 {
        p.fill(&mut b);
        for &x in &b {
            assert!(x.is_finite() && x.abs() <= 0.30);
            loud = f32::max(loud, x.abs());
        }
    }
    assert!(loud >= 0.23 && b == [0.; 960]);
}
