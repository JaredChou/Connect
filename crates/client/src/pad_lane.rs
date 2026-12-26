//! Gamepad state is absolute. Carry new analog samples independently of the
//! video and command streams. Reliable transitions preserve buttons, seating
//! and the final return to rest. Each physical pad has its own sequence.
use crate::model::Pad;
use bytes::{Buf, BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
const TAG: u8 = 10;
const SIZE: usize = 42;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Report {
    pub slot: u8,
    pub token: u32,
    pub state: Option<Pad>,
    group: u32,
    seq: u32,
}
impl Report {
    pub fn valid(&self) -> bool {
        self.slot < 4 && (self.state.is_none() || self.token != 0)
    }
    pub fn packet(self, epoch: u64, stamp: u64) -> Option<Bytes> {
        let p = self.state?;
        let mut b = BytesMut::with_capacity(SIZE);
        b.put_u8(TAG);
        b.put_u64(epoch);
        b.put_u64(stamp);
        b.put_u8(self.slot);
        b.put_u32(self.token);
        b.put_u32(self.group);
        b.put_u32(self.seq);
        b.put_u16(p.buttons);
        b.put_slice(&p.triggers);
        for v in p.axes {
            b.put_i16(v);
        }
        Some(b.freeze())
    }
    pub fn parse(mut b: &[u8]) -> Option<(u64, u64, Self)> {
        if b.len() != SIZE || b.get_u8() != TAG {
            return None;
        }
        let (epoch, stamp) = (b.get_u64(), b.get_u64());
        let (slot, token, group, seq) = (b.get_u8(), b.get_u32(), b.get_u32(), b.get_u32());
        let state = Some(Pad {
            buttons: b.get_u16(),
            triggers: [b.get_u8(), b.get_u8()],
            axes: std::array::from_fn(|_| b.get_i16()),
        });
        let r = Self {
            slot,
            token,
            group,
            seq,
            state,
        };
        r.valid().then_some((epoch, stamp, r))
    }
    fn boundary(&self, next: &Self) -> bool {
        self.token != next.token
            || self.state.map(|p| p.buttons) != next.state.map(|p| p.buttons)
            || self.state.is_some_and(|p| p != Pad::default()) && next.state == Some(Pad::default())
    }
}
#[derive(Default)]
pub(super) struct Sender {
    last: Report,
    checkpoint: Option<Instant>,
}
impl Sender {
    pub fn next(
        &mut self,
        slot: u8,
        token: u32,
        state: Option<Pad>,
        now: Instant,
    ) -> (Report, bool, bool) {
        let mut r = Report {
            slot,
            token,
            state,
            group: self.last.group,
            seq: self.last.seq.wrapping_add(1),
        };
        let boundary = self.last.boundary(&r);
        if boundary {
            r.group = r.group.wrapping_add(1);
        }
        let changed = self.last.state != state;
        let fast =
            changed && self.last.token == token && self.last.state.is_some() && state.is_some();
        let sync = !fast
            || boundary
            || self
                .checkpoint
                .is_none_or(|at| now.saturating_duration_since(at) >= Duration::from_millis(20));
        if sync {
            self.checkpoint = Some(now);
        }
        self.last = r;
        (r, fast, sync)
    }
}
#[derive(Default)]
pub(super) struct Receiver {
    last: Report,
}
impl Receiver {
    pub fn accept(&mut self, r: Report, reliable: bool) -> bool {
        if !r.valid() || (r.seq.wrapping_sub(self.last.seq) as i32) <= 0 {
            return false;
        }
        if !reliable {
            // A datagram cannot attach or replace a controller. An early
            // packet from a newer group cannot jump over a missing press.
            if r.token != self.last.token
                || r.state.is_none()
                || self.last.state.is_none()
                || (r.group != self.last.group && r.group != self.last.group.wrapping_add(1))
                || (r.group == self.last.group
                    && r.state.map(|s| s.buttons) != self.last.state.map(|s| s.buttons))
            {
                return false;
            }
        }
        self.last = r;
        true
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn edges_are_ordered_when_analog_datagrams_overtake_the_stream() {
        for loss in 0..64 {
            let mut tx = Sender::default();
            let mut rx = Receiver::default();
            let mut reliable = Vec::new();
            let mut packets = Vec::new();
            let now = Instant::now();
            for (idx, (x, b)) in [(0, 0), (42, 0), (354, 1), (681, 1), (923, 0), (0, 0)]
                .into_iter()
                .enumerate()
            {
                let (r, fast, sync) = tx.next(
                    2,
                    18,
                    Some(Pad {
                        axes: [x, 0, 0, 0],
                        buttons: b,
                        ..Default::default()
                    }),
                    now,
                );
                if sync {
                    reliable.push(r);
                }
                if fast && loss & (1 << idx) == 0 {
                    let b = r.packet(7, 9).unwrap();
                    for p in 0..b.len() {
                        assert!(Report::parse(&b[..p]).is_none());
                    }
                    assert_eq!(Report::parse(&b), Some((7, 9, r)));
                    packets.push(r);
                }
            }
            assert!(rx.accept(reliable.remove(0), true));
            let mut edges = vec![0u16];
            for (sample, ordered) in packets
                .iter()
                .rev()
                .map(|p| (*p, false))
                .chain(reliable.iter().map(|p| (*p, true)))
                .chain(packets.iter().map(|p| (*p, false)))
            {
                if rx.accept(sample, ordered) {
                    let b = sample.state.unwrap().buttons;
                    if edges.last() != Some(&b) {
                        edges.push(b)
                    }
                }
            }
            assert_eq!(edges, [0, 1, 0]);
            assert_eq!(rx.last.state, Some(Pad::default()));
        }
    }
    #[test]
    fn cannot_attach_or_replace_by_datagram() {
        let mut tx = Sender::default();
        let mut rx = Receiver::default();
        let now = Instant::now();
        let a = tx.next(3, 18, Some(Pad::default()), now).0;
        assert!(!rx.accept(a, false));
        assert!(rx.accept(a, true));
        let b = tx.next(3, 19, Some(Pad::default()), now).0;
        assert!(!rx.accept(b, false));
        assert!(rx.accept(b, true));
        assert!(!rx.accept(a, false));
        assert!(!rx.accept(a, true));
        let end = tx.next(3, 0, None, now).0;
        assert!(!rx.accept(end, false));
        assert!(rx.accept(end, true));
        assert!(!rx.accept(b, false));
    }
}
