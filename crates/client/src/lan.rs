//! A separate authenticated IP tunnel. Granting screen access never grants IP
//! access, and a LAN-only connection never creates any capture or input worker.
#[path = "lan/adapter.rs"]
pub mod adapter;
#[path = "lan/icmp.rs"]
mod icmp;
#[path = "lan/mesh.rs"]
mod mesh;
use crate::{
    model::{Event, Events},
    net::{self, Route},
    rules,
};
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use connect_link::{Device, Id, NETWORK, Wire};
use iroh::{Endpoint, endpoint::Connection};
pub use mesh::Mesh;
#[cfg_attr(feature = "diagnostics", allow(unused_imports))]
pub use mesh::{MeshDiag, MeshState};
use std::{
    net::Ipv4Addr,
    time::{Duration, Instant},
};
use tokio::{
    sync::watch,
    time::{MissedTickBehavior, interval, timeout},
};
pub const MTU: usize = 1100;
const WAIT: Duration = Duration::from_secs(65);
const IO: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pair {
    pub local: Ipv4Addr,
    pub other: Ipv4Addr,
}
impl Pair {
    pub fn reverse(self) -> Self {
        Self {
            local: self.other,
            other: self.local,
        }
    }
    pub fn encode(self) -> [u8; 8] {
        let mut addr = [0; 8];
        addr[..4].copy_from_slice(&self.local.octets());
        addr[4..].copy_from_slice(&self.other.octets());
        addr
    }
    pub fn decode(buf: &[u8], owner: Id) -> Result<Self> {
        ensure!(buf.len() == 8 && buf[3] != buf[7]);
        let pair = Self {
            local: connect_link::private_ip(owner, buf[3]).context("无效的本机虚拟 IP")?,
            other: connect_link::private_ip(owner, buf[7]).context("无效的对端虚拟 IP")?,
        };
        ensure!(pair.encode() == buf, "未分配的虚拟 IP");
        Ok(pair)
    }
    fn accepts(self, b: &[u8], reserved: Option<(u16, bool)>) -> bool {
        self.valid_packet(b, reserved, true, true)
    }
    fn valid_packet(
        self,
        b: &[u8],
        reserved: Option<(u16, bool)>,
        authenticated: bool,
        agreed: bool,
    ) -> bool {
        if !(20..=MTU).contains(&b.len())
            || b[0] != 0x45
            || usize::from(u16::from_be_bytes([b[2], b[3]])) != b.len()
        {
            return false;
        }
        let protocol = b[9];
        if !matches!(protocol, 1 | 6 | 17) {
            return false;
        }
        let fragment = u16::from_be_bytes([b[6], b[7]]);
        if fragment & 0x8000 != 0 {
            return false;
        }
        let first = fragment & 0x1fff == 0;
        if first && b.len() < if protocol == 6 { 40 } else { 28 } {
            return false;
        }
        let loopback = if protocol == 17 && first {
            // Do not advertise the tunnel to itself through iroh's path probes.
            reserved.is_some_and(|(port, out)| {
                let i = if out { 20 } else { 22 };
                u16::from_be_bytes([b[i], b[i + 1]]) == port
            })
        } else {
            false
        };
        let source = u32::from_be_bytes(b[12..16].try_into().unwrap());
        let dest = u32::from_be_bytes(b[16..20].try_into().unwrap());
        rules::tunnel_allowed(
            authenticated,
            agreed,
            source,
            dest,
            self.local.into(),
            self.other.into(),
            loopback,
        )
    }
}
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Decision {
    Pending,
    Accept,
    Stop,
}
#[derive(Debug, Clone)]
pub struct Link {
    pub id: u64,
    pub(crate) missed_end: std::sync::Arc<crate::model::MissedEnd>,
    pub device: Device,
    pub ips: Pair,
    pub incoming: bool,
    pub decision: watch::Sender<Decision>,
}
impl Link {
    pub fn accept(&self) {
        self.decision.send_if_modified(|d| {
            if *d == Decision::Pending {
                *d = Decision::Accept;
                true
            } else {
                false
            }
        });
    }
    pub fn stop(&self) {
        self.decision.send_replace(Decision::Stop);
    }
    pub fn active(&self) -> bool {
        *self.decision.borrow() == Decision::Accept
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Await,
    Adapter,
    Up(Route, u32),
}
pub struct Network {
    pub link: Link,
    pub stage: Stage,
}
pub struct Task {
    pub link: Link,
    pub job: tokio::task::JoinHandle<()>,
}
impl Drop for Task {
    fn drop(&mut self) {
        self.link.stop();
    }
}
pub fn start(
    id: u64,
    ep: Endpoint,
    peer: Device,
    pair: Pair,
    accepted: Option<Connection>,
    events: Events,
) -> Task {
    let incoming = accepted.is_some();
    let (decision, mut stopped) = watch::channel(if incoming {
        Decision::Pending
    } else {
        Decision::Accept
    });
    let link = Link {
        id,
        missed_end: Default::default(),
        device: peer,
        ips: pair,
        incoming,
        decision,
    };
    let handle = link.clone();
    let job = tokio::spawn(async move {
        let result = tokio::select! {
            biased;
            _=stopped.wait_for(|v|*v==Decision::Stop)=>Ok("已断开虚拟局域网"),
            r=negotiate(&ep,&handle,accepted,&events)=>r,
        };
        handle.stop();
        let msg = match result {
            Ok(s) => s.to_string(),
            Err(e) => {
                #[cfg(test)]
                eprintln!("LAN: {e:#}");
                let s = e.to_string();
                if s.chars()
                    .next()
                    .is_some_and(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch))
                {
                    s
                } else {
                    "局域网连接已断开".into()
                }
            }
        };
        events.finish(Event::LanEnd(id, msg), &handle.missed_end);
    });
    Task { link, job }
}
async fn negotiate(
    ep: &Endpoint,
    link: &Link,
    accepted: Option<Connection>,
    events: &Events,
) -> Result<&'static str> {
    let id = link.id;
    let ips = link.ips;
    let conn = match accepted {
        None => {
            events.transition(Event::LanOffer(link.clone())).await?;
            net::dial_protocol(ep, link.device.id, NETWORK)
                .await
                .context("无法联系对方")?
        }
        Some(conn) => conn,
    };
    ensure!(conn.remote_id() == link.device.id && conn.alpn() == NETWORK);
    let path_started = std::time::Instant::now();
    let (send, recv) = if link.incoming {
        timeout(IO, conn.accept_bi()).await??
    } else {
        timeout(IO, conn.open_bi()).await??
    };
    let mut ctrl = Wire::with_limit(tokio::io::join(recv, send), 16);
    if link.incoming {
        ensure!(timeout(IO, ctrl.bytes()).await??.as_ref() == ips.reverse().encode());
        events.transition(Event::LanOffer(link.clone())).await?;
        let mut consent = link.decision.subscribe();
        tokio::select! {
            status=timeout(WAIT,consent.wait_for(|v|*v!=Decision::Pending))=>{ensure!(*status.context("请求已超时")??==Decision::Accept);}
            _=ctrl.bytes()=>return Ok("对方已取消组网"),
        }
        ctrl.send_bytes(Bytes::copy_from_slice(&ips.encode()))
            .await?;
    } else {
        ctrl.send_bytes(Bytes::copy_from_slice(&ips.encode()))
            .await?;
        let response = timeout(WAIT, ctrl.bytes())
            .await
            .context("请求已超时")?
            .context("对方未接受组网")?;
        ensure!(
            response.as_ref() == ips.reverse().encode(),
            "对方虚拟地址不一致"
        );
    }
    ensure!(link.active());
    let _ = net::prefer_direct(
        &conn,
        Duration::from_millis(2400).saturating_sub(path_started.elapsed()),
    )
    .await;
    ensure!(
        conn.max_datagram_size().unwrap_or(0) >= MTU,
        "当前路径无法容纳虚拟网络数据包"
    );
    events.send(Event::LanStage(id, Stage::Adapter));
    let mut adapter = tokio::select! {
        r=timeout(WAIT,adapter::Local::open(ips))=>r.context("等待网卡授权超时")??,
        _=conn.closed()=>return Ok("对方已取消组网"),
    };
    ctrl.send_bytes(Bytes::from_static(b"ready")).await?;
    ensure!(
        timeout(WAIT, ctrl.bytes())
            .await
            .context("等待对方网卡超时")??
            .as_ref()
            == b"ready"
    );
    let port = ep
        .bound_sockets()
        .iter()
        .find(|s| s.is_ipv4())
        .map(|s| s.port());
    tokio::select! {
        _=ctrl.bytes()=>Ok("对方已结束组网"),
        r=forward(&conn,link,&mut adapter.stream,port,events)=>{r?;Ok("已断开虚拟局域网")}
    }
}
pub(crate) async fn forward<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    conn: &Connection,
    link: &Link,
    device: &mut Wire<T>,
    port: Option<u16>,
    events: &Events,
) -> Result<()> {
    let mut tick = interval(Duration::from_secs(2));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut next = Instant::now();
    let mut prev = None;
    let mut path = net::path(conn);
    let authenticated = conn.remote_id() == link.device.id && conn.alpn() == NETWORK;
    let mut echo = icmp::Echo::default();
    ensure!(authenticated);
    while link.active() {
        tokio::select! {
            b=device.bytes()=>{
                let b=b?;
                if !link.ips.valid_packet(&b,port.map(|p|(p,true)),authenticated,link.active()){continue}
                // The fallback path is shared with the private server, not a bulk transit service.
                if !path.0.direct(){
                    let wait=next.saturating_duration_since(Instant::now());
                    if wait>=Duration::from_millis(1){tokio::time::sleep(wait).await;}
                    next=next.max(Instant::now())+Duration::from_micros(b.len()as u64*8/16);
                }
                if !link.active(){break}
                conn.send_datagram_wait(b).await?;
            }
            b=conn.read_datagram()=>{
                let b=b?;
                if !link.active(){break}
                match echo.inbound_with_policy(
                    link.ips.reverse(), &b, port.map(|p| (p, false)), authenticated, link.active(),
                ) {
                    Some(icmp::Disposition::Windows)=>timeout(IO,device.send_bytes(b)).await??,
                    Some(icmp::Disposition::Reply(reply))=>conn.send_datagram(reply)?,
                    None=>{}
                }
            }
            _=tick.tick()=>{
                path=net::path(conn);
                if conn.max_datagram_size().unwrap_or(0)<MTU{bail!("网络已改变，请重新组网")}
                if prev!=Some(path){prev=Some(path);events.send(Event::LanStage(link.id,Stage::Up(path.0,path.1)));}
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn address_and_packet_checks() {
        let owner = net::owner();
        let a = connect_link::private_ip(owner, 2).unwrap();
        let b = connect_link::private_ip(owner, 3).unwrap();
        let pair = Pair { local: a, other: b };
        assert!(Pair::decode(&pair.encode(), owner).is_ok());
        let mut bad = pair.encode();
        bad[0] = 192;
        assert!(Pair::decode(&bad, owner).is_err());
        bad = pair.encode();
        bad[7] = 2;
        assert!(Pair::decode(&bad, owner).is_err());
        let mut udp = [0; 40];
        udp[0] = 69;
        udp[3] = 40;
        udp[9] = 17;
        udp[12..20].copy_from_slice(&pair.encode());
        udp[20..22].copy_from_slice(&31548u16.to_be_bytes());
        assert!(pair.accepts(&udp, None));
        assert!(!pair.valid_packet(&udp, None, true, false));
        assert!(!pair.valid_packet(&udp, None, false, true));
        assert!(!pair.accepts(&udp, Some((31548, true))));
        assert!(!pair.reverse().accepts(&udp, None));
        for i in 0..udp.len() {
            assert!(!pair.accepts(&udp[..i], None));
        }
        for i in 12..20 {
            udp[i] ^= 1;
            assert!(!pair.accepts(&udp, None));
            udp[i] ^= 1;
        }
        udp[9] = 47;
        assert!(!pair.accepts(&udp, None));
    }
}
