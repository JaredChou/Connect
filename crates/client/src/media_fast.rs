//! Video v2 rides the existing authenticated QUIC session. Systematic datagrams
//! normally finish each picture without a round trip. A separate, low priority
//! unidirectional stream carries very large pictures and requested originals.
use super::*;
use iroh::endpoint::SendStream;
use std::collections::{BTreeMap, VecDeque};
use tokio::time::sleep_until;
#[path = "media_fec.rs"]
mod fec;

const MAX_LEAD: u64 = 48;
const BUFFER: usize = 12 * 1024 * 1024;
const MIN_REPAIR: Duration = Duration::from_millis(3);
const MAX_RECORD: usize = HEADER + video::MAX_FRAME;
const IDLE: Duration = Duration::from_secs(12);
type Packets = mpsc::Receiver<Bytes>;

/// Only negotiated v2 traffic reaches this bounded ingress queue. No codec,
/// disk access, blocking send or retransmission runs in the input/audio pump.
pub(super) struct Port {
    host: bool,
    inbox: mpsc::Sender<Bytes>,
    rate: Mutex<(Instant, usize, usize)>,
}
impl Port {
    pub(super) fn open(host: bool) -> (Self, Packets) {
        let (inbox, packets) = mpsc::channel(if host { 48 } else { 1024 });
        (
            Self {
                host,
                inbox,
                rate: Mutex::new((Instant::now(), 0, 0)),
            },
            packets,
        )
    }
    pub(super) fn packet(&self, packet: &Bytes) -> bool {
        let Some(&tag) = packet.first() else {
            return false;
        };
        if self.host {
            if tag != fec::NACK || fec::Missing::parse(packet).is_none() {
                return false;
            }
        } else if tag != fec::SHARD || fec::Layout::parse(packet).is_none() {
            return false;
        }
        let mut rate = self.rate.lock().unwrap_or_else(|e| e.into_inner());
        if rate.0.elapsed() >= BEAT {
            *rate = (Instant::now(), 0, 0);
        }
        rate.1 += 1;
        rate.2 += packet.len();
        if rate.1 > if self.host { 160 } else { 20_000 } || rate.2 > 20 * 1024 * 1024 {
            return false;
        }
        drop(rate);
        // Do not retain a potentially large parent UDP allocation.
        // A full or closed inbox still consumes the rate allowance and tag.
        if let Ok(slot) = self.inbox.try_reserve() {
            slot.send(Bytes::copy_from_slice(packet));
        }
        true
    }
}

#[cfg(test)]
fn wire(frame: Frame) -> Bytes {
    record(frame, false)
}
fn record(frame: Frame, tcp: bool) -> Bytes {
    let len = HEADER + frame.bytes.len();
    let mut data = BytesMut::with_capacity(len + if tcp { 4 } else { 0 });
    // One write, one buffer. TCP_NODELAY would otherwise turn every
    // four-byte prefix into its own tiny encrypted record.
    if tcp {
        data.put_u32(len as u32);
    }
    data.extend_from_slice(&frame.header());
    data.extend_from_slice(&frame.bytes);
    data.freeze()
}
fn picture(mut data: Bytes) -> Result<Frame> {
    ensure!((HEADER + 1..=MAX_RECORD).contains(&data.len()));
    let (mut f, len) = Frame::parse_header(&data[..HEADER])?;
    ensure!(len == data.len() - HEADER);
    // The input may already be shared; no new view is needed here.
    data.advance(HEADER);
    f.bytes = data;
    Ok(f)
}
async fn reliable(tx: &mut SendStream, packet: Bytes) -> Result<()> {
    tx.write_all(&(packet.len() as u32).to_be_bytes()).await?;
    tx.write_chunk(packet).await?;
    Ok(())
}
async fn read_records(conn: Connection, port: mpsc::Sender<Bytes>) -> Result<()> {
    let mut stream = conn.accept_uni().await?;
    loop {
        let mut len = [0; 4];
        stream.read_exact(&mut len).await?;
        let len = u32::from_be_bytes(len) as usize;
        ensure!((HEADER + 1..=MAX_RECORD).contains(&len));
        let mut bytes = vec![0; len];
        stream.read_exact(&mut bytes).await?;
        if port.send(bytes.into()).await.is_err() {
            return Ok(());
        }
    }
}

struct Protection {
    base: (u64, u64),
    checked: Instant,
    loss: u32,
    last_miss: Option<Instant>,
    burst: Option<Instant>,
    best_rtt: u32,
}
impl Protection {
    fn new(conn: &Connection) -> Self {
        let s = conn.stats();
        let loss = if s.sent_packets >= 24 {
            (s.lost_packets * 1000 / s.sent_packets).min(180) as u32
        } else {
            12
        };
        Self {
            base: (s.sent_packets, s.lost_packets),
            checked: Instant::now(),
            loss,
            last_miss: None,
            burst: None,
            best_rtt: u32::MAX,
        }
    }
    fn missed(&mut self, count: usize) {
        let now = Instant::now();
        if count >= 2 && self.last_miss.is_some_and(|t| t.elapsed() < BEAT) {
            self.burst = Some(now);
        }
        self.last_miss = Some(now);
    }
    fn update(&mut self, conn: &Connection, rtt: u32, rate: u32) -> u32 {
        if self.checked.elapsed() >= Duration::from_millis(400) {
            let s = conn.stats();
            let sent = s.sent_packets.saturating_sub(self.base.0);
            if sent >= 32 {
                let measured =
                    (s.lost_packets.saturating_sub(self.base.1) * 1000 / sent).min(180) as u32;
                // Rise faster than we decay. One random bad sample cannot
                // inflate the budget permanently on a healthy route.
                self.loss = if measured > self.loss {
                    (self.loss + measured * 2) / 3
                } else {
                    (self.loss * 3 + measured) / 4
                };
                self.base = (s.sent_packets, s.lost_packets);
            }
            self.checked = Instant::now();
        }
        self.best_rtt = self.best_rtt.min(rtt);
        if rtt > self.best_rtt.saturating_add(14) {
            self.burst = None;
        }
        // Multiple short runs of consecutive losses need extra headroom.
        // Restrict this boost to a flat RTT and a non-constrained bitrate.
        if rate >= 3000
            && self
                .burst
                .is_some_and(|t| t.elapsed() < Duration::from_secs(3))
        {
            self.loss.max(155)
        } else if self
            .last_miss
            .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
        {
            self.loss.max(28)
        } else {
            self.loss
        }
    }
}
struct Saved {
    seq: u64,
    packets: Vec<Bytes>,
    used: usize,
}

/// QUIC already paces packets using the selected congestion controller. Keep
/// its local backlog short enough that audio and input are not stuck behind
/// an entire keyframe. Never use the "evict older datagrams" path when full.
async fn datagrams(
    conn: &Connection,
    batch: &fec::Batch,
    rate: u32,
    capacity: usize,
) -> Result<usize> {
    let chunk = if rate <= 1400 {
        3 * 1024
    } else {
        (rate as usize).clamp(8 * 1024, 56 * 1024)
    };
    let reserve = capacity.saturating_sub(chunk).max(4096);
    let mut sent = 0;
    let step = (chunk / (fec::MAX_WIDTH + fec::HEADER)).clamp(1, 5);
    for shards in batch.packets.chunks(step) {
        let bytes = shards.iter().map(Bytes::len).sum::<usize>();
        let wait = Instant::now();
        while conn.datagram_send_buffer_space() < bytes + reserve {
            if wait.elapsed() > Duration::from_millis(40) {
                return Ok(sent);
            }
            ensure!(conn.close_reason().is_none(), "连接已断开");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        // A path migration can lower the available MTU between two batches.
        let n = conn.send_many_datagrams(shards).unwrap_or_default();
        sent += n;
        if n != shards.len() {
            break;
        }
    }
    Ok(sent)
}
/// Compare receipt timing with the independent input RTT. A large key
/// picture or a compressed train of ACKs is not a link speed measurement.
#[derive(Default)]
struct DeliveryWindow {
    start: Option<Instant>,
    bytes: u64,
    count: u32,
    previous: Option<Instant>,
}
impl DeliveryWindow {
    fn observe(&mut self, now: Instant, queued: Duration, delivered: usize) -> Option<u32> {
        if queued < Duration::from_millis(48)
            || delivered == 0
            || self
                .previous
                .is_some_and(|t| now.duration_since(t) > Duration::from_millis(420))
        {
            *self = Self::default();
            return None;
        }
        self.previous = Some(now);
        let Some(start) = self.start else {
            self.start = Some(now);
            return None;
        };
        self.bytes += delivered as u64;
        self.count += 1;
        let span = now.duration_since(start);
        if self.count < 3 || span < Duration::from_millis(125) {
            return None;
        }
        let kbps = self.bytes * 8000 / span.as_micros() as u64;
        *self = Self::default();
        // A tiny screen change or stalled renderer gives no bandwidth signal.
        (kbps >= 400 && queued >= Duration::from_millis(80))
            .then_some((kbps * 84 / 100).clamp(300, 100_000) as u32)
    }
}
/// Keep references to encoded, unacknowledged TCP frames only. If that
/// socket dies, the existing QUIC stream fills the gap without a new IDR.
#[derive(Default)]
struct PendingTcp {
    frames: VecDeque<(u64, Bytes, Instant)>,
    size: usize,
    delivery: DeliveryWindow,
}
impl PendingTcp {
    fn push(&mut self, seq: u64, b: Bytes, sent: Instant) {
        self.size += b.len();
        self.frames.push_back((seq, b, sent));
    }
    fn confirm(&mut self, ack: Receipt, rtt: u32, flow: &Flow) {
        let seq = ack.seq;
        let before = self.size;
        let mut last = None;
        while self.frames.front().is_some_and(|v| v.0 <= seq) {
            let (n, payload, at) = self.frames.pop_front().unwrap();
            self.size -= payload.len();
            if n == seq {
                last = Some(at);
            }
        }
        if let Some(at) = last {
            let now = Instant::now();
            let queued = now.duration_since(at).saturating_sub(
                Duration::from_millis(u64::from(rtt + 3))
                    + Duration::from_micros(u64::from(ack.decode_us)),
            );
            if let Some(kbps) = self.delivery.observe(now, queued, before - self.size) {
                flow.tcp_limit.store(kbps, Ordering::Release);
            }
        }
    }
    async fn replay(&mut self, stream: &mut SendStream, flow: &Flow) -> Result<()> {
        while let Some((_, b, _)) = self.frames.pop_front() {
            let size = b.len();
            reliable(stream, b).await?;
            self.size -= size;
            flow.update(|c| {
                c.repairs += 1;
                c.wire += size as u64 + 4;
            });
        }
        Ok(())
    }
}
pub(super) async fn send(
    conn: Connection,
    mut input: mpsc::Receiver<Result<Frame>>,
    mut rx: watch::Receiver<Receipt>,
    flow: Arc<Flow>,
    guard: Arc<Guard>,
    mut repairs: Packets,
) -> Result<()> {
    enum Outgoing {
        Repair(Bytes),
        Picture(Frame),
    }
    let mut stream = conn.open_uni().await?;
    stream.set_priority(-1)?;
    let capacity = conn.datagram_send_buffer_space();
    let mut protection = Protection::new(&conn);
    let mut permit = net::media_cc::Permit::selected(&conn);
    let mut cache: VecDeque<Saved> = VecDeque::new();
    let mut tcp_cache = PendingTcp::default();
    // Only sequence and lengths, never duplicate a frame. A cumulative
    // display receipt accounts for skipped acknowledgments as well.
    let mut relay_bytes = VecDeque::<(u64, usize)>::new();
    let link = guard.tcp.get();
    let mut writer = fec::Writer::default();
    let mut retained = 0;
    let mut sent = 0u64;
    let mut acked = 0u64;
    let mut last_progress = Instant::now();
    let mut last_escape = Instant::now();
    let mut checked = Instant::now();
    let (mut route, mut rtt, mut lane) = tcp::media_path(&conn, &guard);
    let mut relay_base = u32::MAX;
    // The throughput probe has already sent hundreds of packets on a
    // healthy direct path. Decide before the first keyframe, not after
    // an entire second has passed with a starved local send queue.
    if route.udp_direct() && !lane {
        let stats = conn.stats();
        if net::media_cc::clean_probe(rtt, stats.sent_packets, stats.lost_packets) {
            permit.windowed();
        }
    }
    let mut fps = 60u32;
    let mut margin = 3;
    while !guard.stopped() {
        let receipt = *rx.borrow_and_update();
        let ack = receipt.seq;
        ensure!(ack <= sent, "无效的视频回执");
        if ack > acked {
            acked = ack;
            if !relay_bytes.is_empty() {
                let mut delivered = 0;
                while relay_bytes.front().is_some_and(|(seq, _)| *seq <= ack) {
                    delivered += relay_bytes.pop_front().unwrap().1 as u64;
                }
                if route == Route::Relay {
                    flow.update(|c| c.confirmed_bytes += delivered);
                }
            }
            tcp_cache.confirm(receipt, rtt, &flow);
            last_progress = Instant::now();
            while cache.front().is_some_and(|f| f.seq <= ack) {
                retained -= cache.pop_front().unwrap().used;
            }
        }
        if let Some(t) = link
            && !tcp_cache.frames.is_empty()
            && (!t.live()
                || last_progress.elapsed()
                    > Duration::from_millis((u64::from(rtt) * 3 + 100).clamp(360, 1800)))
        {
            t.close();
            tcp_cache.replay(&mut stream, &flow).await?;
        }
        if checked.elapsed() >= Duration::from_millis(400)
            || lane != link.is_some_and(|t| t.active())
        {
            let next = tcp::media_path(&conn, &guard);
            if next.0 != route {
                relay_bytes.clear();
                relay_base = u32::MAX;
            }
            (route, rtt, lane) = next;
            permit = net::media_cc::Permit::selected(&conn);
            checked = Instant::now();
        }
        let ahead = sent - acked;
        // A relay stall used to inflate the window to 32 additional frames.
        // Use unqueued transit time for the window; the inflated sample is
        // still delivered to the bitrate controller as congestion feedback.
        let transit = if route == Route::Relay && rtt != 0 {
            relay_base = relay_base.min(rtt);
            rtt.min(relay_base.saturating_add(12)).min(240)
        } else {
            rtt
        };
        let window = ((u64::from(transit) * u64::from(fps)).div_ceil(1000) + margin)
            .clamp(if margin == 1 { 2 } else { 3 }, 32);
        if ahead != 0 && last_progress.elapsed() > Duration::from_secs(7) {
            bail!("对方没有确认显示画面")
        }
        let blocked = ahead >= window;
        // One extra frame exposes a completely missing predecessor. Never
        // spend the whole receiver reorder buffer on speculative frames.
        let stalled = blocked
            && last_escape.elapsed() > Duration::from_millis(125)
            && last_progress.elapsed() > Duration::from_millis(125);
        let escape = route != Route::Relay && stalled && ahead == window;
        if stalled && !escape {
            last_escape = Instant::now();
            // If all packets in this window disappeared, a single original
            // lets the receiver identify the missing sequence and NACK it.
            // A complete or partially sent reliable record is already queued.
            if let Some(entry) = cache.front()
                && entry.seq == acked + 1
                && let Some(p) = entry.packets.first()
                && conn.datagram_send_buffer_space() >= p.len() + 4096
                && conn.send_datagram(p.clone()).is_ok()
            {
                flow.update(|c| c.wire += p.len() as u64);
            }
        }
        let ready = (!blocked || escape) && retained + tcp_cache.size < BUFFER / 2;
        let event = tokio::select! {
            _ = guard_wait(), if !ready || !tcp_cache.frames.is_empty() => continue,
            changed = rx.changed() => { changed?; continue; }
            request = repairs.recv() => match request {
                Some(p) => Outgoing::Repair(p),
                None => break,
            },
            frame = input.recv(), if ready => match frame {
                Some(f) => Outgoing::Picture(f?),
                None => break,
            }
        };
        match event {
            Outgoing::Repair(request) => {
                let Some(missing) = fec::Missing::parse(&request) else {
                    continue;
                };
                let Some(entry) = cache.iter_mut().find(|v| v.seq == missing.seq) else {
                    continue;
                };
                if entry.packets.is_empty() {
                    continue;
                }
                let (mut bytes, mut count) = (0, 0);
                for (i, p) in entry.packets.iter().enumerate() {
                    if missing.needs(i) {
                        reliable(&mut stream, p.clone()).await?;
                        bytes += p.len() + 4;
                        count += 1;
                    }
                }
                if bytes != 0 {
                    protection.missed(count);
                    flow.update(|c| {
                        c.wire += bytes as u64;
                        c.repairs += 1;
                    });
                    // Empty marks a completed repair. Keep the flight charge until ACK.
                    entry.packets = Vec::new();
                }
            }
            Outgoing::Picture(frame) => {
                if guard.stopped() {
                    break;
                }
                let (seq, format, key, elapsed, n) = (
                    frame.sequence,
                    frame.format,
                    frame.key,
                    frame.encode_us,
                    frame.bytes.len(),
                );
                fps = format.fps;
                permit.set(format.kbps);
                let begin = Instant::now();
                if ahead == 0 {
                    last_progress = begin;
                }
                if escape {
                    last_escape = begin;
                }
                let bytes = record(frame, lane);
                let batch = if route.udp_direct() && !lane {
                    let loss = protection.update(&conn, rtt, format.kbps);
                    // At sub-megabit budgets leave room for audio and repair.
                    // A single-shard inter picture still gets one replica at
                    // high loss. Key pictures retain their full protection.
                    let loss = if format.kbps <= 900 && !key {
                        loss.min(32)
                    } else {
                        loss
                    };
                    writer.encode(
                        seq,
                        &bytes,
                        conn.max_datagram_size().unwrap_or(0),
                        loss,
                        key,
                    )?
                } else {
                    None
                };
                let mut cost = 0;
                let mut fallback = true;
                if let Some(mut batch) = batch {
                    let emitted = datagrams(&conn, &batch, format.kbps, capacity).await?;
                    if emitted != 0 {
                        // Layout::packet pads originals and parity to the same wire length.
                        let packet_len = batch.packets[0].len();
                        debug_assert!(batch.packets.iter().all(|p| p.len() == packet_len));
                        cost = emitted * packet_len;
                        // After a partial send, preserve the shards already
                        // emitted and deliver only the remaining originals
                        // reliably. Never duplicate the entire picture.
                        for p in batch.packets[..batch.layout.originals].iter().skip(emitted) {
                            reliable(&mut stream, p.clone()).await?;
                            cost += p.len() + 4;
                        }
                        batch.packets.truncate(emitted.min(batch.layout.originals));
                        let used = batch.packets.len() * packet_len;
                        retained += used;
                        cache.push_back(Saved {
                            seq: batch.layout.seq,
                            packets: batch.packets,
                            used,
                        });
                        fallback = false;
                    }
                }
                if fallback {
                    let payload = if lane {
                        bytes.slice(4..)
                    } else {
                        bytes.clone()
                    };
                    cost = 4 + payload.len();
                    if lane
                        && let Some(t) = link
                        && t.picture(bytes).await
                    {
                        tcp_cache.push(seq, payload, begin);
                    } else {
                        if link.is_some_and(|t| !t.live()) {
                            tcp_cache.replay(&mut stream, &flow).await?;
                        }
                        reliable(&mut stream, payload).await?;
                    }
                }
                sent = seq;
                if route == Route::Relay {
                    if relay_bytes.len() >= MAX_LEAD as usize {
                        relay_bytes.pop_front();
                    }
                    relay_bytes.push_back((seq, n));
                }
                flow.update(|c| {
                    c.frames += 1;
                    c.bytes += n as u64;
                    c.wire += cost as u64;
                    c.encode_sum += elapsed as u64;
                    c.format = Some(format);
                    // Wait before encoding the next frame instead of
                    // discarding already encoded reference pictures.
                    margin = if lane {
                        if begin.elapsed() > Duration::from_millis(8) || c.flight.limited() {
                            1
                        } else {
                            2
                        }
                    } else if route == c.last_route && c.flight.limited() {
                        1
                    } else if route == Route::Relay {
                        2
                    } else if format.kbps <= 1400 {
                        2
                    } else {
                        3
                    };
                    if escape || begin.elapsed() > Duration::from_millis(40) {
                        c.stalls += 1;
                        c.blocked = true;
                    }
                });
            }
        }
    }
    let _ = stream.finish();
    Ok(())
}
async fn guard_wait() {
    tokio::time::sleep(Duration::from_millis(40)).await;
}

enum State {
    Partial(fec::Pending),
    Ready(Frame),
}
struct Slot {
    state: State,
    size: usize,
    last: Instant,
}
struct Queue {
    slots: BTreeMap<u64, Slot>,
    used: usize,
    head: u64,
    decoder: fec::Reader,
    since: Instant,
    requests: Option<Instant>,
}
impl Queue {
    fn new() -> Self {
        Self {
            slots: BTreeMap::new(),
            used: 0,
            head: 1,
            decoder: Default::default(),
            since: Instant::now(),
            requests: None,
        }
    }
    fn push(&mut self, packet: Bytes, stream: bool) -> Result<()> {
        let (seq, part, frame) = if packet.first() == Some(&fec::SHARD) {
            let (layout, index) = fec::Layout::parse(&packet).context("无效的视频分片")?;
            (layout.seq, Some((layout, index, packet)), None)
        } else {
            ensure!(stream);
            let frame = picture(packet)?;
            (frame.sequence, None, Some(frame))
        };
        if seq < self.head {
            return Ok(());
        }
        ensure!(seq - self.head < MAX_LEAD, "视频帧窗口过大");
        if self
            .slots
            .get(&seq)
            .is_some_and(|s| matches!(s.state, State::Ready(_)))
        {
            return Ok(());
        }
        let now = Instant::now();
        if let Some((layout, index, packet)) = part {
            if let std::collections::btree_map::Entry::Vacant(e) = self.slots.entry(seq) {
                let size = layout.capacity();
                ensure!(size + self.used <= BUFFER, "视频重组缓冲已满");
                self.used += size;
                e.insert(Slot {
                    state: State::Partial(fec::Pending::new(layout)),
                    size,
                    last: now,
                });
            }
            let slot = self.slots.get_mut(&seq).unwrap();
            if let State::Partial(pending) = &mut slot.state {
                if let Some(raw) = pending.add(&mut self.decoder, layout, index, packet)? {
                    let complete = picture(raw)?;
                    ensure!(complete.sequence == seq);
                    slot.state = State::Ready(complete);
                }
                slot.last = now;
            }
        } else if let Some(f) = frame {
            if let Some(old) = self.slots.remove(&seq) {
                self.used -= old.size;
            }
            let size = f.bytes.len();
            ensure!(size + self.used <= BUFFER, "视频重组缓冲已满");
            self.used += size;
            self.slots.insert(
                seq,
                Slot {
                    state: State::Ready(f),
                    size,
                    last: now,
                },
            );
        }
        Ok(())
    }
    fn pop(&mut self) -> Option<Frame> {
        if !matches!(self.slots.get(&self.head)?.state, State::Ready(_)) {
            return None;
        }
        let slot = self.slots.remove(&self.head)?;
        self.used -= slot.size;
        self.head += 1;
        self.since = Instant::now();
        self.requests = None;
        if let State::Ready(f) = slot.state {
            Some(f)
        } else {
            None
        }
    }
    fn deadline(&self) -> Instant {
        let limit = self.since + IDLE;
        if let Some(sent) = self.requests {
            return (sent + Duration::from_millis(85)).min(limit);
        }
        let Some((&first, slot)) = self.slots.first_key_value() else {
            return limit;
        };
        let later = first > self.head || self.slots.len() > 1;
        let tail = matches!(&slot.state,State::Partial(p) if p.complete_tail());
        let grace = if later || tail {
            MIN_REPAIR
        } else {
            Duration::from_millis(24)
        };
        (slot.last + grace).min(limit)
    }
    fn repair(&mut self, conn: &Connection) -> Result<()> {
        ensure!(self.since.elapsed() < IDLE, "等待视频画面超时");
        let request = match self.slots.get(&self.head).map(|s| &s.state) {
            Some(State::Partial(p)) => p.missing(),
            _ => fec::Missing::whole(self.head),
        };
        let _ = conn.send_datagram(request.encode());
        self.requests = Some(Instant::now());
        Ok(())
    }
}

async fn assemble(
    conn: &Connection,
    frames: mpsc::Sender<Frame>,
    guard: Arc<Guard>,
    mut packets: Packets,
    mut records: Packets,
) -> Result<()> {
    let mut queue = Queue::new();
    let mut tcp_video = guard.tcp.get().and_then(|t| t.video());
    let mut rate_start = Instant::now();
    let (mut count, mut changes) = (0, 0);
    let mut previous = None;
    while !guard.stopped() {
        let (packet, stream) = tokio::select! {
            p = packets.recv() => (p, false),
            p = records.recv() => (p, true),
            p = tcp::next(&mut tcp_video), if tcp_video.is_some() => (Some(p),true),
            _ = sleep_until(queue.deadline().into()) => { queue.repair(conn)?; continue; }
        };
        let Some(packet) = packet else { break };
        queue.push(packet, stream)?;
        while let Some(f) = queue.pop() {
            if rate_start.elapsed() >= BEAT {
                count = 0;
                changes = 0;
                rate_start = Instant::now();
            }
            count += 1;
            if previous.is_some_and(|old| !matches_surface(old, f.format)) {
                changes += 1;
            }
            ensure!(count <= 400 && changes <= 5, "视频频率异常");
            previous = Some(f.format);
            frames.send(f).await.context("画面显示中断")?;
        }
    }
    Ok(())
}
pub(super) async fn receive(
    conn: Connection,
    frames: mpsc::Sender<Frame>,
    guard: Arc<Guard>,
    packets: Packets,
) -> Result<()> {
    let (send, records) = mpsc::channel(1);
    tokio::select! {
        r=read_records(conn.clone(),send)=>r,
        r=assemble(&conn,frames,guard,packets,records)=>r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn frame(seq: u64, size: usize) -> Frame {
        Frame {
            format: Format {
                width: 1280,
                height: 720,
                fps: 60,
                kbps: 4000,
                engine: 2,
                encoding: video::HEVC,
            },
            sequence: seq,
            stamp: seq * 13,
            encode_us: 2200,
            key: seq == 1,
            bytes: vec![seq as u8; size].into(),
        }
    }
    #[test]
    fn tcp_length_and_payload_match_the_recovery_stream() -> Result<()> {
        let packet = record(frame(4, 123456), true);
        let length = u32::from_be_bytes(packet[..4].try_into()?) as usize;
        assert_eq!(length, packet.len() - 4);
        let body = packet.slice(4..);
        assert_eq!(body, wire(frame(4, 123456)));
        assert_eq!(picture(body)?.sequence, 4);
        Ok(())
    }
    #[test]
    fn tcp_backlog_needs_sustained_payload_before_cutting() {
        let mut window = DeliveryWindow::default();
        let t = Instant::now();
        let ms = Duration::from_millis;
        for i in 0..10 {
            assert_eq!(window.observe(t + ms(i), ms(90), 37500), None);
        }
        assert_eq!(window.observe(t + ms(80), ms(8), 10000), None);
        for i in 0..3 {
            assert_eq!(
                window.observe(t + ms(200 + i * 50), ms(80 + i * 20), 37500),
                None
            );
        }
        assert_eq!(window.observe(t + ms(350), ms(150), 37500), Some(5040));
        assert_eq!(window.observe(t + ms(850), ms(150), 37500), None);
    }
    #[test]
    fn future_picture_waits_for_ordered_repair() -> Result<()> {
        let mut q = Queue::new();
        let mut enc = fec::Writer::default();
        let first = enc
            .encode(1, &wire(frame(1, 6603)), 1150, 0, false)?
            .unwrap();
        let next = enc
            .encode(2, &wire(frame(2, 5400)), 1150, 86, false)?
            .unwrap();
        for p in first.packets.iter().skip(1) {
            q.push(p.clone(), false)?;
        }
        for p in next.packets.iter().rev() {
            q.push(p.clone(), false)?;
        }
        assert!(q.pop().is_none());
        let part = first.packets[0].clone();
        q.push(part.clone(), true)?;
        assert_eq!(q.pop().unwrap().bytes, vec![1; 6603]);
        q.push(part, true)?;
        assert_eq!(q.pop().unwrap().bytes, vec![2; 5400]);
        assert_eq!(q.used, 0);
        assert!(q.pop().is_none());
        Ok(())
    }
    #[test]
    fn large_legacy_picture_and_limits() -> Result<()> {
        let mut q = Queue::new();
        q.push(wire(frame(1, 320000)), true)?;
        assert_eq!(q.pop().unwrap().bytes.len(), 320000);
        assert!(q.push(wire(frame(2, 120)), false).is_err());
        assert!(q.push(wire(frame(2 + MAX_LEAD, 200)), true).is_err());
        assert!(q.push(Bytes::from_static(&[fec::SHARD; 6]), false).is_err());
        let mut enc = fec::Writer::default();
        let mismatched = enc
            .encode(2, &wire(frame(5, 2048)), 1150, 0, false)?
            .unwrap();
        assert!(
            mismatched
                .packets
                .into_iter()
                .any(|p| q.push(p, false).is_err())
        );
        Ok(())
    }
    #[test]
    fn authenticated_port_is_directional_and_bounded() -> Result<()> {
        let (host, mut repair) = Port::open(true);
        let (guest, mut video) = Port::open(false);
        let nack = fec::Missing::whole(1).encode();
        let mut writer = fec::Writer::default();
        let batch = writer
            .encode(1, &wire(frame(1, 680)), 1150, 0, false)?
            .unwrap();
        let shard = &batch.packets[0];
        assert!(host.packet(&nack) && !guest.packet(&nack));
        assert!(!host.packet(shard) && guest.packet(shard));
        assert_eq!(video.try_recv()?, *shard);
        assert_eq!(repair.try_recv()?, nack);
        for _ in 0..159 {
            assert!(host.packet(&nack));
        }
        assert!(!host.packet(&nack));
        assert!(repair.len() <= 48);
        Ok(())
    }
    #[test]
    fn queue_delay_is_not_the_worst_frame() {
        let mut c = Counts::default();
        for d in [4, 5, 4, 4, 300, 6, 5, 6, 5, 7] {
            c.queue(0, d, 14, true);
        }
        assert_eq!(c.pressure(false), 300);
        assert_eq!(c.pressure(true), 6);
    }
}
