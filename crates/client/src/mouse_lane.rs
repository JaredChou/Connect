//! Game motion is sent immediately on the authenticated fast path (QUIC
//! datagrams or, where negotiated, the independent TLS input connection).
//! Accumulated displacement repairs drops with the next movement. Only a
//! reliable checkpoint is needed at rest or before a discrete input event.
//! The epoch is the stream's existing access grant, never a new authority.
use crate::model::Input;
use bytes::{Buf, BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

const TAG: u8 = 9;
const SIZE: usize = 33;
const CHECKPOINT: Duration = Duration::from_millis(8);
#[derive(Debug, Copy, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Mark {
    group: u32,
    seq: u32,
    x: i32,
    y: i32,
}
impl Mark {
    fn next_group(self) -> Self {
        Self {
            group: self.group.wrapping_add(1),
            ..Self::default()
        }
    }
    fn packet(self, epoch: u64, stamp: u64) -> Bytes {
        let mut data = BytesMut::with_capacity(SIZE);
        data.put_u8(TAG);
        data.put_u64(epoch);
        data.put_u64(stamp);
        data.put_u32(self.group);
        data.put_u32(self.seq);
        data.put_i32(self.x);
        data.put_i32(self.y);
        data.freeze()
    }
    pub(super) fn parse(mut b: &[u8]) -> Option<(u64, u64, Self)> {
        if b.len() != SIZE || b.get_u8() != TAG {
            return None;
        }
        Some((
            b.get_u64(),
            b.get_u64(),
            Self {
                group: b.get_u32(),
                seq: b.get_u32(),
                x: b.get_i32(),
                y: b.get_i32(),
            },
        ))
    }
}

#[derive(Default)]
pub(super) struct Sender {
    sent: Mark,
    pub(super) deadline: Option<Instant>,
}
impl Sender {
    pub(super) fn push(&mut self, epoch: u64, stamp: u64, x: i16, y: i16, now: Instant) -> Bytes {
        self.sent.seq = self.sent.seq.wrapping_add(1);
        self.sent.x = self.sent.x.wrapping_add(x.into());
        self.sent.y = self.sent.y.wrapping_add(y.into());
        self.deadline.get_or_insert(now + CHECKPOINT);
        self.sent.packet(epoch, stamp)
    }
    pub(super) fn checkpoint(&mut self, boundary: bool) -> Mark {
        self.deadline = None;
        let mark = self.sent;
        if boundary {
            self.sent = mark.next_group();
        }
        mark
    }
}

#[derive(Default)]
pub(super) struct Receiver {
    applied: Mark,
    // A datagram may beat the click that starts its group. Keep one latest
    // sample, never move the cursor ahead of the click. Later groups are
    // repaired by their own ordered checkpoints.
    next: Option<(u64, Mark)>,
}
impl Receiver {
    pub(super) fn apply(&mut self, m: Mark) -> Option<Input> {
        if m.group != self.applied.group || !newer(m.seq, self.applied.seq) {
            return None;
        }
        let x = m.x.wrapping_sub(self.applied.x);
        let y = m.y.wrapping_sub(self.applied.y);
        self.applied = m;
        // Never expand a malformed or implausibly large sample into a loop
        // of injected events, even if the sender is a trusted peer.
        if x == 0 && y == 0 {
            return None;
        }
        Some(Input::Delta(i16::try_from(x).ok()?, i16::try_from(y).ok()?))
    }
    pub(super) fn datagram(&mut self, stamp: u64, m: Mark) -> Option<Input> {
        if m.group == self.applied.group.wrapping_add(1)
            && self.next.is_none_or(|(_, old)| newer(m.seq, old.seq))
        {
            self.next = Some((stamp, m));
            return None;
        }
        self.apply(m)
    }
    pub(super) fn current(&self, m: Mark) -> bool {
        m.group == self.applied.group
    }
    pub(super) fn already_applied(&self, m: Mark) -> bool {
        newer(self.applied.group, m.group)
    }
    pub(super) fn advance(&mut self) -> Option<(u64, Input)> {
        self.applied = self.applied.next_group();
        let (stamp, m) = self.next.take()?;
        self.apply(m).map(|ev| (stamp, ev))
    }
}
fn newer(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

#[cfg(test)]
mod tests {
    use super::*;
    fn add(sum: &mut (i32, i32), v: Option<Input>) {
        if let Some(Input::Delta(x, y)) = v {
            sum.0 += i32::from(x);
            sum.1 += i32::from(y);
        }
    }
    #[test]
    fn no_drift_or_replay_with_loss_reordering_and_stops() {
        for drop_mask in 0..256 {
            let mut tx = Sender::default();
            let mut rx = Receiver::default();
            let mut delta = (0, 0);
            let mut packets = Vec::new();
            for i in 0..8 {
                let data = tx.push(5, 10, i * 4 - 7, 3 - i * 6, Instant::now());
                let (ep, stamp, mark) = Mark::parse(&data).unwrap();
                assert_eq!((ep, stamp), (5, 10));
                assert!(Mark::parse(&data[..SIZE - 1]).is_none());
                packets.push(mark);
            }
            for i in [2, 0, 2, 1, 4, 3, 6, 5, 7, 7] {
                if drop_mask & (1 << i) == 0 {
                    add(&mut delta, rx.datagram(10, packets[i]));
                }
            }
            let last = tx.checkpoint(false);
            add(&mut delta, rx.apply(last));
            assert_eq!(delta, (56, -144));
            assert_eq!(rx.apply(last), None);
            assert!(tx.deadline.is_none());
        }
    }
    #[test]
    fn late_click_preserves_both_sides_of_the_drag() {
        let mut tx = Sender::default();
        let mut rx = Receiver::default();
        let pre = Mark::parse(&tx.push(1, 1, 20, -1, Instant::now()))
            .unwrap()
            .2;
        let click = tx.checkpoint(true);
        let post = Mark::parse(&tx.push(1, 2, 3, 2, Instant::now())).unwrap().2;
        assert_eq!(rx.datagram(2, post), None);
        assert_eq!(rx.apply(click), Some(Input::Delta(20, -1)));
        assert_eq!(rx.advance(), Some((2, Input::Delta(3, 2))));
        assert_eq!(rx.datagram(1, pre), None);
        assert_eq!(rx.datagram(2, post), None);
    }
}
