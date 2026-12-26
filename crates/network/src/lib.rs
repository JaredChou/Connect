//! A process-local socket preference. Never updates routes, firewall policy,
//! proxy settings, adapter metrics, or the user's other applications.
#![cfg(windows)]
use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    os::windows::io::AsRawSocket,
    sync::{
        RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use windows_sys::Win32::Networking::WinSock::*;
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Preference {
    pub v4: Option<(Ipv4Addr, u32)>,
    pub v6: Option<(Ipv6Addr, u32)>,
    pub wireless: bool,
}
static ROUTE: RwLock<Preference> = RwLock::new(Preference {
    v4: None,
    v6: None,
    wireless: false,
});
static FALLBACK: AtomicBool = AtomicBool::new(false);
pub fn select(plan: Preference) {
    *ROUTE.write().unwrap_or_else(|e| e.into_inner()) = plan;
    FALLBACK.store(false, Ordering::Relaxed);
}
pub fn selected() -> Preference {
    *ROUTE.read().unwrap_or_else(|e| e.into_inner())
}
pub fn used_system() -> bool {
    FALLBACK.load(Ordering::Relaxed)
}
pub fn set_interface(socket: &impl AsRawSocket, index: u32, ipv6: bool) -> io::Result<()> {
    let (level, opt, val) = if ipv6 {
        (IPPROTO_IPV6, IPV6_UNICAST_IF, index)
    } else {
        (IPPROTO_IP, IP_UNICAST_IF, index.to_be())
    };
    let result = unsafe {
        setsockopt(
            socket.as_raw_socket() as _,
            level,
            opt,
            (&val as *const u32).cast(),
            4,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
pub fn configure_udp(socket: &impl AsRawSocket, local: SocketAddr) -> io::Result<()> {
    let plan = selected();
    match local.ip() {
        IpAddr::V4(ip) => {
            if let Some((bound, idx)) = plan.v4 {
                if ip == bound || ip.is_unspecified() {
                    return set_interface(socket, idx, false);
                }
            }
        }
        IpAddr::V6(ip) => {
            if let Some((bound, idx)) = plan.v6 {
                if ip == bound || ip.is_unspecified() {
                    return set_interface(socket, idx, true);
                }
            }
        }
    }
    Ok(())
}
pub async fn connect_tcp(remote: SocketAddr) -> io::Result<tokio::net::TcpStream> {
    use tokio::net::{TcpSocket, TcpStream};
    let plan = selected();
    let physical = match remote {
        SocketAddr::V4(_) => plan.v4.map(|(ip, i)| (IpAddr::V4(ip), i)),
        SocketAddr::V6(_) => plan.v6.map(|(ip, i)| (IpAddr::V6(ip), i)),
    };
    if let Some((ip, index)) = physical.filter(|_| !remote.ip().is_loopback()) {
        let attempt = async {
            let socket = if remote.is_ipv4() {
                TcpSocket::new_v4()?
            } else {
                TcpSocket::new_v6()?
            };
            set_interface(&socket, index, remote.is_ipv6())?;
            socket.bind(SocketAddr::new(ip, 0))?;
            let s = socket.connect(remote).await?;
            if s.local_addr()?.ip() != ip {
                return Err(io::ErrorKind::AddrNotAvailable.into());
            }
            Ok::<_, io::Error>(s)
        };
        if let Ok(Ok(s)) = tokio::time::timeout(Duration::from_millis(2150), attempt).await {
            return Ok(s);
        }
        FALLBACK.store(true, Ordering::Relaxed);
    }
    TcpStream::connect(remote).await
}
