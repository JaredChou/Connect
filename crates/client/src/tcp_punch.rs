//! Simultaneous TCP open between a consenting pair. Both contacts are
//! outbound. No listener, incoming firewall exception or guessed port.
use super::*;
use connect_link::{OpenCheck, PAIR_BIND, PairTicket, RENDEZVOUS, Wire};
use iroh::SecretKey;
use rustls::{ClientConfig, RootCertStore, pki_types::{CertificateDer, ServerName}};
use tokio::net::TcpSocket;
use std::future::Future;
use tokio_rustls::{TlsConnector,client::TlsStream};

type Direct = Option<(Arc<Link>, u32)>;
pub(crate) struct Trial {
    start: Instant,
    status: OpenCheck,
    channels: Option<Channels>,
}

struct Ready {
    // Keep the original mapping alive at least until the peer SYN is sent.
    _contact: Wire<TlsStream<TcpStream>>,
    socket: TcpSocket,
    remote: SocketAddr,
}

fn source() -> Result<SocketAddr> {
    #[cfg(test)]
    return Ok(([127,0,0,1],0).into());
    #[cfg(not(test))]
    {
        let ip=connect_interface::selected().v4.or_else(||net::physical().v4)
            .context("no current IPv4 interface")?.0;
        ensure!(!ip.is_unspecified() && !ip.is_loopback() && !ip.is_link_local() && !ip.is_multicast());
        Ok((ip,0).into())
    }
}

fn bound(local:SocketAddr)->Result<TcpSocket>{
    ensure!(local.is_ipv4() && !local.ip().is_unspecified());
    let socket=TcpSocket::new_v4()?;
    // Both sockets bind the same specific local address. Only the first
    // asks for an ephemeral port. Neither is ever converted to a listener.
    socket.set_reuseaddr(true)?;
    socket.bind(local)?;
    Ok(socket)
}

async fn contact(key:&SecretKey, peer:connect_link::Id, round:[u8;32], lane:u8, progress:&mut OpenCheck)->Result<Ready>{
    #[cfg(not(test))]
    ensure!(net::TCP_RENDEZVOUS.load(std::sync::atomic::Ordering::Relaxed),"node rendezvous disabled");
    #[cfg(test)]
    let (node,cert)={
        let site=net::isolated::SITE.get().context("isolated node required")?;
        ensure!(site.addr.ip().is_loopback());
        (site.addr,site.cert.as_slice())
    };
    #[cfg(not(test))]
    let (node,cert)=(net::address(),net::certificate());
    let socket=bound(source()?)?.connect(node).await?;
    socket.set_nodelay(true)?;
    let local=socket.local_addr()?;
    let mut roots=RootCertStore::empty();
    roots.add(CertificateDer::from(cert.to_vec()))?;
    let mut cfg=ClientConfig::builder_with_provider(iroh_relay::tls::default_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?.with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols=vec![RENDEZVOUS.to_vec()];
    let tls=TlsConnector::from(Arc::new(cfg)).connect(ServerName::IpAddress(node.ip().into()),socket).await?;
    let session=tls.get_ref().1;
    ensure!(session.alpn_protocol()==Some(RENDEZVOUS)
        && session.peer_certificates().and_then(|c|c.first()).is_some_and(|pin|pin.as_ref()==cert));
    let binding=session.export_keying_material([0;32],PAIR_BIND,None)?;
    let mut wire=Wire::with_limit(tls,768);
    wire.send(&PairTicket::new(key,peer,round,lane,binding)).await?;
    let (observed, remote):(u16,SocketAddr)=wire.recv().await?;
    ensure!(paths::eligible(remote,false) && remote!=node && remote!=local);
    #[cfg(test)]
    ensure!(remote.ip().is_loopback());
    progress.matched=1<<lane;
    if observed!=local.port(){progress.changed_port=1<<lane;}
    let socket=bound(local)?;
    progress.bound=1<<lane;
    Ok(Ready{_contact:wire,socket,remote})
}

async fn open(ready:Ready,auth:&auth::Auth,dial:bool,lane:u8,status:&mut OpenCheck)->Result<Tls>{
    let peer=ready.socket.connect(ready.remote).await?;
    status.connected=1<<lane;
    let tls=auth.simultaneous(peer,dial,lane==0).await?;
    status.verified=1<<lane;
    Ok(tls)
}

async fn paired(key:&SecretKey,conn:&Connection,first:&mut OpenCheck,second:&mut OpenCheck)->Result<Channels>{
    let peer=conn.remote_id();
    let client=key.public()<peer;
    ensure!(key.public()!=peer);
    let mut round=[0u8;32];
    conn.export_keying_material(&mut round,b"EXPORTER-Connect-Direct-TCP-v1",b"match")
        .map_err(|_|anyhow::anyhow!("pair unavailable"))?;
    let identity=auth::Identity::new()?;
    let pin=identity.cert.to_vec();
    let prepare=async {
        let (one,two)=tokio::join!(
            contact(key,peer,round,0,first),
            contact(key,peer,round,1,second)
        );
        Ok::<_,anyhow::Error>((one?,two?))
    };
    let exchange=async {
        let (tx,rx)=if client {conn.open_bi().await?} else {conn.accept_bi().await?};
        tx.set_priority(5)?;
        let mut pair=Wire::with_limit(tokio::io::join(rx,tx),1024);
        pair.send_bytes(pin.into()).await?;
        let cert=pair.bytes().await?;
        let verifier=identity.pin(&cert)?;
        Ok::<_,anyhow::Error>((verifier,pair))
    };
    let ((a,b),(auth,mut clock))=tokio::try_join!(prepare,exchange)?;
    // Both have now bound their outgoing sockets before either can dial.
    clock.send_bytes(Bytes::from_static(&[1])).await?;
    ensure!(clock.bytes().await?.as_ref()==[1]);
    let (quick,video)=tokio::join!(
        open(a,&auth,client,0,first),
        open(b,&auth,client,1,second)
    );
    Ok(Channels{quick:quick?,video:video?})
}

async fn run(key:&SecretKey,conn:&Connection)->Trial{
    let start=Instant::now();
    let (mut a,mut b)=(OpenCheck::default(),OpenCheck::default());
    let result=timeout(Duration::from_millis(2450),paired(key,conn,&mut a,&mut b)).await;
    #[cfg(test)]
    if !matches!(&result,Ok(Ok(_))) {
        eprintln!("Simultaneous TCP error={:?} first={a:?} second={b:?}",result.as_ref().map(|x|x.as_ref().err()));
    }
    let status=OpenCheck{
        matched:a.matched|b.matched,
        bound:a.bound|b.bound,
        connected:a.connected|b.connected,
        verified:a.verified|b.verified,
        changed_port:a.changed_port|b.changed_port,
        echo_ms:None,
    };
    Trial{start,status,channels:result.ok().and_then(Result::ok)}
}

pub(crate) async fn parallel(udp:impl Future<Output=Result<Direct>>,key:&SecretKey,conn:&Connection)
    ->Result<(Direct,Option<Trial>)>{
    let sim=run(key,conn);
    tokio::pin!(udp,sim);
    tokio::select! {
        value=&mut udp=>{
            let udp=value?;
            if udp.is_some(){return Ok((udp,None));}
            Ok((None,Some(sim.await)))
        }
        trial=&mut sim=>{
            let udp=udp.await?;
            let fallback=udp.is_none().then_some(trial);
            Ok((udp,fallback))
        }
    }
}

impl Trial {
    pub(crate) async fn commit(mut self,w:&mut Pipe,host:bool,guard:&Guard,conn:&Connection,events:&crate::model::Events)->Result<Direct>{
        let mut trace=Trace::new(events,"sim");
        trace.since=self.start;
        let s=self.status;
        trace.info.local=s.bound;
        trace.info.peer=s.matched;
        trace.info.rx=s.connected;
        trace.info.ready=s.verified;
        let use_tcp=self.channels.is_some() && !guard.stopped() && !net::path(conn).0.udp_direct();
        // Both votes use the control pipe. A local zero cannot win the mask
        // intersection, so release both TCP lanes before waiting for the peer.
        if !use_tcp { self.channels=None; }
        let mask=paths::exchange(w,if use_tcp {3}else{0}).await?;
        trace.info.common=mask;
        if mask!=3 {
            trace.outcome(if s.matched!=3 {"unpaired"} else if s.bound!=3 {"bind"} else if s.connected!=3 {"no_reply"} else if s.verified!=3 {"handshake"} else if !use_tcp {"superseded"} else {"unmatched"});
            return Ok(None)
        }
        let pair=self.channels.as_mut().context("missing simultaneous TCP")?;
        let measured=timeout(Duration::from_millis(1850),pair.probe(host)).await.ok().and_then(Result::ok);
        let accept=measured.is_some() && !guard.stopped();
        if !accept { self.channels=None; }
        if paths::exchange(w,u8::from(accept)).await? ==0 {
            trace.outcome(if measured.is_some() {"peer_test_failed"}else{"test_failed"});
            return Ok(None)
        }
        let (kbps,rtt)=measured.context("missing TCP speed")?;
        let pair=self.channels.context("missing simultaneous TCP")?;
        trace.route(Route::Tcp);
        Ok(Some((Link::start(pair,host,None,rtt),kbps)))
    }
}

/// A scheduled test uses only an echo on each authenticated socket.
/// No session, media pipeline, port mapping or remote input is created.
pub(crate) async fn check(key:&SecretKey,conn:&Connection)->OpenCheck{
    let mut trial=run(key,conn).await;
    if let Some(mut pair)=trial.channels {
        let start=Instant::now();
        let echo=async {
            for (s,tag) in [(&mut pair.quick,1),(&mut pair.video,2)]{
                s.write_u8(tag).await?;
                s.flush().await?;
                ensure!(s.read_u8().await?==tag);
            }
            Ok::<_,anyhow::Error>(())
        };
        if matches!(timeout(Duration::from_millis(900),echo).await,Ok(Ok(()))){
            trial.status.echo_ms=Some(start.elapsed().as_millis().clamp(1,900) as u32);
        }
    }
    trial.status
}
