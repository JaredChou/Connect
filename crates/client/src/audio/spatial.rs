//! Capture the rendered stereo mix at the DTS device, before speaker-only correction.
//! The route marker contains no samples. Use the same endpoint as SpatialRelay.
use super::*;
use std::{ffi::c_void, sync::mpsc as sync};
use windows_sys::Win32::{
    Foundation::{CloseHandle, WAIT_OBJECT_0},
    System::Threading::{OpenEventW, WaitForSingleObject},
};
const SYNCHRONIZE: u32 = 0x00100000;

unsafe extern "C" {
    fn cn_pre_correction(
        ctx: *mut c_void,
        id: *const u16,
        cb: extern "C" fn(*mut c_void, *const f32, u32, u32) -> i32,
    ) -> i32;
}
pub(super) fn active(id: &str) -> bool {
    let name: Vec<u16> = format!(r"Local\SpatialRelay.Active.v1.{id}")
        .encode_utf16()
        .chain(Some(0))
        .collect();
    unsafe {
        let h = OpenEventW(SYNCHRONIZE, 0, name.as_ptr());
        if h.is_null() {
            return false;
        }
        let on = WaitForSingleObject(h, 0) == WAIT_OBJECT_0;
        CloseHandle(h);
        on
    }
}
struct Input {
    pack: Pack,
    meter: Meter,
    stop: Arc<AtomicBool>,
    ready: Option<sync::SyncSender<()>>,
}
extern "C" fn process(ctx: *mut c_void, data: *const f32, n: u32, flags: u32) -> i32 {
    // The worker owns both context and stream until the blocking call returns.
    let s = unsafe { &mut *ctx.cast::<Input>() };
    if s.stop.load(Ordering::Acquire) || n > 4800 {
        return 0;
    }
    if n == 0 {
        return i32::from(s.ready.take().is_none_or(|tx| tx.try_send(()).is_ok()));
    }
    if flags & 1 != 0 {
        s.pack.fill = 0;
    }
    let now = Instant::now();
    let span = Duration::from_secs_f64((n as usize + s.pack.fill / 2) as f64 / RATE as f64);
    s.pack.sampled = now.checked_sub(span).unwrap_or(now);
    if data.is_null() || flags & 2 != 0 {
        s.meter.record(&[]);
        for _ in 0..n {
            s.pack.push(0., 0.);
        }
    } else {
        let samples = unsafe { std::slice::from_raw_parts(data, n as usize * 2) };
        s.meter.record(samples);
        s.pack.samples(samples, 2);
    }
    1
}
pub(super) struct Worker(Arc<AtomicBool>);
impl Drop for Worker {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}
pub(super) fn start(id: &str, device: String) -> Result<Capture> {
    let wide: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
    let (tx, data) = mpsc::channel(8);
    let pack = Pack::new(RATE, tx)?;
    let bitrate = pack.bitrate.clone();
    let meter = Meter::default();
    let stop = Worker(Arc::new(AtomicBool::new(false)));
    let bad = Arc::new(AtomicBool::new(false));
    let flag = bad.clone();
    let (ready, rx) = sync::sync_channel(1);
    let mut s = Input {
        pack,
        meter: meter.clone(),
        stop: stop.0.clone(),
        ready: Some(ready),
    };
    std::thread::Builder::new()
        .name("Connect spatial".into())
        .spawn(move || {
            unsafe {
                cn_pre_correction((&mut s as *mut Input).cast(), wide.as_ptr(), process);
            }
            flag.store(true, Ordering::Release);
        })?;
    rx.recv_timeout(Duration::from_millis(350))?;
    Ok(Capture {
        _stream: None,
        spatial: true,
        _worker: Some(stop),
        meter,
        rate: RATE,
        channels: 2,
        bad,
        bitrate,
        device,
        data,
    })
}
