//! One authenticated media datagram is one systematic shard. Recovery never
//! spans pictures, so a missing video packet cannot stall unrelated traffic.
//! Inspired by Sunshine's frame-local FEC and Moonlight's RTP video queue.
use anyhow::{Result, ensure};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use reed_solomon_simd::{ReedSolomonDecoder, ReedSolomonEncoder};

pub const SHARD: u8 = 7;
pub const NACK: u8 = 8;
pub const HEADER: usize = 18;
pub const MAX_WIDTH: usize = 1088;
pub const MAX_DATA: usize = 192;
const MAX_PARITY: usize = 80;
const MASK: usize = MAX_DATA / 8;
pub const REQUEST: usize = 9 + MASK;

/// Negative-binomial CDF for getting k originals before more than r losses.
/// Size the recovery budget against independent loss. Bursts exceeding that
/// budget use selective repair. Never promise that random loss is congestion.
fn redundancy(k: usize, loss: u32, key: bool) -> usize {
    if loss <= 2 {
        return if key {
            k.div_ceil(48).min(3)
        } else {
            usize::from(k >= 32)
        };
    }
    let p = (loss.min(180) as f64 * 1.08 + 3.) / 1000.;
    let mut term = (1. - p).powi(k as i32);
    let mut covered = term;
    let mut n = 0;
    let limit = MAX_PARITY.min((k * 2).div_ceil(3) + 2);
    let goal = if key { 0.9999 } else { 0.998 };
    while n < limit && covered < goal {
        term *= p * (k + n) as f64 / (n + 1) as f64;
        covered += term;
        n += 1;
    }
    n
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub seq: u64,
    len: usize,
    width: usize,
    pub originals: usize,
    parity: usize,
}
impl Layout {
    fn plan(seq: u64, len: usize, mtu: usize, loss: u32, key: bool) -> Option<Self> {
        let limit = mtu.saturating_sub(HEADER).min(MAX_WIDTH) & !63;
        if limit < 512 || seq == 0 || len == 0 || len > MAX_DATA * limit {
            return None;
        }
        let originals = len.div_ceil(limit);
        // Balance tiny pictures instead of sending a mostly empty last shard.
        let parity = redundancy(originals, loss, key);
        // noq can combine several small DATAGRAM frames into one UDP packet.
        // Keep independent recovery shards in separate packets at 1452 MTU.
        let min_width = if parity == 0 { 64 } else { 704.min(limit) };
        let width = len.div_ceil(originals).next_multiple_of(64).max(min_width);
        Some(Self {
            seq,
            len,
            width,
            originals,
            parity,
        })
    }
    pub fn parse(mut bytes: &[u8]) -> Option<(Self, usize)> {
        if !(HEADER + 64..=HEADER + MAX_WIDTH).contains(&bytes.len()) || bytes.get_u8() != SHARD {
            return None;
        }
        let seq = bytes.get_u64();
        let len = bytes.get_u32() as usize;
        let width = bytes.get_u16() as usize;
        let parity = bytes.get_u8() as usize;
        let index = bytes.get_u16() as usize;
        if seq == 0
            || width != bytes.len()
            || !width.is_multiple_of(64)
            || len == 0
            || len > MAX_DATA * width
            || parity > MAX_PARITY
        {
            return None;
        }
        let originals = len.div_ceil(width);
        if index >= originals + parity
            || parity > (originals * 2).div_ceil(3) + 2
            || (originals > 1 && width < 256)
        {
            return None;
        }
        Some((
            Self {
                seq,
                len,
                width,
                originals,
                parity,
            },
            index,
        ))
    }
    pub fn capacity(self) -> usize {
        (self.originals + self.parity) * (self.width + std::mem::size_of::<Option<Bytes>>())
    }
    fn packet(self, index: usize, data: &[u8]) -> Bytes {
        let mut b = BytesMut::with_capacity(HEADER + self.width);
        b.put_u8(SHARD);
        b.put_u64(self.seq);
        b.put_u32(self.len as u32);
        b.put_u16(self.width as u16);
        b.put_u8(self.parity as u8);
        b.put_u16(index as u16);
        b.extend_from_slice(data);
        b.resize(HEADER + self.width, 0);
        b.freeze()
    }
}

#[derive(Default)]
pub struct Writer {
    encoder: Option<ReedSolomonEncoder>,
}
pub struct Batch {
    pub layout: Layout,
    pub packets: Vec<Bytes>,
}
impl Writer {
    pub fn encode(
        &mut self,
        seq: u64,
        frame: &[u8],
        mtu: usize,
        loss: u32,
        key: bool,
    ) -> Result<Option<Batch>> {
        let Some(layout) = Layout::plan(seq, frame.len(), mtu, loss, key) else {
            return Ok(None);
        };
        let Layout {
            originals,
            parity,
            width,
            ..
        } = layout;
        let mut packets = Vec::with_capacity(originals + parity);
        for (i, s) in frame.chunks(width).enumerate() {
            packets.push(layout.packet(i, s));
        }
        if parity != 0 {
            if originals == 1 {
                // A single systematic shard needs replicas, not a matrix.
                for i in 0..parity {
                    packets.push(layout.packet(i + 1, frame));
                }
            } else {
                let enc = if let Some(enc) = self.encoder.as_mut() {
                    enc.reset(originals, parity, width)?;
                    enc
                } else {
                    self.encoder
                        .insert(ReedSolomonEncoder::new(originals, parity, width)?)
                };
                for p in &packets {
                    enc.add_original_shard(&p[HEADER..])?;
                }
                let encoded = enc.encode()?;
                for (i, recovery) in encoded.recovery_iter().enumerate() {
                    packets.push(layout.packet(originals + i, recovery));
                }
            }
        }
        Ok(Some(Batch { layout, packets }))
    }
}

pub struct Missing {
    pub seq: u64,
    mask: [u8; MASK],
}
impl Missing {
    pub fn whole(seq: u64) -> Self {
        Self {
            seq,
            mask: [255; MASK],
        }
    }
    pub fn parse(mut bytes: &[u8]) -> Option<Self> {
        if bytes.len() != REQUEST || bytes.get_u8() != NACK {
            return None;
        }
        let seq = bytes.get_u64();
        if seq == 0 || bytes.iter().all(|v| *v == 0) {
            return None;
        }
        let mut mask = [0; MASK];
        mask.copy_from_slice(bytes);
        Some(Self { seq, mask })
    }
    pub fn encode(self) -> Bytes {
        let mut out = BytesMut::with_capacity(REQUEST);
        out.put_u8(NACK);
        out.put_u64(self.seq);
        out.extend_from_slice(&self.mask);
        out.freeze()
    }
    pub fn needs(&self, i: usize) -> bool {
        i < MAX_DATA && (self.mask[i / 8] & (1 << (i % 8))) != 0
    }
}

#[derive(Default)]
pub struct Reader(Option<ReedSolomonDecoder>);
pub struct Pending {
    pub layout: Layout,
    shards: Vec<Option<Bytes>>,
    count: usize,
    originals: usize,
}
impl Pending {
    pub fn new(layout: Layout) -> Self {
        Self {
            layout,
            shards: vec![None; layout.originals + layout.parity],
            count: 0,
            originals: 0,
        }
    }
    pub fn missing(&self) -> Missing {
        let mut mask = [0; MASK];
        for (i, s) in self.shards[..self.layout.originals].iter().enumerate() {
            if s.is_none() {
                mask[i / 8] |= 1 << (i % 8);
            }
        }
        Missing {
            seq: self.layout.seq,
            mask,
        }
    }
    pub fn complete_tail(&self) -> bool {
        self.shards.last().is_some_and(Option::is_some)
    }
    /// Reject inconsistent layouts before a decoder allocation. A duplicate
    /// shard never advances the count, even when sent over the repair stream.
    pub fn add(
        &mut self,
        bank: &mut Reader,
        layout: Layout,
        i: usize,
        mut packet: Bytes,
    ) -> Result<Option<Bytes>> {
        ensure!(
            layout == self.layout && i < self.shards.len() && packet.len() == HEADER + layout.width,
            "视频分片不一致"
        );
        if self.shards[i].is_some() {
            return Ok(None);
        }
        // Move the view, whether or not another owner shares its backing storage.
        packet.advance(HEADER);
        self.shards[i] = Some(packet);
        self.count += 1;
        self.originals += usize::from(i < layout.originals);
        let Layout {
            originals,
            parity,
            width,
            len,
            ..
        } = layout;
        if self.count < originals {
            return Ok(None);
        }
        ensure!(self.count == originals);
        if originals == 1 {
            let mut payload = self.shards[i].take().unwrap();
            payload.truncate(len);
            return Ok(Some(payload));
        }
        if self.originals < originals {
            let decoder = if let Some(dec) = bank.0.as_mut() {
                dec.reset(originals, parity, width)?;
                dec
            } else {
                bank.0
                    .insert(ReedSolomonDecoder::new(originals, parity, width)?)
            };
            for (i, s) in self.shards.iter().enumerate() {
                if let Some(b) = s {
                    if i < originals {
                        decoder.add_original_shard(i, b)?;
                    } else {
                        decoder.add_recovery_shard(i - originals, b)?;
                    }
                }
            }
            let decoded = decoder.decode()?;
            for (i, part) in decoded.restored_original_iter() {
                self.shards[i] = Some(Bytes::copy_from_slice(part));
            }
        }
        let mut out = BytesMut::with_capacity(len);
        for s in self.shards[..originals].iter().flatten() {
            out.extend_from_slice(&s[..s.len().min(len - out.len())]);
        }
        ensure!(out.len() == len, "视频恢复失败");
        Ok(Some(out.freeze()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_and_exact() -> Result<()> {
        let mut enc = Writer::default();
        let mut dec = Reader::default();
        for len in [
            1,
            46,
            479,
            512,
            1024,
            1088,
            1089,
            2176,
            32767,
            102400,
            MAX_WIDTH * MAX_DATA,
        ] {
            let initial: Vec<_> = (0..len).map(|i| (i * 193 + 7) as u8).collect();
            for loss in [0, 3, 20, 86, 180, 950] {
                let batch = enc.encode(1, &initial, 1170, loss, true)?.unwrap();
                let mut rx = Pending::new(batch.layout);
                let mut final_frame = None;
                for packet in batch.packets.iter().rev().take(batch.layout.originals) {
                    let (l, i) = Layout::parse(packet).unwrap();
                    final_frame = rx.add(&mut dec, l, i, packet.clone())?;
                    if final_frame.is_none() {
                        assert!(rx.add(&mut dec, l, i, packet.clone())?.is_none());
                    }
                }
                assert_eq!(initial.as_slice(), final_frame.unwrap().as_ref());
            }
        }
        assert!(Layout::plan(1, MAX_DATA * MAX_WIDTH + 1, 1200, 1, true).is_none());
        assert!(Layout::plan(1, 1024, 1, 1, false).is_none());
        Ok(())
    }
    #[test]
    fn invalid_headers_and_selective_request() -> Result<()> {
        let mut enc = Writer::default();
        let mut dec = Reader::default();
        let batch = enc.encode(23, &[94; 2411], 1090, 0, false)?.unwrap();
        assert_eq!(batch.layout.originals, 3);
        let mut rx = Pending::new(batch.layout);
        let mut p = batch.packets[1].to_vec();
        for n in 0..p.len() {
            assert!(Layout::parse(&p[..n]).is_none());
        }
        p[13] = 255;
        assert!(Layout::parse(&p).is_none());
        rx.add(&mut dec, batch.layout, 1, batch.packets[1].clone())?;
        let req = Missing::parse(&rx.missing().encode()).unwrap();
        assert!(req.needs(0) && req.needs(2) && !req.needs(1) && !req.needs(3));
        assert_eq!(req.seq, 23);
        assert!(
            Missing::parse(&Missing::whole(23).encode())
                .unwrap()
                .needs(191)
        );
        assert!(Missing::parse(&[NACK; REQUEST - 1]).is_none());
        Ok(())
    }
    #[test]
    fn independent_loss_curve() {
        let mut state = 33121u32;
        for k in [1, 2, 3, 7, 15, 64, 128, 192] {
            let n = k + redundancy(k, 86, false);
            let mut late = 0;
            for _ in 0..10000 {
                let mut got = 0;
                for _ in 0..n {
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    got += usize::from(state % 1000 >= 86);
                }
                late += usize::from(got < k);
            }
            eprintln!(
                "k={k} parity={} 8.6% loss, reliable repairs={late}/10000",
                n - k
            );
            assert!(late < 32);
        }
    }
}
