use super::site;
use rustls::{
    ClientConfig, RootCertStore,
    pki_types::{CertificateDer, ServerName},
};
use serde_json::{Value, json};
use std::{
    io::ErrorKind,
    net::SocketAddrV4,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use tokio_rustls::TlsConnector;
use windows_sys::Win32::NetworkManagement::IpHelper::GetBestInterface;

pub fn run() -> (u8, Value) {
    let Ok(dir) = crate::location::directory() else {
        return (3, json!({"ok":false,"error":"unknown_location"}));
    };
    let site = match site::File::trusted(&dir) {
        Ok(profile) => profile,
        Err(e) => return (3, json!({"ok":false,"error":e.code()})),
    };
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return (7, json!({"error":"runtime"}));
    };
    rt.block_on(probe(site.address, &site.certificate))
}

fn connector(der: &[u8]) -> Option<TlsConnector> {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(der)).ok()?;
    let mut tls = ClientConfig::builder_with_provider(iroh_relay::tls::default_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .ok()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    Some(TlsConnector::from(Arc::new(tls)))
}

async fn probe(addr: SocketAddrV4, der: &[u8]) -> (u8, Value) {
    let mut interface = 0;
    let ip = u32::from_ne_bytes(addr.ip().octets());
    let route = unsafe { GetBestInterface(ip, &mut interface) } == 0;
    let mut node = json!({"route_found":route});
    match request(addr, der, &mut node).await {
        Ok(()) => {
            node["ok"] = json!(true);
            (0, node)
        }
        Err((code, reason)) => {
            node["ok"] = json!(false);
            node["error"] = json!(reason);
            (code, node)
        }
    }
}

type Failure = (u8, &'static str);

async fn request(addr: SocketAddrV4, der: &[u8], node: &mut Value) -> Result<(), Failure> {
    let connector = connector(der).ok_or((5, "profile_certificate"))?;
    let started = Instant::now();
    let tcp = timeout(Duration::from_secs(3), TcpStream::connect(addr))
        .await
        .map_err(|_| (4, "tcp_timeout"))?
        .map_err(|e| {
            (
                4,
                match e.kind() {
                    ErrorKind::TimedOut => "tcp_timeout",
                    ErrorKind::ConnectionRefused => "tcp_refused",
                    ErrorKind::NetworkUnreachable | ErrorKind::HostUnreachable => "tcp_unreachable",
                    ErrorKind::PermissionDenied => "tcp_denied",
                    _ => "tcp_connect",
                },
            )
        })?;
    node["tcp_ms"] = json!(started.elapsed().as_millis());
    let _ = tcp.set_nodelay(true);
    let started = Instant::now();
    let name = ServerName::IpAddress((*addr.ip()).into());
    let mut tls = timeout(Duration::from_secs(3), connector.connect(name, tcp))
        .await
        .map_err(|_| (5, "tls_timeout"))?
        .map_err(|_| (5, "tls_handshake"))?;
    let peer = tls.get_ref().1;
    if peer
        .peer_certificates()
        .and_then(|c| c.first())
        .map(|c| c.as_ref())
        != Some(der)
    {
        return Err((5, "certificate_mismatch"));
    }
    if peer.alpn_protocol() != Some(b"http/1.1") {
        return Err((5, "tls_protocol"));
    }
    node["tls_ms"] = json!(started.elapsed().as_millis());
    let started = Instant::now();
    timeout(Duration::from_secs(2), async {
        let query = format!("GET /ping HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        tls.write_all(query.as_bytes())
            .await
            .map_err(|_| (6, "ping_write"))?;
        let mut header = [0u8; 4096];
        let mut used = 0;
        while used < header.len() {
            let n = tls
                .read(&mut header[used..])
                .await
                .map_err(|_| (6, "ping_read"))?;
            if n == 0 {
                break;
            }
            let from = used.saturating_sub(3);
            used += n;
            if header[from..used].windows(4).any(|w| w == b"\r\n\r\n") {
                return if header.starts_with(b"HTTP/1.1 200 ") {
                    Ok(())
                } else {
                    Err((6, "ping_status"))
                };
            }
        }
        Err((6, "ping_header"))
    })
    .await
    .map_err(|_| (6, "ping_timeout"))??;
    node["ping_ms"] = json!(started.elapsed().as_millis());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::{ServerConfig, pki_types::PrivatePkcs8KeyDer};
    use std::net::{Ipv4Addr, SocketAddr};
    use tokio::net::TcpListener;

    // Ephemeral loopback server only. Never contact the configured node in tests.
    async fn check(wrong_pin: bool, response: &[u8]) -> (u8, Value) {
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let SocketAddr::V4(addr) = server.local_addr().unwrap() else {
            unreachable!()
        };
        let identity = || rcgen::generate_simple_self_signed(vec![addr.ip().to_string()]).unwrap();
        let id = identity();
        let pin = if wrong_pin {
            identity().cert.der().clone()
        } else {
            id.cert.der().clone()
        };
        let key = PrivatePkcs8KeyDer::from(id.signing_key.serialize_der());
        let mut cfg = ServerConfig::builder_with_provider(iroh_relay::tls::default_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![id.cert.der().clone()], key.into())
            .unwrap();
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        let accept = async {
            let (socket, _) = server.accept().await.unwrap();
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(cfg));
            let Ok(mut tls) = acceptor.accept(socket).await else {
                assert!(wrong_pin);
                return;
            };
            let expected =
                format!("GET /ping HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
            let mut data = vec![0; expected.len()];
            tls.read_exact(&mut data).await.unwrap();
            assert!(!wrong_pin);
            assert_eq!(data, expected.as_bytes());
            tls.write_all(response).await.unwrap();
        };
        let (result, ()) = timeout(Duration::from_secs(10), async {
            tokio::join!(probe(addr, pin.as_ref()), accept)
        })
        .await
        .unwrap();
        assert!(!result.1.to_string().contains(&addr.ip().to_string()));
        assert!(!result.1.to_string().contains("PRIVATE"));
        result
    }

    #[tokio::test]
    async fn pinned_health_only() {
        let (code, node) = check(false, b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await;
        assert_eq!(code, 0);
        assert_eq!(node["ok"], true);
        assert_eq!(check(true, b"").await.0, 5);
        assert_eq!(
            check(false, b"HTTP/1.1 302 Found\r\nLocation: PRIVATE\r\n\r\n")
                .await
                .0,
            6
        );
        assert_eq!(check(false, b"HTTP/1.1 200 OK").await.0, 6);
    }
}
