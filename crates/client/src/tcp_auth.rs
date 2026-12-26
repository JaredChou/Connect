//! Both ephemeral leaf certificates travel only over the existing,
//! consented iroh connection. No trust store or persistent certificate files.
use super::*;
use rustls::{
    ClientConfig, RootCertStore, ServerConfig,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName},
    server::WebPkiClientVerifier,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};

pub(super) const NAME: &str = "connect-session.invalid";
const QUICK: &[u8] = b"connect-events/1";
const VIDEO: &[u8] = b"connect-frames/1";
pub(super) struct Identity {
    pub cert: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
}
impl Identity {
    pub fn new() -> Result<Self> {
        let generated = rcgen::generate_simple_self_signed(vec![NAME.to_owned()])?;
        Ok(Self {
            cert: generated.cert.der().clone(),
            key: generated.signing_key.serialize_der().into(),
        })
    }
    pub(super) fn configs(
        self,
        remote: &[u8],
    ) -> Result<(ClientConfig, ServerConfig, CertificateDer<'static>)> {
        ensure!((150..=1024).contains(&remote.len()) && remote != self.cert.as_ref());
        let pin = CertificateDer::from(remote.to_vec());
        let mut roots = RootCertStore::empty();
        roots.add(pin.clone())?;
        let roots = Arc::new(roots);
        let provider = iroh_relay::tls::default_provider();
        let clients =
            WebPkiClientVerifier::builder_with_provider(roots.clone(), provider.clone()).build()?;
        let mut server = ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(clients)
            .with_single_cert(vec![self.cert.clone()], self.key.clone_key().into())?;
        server.alpn_protocols = vec![QUICK.to_vec(), VIDEO.to_vec()];
        server.send_tls13_tickets = 0;
        let mut client = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_root_certificates(roots)
            .with_client_auth_cert(vec![self.cert], self.key.into())?;
        client.resumption = rustls::client::Resumption::disabled();
        Ok((client, server, pin))
    }
    pub fn pin(self, remote: &[u8]) -> Result<Auth> {
        let (mut client, server, pin) = self.configs(remote)?;
        client.alpn_protocols = vec![QUICK.to_vec()];
        let fast = TlsConnector::from(Arc::new(client.clone()));
        client.alpn_protocols = vec![VIDEO.to_vec()];
        Ok(Auth {
            accept: TlsAcceptor::from(Arc::new(server)),
            fast,
            video: TlsConnector::from(Arc::new(client)),
            pin,
        })
    }
}
#[derive(Clone)]
pub(super) struct Auth {
    accept: TlsAcceptor,
    fast: TlsConnector,
    video: TlsConnector,
    pin: CertificateDer<'static>,
}
fn tune(s: &TcpStream) -> Result<()> {
    s.set_nodelay(true)?;
    // Guard against leaving an unbounded old stream in the kernel on disconnect.
    // Some drivers reject non-default keepalive intervals. Heartbeats
    // still bound the session lifetime when this optimization is absent.
    let _ = socket2::SockRef::from(s).set_tcp_keepalive(
        &socket2::TcpKeepalive::new()
            .with_time(Duration::from_secs(6))
            .with_interval(Duration::from_secs(1)),
    );
    Ok(())
}
impl Auth {
    fn identify(&self, stream: &Tls) -> Result<bool> {
        let (_, s) = stream.get_ref();
        ensure!(
            s.peer_certificates()
                .is_some_and(|cs| cs.len() == 1 && cs[0] == self.pin)
        );
        match s.alpn_protocol() {
            Some(QUICK) => Ok(true),
            Some(VIDEO) => Ok(false),
            _ => bail!("TCP 通道不匹配"),
        }
    }
    async fn connect(&self, remote: SocketAddr, quick: bool, activity: &AtomicU32, index: usize) -> Result<Tls> {
        let s = connect_interface::connect_tcp(remote).await?;
        activity.fetch_or(1 << index, Ordering::Relaxed);
        self.connect_on(s,quick).await
    }
    pub(super) async fn simultaneous(&self, socket:TcpStream, client:bool, quick:bool)->Result<Tls>{
        if client {
            self.connect_on(socket,quick).await
        } else {
            let (observed,stream)=self.accept_one(socket).await?;
            ensure!(quick==observed);
            Ok(stream)
        }
    }
    async fn connect_on(&self,s:TcpStream,quick:bool)->Result<Tls>{
        tune(&s)?;
        let connector = if quick { &self.fast } else { &self.video };
        let mut stream: Tls = connector
            .connect(ServerName::try_from(NAME)?, s)
            .await?
            .into();
        ensure!(self.identify(&stream)? == quick);
        // The server only sends this after verifying our client certificate.
        ensure!(stream.read_u8().await? == 1);
        Ok(stream)
    }
    #[cfg(test)]
    pub async fn dial(&self, remote: SocketAddr) -> Result<Channels> {
        self.dial_observed(remote, Arc::default(), 0).await
    }
    pub async fn dial_observed(&self, remote: SocketAddr, activity: Arc<AtomicU32>, index: usize) -> Result<Channels> {
        let (quick, video) =
            tokio::try_join!(self.connect(remote, true, &activity, index), self.connect(remote, false, &activity, index))?;
        Ok(Channels { quick, video })
    }
    pub(super) async fn accept_one(&self, s: TcpStream) -> Result<(bool, Tls)> {
        tune(&s)?;
        let mut stream: Tls = self.accept.accept(s).await?.into();
        let quick = self.identify(&stream)?;
        stream.write_u8(1).await?;
        stream.flush().await?;
        Ok((quick, stream))
    }
    #[cfg(test)]
    pub async fn accept(&self, listener: TcpListener) -> Result<Channels> {
        self.accept_observed(listener, Arc::default(), 0).await
    }
    pub async fn accept_observed(&self, listener: TcpListener, activity: Arc<AtomicU32>, index: usize) -> Result<Channels> {
        let mut tasks = tokio::task::JoinSet::new();
        let (mut quick, mut video) = (None, None);
        let mut accepted = 0usize;
        while quick.is_none() || video.is_none() {
            tokio::select! {
                s=listener.accept(),if tasks.len()<4 && accepted<8=>{
                    let s=s?.0;
                    activity.fetch_or(1 << index, Ordering::Relaxed);
                    accepted+=1;
                    let auth=self.clone();
                    tasks.spawn(async move{ timeout(Duration::from_millis(950),auth.accept_one(s)).await });
                }
                value=tasks.join_next(),if !tasks.is_empty()=>{
                    if let Some(Ok(Ok(Ok((kind,stream)))))=value{
                        let slot=if kind{&mut quick}else{&mut video};
                        if slot.is_none(){*slot=Some(stream);}
                    }
                }
                else=>bail!("未能验证 TCP 连接")
            }
        }
        Ok(Channels {
            quick: quick.unwrap(),
            video: video.unwrap(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn wrong_call_on_either_end_cannot_enter_the_quick_channel() -> Result<()> {
        for wrong_listener in [true, false] {
            let a = Identity::new()?;
            let b = Identity::new()?;
            let other = Identity::new()?;
            let ca = a.cert.clone();
            let cb = b.cert.clone();
            let server = a.pin(if wrong_listener { &other.cert } else { &cb })?;
            let client = b.pin(if wrong_listener { &ca } else { &other.cert })?;
            let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
            let addr = listener.local_addr()?;
            let activity = AtomicU32::new(0);
            let (s, c) = timeout(Duration::from_secs(2), async {
                tokio::join!(
                    async { server.accept_one(listener.accept().await?.0).await },
                    client.connect(addr, true, &activity, 0)
                )
            })
            .await?;
            ensure!(s.is_err() && c.is_err());
        }
        let a = Identity::new()?;
        let own = a.cert.clone();
        ensure!(a.pin(&own).is_err());
        ensure!(Identity::new()?.pin(&[0; 1025]).is_err());
        Ok(())
    }
}
