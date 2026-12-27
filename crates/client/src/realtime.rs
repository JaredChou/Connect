//! A viewer can submit cumulative motion and absolute pad state directly
//! from the producer. MEDIA4 also sends a low-latency copy of ordered
//! boundaries. Only recovery copies need to go through the session loop.
use super::{Signal, mouse_lane, pad_lane};
use crate::{
    input::{MAX_INPUT_AGE, PointerBatch},
    model::{Access, Guard, Input, Pad},
};
use bytes::Bytes;
use iroh::endpoint::Connection;
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    sync::{Mutex, MutexGuard, atomic::Ordering},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

const EDGE: u8 = 11;
const MAX_EDGE: usize = 128;
const RETRY: Duration = Duration::from_millis(4);

// One predecessor repairs a lost boundary even on a very quick double tap.
// A fixed-size tuple bounds both decoding work and the number of injections.
#[derive(Debug, Copy, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Edge {
    pub stamp: u64,
    pub mark: mouse_lane::Mark,
    pub action: Input,
}
impl Edge {
    pub(super) fn packet(self, epoch: u64, previous: Option<Self>) -> Option<Bytes> {
        let mut buf = [EDGE; MAX_EDGE];
        let n = postcard::to_slice(&(epoch, previous, self), &mut buf[1..])
            .ok()?
            .len();
        Some(Bytes::copy_from_slice(&buf[..=n]))
    }
    pub(super) fn parse(data: &[u8]) -> Option<(u64, Option<Self>, Self)> {
        if data.len() > MAX_EDGE || data.first() != Some(&EDGE) {
            return None;
        }
        let (edges, tail) = postcard::take_from_bytes(&data[1..]).ok()?;
        tail.is_empty().then_some(edges)
    }
}

pub(super) enum Work {
    Arm(Instant),
    Reliable(Signal),
}
pub(crate) struct Sender {
    pub(super) tcp: Option<std::sync::Arc<super::tcp::Link>>,
    conn: Connection,
    edges: bool,
    out: mpsc::Sender<Work>,
    state: Mutex<State>,
}
impl fmt::Debug for Sender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GameInput")
    }
}
struct State {
    epoch: u64,
    stamp: u64,
    access: Access,
    direct: bool,
    batch: PointerBatch,
    motion: mouse_lane::Sender,
    pads: [pad_lane::Sender; 4],
    previous: Option<Edge>,
    retry: Option<(Instant, Bytes)>,
    pad_tail: [Option<(Instant, u64, pad_lane::Report)>; 4],
    armed: Option<Instant>,
    #[cfg(test)]
    timing: Timing,
}
#[cfg(test)]
#[derive(Default)]
pub(super) struct Timing {
    pub motion: Vec<(Instant, i16)>,
    pub pad: Vec<(Instant, i16)>,
}
impl State {
    fn new(epoch: u64, access: Access, direct: bool) -> Self {
        Self {
            epoch,
            access,
            direct,
            stamp: 0,
            batch: Default::default(),
            motion: Default::default(),
            pads: Default::default(),
            previous: None,
            retry: None,
            pad_tail: [None; 4],
            armed: None,
            #[cfg(test)]
            timing: Timing::default(),
        }
    }
    fn deadline(&self) -> Option<Instant> {
        [
            self.batch.deadline(),
            self.motion.deadline,
            self.retry.as_ref().map(|r| r.0),
        ]
        .into_iter()
        .flatten()
        .chain(self.pad_tail.iter().flatten().map(|t| t.0))
        .min()
    }
}
fn controls(g: &Guard) -> bool {
    g.viewer_focused.load(Ordering::Acquire) && !g.shield.load(Ordering::Acquire) && !g.stopped()
}
impl Sender {
    pub(super) fn open(
        conn: Connection,
        epoch: u64,
        access: Access,
        direct: bool,
    ) -> (Self, mpsc::Receiver<Work>) {
        let (out, rx) = mpsc::channel(256);
        (
            Self {
                edges: crate::net::fast_edges(conn.alpn()),
                tcp: None,
                conn,
                out,
                state: Mutex::new(State::new(epoch, access, direct)),
            },
            rx,
        )
    }
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub(super) fn sync(&self, epoch: u64, access: Access, stamp: u64, direct: bool) {
        let mut s = self.lock();
        if epoch != s.epoch {
            *s = State::new(epoch, access, direct);
        }
        s.stamp = stamp;
        if !direct {
            s.retry = None;
            s.previous = None;
            s.pad_tail = [None; 4];
        }
        s.direct = direct;
    }
    fn order(&self, item: Signal) -> bool {
        self.out.try_send(Work::Reliable(item)).is_ok()
    }
    // A later delta includes all earlier motion; pad axes are absolute.
    // Leave space for transitions and avoid filling the transport with
    // superseded samples. Ordered checkpoints and stops are never shed.
    fn backlog(&self) -> bool {
        if let Some(link) = self.tcp.as_ref().filter(|link| link.active()) {
            return link.congested();
        }
        self.edges && self.conn.datagram_send_buffer_space() < crate::net::SEND_BUFFER - 128
    }
    // The mutex covers sequence assignment and enqueue only. Never wait for
    // a writer, an ACK, device I/O or an async lock while holding it.
    fn checkpoint(&self, s: &mut State, action: Option<Input>) -> bool {
        let mark = s.motion.checkpoint(action.is_some());
        if !self.order(Signal::Pointer(s.epoch, s.stamp, mark, action)) {
            return false;
        }
        if self.edges
            && s.direct
            && let Some(action) = action
        {
            let edge = Edge {
                stamp: s.stamp,
                mark,
                action,
            };
            let prev = s.previous.replace(edge);
            if let Some(packet) = edge.packet(s.epoch, prev)
                && super::tcp::send(&self.conn, self.tcp.as_ref(), packet.clone()).is_ok()
            {
                s.retry = Some((Instant::now() + RETRY, packet));
                return self.arm(s);
            }
        }
        true
    }
    fn emit(&self, s: &mut State, e: Input, now: Instant) -> bool {
        if !s.access.mouse && !self.edges {
            return self.order(Signal::Action(s.epoch, s.stamp, e));
        }
        if let Input::Delta(x, y) = e {
            let b = s.motion.push(s.epoch, s.stamp, x, y, now);
            if s.direct && self.backlog() {
                return true;
            }
            if s.direct && super::tcp::send(&self.conn, self.tcp.as_ref(), b).is_ok() {
                #[cfg(test)]
                s.timing.motion.push((Instant::now(), x));
                return true;
            }
            return self.checkpoint(s, None);
        }
        self.checkpoint(s, Some(e))
    }
    fn arm(&self, s: &mut State) -> bool {
        if let Some(at) = s.deadline()
            && s.armed.is_none_or(|current| at < current)
        {
            s.armed = Some(at);
            return self.out.try_send(Work::Arm(at)).is_ok();
        }
        true
    }
    pub(crate) fn input(&self, guard: &Guard, at: Instant, e: Input) -> bool {
        let mut s = self.lock();
        let now = Instant::now();
        if guard.stopped() || !e.permitted(s.access) {
            return true;
        }
        if e == Input::Release {
            s.batch = PointerBatch::default();
            s.retry = None;
            s.previous = None;
            s.pad_tail = [None; 4];
            return self.emit(&mut s, e, now);
        }
        if !controls(guard) || (!e.releases() && now.saturating_duration_since(at) > MAX_INPUT_AGE) {
            return true;
        }
        if matches!(e, Input::Delta(..) | Input::Move(..)) {
            if self.out.capacity() <= crate::input::CONTROL_RESERVE {
                return true;
            }
            let fast = s.direct && matches!(e, Input::Delta(..));
            s.batch.direct_game(fast);
            if let Some((_, motion)) = s.batch.push(at, e, now)
                && !self.emit(&mut s, motion, now)
            {
                return false;
            }
            return self.arm(&mut s);
        }
        if let Some((when, motion)) = s.batch.flush(now)
            && now.saturating_duration_since(when) <= MAX_INPUT_AGE
            && !self.emit(&mut s, motion, now)
        {
            return false;
        }
        self.emit(&mut s, e, now)
    }
    pub(super) fn tick(&self, guard: &Guard) -> bool {
        let mut s = self.lock();
        if guard.stopped() {
            return true;
        }
        let now = Instant::now();
        let Some(due) = s.armed.take() else {
            return true;
        };
        if due > now {
            // An old wake can race a new grant. Keep the current deadline
            // alive even if this was the last movement before the mouse stopped.
            return self.arm(&mut s);
        }
        if !controls(guard) {
            s.batch = Default::default();
            s.motion.deadline = None;
            s.retry = None;
            s.previous = None;
            s.pad_tail = [None; 4];
            return true;
        }
        if s.retry.as_ref().is_some_and(|(at, _)| *at <= now)
            && let Some((_, data)) = s.retry.take()
        {
            if !self.backlog() {
                let _ = super::tcp::send(&self.conn, self.tcp.as_ref(), data);
            }
        }
        let epoch = s.epoch;
        for tail in &mut s.pad_tail {
            if let Some((at, stamp, r)) = *tail
                && at <= now
            {
                *tail = None;
                if now.saturating_duration_since(at) <= MAX_INPUT_AGE
                    && let Some(b) = r.packet(epoch, stamp)
                {
                    let _ = super::tcp::send(&self.conn, self.tcp.as_ref(), b);
                }
            }
        }
        if s.batch.deadline().is_some_and(|at| at <= now)
            && let Some((at, e)) = s.batch.flush(now)
            && now.saturating_duration_since(at) <= MAX_INPUT_AGE
            && !self.emit(&mut s, e, now)
        {
            return false;
        }
        if s.motion.deadline.is_some_and(|at| at <= now) && !self.checkpoint(&mut s, None) {
            return false;
        }
        self.arm(&mut s)
    }
    pub(super) fn pad(&self, guard: &Guard, slot: u8, token: u32, state: Option<Pad>) -> bool {
        let mut s = self.lock();
        if guard.stopped() || !s.access.pads || slot >= 4 || (state.is_some() && token == 0) {
            return true;
        }
        let state = if controls(guard) {
            state
        } else {
            state.map(|_| Pad::default())
        };
        let now = Instant::now();
        let index = slot as usize;
        let (r, fast, sync) = s.pads[index].next(slot, token, state, now);
        // A stopped stick, single tap or release has no following sample
        // to repair a drop. Send the latest state once more after a pause.
        // A new sample, device swap or permission change cancels this tail.
        if self.edges && s.direct {
            s.pad_tail[index] = fast.then_some((now + RETRY, s.stamp, r));
            if fast && !sync && self.backlog() {
                return self.arm(&mut s);
            }
        }
        let sent = fast
            && s.direct
            && r.packet(s.epoch, s.stamp)
                .is_some_and(|b| super::tcp::send(&self.conn, self.tcp.as_ref(), b).is_ok());
        #[cfg(test)]
        if let Some(p) = state {
            s.timing.pad.push((Instant::now(), p.axes[0]));
        }
        ((!sync && sent) || self.order(Signal::Gamepad(s.epoch, s.stamp, r)))
            && (!self.edges || !s.direct || !fast || self.arm(&mut s))
    }
    #[cfg(test)]
    pub(super) fn take_timings(&self) -> Timing {
        std::mem::take(&mut self.lock().timing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_edge_codec_rejects_partial_and_trailing_data() {
        let mut motion = mouse_lane::Sender::default();
        motion.push(1, 1, -300, 200, Instant::now());
        let e = Edge {
            stamp: u64::MAX,
            mark: motion.checkpoint(true),
            action: Input::Button(4, true),
        };
        for action in [
            Input::Wheel(i16::MIN, true),
            Input::Move(u16::MAX, 0),
            Input::Release,
            Input::Key {
                vk: 255,
                scan: 127,
                extended: true,
                down: false,
            },
        ] {
            let next = Edge {
                mark: motion.checkpoint(true),
                action,
                ..e
            };
            let data = next.packet(u64::MAX, Some(e)).unwrap();
            assert_eq!(Edge::parse(&data), Some((u64::MAX, Some(e), next)));
            for i in 0..data.len() {
                assert!(Edge::parse(&data[..i]).is_none());
            }
            let mut bad = data.to_vec();
            bad.push(0);
            assert!(Edge::parse(&bad).is_none());
            assert!(Edge::parse(&[EDGE; MAX_EDGE + 1]).is_none());
            bad[0] = 10;
            assert!(Edge::parse(&bad[..data.len()]).is_none());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "local QUIC only, no physical devices"]
    async fn pad_tail_is_per_seat_and_cleared_on_focus_or_grant_change() -> anyhow::Result<()> {
        let (l, r, peer, conn, proxy) = crate::media::lab::game_pair(crate::net::MEDIA4, 0).await?;
        let g = Guard::default();
        g.viewer_focused.store(true, Ordering::Release);
        let a = Access {
            mouse: true,
            keyboard: true,
            sound: false,
            pads: true,
        };
        let (fast, _rx) = Sender::open(conn, 1, a, true);
        fast.sync(1, a, 99, true);
        let report = |i, id, b| {
            fast.pad(
                &g,
                i,
                id,
                Some(Pad {
                    buttons: b,
                    ..Default::default()
                }),
            )
        };
        for (i, id) in [(0, 10), (1, 11)] {
            assert!(report(i, id, 0) && report(i, id, 1));
        }
        assert!(report(0, 10, 0));
        let tail = fast.lock().pad_tail;
        assert_eq!(tail[0].unwrap().2.state, Some(Pad::default()));
        assert_eq!(tail[1].unwrap().2.state.unwrap().buttons, 1);
        assert!(report(0, 77, 0));
        assert!(fast.lock().pad_tail[0].is_none());
        fast.sync(2, a, 101, true);
        assert!(fast.lock().pad_tail.iter().all(Option::is_none));
        assert!(report(1, 11, 0) && report(1, 11, 1));
        assert!(fast.input(&g, Instant::now(), Input::Release));
        assert!(fast.lock().pad_tail.iter().all(Option::is_none));
        g.viewer_focused.store(false, Ordering::Release);
        tokio::time::sleep(Duration::from_millis(7)).await;
        assert!(fast.tick(&g));
        assert!(fast.lock().deadline().is_none());
        drop((fast, peer));
        tokio::join!(l.close(), r.close());
        proxy.abort();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "local QUIC endpoints, simulated mouse and two pads"]
    async fn focus_grant_and_seats() -> anyhow::Result<()> {
        let (l, r, peer, conn, proxy) = crate::media::lab::game_pair(crate::net::MEDIA3, 0).await?;
        let g = Guard::default();
        g.viewer_focused.store(true, Ordering::Release);
        let a = Access {
            mouse: true,
            keyboard: true,
            pads: true,
            sound: false,
        };
        let (fast, mut rx) = Sender::open(conn, 1, a, true);
        fast.sync(1, a, 77, true);
        let move_mouse = || fast.input(&g, Instant::now(), Input::Delta(3, -2));
        assert!(move_mouse());
        let Work::Arm(due) = rx.try_recv()? else {
            panic!("lost checkpoint")
        };
        tokio::time::sleep_until(due.into()).await;
        assert!(fast.tick(&g));
        assert!(matches!(
            rx.try_recv()?,
            Work::Reliable(Signal::Pointer(1, 77, _, None))
        ));
        let p = Pad {
            buttons: 1,
            ..Default::default()
        };
        for (i, token) in [(0, 9), (1, 12)] {
            assert!(fast.pad(&g, i, token, Some(p)));
            assert!(
                matches!(rx.try_recv()?, Work::Reliable(Signal::Gamepad(1,77,r))
                if (r.slot,r.token,r.state)==(i,token,Some(p)))
            );
        }
        g.shield.store(true, Ordering::Release);
        assert!(move_mouse());
        assert!(fast.input(&g, Instant::now(), Input::Release));
        assert!(matches!(
            rx.try_recv()?,
            Work::Reliable(Signal::Pointer(1, 77, _, Some(Input::Release)))
        ));
        for (i, token) in [(0, 9), (1, 12)] {
            assert!(fast.pad(&g, i, token, Some(p)));
            assert!(
                matches!(rx.try_recv()?, Work::Reliable(Signal::Gamepad(1,77,r))
                if (r.slot,r.token,r.state)==(i,token,Some(Pad::default())))
            );
        }
        g.shield.store(false, Ordering::Release);
        g.viewer_focused.store(false, Ordering::Release);
        assert!(move_mouse());
        assert_eq!(fast.take_timings().motion.len(), 1);
        g.viewer_focused.store(true, Ordering::Release);
        fast.sync(
            2,
            Access {
                mouse: false,
                pads: false,
                ..a
            },
            88,
            true,
        );
        assert!(move_mouse() && fast.pad(&g, 0, 9, Some(p)));
        assert!(rx.is_empty() && fast.take_timings().motion.is_empty());
        fast.sync(3, a, 99, false);
        assert!(move_mouse());
        assert!(matches!(
            rx.try_recv()?,
            Work::Reliable(Signal::Pointer(3, 99, _, None))
        ));
        // Withhold the relay writer. Large deltas force the accumulator
        // to flush every sample, even on a fast machine.
        let key = |down| Input::Key { vk: 0x11, scan: 0x1d, extended: false, down };
        assert!(fast.input(&g, Instant::now(), key(true)));
        for _ in 0..1024 {
            assert!(fast.input(&g, Instant::now(), Input::Delta(20000, 0)));
        }
        let late = Instant::now() - MAX_INPUT_AGE - Duration::from_millis(1);
        assert!(fast.input(&g, late, key(true)));
        assert!(fast.input(&g, late, key(false)));
        assert!(fast.input(&g, Instant::now(), Input::Release));
        let mut boundaries = vec![];
        while let Ok(item) = rx.try_recv() {
            if let Work::Reliable(Signal::Pointer(3, 99, _, Some(e))) = item {
                boundaries.push(e);
            }
        }
        assert_eq!(boundaries, [key(true), key(false), Input::Release]);
        g.stop();
        assert!(move_mouse() && fast.pad(&g, 1, 12, Some(p)));
        assert!(rx.is_empty());
        drop((fast, rx, peer));
        tokio::join!(l.close(), r.close());
        proxy.abort();
        let _ = proxy.await;
        Ok(())
    }
}
