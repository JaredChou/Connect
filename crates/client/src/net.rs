//! Only the private node is used for rendezvous. Keep iroh's direct-first
//! ranking and account for recent loss when more than one IP path is open.
#[path = "campus.rs"]
mod campus;
use anyhow::{Result, ensure};
use connect_link::{
    Device, Id, SESSION,
    directory::{self, Channel},
};
use iroh::{
    Endpoint, EndpointAddr, RelayMap, RelayMode, RelayUrl, SecretKey,
    endpoint::{ConnectOptions, Connection, QuicTransportConfig, presets},
};
use iroh_base::TransportAddr;
use iroh_relay::{RelayConfig, RelayQuicConfig, http::ProtocolVersion, tls::CaTlsConfig};
use rustls::pki_types::CertificateDer;
use std::{net::SocketAddr, time::Duration};
use tokio::time::timeout;

pub use crate::site::PORTABLE;
static ACTIVE: std::sync::OnceLock<crate::site::Profile> = std::sync::OnceLock::new();
pub static TCP_RENDEZVOUS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn activate(profile: crate::site::Profile) -> Result<()> {
    let rendezvous = profile.rendezvous;
    ensure!(ACTIVE.set(profile).is_ok(), "节点已加载");
    TCP_RENDEZVOUS.store(rendezvous, std::sync::atomic::Ordering::Relaxed);
    Ok(())
}
pub fn profile() -> &'static crate::site::Profile {
    #[cfg(test)]
    return ACTIVE.get_or_init(crate::site::fixture);
    #[cfg(not(test))]
    ACTIVE.get().expect("node profile checked before startup")
}
pub fn certificate() -> &'static [u8] {
    &profile().certificate
}
#[cfg(test)]
#[path = "net_isolated.rs"]
pub mod isolated;
pub const AUTO: &[u8] = b"connect-mesh/1";
pub const RTT: &[u8] = b"connect-rtt/1";
pub const CHECK: &[u8] = b"connect-diagnosis/1";
pub const MEDIA2: &[u8] = b"connect-media/2";
pub const MEDIA3: &[u8] = b"connect-media/3";
// Fast input edges share the authenticated session. Negotiate this before
// transmitting any redundant boundary, including when only keys are allowed.
pub const MEDIA4: &[u8] = b"connect-media/4";
pub const MEDIA5: &[u8] = b"connect-media/5";
pub const MEDIA6: &[u8] = b"connect-media/6";
pub const MEDIA7: &[u8] = b"connect-media/7";
pub const MEDIA8: &[u8] = b"connect-media/8";
pub(crate) const SEND_BUFFER: usize = 96 * 1024;
pub fn fast_edges(alpn: &[u8]) -> bool {
    matches!(alpn, MEDIA8 | MEDIA7 | MEDIA6 | MEDIA5 | MEDIA4)
}
pub fn fast_input(alpn: &[u8]) -> bool {
    fast_edges(alpn) || alpn == MEDIA3
}
pub fn protected_media(alpn: &[u8]) -> bool {
    fast_input(alpn) || alpn == MEDIA2
}
fn protocols() -> Vec<Vec<u8>> {
    [
        MEDIA8,
        MEDIA7,
        MEDIA6,
        MEDIA5,
        MEDIA4,
        MEDIA3,
        MEDIA2,
        SESSION,
        connect_link::NETWORK,
        AUTO,
        RTT,
        CHECK,
    ]
    .into_iter()
    .map(<[u8]>::to_vec)
    .collect()
}
pub fn address() -> SocketAddr {
    #[cfg(test)]
    if let Some(site) = isolated::SITE.get() {
        return site.addr;
    }
    profile().address.into()
}
pub fn update_key() -> Result<Id> {
    #[cfg(test)]
    if let Some(site) = isolated::SITE.get() {
        return Ok(site.signer);
    }
    if PORTABLE {
        return connect_link::official::key();
    }
    profile().signer.ok_or_else(|| anyhow::anyhow!("本客户端未配置更新签名公钥"))
}
pub fn owner() -> Id {
    #[cfg(test)]
    if let Some(site) = isolated::SITE.get() {
        return site.owner;
    }
    profile().owner
}
pub fn url() -> RelayUrl {
    #[cfg(test)]
    if let (Some(site), Some(port)) = (isolated::SITE.get(), isolated::RELAY_LAB.get()) {
        assert!(site.addr.ip().is_loopback() && *port >= 1024 && *port != connect_link::PORT);
        return format!("https://127.0.0.1:{port}/").parse().unwrap();
    }
    format!("https://{}/", address())
        .parse()
        .expect("relay URL")
}
pub async fn login(device: Device, key: &SecretKey, build: u64) -> Result<Channel> {
    #[cfg(test)]
    if let Some(site) = isolated::SITE.get() {
        return directory::sign_in(site.addr, &site.cert, device, key, build).await;
    }
    directory::sign_in(address(), certificate(), device, key, build).await
}
#[path = "media_cc.rs"]
pub(crate) mod media_cc;
pub(crate) fn transport(bbr: bool) -> QuicTransportConfig {
    let config = QuicTransportConfig::builder()
        .max_concurrent_bidi_streams(4u32.into())
        .max_concurrent_uni_streams(8u32.into())
        .stream_receive_window((2 * 1024 * 1024u32).into())
        .receive_window((3 * 1024 * 1024u32).into())
        .send_window(2 * 1024 * 1024)
        .datagram_receive_buffer_size(Some(512 * 1024))
        .datagram_send_buffer_size(SEND_BUFFER)
        .initial_rtt(Duration::from_millis(75));
    if bbr {
        config
            .congestion_controller_factory(std::sync::Arc::new(media_cc::StreamBbr))
            .build()
    } else {
        config.build()
    }
}
pub async fn bind(key: SecretKey, ip: bool) -> Result<Endpoint> {
    #[cfg(test)]
    if let Some(site) = isolated::SITE.get() {
        let relay = RelayConfig::new(url(), Some(RelayQuicConfig::new(site.addr.port())));
        let mut builder = Endpoint::builder(presets::Minimal)
            .secret_key(key)
            .alpns(protocols())
            .clear_ip_transports()
            .ca_tls_config(CaTlsConfig::custom_roots([CertificateDer::from(
                site.cert.clone(),
            )]))
            .transport_config(transport(true))
            .min_relay_protocol_version(ProtocolVersion::V3)
            .relay_mode(RelayMode::Custom(RelayMap::from_iter([relay])));
        if ip {
            builder = builder.bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))?;
        }
        return Ok(builder.bind().await?);
    }
    let relay = RelayConfig::new(url(), profile().discovery.then(||RelayQuicConfig::new(address().port())));
    let roots = CaTlsConfig::custom_roots([CertificateDer::from(certificate().to_vec())]);
    let config = transport(true);
    let mut builder = Endpoint::builder(presets::Minimal)
        .secret_key(key)
        .alpns(protocols())
        .path_selector(std::sync::Arc::new(campus::Selector))
        .ca_tls_config(roots)
        .transport_config(config)
        .min_relay_protocol_version(ProtocolVersion::V3)
        .relay_mode(RelayMode::Custom(RelayMap::from_iter([relay])));
    if !ip {
        builder = builder.clear_ip_transports();
    }
    #[cfg(windows)]
    if ip {
        let plan = connect_interface::selected();
        if let Some((v4, _)) = plan.v4 {
            builder = builder.clear_ip_transports().bind_addr((v4, 0))?;
            if let Some((v6, _)) = plan.v6 {
                builder = builder.bind_addr((v6, 0))?;
            }
        }
    }
    Ok(builder.bind().await?)
}
pub async fn dial(endpoint: &Endpoint, id: Id) -> Result<Connection> {
    media_connection(endpoint, EndpointAddr::new(id).with_relay_url(url())).await
}
async fn media_connection(endpoint: &Endpoint, addr: EndpointAddr) -> Result<Connection> {
    let id = addr.id;
    ensure!(id != endpoint.id(), "不能连接到自己");
    // Offer all media protocols in the same authenticated handshake.
    // Legacy peers never see a second incoming request.
    let opts = ConnectOptions::new().with_additional_alpns(vec![
        MEDIA7.to_vec(),
        MEDIA6.to_vec(),
        MEDIA5.to_vec(),
        MEDIA4.to_vec(),
        MEDIA3.to_vec(),
        MEDIA2.to_vec(),
        SESSION.to_vec(),
    ]);
    let conn = timeout(Duration::from_secs(14), async {
        let attempt = endpoint.connect_with_opts(addr, MEDIA8, opts).await?;
        Ok::<_, anyhow::Error>(attempt.await?)
    })
    .await??;
    ensure!(
        conn.remote_id() == id && (protected_media(conn.alpn()) || conn.alpn() == SESSION),
        "设备身份或串流协议不符"
    );
    Ok(conn)
}
pub async fn dial_protocol(endpoint: &Endpoint, id: Id, protocol: &[u8]) -> Result<Connection> {
    ensure!(id != endpoint.id(), "不能连接到自己");
    let addr = EndpointAddr::new(id).with_relay_url(url());
    let conn = timeout(Duration::from_secs(14), endpoint.connect(addr, protocol)).await??;
    ensure!(
        conn.remote_id() == id && conn.alpn() == protocol,
        "设备身份或协议不符"
    );
    Ok(conn)
}
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub enum Route {
    #[default]
    Probing,
    V4,
    V6,
    Lan,
    Tcp,
    LanTcp,
    WifiDirect,
    Relay,
}
impl Route {
    pub fn direct(self) -> bool {
        self.udp_direct() || self.tcp_direct()
    }
    pub fn tcp_direct(self) -> bool {
        matches!(self, Self::Tcp | Self::LanTcp | Self::WifiDirect)
    }
    pub fn udp_direct(self) -> bool {
        matches!(self, Self::V4 | Self::V6 | Self::Lan)
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Probing => "探测直连",
            Self::V4 => "IPv4 直连",
            Self::V6 => "IPv6 直连",
            Self::Lan => "内网直连",
            Self::Tcp => "TCP 直连",
            Self::LanTcp => "内网 TCP",
            Self::WifiDirect => "Wi-Fi Direct",
            Self::Relay => "加密中继",
        }
    }
}
#[cfg(test)]
pub(crate) const LAB_LOOPBACK_TCP: u64 = 0x434e36;
pub fn path(conn: &Connection) -> (Route, u32) {
    let paths = conn.paths();
    if let Some(path) = paths.iter().find(|p| p.is_selected()) {
        let route = match path.remote_addr() {
            TransportAddr::Ip(SocketAddr::V4(a))
                if a.ip().is_private() || a.ip().is_loopback() || a.ip().is_link_local() =>
            {
                Route::Lan
            }
            TransportAddr::Ip(SocketAddr::V4(_)) => Route::V4,
            TransportAddr::Ip(SocketAddr::V6(a))
                if a.ip().is_loopback()
                    || a.ip().is_unique_local()
                    || a.ip().is_unicast_link_local() =>
            {
                Route::Lan
            }
            TransportAddr::Ip(SocketAddr::V6(_)) => Route::V6,
            TransportAddr::Relay(_) => Route::Relay,
            // Only the test carrier binds loopback TCP, with both standard
            // transports disabled. A release never promotes a custom path.
            #[cfg(test)]
            TransportAddr::Custom(addr) if addr.id() == LAB_LOOPBACK_TCP => Route::Lan,
            _ => Route::Probing,
        };
        let stats = path.stats();
        campus::observe(conn, &path, &stats);
        return (route, stats.rtt.as_millis().clamp(1, 9999) as u32);
    }
    (Route::Probing, 0)
}
pub async fn prefer_direct(conn: &Connection, wait: Duration) -> Route {
    if !wait.is_zero() && !path(conn).0.direct() {
        let mut paths = conn.paths_stream();
        let _ = timeout(wait, paths.wait_any(|p| p.is_selected() && p.is_ip())).await;
    }
    let current = path(conn).0;
    if current != Route::Probing {
        return current;
    }
    // A selected path can briefly disappear while QUIC migrates.
    let mut paths = conn.paths_stream();
    let _ = timeout(
        Duration::from_millis(350),
        paths.wait_any(|p| p.is_selected()),
    )
    .await;
    path(conn).0
}

#[cfg(windows)]
pub fn physical() -> connect_interface::Preference {
    #[repr(C)]
    #[derive(Default)]
    struct Info {
        idx4: u32,
        idx6: u32,
        wireless: u32,
        v4: [u8; 4],
        v6: [u8; 16],
    }
    unsafe extern "C" {
        fn cn_physical(info: *mut Info);
    }
    let mut item = Info::default();
    unsafe {
        cn_physical(&mut item);
    }
    connect_interface::Preference {
        v4: (item.idx4 != 0).then_some((item.v4.into(), item.idx4)),
        v6: (item.idx6 != 0).then_some((item.v6.into(), item.idx6)),
        wireless: item.wireless != 0,
    }
}
#[cfg(windows)]
pub fn current_network(system: bool) -> &'static str {
    let route = connect_interface::selected();
    if system {
        "跟随系统网络"
    } else if route.v4.is_none() {
        "未找到可用物理网卡，沿用系统网络"
    } else if connect_interface::used_system() {
        "节点连接已回退至系统网络"
    } else if route.wireless {
        "已选择 Wi-Fi"
    } else {
        "已选择有线网络"
    }
}

#[cfg(all(windows, test))]
mod tests {
    use super::*;
    #[tokio::test]
    async fn media_handshake_chooses_new_or_legacy_without_ringing_twice() -> Result<()> {
        use std::net::Ipv4Addr;
        let endpoint = |alpns: Vec<Vec<u8>>| async move {
            Ok::<_, anyhow::Error>(
                Endpoint::builder(presets::Minimal)
                    .relay_mode(RelayMode::Disabled)
                    .clear_ip_transports()
                    .bind_addr((Ipv4Addr::LOCALHOST, 0))?
                    .alpns(alpns)
                    .transport_config(transport(true))
                    .bind()
                    .await?,
            )
        };
        for (alpns, expected) in [
            (protocols(), MEDIA8),
            (vec![MEDIA7.to_vec(), MEDIA6.to_vec()], MEDIA7),
            (vec![MEDIA6.to_vec(), MEDIA5.to_vec()], MEDIA6),
            (vec![MEDIA5.to_vec(), MEDIA4.to_vec()], MEDIA5),
            (
                vec![
                    MEDIA4.to_vec(),
                    MEDIA3.to_vec(),
                    MEDIA2.to_vec(),
                    SESSION.to_vec(),
                ],
                MEDIA4,
            ),
            (
                vec![MEDIA3.to_vec(), MEDIA2.to_vec(), SESSION.to_vec()],
                MEDIA3,
            ),
            (vec![MEDIA2.to_vec(), SESSION.to_vec()], MEDIA2),
            (vec![SESSION.to_vec()], SESSION),
        ] {
            let (a, b) = tokio::try_join!(endpoint(protocols()), endpoint(alpns))?;
            let addr = EndpointAddr::new(b.id()).with_ip_addr(b.bound_sockets()[0]);
            let receive = async {
                let inc = b.accept().await.ok_or_else(|| anyhow::anyhow!("closed"))?;
                Ok::<_, anyhow::Error>(inc.await?)
            };
            let (out, inc) = timeout(Duration::from_secs(5), async {
                tokio::try_join!(media_connection(&a, addr), receive)
            })
            .await??;
            ensure!(out.alpn() == expected && inc.alpn() == expected);
            ensure!(out.remote_id() == b.id() && inc.remote_id() == a.id());
            ensure!(
                timeout(Duration::from_millis(30), b.accept())
                    .await
                    .is_err()
            );
            out.close(0u32.into(), b"done");
            tokio::join!(a.close(), b.close());
        }
        Ok(())
    }
}
