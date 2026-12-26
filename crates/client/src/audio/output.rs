use super::*;
use std::ffi::c_void;
use std::sync::mpsc as sync;
use std::thread;

unsafe extern "C" {
    fn cn_audio_stream(
        ctx: *mut c_void,
        render: extern "C" fn(*mut c_void, *mut f32, u32, u32) -> i32,
        muted: i32,
    ) -> i32;
}
struct Callback {
    meter: Meter,
    speaker: Speaker,
    swap: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    ready: Option<sync::SyncSender<(u32, u32)>>,
}
extern "C" fn render(ctx: *mut c_void, buffer: *mut f32, frames: u32, delay: u32) -> i32 {
    // C++ borrows the context synchronously on this same thread.
    let state = unsafe { &mut *ctx.cast::<Callback>() };
    if state.stop.load(Ordering::Acquire) {
        return 0;
    }
    if buffer.is_null() {
        if let Some(ready) = state.ready.take() {
            return i32::from(ready.try_send((frames, delay)).is_ok());
        }
        return 1;
    }
    if frames == 0 || frames > 1008 {
        return 0;
    }
    let samples = unsafe { std::slice::from_raw_parts_mut(buffer, (frames * 2) as usize) };
    let time = state.speaker.clock.now();
    state
        .speaker
        .render(samples, time, delay, state.swap.load(Ordering::Relaxed));
    state.meter.record(samples);
    1
}
pub(super) struct Task {
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Task {
    pub fn start(
        clock: Clock,
        swap: Arc<AtomicBool>,
        bad: Arc<AtomicBool>,
        silent: bool,
    ) -> Option<(Task, Unpack)> {
        let (out, input) = HeapRb::<Block>::new(12).split();
        let unpack = Unpack::new(out).ok()?;
        let stop = Arc::new(AtomicBool::new(false));
        let (ready, wait) = sync::sync_channel(1);
        let mut cb = Callback {
            meter: unpack.meter.clone(),
            speaker: Speaker::new(input, clock),
            swap,
            stop: stop.clone(),
            ready: Some(ready),
        };
        let worker = thread::Builder::new()
            .name("Connect WASAPI".into())
            .spawn(move || {
                unsafe {
                    cn_audio_stream((&mut cb as *mut Callback).cast(), render, i32::from(silent));
                }
                if cb.ready.is_none() && !cb.stop.load(Ordering::Acquire) {
                    bad.store(true, Ordering::Release);
                }
            })
            .ok()?;
        let task = Task {
            stop,
            worker: Some(worker),
        };
        let (_period, _latency) = wait.recv_timeout(Duration::from_millis(400)).ok()?;
        #[cfg(test)]
        eprintln!("Shared WASAPI {_period} frames, reported upper bound {_latency}ms");
        Some((task, unpack))
    }
}
impl Drop for Task {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            if worker.is_finished() {
                let _ = worker.join();
            }
        }
    }
}
