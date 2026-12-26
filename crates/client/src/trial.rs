//! One local, fixed-size, session-only test mailbox. No audio, identifiers,
//! names, commands, or file paths are accepted through it. Newer samples
//! supersede older ones. Consent is enforced in the running stream itself.
use crate::haptics::Pulse;
use std::{
    ptr::null,
    sync::atomic::{
        AtomicU32, AtomicU64,
        Ordering::{Acquire, Relaxed, Release},
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    System::{
        Memory::*,
        Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
    },
};
const NAME: &str = "Local\\Connect.Open.MotorCheck.v1\0";
const SIGNATURE: u32 = 0x4d540000;
#[repr(C, align(8))]
struct Shared {
    status: AtomicU32,
    heartbeat: AtomicU32,
    sample: AtomicU64,
    sent: AtomicU32,
}
fn tick() -> u32 {
    static FREQ: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let freq = *FREQ.get_or_init(|| {
        let mut f = 0;
        unsafe {
            QueryPerformanceFrequency(&mut f);
        }
        f.max(1) as u64
    });
    let mut t = 0;
    unsafe {
        QueryPerformanceCounter(&mut t);
    }
    (((t as u128 * 1000) / freq as u128) as u32).max(1)
}
pub struct Link {
    handle: HANDLE,
    ptr: MEMORY_MAPPED_VIEW_ADDRESS,
    owner: bool,
    last: u64,
}
// The mapped page contains only naturally aligned, lock-free atomic integers.
// Its address remains valid until the last owning Rust value is dropped.
unsafe impl Send for Link {}
unsafe impl Sync for Link {}
impl Link {
    pub fn connect(owner: bool) -> Option<Self> {
        Self::open(NAME, owner)
    }
    fn open(name: &str, owner: bool) -> Option<Self> {
        let wide: Vec<u16> = name.encode_utf16().collect();
        let bytes = std::mem::size_of::<Shared>();
        unsafe {
            let handle = if owner {
                CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    null(),
                    PAGE_READWRITE,
                    0,
                    bytes as u32,
                    wide.as_ptr(),
                )
            } else {
                OpenFileMappingW(FILE_MAP_READ | FILE_MAP_WRITE, 0, wide.as_ptr())
            };
            if handle.is_null() {
                return None;
            }
            if owner && GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(handle);
                return None;
            }
            let ptr = MapViewOfFile(handle, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, bytes);
            if ptr.Value.is_null() {
                CloseHandle(handle);
                return None;
            }
            let link = Self {
                handle,
                ptr,
                owner,
                last: 0,
            };
            if owner {
                link.status(0, 0, false);
            } else if !link.present() {
                return None;
            }
            Some(link)
        }
    }
    fn page(&self) -> &Shared {
        unsafe { &*self.ptr.Value.cast::<Shared>() }
    }
    fn state(&self) -> u32 {
        self.page().status.load(Acquire)
    }
    pub fn present(&self) -> bool {
        self.state() & 0xffff0000 == SIGNATURE
    }
    pub fn slots(&self) -> u8 {
        (self.state() & 15) as u8
    }
    pub fn remote(&self) -> u8 {
        ((self.state() >> 4) & 15) as u8
    }
    pub fn status(&self, slots: u8, remote: u8, allowed: bool) {
        if self.owner {
            self.page().status.store(
                SIGNATURE
                    | u32::from(slots & 15)
                    | (u32::from(if allowed { remote & 15 } else { 0 }) << 4),
                Release,
            );
        }
    }
    pub fn heartbeat(&self) {
        self.page().heartbeat.store(tick(), Release);
    }
    pub fn live(&self) -> bool {
        let last = self.page().heartbeat.load(Acquire);
        last != 0 && tick().wrapping_sub(last) <= 420
    }
    pub fn put(&self, p: Pulse, age: Duration) {
        let stamp = tick().wrapping_sub(age.as_millis().min(43) as u32);
        let offer = (u64::from(stamp) << 32) | u64::from(u32::from_le_bytes(p.0));
        self.page().sample.store(offer, Release);
    }
    pub fn take(&mut self) -> Option<(Pulse, Instant)> {
        let sample = self.page().sample.load(Acquire);
        if sample == 0 || self.last == sample {
            return None;
        }
        self.last = sample;
        let age = tick().wrapping_sub((sample >> 32) as u32);
        if age > 55 || !self.live() {
            return None;
        }
        let mut pulse = Pulse((sample as u32).to_le_bytes());
        pulse.0[2] = pulse.0[2].min(140);
        pulse.0[3] = pulse.0[3].min(140);
        Some((
            pulse,
            Instant::now().checked_sub(Duration::from_millis(age as u64))?,
        ))
    }
    pub fn forwarded(&self) {
        self.page().sent.fetch_add(1, Relaxed);
    }
    pub fn count(&self) -> u32 {
        self.page().sent.load(Relaxed)
    }
}
impl Drop for Link {
    fn drop(&mut self) {
        if self.owner {
            self.page().status.store(0, Release);
        } else {
            self.page().heartbeat.store(0, Release);
            self.page().sample.store(0, Release);
        }
        unsafe {
            UnmapViewOfFile(self.ptr);
            CloseHandle(self.handle);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_link_ends_and_discards_duplicates() {
        let id = format!("Local\\Connect.TestOnly.{}\0", std::process::id());
        let mut host = Link::open(&id, true).unwrap();
        host.status(12, 2, true);
        let tool = Link::open(&id, false).unwrap();
        assert_eq!(tool.slots(), 12);
        assert_eq!(tool.remote(), 2);
        let p = Pulse([24, 52, 29, 17]);
        tool.heartbeat();
        tool.put(p, Duration::ZERO);
        assert!(host.live());
        assert_eq!(host.take().unwrap().0, p);
        assert!(host.take().is_none());
        host.status(0, 2, false);
        assert_eq!(tool.remote(), 0);
        drop(tool);
        assert!(!host.live());
    }
}
