//! One authenticated, on-demand UDP round trip to this installation's node.
//! No DNS, public STUN service, login, or persistent address information.
use crate::net;
use futures_util::StreamExt;
use iroh_relay::quic::{QUIC_ADDR_DISC_CLOSE_CODE, QUIC_ADDR_DISC_CLOSE_REASON, QuicClient};
use rustls::{ClientConfig, RootCertStore, pki_types::CertificateDer};
use std::{net::SocketAddr, time::Duration};

// Closing the endpoint also cancels a handshake still in progress when the
// caller goes away or the time limit expires.
struct Probe(noq::Endpoint);
impl Drop for Probe {
    fn drop(&mut self) {
        self.0
            .close(QUIC_ADDR_DISC_CLOSE_CODE, QUIC_ADDR_DISC_CLOSE_REASON);
    }
}

#[cfg(not(test))]
fn bind(remote: SocketAddr) -> Option<Probe> {
    use std::net::{Ipv4Addr, Ipv6Addr};
    #[cfg(windows)]
    {
        let plan = connect_interface::selected();
        let local = match remote {
            SocketAddr::V4(_) => plan.v4.map(|(ip, _)| SocketAddr::new(ip.into(), 0)),
            SocketAddr::V6(_) => plan.v6.map(|(ip, _)| SocketAddr::new(ip.into(), 0)),
        };
        if let Some(ep) = local.and_then(|addr| noq::Endpoint::client(addr).ok()) {
            return Some(Probe(ep));
        }
    }
    let local = match remote {
        SocketAddr::V4(_) => SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0),
        SocketAddr::V6(_) => SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), 0),
    };
    noq::Endpoint::client(local).ok().map(Probe)
}

async fn round_trip() -> Option<u32> {
    #[cfg(not(test))]
    if !net::profile().discovery {return None;}
    #[cfg(test)]
    let (remote, cert, probe) = {
        let site = net::isolated::SITE.get()?;
        if !site.addr.ip().is_loopback() || site.addr.port() == 0 {
            return None;
        }
        let local = SocketAddr::new(site.addr.ip(), 0);
        (
            site.addr,
            site.cert.as_slice(),
            Probe(noq::Endpoint::client(local).ok()?),
        )
    };
    #[cfg(not(test))]
    let (remote, cert, probe) = {
        let addr = net::address();
        (addr, net::certificate(), bind(addr)?)
    };
    observed(&probe.0, remote, cert).await.map(|(_, ms)| ms)
}

/// The socket that contacts the pinned address-discovery endpoint must be
/// the socket used for the candidate. Never write its address to a log.
pub(crate) async fn observed(
    endpoint: &noq::Endpoint,
    remote: SocketAddr,
    cert: &[u8],
) -> Option<(SocketAddr, u32)> {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(cert)).ok()?;
    let config = ClientConfig::builder_with_provider(iroh_relay::tls::default_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .ok()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let client = QuicClient::new(endpoint.clone(), config);
    let conn = client
        .create_conn(remote, &remote.ip().to_string())
        .await
        .ok()?;
    let chain = conn
        .peer_identity()?
        .downcast::<Vec<CertificateDer<'static>>>()
        .ok()?;
    if chain.first()?.as_ref() != cert {
        return None;
    }
    // Require the node's address-discovery response, not just a local send
    // or a successful socket bind. Do not retain the reported address.
    let address = conn.observed_external_addr().next().await?;
    let rtt = conn.rtt(noq_proto::PathId::ZERO)?;
    conn.close(QUIC_ADDR_DISC_CLOSE_CODE, QUIC_ADDR_DISC_CLOSE_REASON);
    Some((address, rtt.as_millis().max(1) as u32))
}

#[cfg(all(windows, test))]
#[tokio::test]
#[ignore = "only with explicit permission to check this PC's own routes against its pinned node"]
async fn local_mapping_capability() -> anyhow::Result<()> {
    let p = net::physical();
    let (ip, _) = p.v4.ok_or_else(|| anyhow::anyhow!("no IPv4"))?;
    connect_interface::select(p);
    let probe = Probe(noq::Endpoint::client((ip, 0).into())?);
    let local = probe.0.local_addr()?;
    let (mapped, ms) = tokio::time::timeout(
        Duration::from_secs(4),
        observed(&probe.0, net::address(), net::certificate()),
    )
    .await?
    .ok_or_else(|| anyhow::anyhow!("no discovery"))?;
    eprintln!(
        "NATIVE private={} v6={} translated={} preserved_port={} udp_ms={ms} v4_reply={} high_port={}",
        ip.is_private(),
        p.v6.is_some(),
        mapped.ip() != local.ip(),
        mapped.port() == local.port(),
        mapped.is_ipv4(),
        mapped.port() >= 1024
    );
    if let Some(home) = netwatch::interfaces::HomeRouter::new() {
        let ours = home.my_ip == Some(ip.into())
            && matches!(home.gateway,std::net::IpAddr::V4(a) if a.is_private());
        eprintln!("NATIVE router matches={ours}");
        if ours {
            let client = portmapper::Client::default();
            let supported =
                tokio::time::timeout(Duration::from_secs(5), client.probe()).await???;
            eprintln!("NATIVE gateway {supported}");
        }
    }
    Ok(())
}

/// Estimated full round-trip latency in milliseconds. Failure is inconclusive
/// about direct peer reachability and never forces a switch to relay.
pub async fn check() -> Option<u32> {
    tokio::time::timeout(Duration::from_millis(2850), round_trip())
        .await
        .ok()?
}
