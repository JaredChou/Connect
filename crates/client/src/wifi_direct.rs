//! Only created on an explicitly opted-in paired call. The Windows
//! apartment owns the radio for exactly the lifetime of the direct link.
use super::*;
use std::ffi::c_void;
use tokio::sync::oneshot;
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE},
    System::Threading::{CreateEventW, SetEvent},
};

#[derive(Clone, Copy)]
pub(super) struct Pair {
    pub local: Ipv4Addr,
    pub remote: Ipv4Addr,
}
type Answer = std::result::Result<Pair, &'static str>;
type Ready = Option<oneshot::Sender<Answer>>;

struct Stop(isize);
impl Drop for Stop {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0 as HANDLE);
        }
    }
}
pub(crate) struct Radio(Option<Arc<Stop>>);
impl Drop for Radio {
    fn drop(&mut self) {
        if let Some(h) = &self.0 {
            unsafe {
                SetEvent(h.0 as HANDLE);
            }
        }
    }
}
unsafe extern "C" {
    fn cn_wifi_link(
        host: i32,
        token: *const u8,
        stop: HANDLE,
        context: *mut c_void,
        report: extern "C" fn(*mut c_void, u32, u32),
    ) -> i32;
}
extern "C" fn report(ctx: *mut c_void, a: u32, b: u32) {
    // Synchronous callback, never used by the WinRT event handlers.
    let send = unsafe { &mut *ctx.cast::<Ready>() };
    if let Some(sender) = send.take() {
        let _ = sender.send(Ok(Pair {
            local: Ipv4Addr::from(a),
            remote: Ipv4Addr::from(b),
        }));
    }
}
fn reason(status: i32) -> &'static str {
    match status {
        2 => "not_found",
        3 => "declined",
        4 => "pairing",
        5 => "no_route",
        6 => "timeout",
        _ => "unavailable",
    }
}
async fn native(role: i32, token: Tag) -> std::result::Result<(Radio, Pair), &'static str> {
    let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if handle.is_null() {
        return Err("unavailable");
    }
    let stop = Arc::new(Stop(handle as isize));
    let radio = Radio(Some(stop.clone()));
    let (send, recv) = oneshot::channel::<Answer>();
    std::thread::Builder::new()
        .name("connect-wifi".into())
        .spawn(move || {
            let mut ready = Some(send);
            let status = unsafe {
                cn_wifi_link(
                    role,
                    token.as_ptr(),
                    stop.0 as HANDLE,
                    (&mut ready as *mut Ready).cast(),
                    report,
                )
            };
            if let Some(send) = ready {
                let _ = send.send(Err(reason(status)));
            }
        })
        .map_err(|_| "unavailable")?;
    let pair = timeout(Duration::from_secs(30), recv)
        .await
        .map_err(|_| "timeout")?
        .map_err(|_| "unavailable")??;
    if pair.local == pair.remote || !pair.local.is_private() || !pair.remote.is_private() {
        return Err("no_route");
    }
    Ok((radio, pair))
}
pub(super) async fn open(
    host: bool,
    token: Tag,
) -> std::result::Result<(Radio, Pair), &'static str> {
    #[cfg(test)]
    {
        let _ = token;
        let case = udp_pair::QA.load(Ordering::Acquire);
        assert_ne!(case, 12, "declined request must never start discovery");
        if case != 10 {
            return Err("unavailable");
        }
        let a = Ipv4Addr::LOCALHOST;
        let b = Ipv4Addr::new(127, 0, 0, 2);
        let (local, remote) = if host { (a, b) } else { (b, a) };
        Ok((Radio(None), Pair { local, remote }))
    }
    #[cfg(not(test))]
    native(host as i32, token).await
}
#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "diagnostics")]
    #[tokio::test]
    #[ignore = "Only after consent. Brief discovery with every request refused."]
    async fn beacon() {
        assert_eq!(
            std::env::var("CONNECT_QA_BEACON").as_deref(),
            Ok("deny-all")
        );
        let mut token = [0; 16];
        token.copy_from_slice(&iroh::SecretKey::generate().public().as_bytes()[..16]);
        let result = native(3, token).await;
        eprintln!("NATIVE beacon start and stop verified {}", result.is_ok());
        assert!(result.is_ok());
    }
    #[cfg(feature = "diagnostics")]
    #[tokio::test]
    #[ignore = "On this PC, activate Windows Wi-Fi Direct factories only. No pairing."]
    async fn factories() {
        let result = native(2, [29; 16]).await;
        eprintln!(
            "NATIVE Wi-Fi Direct factory and IE self-test {}",
            result.is_ok()
        );
        assert!(result.is_ok());
    }
}
