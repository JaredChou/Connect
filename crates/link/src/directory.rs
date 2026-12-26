use crate::{DIRECTORY, Device, EXPORT, SignIn, Wire};
use anyhow::{Result, ensure};
use iroh_base::SecretKey;
use rustls::{
    ClientConfig, RootCertStore,
    pki_types::{CertificateDer, ServerName},
};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::net::TcpStream;
use tokio_rustls::{TlsConnector, client::TlsStream};

pub type Channel = Wire<TlsStream<TcpStream>>;
pub async fn sign_in(
    addr: SocketAddr,
    cert: &[u8],
    device: Device,
    key: &SecretKey,
    build: u64,
) -> Result<Channel> {
    tokio::time::timeout(Duration::from_secs(8), async {
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from(cert.to_vec()))?;
        let mut tls = ClientConfig::builder_with_provider(iroh_relay::tls::default_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls.alpn_protocols.push(DIRECTORY.to_vec());
        #[cfg(windows)]
        let tcp = connect_interface::connect_tcp(addr).await?;
        #[cfg(not(windows))]
        let tcp = TcpStream::connect(addr).await?;
        tcp.set_nodelay(true)?;
        let stream = TlsConnector::from(Arc::new(tls))
            .connect(ServerName::IpAddress(addr.ip().into()), tcp)
            .await?;
        ensure!(
            stream.get_ref().1.alpn_protocol() == Some(DIRECTORY),
            "wrong service"
        );
        let binding = stream
            .get_ref()
            .1
            .export_keying_material([0; 32], EXPORT, None)?;
        let mut wire = Wire::new(stream);
        wire.send(&SignIn::new(key, device, build, binding)).await?;
        Ok::<_, anyhow::Error>(wire)
    })
    .await?
}
