//! Win32 capture and display use thread-affine D3D11 objects. AV handles never
//! leave the owning thread. Only compressed frames cross the network boundary.
use anyhow::{Result, ensure};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::{ffi::c_void, ptr};
pub const H264: u32 = 0;
pub const HEVC: u32 = 1;
pub const HDR: u32 = 2;
pub const MAX_FRAME: usize = 4 * 1024 * 1024;
#[repr(C)]
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Format {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub kbps: u32,
    pub encoding: u32,
    pub engine: u32,
}
impl Format {
    pub fn validate(self) -> Result<()> {
        ensure!(
            (240..=3840).contains(&self.width)
                && (144..=3840).contains(&self.height)
                && self.width.min(self.height) <= 2160
                && self.width % 2 == 0
                && self.height % 2 == 0
                && (10..=144).contains(&self.fps)
                && (250..=100_000).contains(&self.kbps)
                && self.encoding <= HDR
                && matches!(self.engine, 0..=4 | 6),
            "画面规格无效"
        );
        Ok(())
    }
    pub fn encoder(self) -> &'static str {
        match self.engine {
            1 => "AMD AMF",
            2 => "NVENC",
            3 => "Intel QSV",
            4 => "OpenH264",
            6 => "QSV 兼容",
            _ => "自动",
        }
    }
    pub fn codec(self) -> &'static str {
        match self.encoding {
            HDR => "HEVC · HDR10",
            HEVC => "HEVC",
            _ => "H.264",
        }
    }
}
#[repr(C)]
#[derive(Default)]
struct NativeFrame {
    ptr: *const u8,
    length: u32,
    sequence: u32,
    key: u32,
    submitted: u32,
    waited: u32,
}
// Mirror Frame in common.hpp. Keep the FFI boundary checked on both sides.
const _: () =
    assert!(std::mem::size_of::<NativeFrame>() == 32 && std::mem::size_of::<Format>() == 24);
unsafe extern "C" {
    fn cv_error_line() -> u32;
    fn cv_probe(ptr: *mut c_void, values: *mut u32) -> i32;
    fn cv_capabilities() -> u32;
    fn cv_encoder(ptr: *mut *mut c_void, f: *mut Format, source: u32) -> i32;
    fn cv_encoder_free(ptr: *mut c_void);
    fn cv_encode(ptr: *mut c_void, wait: u32, key: u32, repeat: u32, out: *mut NativeFrame) -> i32;
    fn cv_rate(ptr: *mut c_void, kbps: u32) -> i32;
    fn cv_decoder(ptr: *mut *mut c_void, f: *const Format, hwnd: *mut c_void, sw: u32) -> i32;
    fn cv_decoder_free(ptr: *mut c_void);
    fn cv_decode(ptr: *mut c_void, bytes: *const u8, size: u32, flags: *mut u32) -> i32;
    fn cv_redraw(ptr: *mut c_void) -> i32;
    #[cfg(test)]
    fn cv_readback(ptr: *mut c_void, out: *mut u32) -> i32;
}
fn check(code: i32) -> Result<()> {
    ensure!(code == 0, "视频接口错误 {:08X} / {}", code, unsafe {
        cv_error_line()
    });
    Ok(())
}
pub fn capabilities() -> u32 {
    unsafe { cv_capabilities() }
}
pub struct Encoder {
    ptr: *mut c_void,
    pub format: Format,
    soft: Option<openh264::encoder::Encoder>,
}
pub struct Encoded {
    pub data: Bytes,
    pub key: bool,
    pub sequence: u32,
    pub submitted: u32,
    pub waited: u32,
}
fn cpu_threads(f: Format) -> u32 {
    // Leave capacity for the game and the network tasks. Slice threading does
    // not incur the extra frame queue used by FFmpeg frame threading.
    let available = std::thread::available_parallelism().map_or(2, |v| v.get() as u32);
    let useful = match f.width.saturating_mul(f.height) {
        0..=520_000 => 1,
        520_001..=1_100_000 => 2,
        1_100_001..=2_400_000 => 3,
        _ => 4,
    };
    (available / 2).clamp(1, useful)
}
impl Encoder {
    pub fn new(mut f: Format, source: u32) -> Result<Self> {
        f.validate()?;
        let mut ptr = ptr::null_mut();
        check(unsafe { cv_encoder(&mut ptr, &mut f, source) })?;
        ensure!(!ptr.is_null());
        let mut result = Self {
            ptr,
            format: f,
            soft: None,
        };
        if f.engine == 4 {
            use openh264::encoder::*;
            let config = EncoderConfig::new()
                .usage_type(UsageType::ScreenContentRealTime)
                .rate_control_mode(RateControlMode::Bitrate)
                .bitrate(BitRate::from_bps(f.kbps * 1000))
                .max_frame_rate(FrameRate::from_hz(f.fps.min(60) as f32))
                .intra_frame_period(IntraFramePeriod::from_num_frames(2 * f.fps))
                .vui(VuiConfig::bt709())
                .num_threads(cpu_threads(f) as u16)
                .complexity(Complexity::Low)
                .skip_frames(true);
            result.soft = Some(openh264::encoder::Encoder::with_api_config(
                openh264::OpenH264API::from_source(),
                config,
            )?);
        }
        Ok(result)
    }
    pub fn step(&mut self, wait: u32, force: bool, repeat: bool) -> Result<Option<Encoded>> {
        let mut raw = NativeFrame::default();
        check(unsafe {
            cv_encode(
                self.ptr,
                wait,
                u32::from(force),
                u32::from(repeat),
                &mut raw,
            )
        })?;
        if raw.length == 0 {
            return Ok(None);
        }
        ensure!(!raw.ptr.is_null(), "视频帧无效");
        let len = raw.length as usize;
        let (w, h) = (self.format.width as usize, self.format.height as usize);
        if self.soft.is_some() {
            self.format.validate()?;
            ensure!(len == w * h * 3 / 2);
        } else {
            ensure!(len <= MAX_FRAME, "视频帧无效");
        }
        // SAFETY: cv_encode lends exactly len bytes of I420 or AVPacket data until
        // the next encoder call. Only owned bytes may cross the send queue.
        let src = unsafe { std::slice::from_raw_parts(raw.ptr, len) };
        let data = if let Some(enc) = &mut self.soft {
            let (y, uv) = src.split_at(w * h);
            let (u, v) = uv.split_at(w * h / 4);
            let planes = openh264::formats::YUVSlices::new((y, u, v), (w, h), (w, w / 2, w / 2));
            if force {
                enc.force_intra_frame();
            }
            let output = enc.encode(&planes)?;
            if output.num_layers() == 0 {
                return Ok(None);
            }
            raw.key = u32::from(matches!(
                output.frame_type(),
                openh264::encoder::FrameType::IDR
            ));
            let data = output.to_vec();
            if data.is_empty() {
                return Ok(None);
            }
            ensure!(data.len() <= MAX_FRAME);
            Bytes::from(data)
        } else {
            Bytes::copy_from_slice(src)
        };
        Ok(Some(Encoded {
            data,
            key: raw.key != 0,
            sequence: raw.sequence,
            submitted: raw.submitted,
            waited: raw.waited,
        }))
    }
    #[cfg(test)]
    pub fn probe(&self) -> Result<[u32; 8]> {
        let mut values = [0; 8];
        check(unsafe { cv_probe(self.ptr, values.as_mut_ptr()) })?;
        Ok(values)
    }
    pub fn rate(&mut self, kbps: u32) -> Result<()> {
        check(unsafe { cv_rate(self.ptr, kbps) })?;
        self.format.kbps = kbps;
        Ok(())
    }
}
impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { cv_encoder_free(self.ptr) }
    }
}
pub struct Decoder {
    ptr: *mut c_void,
}
impl Decoder {
    pub fn new(f: Format, hwnd: isize, software: bool) -> Result<Self> {
        f.validate()?;
        let mut ptr = ptr::null_mut();
        check(unsafe {
            cv_decoder(
                &mut ptr,
                &f,
                hwnd as _,
                if software { cpu_threads(f) } else { 0 },
            )
        })?;
        ensure!(!ptr.is_null());
        Ok(Self { ptr })
    }
    pub fn frame(&mut self, data: &[u8]) -> Result<u32> {
        ensure!(!data.is_empty() && data.len() <= MAX_FRAME, "画面数据异常");
        let mut flags = 0;
        check(unsafe { cv_decode(self.ptr, data.as_ptr(), data.len() as u32, &mut flags) })?;
        Ok(flags)
    }
    pub fn redraw(&mut self) -> Result<()> {
        check(unsafe { cv_redraw(self.ptr) })
    }
    #[cfg(test)]
    pub fn samples(&self) -> Result<[u32; 10]> {
        let mut result = [0; 10];
        check(unsafe { cv_readback(self.ptr, result.as_mut_ptr()) })?;
        Ok(result)
    }
}
impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { cv_decoder_free(self.ptr) }
    }
}

#[cfg(test)]
#[test]
#[ignore = "Offline AMF encoder, synthetic bars, no screen capture"]
fn amf_rate_no_black_frames() -> Result<()> {
    let f = Format {
        width: 1920,
        height: 1080,
        fps: 60,
        kbps: 15225,
        engine: 1,
        encoding: HEVC,
    };
    let mut enc = Encoder::new(f, 1)?;
    let mut dec = Decoder::new(f, 0, false)?;
    let mut total = 0;
    for rate in [15225, 300, 485, 1145, 5000, 15225, 25000, 300, 15225] {
        if enc.format.kbps != rate {
            enc.rate(rate)?;
        }
        let mut n = 0;
        for i in 0..8 {
            let Some(frame) = enc.step(0, i == 0, true)? else {
                continue;
            };
            let flags = dec.frame(&frame.data)?;
            if flags & 8 == 0 {
                continue;
            }
            let values = dec.samples()?;
            ensure!(
                values[1] > 120 && values[1] > values[0] + 60,
                "blank frame at {rate} kbps: {values:?}"
            );
            n += 1;
        }
        ensure!(n >= 6, "too few frames at {rate}: {n}");
        total += n;
    }
    eprintln!("AMF HEVC nine bitrate stages {total} decoded pictures, no black output");
    Ok(())
}

#[cfg(all(test, feature = "diagnostics"))]
#[path = "video_qa.rs"]
mod qa;
