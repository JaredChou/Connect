//! WASAPI output-loopback only. The microphone is never opened. A 5ms stereo
//! Opus frame fits into one encrypted, independently discardable QUIC datagram.
use crate::model::SoundMetrics;
use crate::playout::Clock;
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
mod output;
mod spatial;
use cpal::{
    BufferSize, Stream, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use opus::{Application, Bitrate, Channels};
use ringbuf::{HeapCons, HeapProd, HeapRb, traits::*};
use sha2::{Digest, Sha256};
use speexdsp_resampler::State;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use windows_sys::Win32::System::Registry::*;

// Static wave data remains valid throughout asynchronous WinMM playback.
#[cfg(not(test))]
pub fn bubble(sent: bool) {
    #[link(name = "winmm")]
    unsafe extern "system" {
        fn PlaySoundW(data: *const u16, module: *mut std::ffi::c_void, flags: u32) -> i32;
    }
    #[repr(align(4))]
    struct Wave<const N: usize>([u8; N]);
    static IN: Wave<{ include_bytes!(concat!(env!("OUT_DIR"),"/bubble.wav")).len() }> =
        Wave(*include_bytes!(concat!(env!("OUT_DIR"),"/bubble.wav")));
    static OUT: Wave<{ include_bytes!(concat!(env!("OUT_DIR"),"/sent.wav")).len() }> =
        Wave(*include_bytes!(concat!(env!("OUT_DIR"),"/sent.wav")));
    let source = if sent { OUT.0.as_ptr() } else { IN.0.as_ptr() };
    const SND_ASYNC_MEMORY_NODEFAULT: u32 = 1 | 4 | 2;
    unsafe {
        PlaySoundW(
            source.cast(),
            std::ptr::null_mut(),
            SND_ASYNC_MEMORY_NODEFAULT,
        );
    }
}

const RATE: u32 = 48_000;
pub const FRAME_MS: u64 = 5;
const N: usize = RATE as usize * FRAME_MS as usize / 1000;
const LEN: usize = N * 2;
// Low and high halves count callbacks and callbacks with non-silent PCM.
// Counters are drained once per second off the real-time threads.
#[derive(Clone, Default)]
struct Meter(Arc<AtomicU64>);
fn audible(samples: &[f32]) -> bool {
    samples.iter().any(|x| x.abs() > 0.0001)
}
impl Meter {
    fn record(&self, samples: &[f32]) {
        self.0
            .fetch_add(1 + ((audible(samples) as u64) << 32), Ordering::Relaxed);
    }
    fn collect(&self, m: &mut SoundMetrics) {
        let v = self.0.swap(0, Ordering::Relaxed);
        m.callbacks = v as u32;
        m.io_active = (v >> 32) as u32;
    }
}
pub fn mute_flags() -> u32 {
    unsafe extern "C" {
        fn cn_audio_mute() -> u32;
    }
    unsafe { cn_audio_mute() }
}

struct Pack {
    encoder: opus::Encoder,
    swap: bool,
    current: u32,
    bitrate: Arc<AtomicU32>,
    out: mpsc::Sender<(u32, Instant, Bytes)>,
    sequence: u32,
    sampled: Instant,
    frame: [f32; LEN],
    fill: usize,
    rate: Option<[State; 2]>,
    input: [[f32; 512]; 2],
    resampled: [[f32; 4096]; 2],
}
fn stereo(s: &[f32]) -> (f32, f32) {
    if s.len() == 1 {
        return (s[0], s[0]);
    }
    if s.len() == 2 {
        return (s[0], s[1]);
    }
    let v = |n: usize| s.get(n).copied().unwrap_or(0.);
    let center = if s.len() == 4 { 0. } else { v(2) * 0.707 };
    let (a, b) = if s.len() == 4 {
        (v(2), v(3))
    } else {
        (v(4) + v(6), v(5) + v(7))
    };
    (
        (s[0] + center + 0.5 * a).clamp(-1., 1.),
        (s[1] + center + 0.5 * b).clamp(-1., 1.),
    )
}
impl Pack {
    fn new(rate: u32, out: mpsc::Sender<(u32, Instant, Bytes)>) -> Result<Self> {
        ensure!((8000..=384000).contains(&rate));
        let mut encoder = opus::Encoder::new(RATE, Channels::Stereo, Application::LowDelay)?;
        encoder.set_bitrate(Bitrate::Bits(128000))?;
        encoder.set_complexity(5)?;
        encoder.set_force_channels(Some(Channels::Stereo))?;
        encoder.set_vbr_constraint(true)?;
        let rate = if rate == RATE {
            None
        } else {
            // Independent filter histories avoid channel crosstalk on non-48kHz devices.
            let make = || -> Result<State> {
                let mut state = State::new(1, rate as usize, RATE as usize, 4)
                    .map_err(|_| anyhow::anyhow!("音频重采样初始化失败"))?;
                state.skip_zeros();
                Ok(state)
            };
            Some([make()?, make()?])
        };
        Ok(Self {
            encoder,
            swap: false,
            current: 128000,
            bitrate: Arc::new(AtomicU32::new(128000)),
            out,
            sequence: 0,
            sampled: Instant::now(),
            frame: [0.; LEN],
            fill: 0,
            rate,
            input: [[0.; 512]; 2],
            resampled: [[0.; 4096]; 2],
        })
    }
    fn push(&mut self, l: f32, r: f32) {
        let (l, r) = if self.swap { (r, l) } else { (l, r) };
        self.frame[self.fill] = l;
        self.frame[self.fill + 1] = r;
        self.fill += 2;
        if self.fill == LEN {
            self.fill = 0;
            let next = self.bitrate.load(Ordering::Relaxed);
            if self.current != next && self.encoder.set_bitrate(Bitrate::Bits(next as i32)).is_ok()
            {
                self.current = next
            }
            let mut data = [0; 900];
            if let Ok(n) = self.encoder.encode_float(&self.frame, &mut data) {
                let _ = self.out.try_send((
                    self.sequence,
                    self.sampled,
                    Bytes::copy_from_slice(&data[..n]),
                ));
                self.sequence = self.sequence.wrapping_add(1);
            }
            self.sampled += Duration::from_millis(FRAME_MS);
        }
    }
    fn samples(&mut self, s: &[f32], c: usize) {
        if self.rate.is_none() {
            for frame in s.chunks_exact(c) {
                let (l, r) = stereo(frame);
                self.push(l, r);
            }
        } else {
            for block in s.chunks(c * 512) {
                let n = block.len() / c;
                if n == 0 {
                    break;
                }
                for (j, frame) in block.chunks_exact(c).enumerate() {
                    let (l, r) = stereo(frame);
                    self.input[0][j] = l;
                    self.input[1][j] = r;
                }
                let Some(rate) = self.rate.as_mut() else {
                    return;
                };
                let Ok((_, l)) =
                    rate[0].process_float(0, &self.input[0][..n], &mut self.resampled[0])
                else {
                    return;
                };
                let Ok((_, r)) =
                    rate[1].process_float(0, &self.input[1][..n], &mut self.resampled[1])
                else {
                    return;
                };
                for i in 0..l.min(r) {
                    self.push(self.resampled[0][i], self.resampled[1][i]);
                }
            }
        }
    }
}

pub fn default_device() -> Result<String> {
    let device = cpal::default_host()
        .default_output_device()
        .context("没有可用的播放设备")?;
    device_hash(&device)
}
fn device_hash(device: &cpal::Device) -> Result<String> {
    Ok(hex::encode(Sha256::digest(
        device.id()?.to_string().as_bytes(),
    )))
}
fn audio_key() -> Vec<u16> {
    "Software\\ConnectOpen\\Audio"
        .encode_utf16()
        .chain(Some(0))
        .collect()
}
pub fn calibrated(hash: &str) -> bool {
    let name: Vec<_> = hash.encode_utf16().chain(Some(0)).collect();
    let mut value = 0u32;
    let mut len = 4u32;
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            audio_key().as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut value as *mut u32).cast(),
            &mut len,
        ) == 0
            && value == 1
    }
}
pub fn save_calibration(hash: &str, flip: bool) -> Result<()> {
    ensure!(hash.len() == 64 && hash.bytes().all(|x| x.is_ascii_hexdigit()));
    let name: Vec<_> = hash.encode_utf16().chain(Some(0)).collect();
    let value = u32::from(flip);
    let result = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            audio_key().as_ptr(),
            name.as_ptr(),
            REG_DWORD,
            (&value as *const u32).cast(),
            4,
        )
    };
    ensure!(result == 0, "未能保存此声音设备的校正");
    Ok(())
}
pub fn desired_bitrate(kbps: u32, loss: u32, relay: bool) -> u32 {
    if loss > 35 || (kbps != 0 && kbps < 1800) {
        64_000
    } else if loss > 12 || relay || (kbps != 0 && kbps < 5000) {
        96_000
    } else if kbps >= 18000 && loss <= 3 {
        192_000
    } else {
        128_000
    }
}
pub struct Capture {
    _stream: Option<Stream>,
    _worker: Option<spatial::Worker>,
    spatial: bool,
    meter: Meter,
    rate: u32,
    channels: u16,
    pub bad: Arc<AtomicBool>,
    pub bitrate: Arc<AtomicU32>,
    pub device: String,
    pub data: mpsc::Receiver<(u32, Instant, Bytes)>,
}
impl Capture {
    pub fn current(&self) -> bool {
        if self.bad.load(Ordering::Acquire) {
            return false;
        }
        let Some(id) = cpal::default_host()
            .default_output_device()
            .and_then(|d| d.id().ok())
        else {
            return false;
        };
        self.device == hex::encode(Sha256::digest(id.to_string().as_bytes()))
            && self.spatial == spatial::active(id.id())
    }
    pub fn metrics(&self, m: &mut SoundMetrics) {
        m.mode = "send";
        m.rate = self.rate;
        m.channels = self.channels;
        self.meter.collect(m);
    }
    pub fn open() -> Result<Self> {
        Self::open_mode(true)
    }
    fn open_mode(correct: bool) -> Result<Self> {
        let device = cpal::default_host()
            .default_output_device()
            .context("没有播放设备")?;
        let id = device.id()?;
        let hash = hex::encode(Sha256::digest(id.to_string().as_bytes()));
        let spatial = spatial::active(id.id());
        if correct && spatial {
            if let Ok(c) = spatial::start(id.id(), hash.clone()) {
                return Ok(c);
            }
        }
        // Bind this exact render endpoint, even during a system role change.
        let device = cpal::default_host()
            .device_by_id(&id)
            .context("播放设备已切换")?;
        ensure!(device.supports_output());
        let config = device.default_output_config()?.config();
        let channels = config.channels as usize;
        ensure!((1..=32).contains(&channels));
        let (out, data) = mpsc::channel(8);
        let mut pack = Pack::new(config.sample_rate, out)?;
        pack.swap = correct && !spatial && calibrated(&hash);
        let bitrate = pack.bitrate.clone();
        let bad = Arc::new(AtomicBool::new(false));
        let flag = bad.clone();
        let meter = Meter::default();
        let input = meter.clone();
        let stream = device.build_input_stream(
            config,
            move |samples: &[f32], info| {
                input.record(samples);
                // WASAPI dates the first sample in this callback. Account for a
                // partial frame left in the Opus accumulator from the last one.
                let ts = info.timestamp();
                let duration = Duration::from_secs_f64(
                    (samples.len() / channels) as f64 / config.sample_rate as f64,
                );
                let delay = ts.callback.duration_since(ts.capture);
                // Some drivers return stale QPC timestamps on every callback.
                // Accept an ordinary device period plus scheduling jitter, never
                // stamp every fresh packet as older than the sender's 75ms bound.
                let delay = if delay.is_zero() || delay > duration + Duration::from_millis(35) {
                    duration
                } else {
                    delay
                };
                let partial = Duration::from_micros((pack.fill as u64) * 500_000 / u64::from(RATE));
                let now = Instant::now();
                pack.sampled = now.checked_sub(delay + partial).unwrap_or(now);
                pack.samples(samples, channels);
            },
            move |e| {
                if e.kind() == cpal::ErrorKind::Xrun {
                    return;
                }
                #[cfg(test)]
                eprintln!("WASAPI {e:?}");
                flag.store(true, Ordering::Release);
            },
            None,
        )?;
        #[cfg(test)]
        eprintln!("opening {}Hz {}ch", config.sample_rate, config.channels);
        stream.play()?;
        Ok(Self {
            _stream: Some(stream),
            _worker: None,
            spatial,
            meter,
            rate: config.sample_rate,
            channels: config.channels,
            bad,
            bitrate,
            device: hash,
            data,
        })
    }
}
struct Block {
    samples: [f32; LEN],
    stamp: u64,
}
struct Unpack {
    meter: Meter,
    ok: u32,
    active: u32,
    missing: u32,
    opus: opus::Decoder,
    out: HeapProd<Block>,
    expected: Option<u32>,
}
impl Unpack {
    fn new(out: HeapProd<Block>) -> Result<Self> {
        Ok(Self {
            opus: opus::Decoder::new(RATE, Channels::Stereo)?,
            meter: Meter::default(),
            ok: 0,
            active: 0,
            missing: 0,
            out,
            expected: None,
        })
    }
    fn feed(&mut self, seq: u32, stamp: u64, packet: &[u8]) {
        if packet.is_empty() || packet.len() > 900 || stamp == 0 {
            return;
        }
        let missing = self
            .expected
            .map(|n| seq.wrapping_sub(n))
            .unwrap_or_default();
        if missing > i32::MAX as u32 {
            return;
        }
        self.expected = Some(seq.wrapping_add(1));
        self.missing = self.missing.saturating_add(missing.min(60_000));
        let mut samples = [0.; LEN];
        if missing <= 3 {
            for left in (1..=missing).rev() {
                if matches!(self.opus.decode_float(&[], &mut samples, false), Ok(N))
                    && self.out.vacant_len() > 1
                {
                    let _ = self.out.try_push(Block {
                        samples,
                        stamp: stamp.saturating_sub(u64::from(left) * FRAME_MS),
                    });
                }
            }
        } else {
            let _ = self.opus.reset_state();
        }
        if matches!(self.opus.decode_float(packet, &mut samples, false), Ok(N)) {
            let live = audible(&samples);
            if self.out.try_push(Block { samples, stamp }).is_ok() {
                self.ok += 1;
                self.active += u32::from(live);
            }
        }
    }
}
// Consume complete interleaved stereo frames. The callback holds no lock,
// allocates nothing, and handles device periods shorter or longer than Opus.
struct Speaker {
    input: HeapCons<Block>,
    clock: Clock,
    used: usize,
    playing: bool,
    buffer: usize,
    stable: usize,
}
impl Speaker {
    fn new(input: HeapCons<Block>, clock: Clock) -> Self {
        Self {
            input,
            clock,
            used: 0,
            playing: false,
            buffer: 1,
            stable: 0,
        }
    }
    fn render(&mut self, s: &mut [f32], now: u64, device_ms: u32, flip: bool) {
        let mut count = self.input.occupied_len();
        // A partial first block cannot fill a complete device period. One
        // extra 5 ms block is reserved only after an actual underrun.
        let period = (s.len() + self.used).div_ceil(LEN).max(1);
        let target = period + self.buffer.saturating_sub(1);
        if count > period + 4 {
            // A burst after a stall should not add permanent latency.
            let keep = target.min(count);
            self.input.skip(count - keep);
            count = keep;
            self.used = 0;
        }
        if self.playing
            && self.used == 0
            && count > target
            && self
                .input
                .first()
                .is_some_and(|b| b.samples.iter().all(|v| v.abs() < 0.0005))
        {
            // Shed emergency margin on silence, never cut a live syllable.
            self.input.skip(1);
        }
        if !self.playing {
            let ahead = self
                .input
                .first()
                .and_then(|b| self.clock.video_wait(b.stamp, now))
                .is_some_and(|left| left > i64::from(device_ms) + 10);
            if count < target.max(period + usize::from(ahead)) {
                s.fill(0.);
                return;
            }
        }
        let mut cursor = 0;
        while cursor < s.len() {
            let Some(b) = self.input.first() else { break };
            if cursor == 0 {
                let first = b.stamp + (self.used as u64 * 500 / u64::from(RATE));
                self.clock.played(first, now, device_ms);
            }
            let n = (LEN - self.used).min(s.len() - cursor);
            s[cursor..cursor + n].copy_from_slice(&b.samples[self.used..self.used + n]);
            self.used += n;
            cursor += n;
            if self.used == LEN {
                self.input.skip(1);
                self.used = 0;
            }
        }
        if cursor < s.len() {
            s[cursor..].fill(0.);
            if self.playing {
                self.buffer = (self.buffer + 1).min(3);
            }
            self.playing = false;
            self.stable = 0;
        } else {
            self.playing = true;
            self.stable += s.len();
            if self.stable >= RATE as usize * 8 {
                self.stable = 0;
                self.buffer = self.buffer.saturating_sub(1).max(1);
            }
        }
        if flip {
            for pair in s[..cursor].chunks_exact_mut(2) {
                pair.swap(0, 1);
            }
        }
    }
}
pub struct Playback {
    rate: u32,
    channels: u16,
    _stream: Option<Stream>,
    _native: Option<output::Task>,
    pub bad: Arc<AtomicBool>,
    pub swap: Arc<AtomicBool>,
    pub device: String,
    unpack: Unpack,
}
impl Playback {
    pub fn metrics(&mut self, m: &mut SoundMetrics) {
        m.mode = if self._native.is_some() {
            "wasapi"
        } else {
            "shared"
        };
        m.rate = self.rate;
        m.channels = self.channels;
        self.unpack.meter.collect(m);
        m.ok = std::mem::take(&mut self.unpack.ok);
        m.active = std::mem::take(&mut self.unpack.active);
        m.missing = std::mem::take(&mut self.unpack.missing);
    }
    pub fn open(clock: Clock) -> Result<Self> {
        Self::start::<false>(clock)
    }
    #[cfg(test)]
    pub fn muted(clock: Clock) -> Result<Self> {
        Self::start::<true>(clock)
    }
    fn start<const SILENT: bool>(clock: Clock) -> Result<Self> {
        let device = cpal::default_host()
            .default_output_device()
            .context("没有播放设备")?;
        let config = StreamConfig {
            channels: 2,
            sample_rate: RATE,
            buffer_size: BufferSize::Default,
        };
        let hash = device_hash(&device)?;
        let (rate, channels) = device
            .default_output_config()
            .map(|d| (d.sample_rate(), d.channels()))
            .unwrap_or((0, 0));
        let swap = Arc::new(AtomicBool::new(false));
        let correction = swap.clone();
        let bad = Arc::new(AtomicBool::new(false));
        let flag = bad.clone();
        clock.clear_audio();
        if let Some((task, unpack)) =
            output::Task::start(clock.clone(), swap.clone(), bad.clone(), SILENT)
        {
            return Ok(Self {
                rate,
                channels,
                _stream: None,
                _native: Some(task),
                bad,
                device: hash,
                swap,
                unpack,
            });
        }
        let (out, input) = HeapRb::<Block>::new(12).split();
        let unpack = Unpack::new(out)?;
        let meter = unpack.meter.clone();
        let mut speaker = Speaker::new(input, clock);
        #[cfg(test)]
        let mut count = 0;
        let stream=device.build_output_stream(config,move |s:&mut [f32],info|{
            let ts=info.timestamp();
            let buffered=ts.playback.duration_since(ts.callback).as_millis().min(120)as u32;
            let now=speaker.clock.now();
            // Long-period drivers can request more than the entire jitter
            // buffer. Never wait for an unattainable fill level.
            for (i,chunk) in s.chunks_mut(4*LEN).enumerate(){
                speaker.render(chunk,now,buffered+(i as u32)*20,correction.load(Ordering::Relaxed));
            }
            meter.record(s);
            if SILENT{
                s.fill(0.);
                #[cfg(test)]{count+=1;
                    if count%100==55{eprintln!("speaker callback {} samples buffered {}ms reserve {} blocks goal {} running {}",s.len(),buffered,speaker.input.occupied_len(),speaker.buffer,speaker.playing);}
                }
            }
        },move |e|{
                if e.kind()==cpal::ErrorKind::Xrun{return}
                #[cfg(test)]eprintln!("WASAPI {e:?}");
                flag.store(true,Ordering::Release);
            },None)?;
        #[cfg(test)]
        eprintln!("opening {}Hz {}ch", config.sample_rate, config.channels);
        stream.play()?;
        Ok(Self {
            _stream: Some(stream),
            rate,
            channels,
            _native: None,
            bad,
            device: hash,
            swap,
            unpack,
        })
    }
    pub fn feed(&mut self, seq: u32, stamp: u64, packet: &[u8]) {
        self.unpack.feed(seq, stamp, packet);
    }
}

#[cfg(test)]
pub fn synthetic_opus() -> Result<Vec<Bytes>> {
    let (tx, mut rx) = mpsc::channel(256);
    let mut pack = Pack::new(RATE, tx)?;
    for i in 0..RATE {
        let v = (i as f32 * 0.0623).sin() * 0.017;
        pack.push(v, -v);
    }
    let mut frames = Vec::new();
    while let Ok((_, _, bytes)) = rx.try_recv() {
        frames.push(bytes);
    }
    ensure!(frames.len() == 1000 / FRAME_MS as usize);
    Ok(frames)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn short_device_periods_swap_underrun_recovery_and_bursts() {
        let (mut out, input) = HeapRb::<Block>::new(12).split();
        let clock = Clock::new(60);
        let mut speaker = Speaker::new(input, clock);
        let block = |n| Block {
            samples: std::array::from_fn(|i| if i % 2 == 0 { 0.125 } else { -0.25 }),
            stamp: n,
        };
        out.try_push(block(10)).ok().unwrap();
        let mut s = [0f32; LEN / 2];
        speaker.render(&mut s, 20, 7, true);
        assert!(s.chunks_exact(2).all(|p| p == [-0.25, 0.125]));
        speaker.render(&mut s, 25, 7, false);
        assert!(s.chunks_exact(2).all(|p| p == [0.125, -0.25]));
        speaker.render(&mut s, 30, 7, false);
        assert!(s.iter().all(|&v| v == 0.));
        assert_eq!(speaker.buffer, 2);
        out.try_push(block(30)).ok().unwrap();
        speaker.render(&mut s, 35, 7, false);
        assert!(!speaker.playing);
        out.try_push(block(40)).ok().unwrap();
        speaker.render(&mut s, 40, 7, false);
        assert!(speaker.playing);
        for i in 0..8 {
            out.try_push(block(50 + i * 10)).ok().unwrap();
        }
        speaker.render(&mut [0.; LEN * 2], 138, 7, false);
        assert!(speaker.input.occupied_len() <= 2);
    }
    #[test]
    fn device_period_jitter_reserve_then_release_on_silence() {
        let (mut out, input) = HeapRb::<Block>::new(12).split();
        let mut playback = Speaker::new(input, Clock::new(120));
        let push = |out: &mut HeapProd<Block>, level: f32| {
            out.try_push(Block {
                samples: [level; LEN],
                stamp: 1,
            })
            .ok()
            .unwrap();
        };
        let mut samples = [0.; LEN * 2];
        push(&mut out, 0.5);
        push(&mut out, 0.5);
        playback.render(&mut samples, 20, 1, false);
        playback.render(&mut samples, 30, 1, false);
        assert!(!playback.playing && playback.buffer == 2);
        push(&mut out, 0.25);
        push(&mut out, 0.25);
        playback.render(&mut samples, 40, 1, false);
        assert!(!playback.playing);
        push(&mut out, 0.);
        playback.render(&mut samples, 50, 1, false);
        assert!(playback.playing && samples[0] == 0.25);
        playback.buffer = 1;
        push(&mut out, 0.4);
        push(&mut out, 0.4);
        playback.render(&mut samples, 60, 1, false);
        assert!(samples[0] == 0.4 && playback.input.is_empty());
    }
    #[test]
    fn opus_frame_cost() {
        for frames in [120usize, 240, 480] {
            let mut enc =
                opus::Encoder::new(RATE, Channels::Stereo, Application::LowDelay).unwrap();
            enc.set_bitrate(Bitrate::Bits(128000)).unwrap();
            enc.set_complexity(5).unwrap();
            enc.set_force_channels(Some(Channels::Stereo)).unwrap();
            enc.set_vbr_constraint(true).unwrap();
            let mut dec = opus::Decoder::new(RATE, Channels::Stereo).unwrap();
            let pcm: Vec<_> = (0..frames)
                .flat_map(|i| {
                    [
                        (i as f32 * 0.122).sin() * 0.28,
                        (i as f32 * 0.037).sin() * 0.31,
                    ]
                })
                .collect();
            let mut packet = [0u8; 900];
            let mut out = [0f32; 960];
            let mut total = 0usize;
            let start = Instant::now();
            for _ in 0..RATE as usize * 3 / frames {
                let n = enc.encode_float(&pcm, &mut packet).unwrap();
                total += n + 21;
                assert_eq!(
                    dec.decode_float(&packet[..n], &mut out, false).unwrap(),
                    frames
                );
            }
            eprintln!(
                "{} samples: {:.1}ms encode+decode per audio second, {} kbps inc. Connect header, Opus lookahead {} samples",
                frames,
                start.elapsed().as_secs_f64() * 1000. / 3.,
                total * 8 / 3000,
                enc.get_lookahead().unwrap()
            );
        }
    }
    #[test]
    fn stereo_encode_loss_recovery() {
        for rate in [44100, 48000, 96000] {
            let (tx, mut rx) = mpsc::channel(64);
            let mut p = Pack::new(rate, tx).unwrap();
            let tone: Vec<f32> = (0..rate / 5)
                .flat_map(|n| {
                    [
                        (n as f32 * 880. * std::f32::consts::PI / rate as f32).sin() * 0.5,
                        0.,
                    ]
                })
                .collect();
            p.samples(&tone, 2);
            let n = rx.len();
            assert!(
                ((200 / FRAME_MS - 1) as usize..=(200 / FRAME_MS) as usize).contains(&n),
                "rate {rate} packets {n}"
            );
            let (out, mut input) = HeapRb::new(64).split();
            let mut test = Unpack::new(out).unwrap();
            while let Ok((seq, _, data)) = rx.try_recv() {
                if seq == 4 {
                    continue;
                }
                test.feed(seq, 1 + FRAME_MS * u64::from(seq), &data);
                test.feed(seq, 1 + FRAME_MS * u64::from(seq), &data);
            }
            assert_eq!(input.occupied_len(), n);
            let mut samples = Vec::new();
            while let Some(block) = input.try_pop() {
                assert_eq!(
                    block.stamp,
                    samples.len() as u64 * FRAME_MS / LEN as u64 + 1
                );
                samples.extend_from_slice(&block.samples);
            }
            let energy = |ix| {
                samples
                    .chunks_exact(2)
                    .map(|s: &[f32]| {
                        let v: f32 = s[ix];
                        v * v
                    })
                    .sum::<f32>()
            };
            eprintln!("sample rate {rate} energy {} {}", energy(0), energy(1));
            assert!(energy(0) > energy(1) * 30. + 10.);
        }
    }
    #[test]
    #[ignore = "Muted end-to-end render callback; synthetic stereo only"]
    fn sound_counters() -> Result<()> {
        let mut sink = Playback::muted(Clock::new(90))?;
        let pcm = synthetic_opus()?;
        for seq in 0..120u32 {
            if seq != 70 {
                sink.feed(seq, 1 + 5 * u64::from(seq), &pcm[seq as usize % pcm.len()]);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut m = SoundMetrics::default();
        sink.metrics(&mut m);
        m.muted = mute_flags();
        eprintln!("Silent output test {m:?}");
        ensure!(m.packets == 0 && m.io_active > 10 && m.active > 60 && m.ok > 80 && m.missing == 1);
        sink.metrics(&mut m);
        ensure!(m.active == 0 && m.ok == 0 && m.missing == 0);
        Ok(())
    }
    #[test]
    #[ignore = "Check Windows loopback and playback. Never send, save, or play captured audio."]
    fn wasapi_silent_open() -> Result<()> {
        let _capture = Capture::open()?;
        let _play = Playback::open(Clock::new(60))?;
        std::thread::sleep(std::time::Duration::from_millis(80));
        ensure!(!_capture.bad.load(Ordering::Relaxed) && !_play.bad.load(Ordering::Relaxed));
        Ok(())
    }
}

// Local, opt-in diagnostic. Detect only the two known pilot frequencies,
// after the exact Windows→Opus path used by a real session. No audio file.
pub fn channel_test() -> Result<Option<bool>> {
    use std::time::{Duration, Instant};
    const FREQ: [f32; 2] = [730., 1130.];
    let mut capture = Capture::open_mode(false)?;
    let device = cpal::default_host()
        .default_output_device()
        .context("没有可用的播放设备")?;
    let config = StreamConfig {
        channels: 2,
        sample_rate: RATE,
        buffer_size: BufferSize::Default,
    };
    let mut t = 0u32;
    let stream = device.build_output_stream(
        config,
        move |dest: &mut [f32], _| {
            for frame in dest.chunks_exact_mut(2) {
                frame.fill(0.);
                if (9600..24960).contains(&t) || (34560..49920).contains(&t) {
                    let i = usize::from(t >= 34560);
                    let pos = t - if i == 0 { 9600 } else { 34560 };
                    let envelope = pos.min(15359 - pos).min(1200) as f32 / 1200.;
                    frame[i] = 0.016
                        * envelope
                        * (std::f32::consts::TAU * FREQ[i] * pos as f32 / RATE as f32).sin();
                }
                t = t.saturating_add(1);
            }
        },
        |_| {},
        None,
    )?;
    let mut decoder = opus::Decoder::new(RATE, Channels::Stereo)?;
    let mut samples = [0.; LEN];
    let mut energy = [[0f64; 2]; 2];
    let mut noise = [[0f64; 2]; 2];
    let started = Instant::now();
    stream.play()?;
    while started.elapsed() < Duration::from_millis(1380) {
        let Ok((_, _, packet)) = capture.data.try_recv() else {
            std::thread::sleep(Duration::from_millis(3));
            continue;
        };
        let n = decoder.decode_float(&packet, &mut samples, false)?;
        for (i, freq) in FREQ.into_iter().enumerate() {
            for delta in [0., -200., 200.] {
                let mut re = [0f64; 2];
                let mut im = re;
                for (j, pair) in samples[..n * 2].chunks_exact(2).enumerate() {
                    let (s, c) = (std::f64::consts::TAU * (freq + delta) as f64 * j as f64
                        / RATE as f64)
                        .sin_cos();
                    for ch in 0..2 {
                        re[ch] += c * pair[ch] as f64;
                        im[ch] += s * pair[ch] as f64;
                    }
                }
                for ch in 0..2 {
                    let e = (re[ch] * re[ch] + im[ch] * im[ch]) / (n * n) as f64;
                    if delta == 0. {
                        energy[i][ch] += e;
                    } else {
                        noise[i][ch] += e * 0.5;
                    }
                }
            }
        }
    }
    let detected = |t: usize, c: usize| {
        energy[t][c] > noise[t][c] * 8. + 1e-10 && energy[t][c] > energy[t][1 - c] * 5.
    };
    if detected(0, 0) && detected(1, 1) {
        Ok(Some(false))
    } else if detected(0, 1) && detected(1, 0) {
        Ok(Some(true))
    } else {
        Ok(None)
    }
}
#[cfg(test)]
#[test]
#[ignore = "Manual permission required. Two soft calibration tones."]
fn channel_check() -> Result<()> {
    ensure!(std::env::var("CONNECT_TONE_TEST").as_deref() == Ok("agreed"));
    let result = channel_test()?;
    eprintln!(
        "Audio after WASAPI loopback -> Opus -> decoder: {}",
        match result {
            Some(true) => "L/R REVERSED",
            Some(false) => "L/R CORRECT",
            None => "inconclusive",
        }
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn calibrated_signal_is_restored() -> Result<()> {
    let (tx, mut rx) = mpsc::channel(20);
    let mut p = Pack::new(48_000, tx)?;
    p.swap = true;
    let tone: Vec<f32> = (0..4800)
        .flat_map(|i| [0., 0.3 * (i as f32 * 0.147).sin()])
        .collect();
    p.samples(&tone, 2);
    let mut decoder = opus::Decoder::new(RATE, Channels::Stereo)?;
    let mut samples = [0.; LEN];
    let mut energy = [0f32; 2];
    while let Ok((_, _, b)) = rx.try_recv() {
        decoder.decode_float(&b, &mut samples, false)?;
        for pair in samples.chunks_exact(2) {
            for i in 0..2 {
                energy[i] += pair[i] * pair[i];
            }
        }
    }
    ensure!(energy[0] > energy[1] * 100. + 1.);
    Ok(())
}
#[cfg(test)]
#[test]
#[ignore = "Apply a previously confirmed calibration on this Windows profile"]
fn apply_known_calibration() -> Result<()> {
    ensure!(std::env::var("CONNECT_CALIBRATION").as_deref() == Ok("confirmed-reversed"));
    let d = default_device()?;
    save_calibration(&d, true)?;
    ensure!(calibrated(&d) && !calibrated(&"0".repeat(64)));
    eprintln!("Correction applies only to current render device");
    Ok(())
}
