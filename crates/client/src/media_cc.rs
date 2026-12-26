//! Preserve a bounded, measured delivery rate on a lossy, low-queue video
//! path. noq's BBRv3 still sees ALL ACK, loss, ECN and congestion events.
//! The application can enable the short-lived delivery history only on its
//! selected, authenticated, direct media path. Relayed video uses stock
//! CUBIC: delivery bursts after TCP retransmits aren't UDP bandwidth samples.
use iroh::endpoint::Connection;
use noq_proto::{
    RttEstimator,
    congestion::{Bbr3Config, Controller, ControllerFactory, ControllerMetrics, CubicConfig},
};
use std::{any::Any, sync::atomic::AtomicU64};
use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

#[derive(Debug, Default)]
pub(crate) struct StreamBbr;
impl ControllerFactory for StreamBbr {
    fn build(self: Arc<Self>, now: Instant, mtu: u16) -> Box<dyn Controller> {
        Box::new(Live {
            inner: Arc::new(Bbr3Config::default()).build(now, mtu),
            controls: false,
            history: History::new(now),
            gate: Arc::new(AtomicU64::new(0)),
            mtu,
        })
    }
}
#[derive(Debug, Clone)]
struct History {
    start: Instant,
    delivered: u64,
    lost: u64,
    peak: u64,
    rate: u64,
    base: Duration,
    last_ack: Instant,
    until: Instant,
}
impl History {
    fn new(now: Instant) -> Self {
        Self {
            start: now,
            delivered: 0,
            lost: 0,
            peak: 0,
            rate: 0,
            base: Duration::ZERO,
            last_ack: now,
            until: now,
        }
    }
    fn reset(&mut self, now: Instant) {
        *self = Self::new(now);
        self.until = now + Duration::from_millis(400);
    }
    fn ack(&mut self, now: Instant, bytes: u64, base: Duration, smooth: Duration) {
        if now.saturating_duration_since(self.last_ack) > Duration::from_secs(1) {
            *self = Self::new(now);
        }
        self.last_ack = now;
        self.base = base;
        let delay = smooth.saturating_sub(base);
        // Serialising a single 1200-byte packet takes nearly 10 ms on a
        // 1 Mbps access link. Allow at most one such interval while retaining
        // an absolute bound and the ECN/persistent-congestion veto.
        let serialization = if self.peak == 0 {
            Duration::ZERO
        } else {
            Duration::from_micros((1_200_000_000 / self.peak).min(8000))
        };
        let queued = delay
            > (base / 4).clamp(Duration::from_millis(6), Duration::from_millis(12)) + serialization;
        if queued {
            // New queue formation: immediately return control to BBR.
            self.rate = 0;
            self.peak = 0;
        }
        self.delivered = self.delivered.saturating_add(bytes);
        let duration = now.saturating_duration_since(self.start);
        if duration < (base * 3).clamp(Duration::from_millis(140), Duration::from_millis(400)) {
            return;
        }
        let rate = self.delivered * 1_000_000 / duration.as_micros().max(1) as u64;
        let loss = self.lost * 1000 / (self.delivered + self.lost).max(1);
        self.delivered = 0;
        self.lost = 0;
        self.start = now;
        if loss >= 220 || queued {
            self.reset(now);
            return;
        }
        // A rate must have actually been delivered over a multi-RTT interval.
        // Phase out older estimates even on idle or application-limited video.
        self.peak = rate.max(self.peak * 99 / 100).min(1_500_000);
        self.rate = if loss >= 15 && now >= self.until {
            (self.peak * 130 / 100).min(1_500_000)
        } else {
            0
        };
    }
}
#[derive(Debug)]
struct Live {
    inner: Box<dyn Controller>,
    controls: bool,
    history: History,
    gate: Arc<AtomicU64>,
    mtu: u16,
}
// Clean short video paths can use stock CUBIC. Long/unknown/lossy video
// paths keep the delivery-rate controller. Input has an independent role.
pub(crate) fn clean_probe(rtt_ms: u32, sent: u64, lost: u64) -> bool {
    (1..=45).contains(&rtt_ms) && sent >= 96 && lost.saturating_mul(100) < sent
}
const WINDOWED: u64 = u64::MAX;
// MEDIA4 keeps BBR's window and loss feedback, with QUIC's window-based
// pacer while the same path has recent delivery and no queue. The cap is
// in bytes/s and applies only to the measured-rate window adjustment.
const INPUT_HISTORY: u64 = u64::MAX - 2;
const INPUT_LIMIT: u64 = 180_000;
#[cfg(test)]
const LEGACY_TEST: u64 = u64::MAX - 1;
#[cfg(test)]
pub(crate) fn legacy_viewer_for_test(conn: &Connection) -> bool {
    for path in conn.paths().iter().filter(|p| p.is_selected()) {
        if let Some(cc) = conn
            .congestion_state(path.id())
            .and_then(|c| c.into_any().downcast::<Live>().ok())
        {
            cc.gate.store(LEGACY_TEST, Ordering::Release);
            return true;
        }
    }
    false
}
pub(crate) fn viewer(conn: &Connection) {
    if !super::protected_media(conn.alpn()) {
        return;
    }
    // A media link may share an endpoint with LAN and latency probes. Its
    // current selector snapshot can be empty during migration while QUIC
    // continues moving application frames. Prepare every open return path.
    for path in conn.paths().iter() {
        if let Some(cc) = conn
            .congestion_state(path.id())
            .and_then(|c| c.into_any().downcast::<Live>().ok())
        {
            #[cfg(test)]
            if cc.gate.load(Ordering::Acquire) == LEGACY_TEST {
                continue;
            }
            let mode = if super::fast_edges(conn.alpn()) && path.is_ip() {
                INPUT_HISTORY
            } else {
                WINDOWED
            };
            cc.gate.store(mode, Ordering::Release);
        }
    }
}
/// A relay is already paced by an ordered TCP transport on both legs.
/// Use QUIC's window-based pacing even after a long application-limited
/// desktop. Never transfer the mode or delivery history to a direct IP path.
pub(crate) fn relay_video(conn: &Connection) {
    if !super::protected_media(conn.alpn()) {
        return;
    }
    for p in conn.paths().iter().filter(|p| {
        p.is_selected() && matches!(p.remote_addr(), iroh_base::TransportAddr::Relay(_))
    }) {
        if let Some(cc) = conn
            .congestion_state(p.id())
            .and_then(|v| v.into_any().downcast::<Live>().ok())
        {
            cc.gate.store(WINDOWED, Ordering::Release);
        }
    }
}
impl Live {
    fn role(&mut self, t: Instant) {
        if !self.controls && self.gate.load(Ordering::Acquire) == WINDOWED {
            let mut cubic = CubicConfig::default();
            // This is an already established path. Retain only a small
            // part of a recently proven window for the first keyframe.
            // Never carry it over from a different path or after congestion.
            let h = &self.history;
            if h.lost == 0
                && h.until <= t
                && h.base > Duration::ZERO
                && h.base <= Duration::from_millis(45)
                && t.saturating_duration_since(h.last_ack) <= Duration::from_millis(500)
                && (h.delivered >= 96 * 1024 || h.peak >= 1_000_000)
            {
                let warm = self.inner.window().min(32 * u64::from(self.mtu));
                if warm > 12_000 {
                    cubic.initial_window(warm);
                }
            }
            self.inner = Arc::new(cubic).build(t, self.mtu);
            self.controls = true;
        }
    }
    fn floor(&self, mode: u64) -> u64 {
        match mode {
            WINDOWED => 0,
            INPUT_HISTORY => {
                let h = &self.history;
                if h.last_ack < h.until {
                    return 0;
                }
                (h.peak * 130 / 100).min(INPUT_LIMIT)
            }
            limit => self.history.rate.min(limit),
        }
    }
    fn window_with_floor(&self, base: u64, floor: u64) -> u64 {
        if floor == 0 {
            return base;
        }
        let bdp = floor * self.history.base.as_micros().min(200_000) as u64 / 1_000_000;
        base.max((bdp * 3 / 2 + 2 * u64::from(self.mtu)).min(256 * 1024))
    }
}
impl Controller for Live {
    fn on_sent(&mut self, t: Instant, n: u64, p: u64) {
        self.role(t);
        self.inner.on_sent(t, n, p);
    }
    fn on_packet_sent(&mut self, t: Instant, n: u16, p: u64) {
        self.role(t);
        self.inner.on_packet_sent(t, n, p);
    }
    fn on_cwnd_limited(&mut self) {
        self.inner.on_cwnd_limited();
    }
    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        pn: u64,
        limited: bool,
        rtt: &RttEstimator,
    ) {
        self.role(now);
        self.inner.on_ack(now, sent, bytes, pn, limited, rtt);
        if !self.controls {
            self.history.ack(now, bytes, rtt.min(), rtt.get());
        }
    }
    fn on_end_acks(&mut self, t: Instant, n: u64, a: bool, p: Option<u64>) {
        self.inner.on_end_acks(t, n, a, p);
    }
    fn on_congestion_event(
        &mut self,
        t: Instant,
        sent: Instant,
        persistent: bool,
        ecn: bool,
        n: u64,
        p: u64,
    ) {
        self.inner
            .on_congestion_event(t, sent, persistent, ecn, n, p);
        if ecn || persistent {
            self.history.reset(t);
        }
    }
    fn on_packet_lost(&mut self, n: u16, p: u64, t: Instant) {
        self.inner.on_packet_lost(n, p, t);
        self.history.lost = self.history.lost.saturating_add(n.into());
    }
    fn on_spurious_congestion_event(&mut self) {
        self.inner.on_spurious_congestion_event();
    }
    fn on_mtu_update(&mut self, mtu: u16) {
        self.mtu = mtu;
        self.inner.on_mtu_update(mtu);
    }
    fn on_ack_frequency_update(&mut self, a: u64, d: Duration) {
        self.inner.on_ack_frequency_update(a, d);
    }
    fn window(&self) -> u64 {
        let base = self.inner.window();
        let mode = self.gate.load(Ordering::Relaxed);
        self.window_with_floor(base, self.floor(mode))
    }
    fn metrics(&self) -> ControllerMetrics {
        let mut m = self.inner.metrics();
        // The permit can change concurrently. Use one mode for both cwnd and pacing.
        let mode = self.gate.load(Ordering::Relaxed);
        let floor = self.floor(mode);
        if floor != 0 {
            m.congestion_window = self.window_with_floor(self.inner.window(), floor);
            if mode == INPUT_HISTORY {
                // Let QUIC pace to the available congestion window. A
                // trickle of idle receipts is not an upload speed test.
                m.pacing_rate = None;
            } else {
                m.pacing_rate = Some(m.pacing_rate.unwrap_or(0).max(floor));
            }
        }
        m
    }
    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(Self {
            inner: self.inner.clone_box(),
            controls: self.controls,
            history: self.history.clone(),
            gate: self.gate.clone(),
            mtu: self.mtu,
        })
    }
    fn initial_window(&self) -> u64 {
        self.inner.initial_window()
    }
    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}
#[derive(Default)]
pub(crate) struct Permit(Option<Arc<AtomicU64>>);
impl Permit {
    pub(crate) fn selected(conn: &Connection) -> Self {
        if !super::protected_media(conn.alpn()) {
            return Self::default();
        }
        let paths = conn.paths();
        let Some(path) = paths.iter().find(|p| p.is_selected() && p.is_ip()) else {
            return Self::default();
        };
        Self(
            conn.congestion_state(path.id())
                .and_then(|s| s.into_any().downcast::<Live>().ok())
                .map(|s| s.gate.clone()),
        )
    }
    pub(crate) fn set(&self, rate_kbps: u32) {
        if let Some(gate) = &self.0 {
            // This is a ceiling on the measured-rate safeguard, not a
            // reservation. Tiny video frames need proportionally more parity.
            // A path that switched congestion controllers keeps its choice
            // across keyframes and Permit replacement. Never reset its cwnd
            // on each new estimate.
            let limit = u64::from(rate_kbps) * 300;
            let _ = gate.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                (v != WINDOWED && v != limit).then_some(limit)
            });
        }
    }
    pub(crate) fn windowed(&self) {
        if let Some(gate) = &self.0 {
            gate.store(WINDOWED, Ordering::Release);
        }
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        self.set(0);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn short_direct_probe_needs_enough_evidence_before_changing_controller() {
        assert!(clean_probe(13, 370, 0));
        assert!(clean_probe(30, 400, 2));
        assert!(!clean_probe(0, 370, 0));
        assert!(!clean_probe(54, 370, 0));
        assert!(!clean_probe(12, 32, 0));
        assert!(!clean_probe(12, 400, 4));
        assert!(!clean_probe(12, 400, 38));
    }
    #[test]
    fn windowed_video_survives_permit_drop_and_rate_change() {
        let t = Instant::now();
        let mut path = Arc::new(StreamBbr)
            .build(t, 1200)
            .into_any()
            .downcast::<Live>()
            .unwrap();
        let permit = Permit(Some(path.gate.clone()));
        permit.windowed();
        permit.set(15000);
        drop(permit);
        path.role(t);
        assert!(path.controls);
        assert_eq!(path.floor(path.gate.load(Ordering::Relaxed)), 0);
        assert_eq!(path.gate.load(Ordering::Relaxed), WINDOWED);
    }
    #[test]
    fn history_requires_recent_delivery_and_no_queue() {
        let t = Instant::now();
        let rtt = Duration::from_millis(55);
        let mut h = History::new(t);
        let at = |n| t + Duration::from_millis(n);
        h.ack(at(200), 100000, rtt, rtt);
        assert_eq!(h.rate, 0);
        h.lost = 7500;
        h.ack(at(400), 90000, rtt, rtt);
        assert!(h.rate > 0 && h.rate <= 1_500_000);
        h.ack(at(402), 1000, rtt, Duration::from_millis(90));
        assert_eq!(h.rate, 0);
        h.lost = 50000;
        h.ack(at(600), 50000, rtt, rtt);
        assert_eq!((h.rate, h.peak), (0, 0));
        h.lost = 6000;
        h.ack(at(800), 80000, rtt, rtt);
        assert_eq!(h.rate, 0);
        h.lost = 6000;
        h.ack(at(1100), 80000, rtt, rtt);
        assert!(h.rate > 0);
        h.ack(at(2200), 500, rtt, rtt);
        assert_eq!((h.rate, h.peak), (0, 0));
    }
    #[test]
    fn input_pacing_uses_only_unqueued_delivery_and_respects_congestion() {
        let now = Instant::now();
        let mut c = Arc::new(StreamBbr)
            .build(now, 1200)
            .into_any()
            .downcast::<Live>()
            .unwrap();
        c.gate.store(INPUT_HISTORY, Ordering::Relaxed);
        assert_eq!(c.floor(c.gate.load(Ordering::Relaxed)), 0);
        let base = Duration::from_millis(80);
        c.history
            .ack(now + Duration::from_millis(400), 100000, base, base);
        assert_eq!(c.floor(c.gate.load(Ordering::Relaxed)), INPUT_LIMIT);
        assert_eq!(c.metrics().pacing_rate, None);
        c.history.ack(
            now + Duration::from_millis(410),
            1000,
            base,
            base + Duration::from_millis(40),
        );
        assert_eq!(c.floor(c.gate.load(Ordering::Relaxed)), 0);
        assert_eq!(c.window(), c.inner.window());
        for (persistent, ecn) in [(false, true), (true, false)] {
            c.history.peak = 100_000;
            c.on_congestion_event(now, now, persistent, ecn, 0, 1);
            assert_eq!(c.floor(c.gate.load(Ordering::Relaxed)), 0);
            assert_eq!(c.metrics().pacing_rate, c.inner.metrics().pacing_rate);
        }
    }
    #[test]
    fn disabled_matches_stock_and_congestion_revokes_floor() {
        let t = Instant::now();
        let mut backed = Arc::new(StreamBbr)
            .build(t, 1200)
            .into_any()
            .downcast::<Live>()
            .unwrap();
        let before = backed.inner.window();
        backed.history.rate = 750000;
        backed.history.base = Duration::from_millis(80);
        assert_eq!(backed.window(), before);
        let p = Permit(Some(backed.gate.clone()));
        p.set(6000);
        assert!(backed.window() > before);
        backed.on_congestion_event(t, t, false, true, 0, 3);
        assert_eq!(backed.window(), backed.inner.window());
        backed.history.rate = 750000;
        backed.history.base = Duration::from_millis(80);
        drop(p);
        assert_eq!(backed.window(), backed.inner.window());
    }
}
