

use crate::registry::Registry;
use anyhow::{Result, ensure};
use connect_link::{Id, MAX_PEERS, PAIR_BIND, PairTicket, Wire};
use std::{collections::BTreeMap, net::SocketAddr, sync::Mutex, time::Duration};
use tokio::{net::TcpStream, sync::oneshot, time::{Instant,timeout}};
use tokio_rustls::server::TlsStream;

struct Entry {
    peer: Id,
    round:[u8;32],
    addr: SocketAddr,
    answer: oneshot::Sender<SocketAddr>,
    started: Instant,
}
type Key = (Id,u8);
#[derive(Default)]
pub struct Board(Mutex<BTreeMap<Key,Entry>>);
const LIFE:Duration=Duration::from_millis(1600);
struct Pending<'a>(&'a Board,Key,[u8;32]);
impl Drop for Pending<'_>{
    fn drop(&mut self){
        let mut entries = self.0.0.lock().unwrap_or_else(|e|e.into_inner());
        if entries.get(&self.1).is_some_and(|e|e.round==self.2) { entries.remove(&self.1); }
    }
}
impl Board {
    async fn paired(&self, req:&PairTicket, addr:SocketAddr)->Result<SocketAddr>{
        let key=(req.id,req.lane);
        let (tx,rx)=oneshot::channel();
        {
            let mut entries=self.0.lock().unwrap_or_else(|e|e.into_inner());
            entries.retain(|_,e|e.started.elapsed()<LIFE && !e.answer.is_closed());
            let reverse=(req.peer,req.lane);
            if entries.get(&reverse).is_some_and(|e| e.peer==req.id && e.round==req.round){
                let found=entries.remove(&reverse).expect("locked pair");
                ensure!(found.answer.send(addr).is_ok());
                return Ok(found.addr)
            }
            ensure!(!entries.contains_key(&key) && entries.len()<MAX_PEERS*2);
            entries.insert(key,Entry{peer:req.peer,round:req.round,addr,answer:tx,started:Instant::now()});
        }
        let _pending=Pending(self,key,req.round);
        Ok(timeout(LIFE,rx).await??)
    }
    pub async fn meet(&self,tls:TlsStream<TcpStream>,registry:&Registry)->Result<()> {
        let addr=tls.get_ref().0.peer_addr()?;
        ensure!(addr.is_ipv4() && addr.port()>=1024);
        let binding=tls.get_ref().1.export_keying_material([0;32], PAIR_BIND, None)?;
        let mut wire=Wire::with_limit(tls,768);
        let req:PairTicket=timeout(Duration::from_secs(1),wire.recv()).await??;
        req.check(binding)?;
        ensure!(registry.allowed(req.id) && registry.allowed(req.peer));
        let other=self.paired(&req,addr).await?;
        ensure!(registry.allowed(req.id) && registry.allowed(req.peer));
        wire.send(&(addr.port(),other)).await?;


        let _=timeout(Duration::from_millis(1700),wire.bytes()).await;
        Ok(())
    }
}
