//! Optional, consent-bound local TCP. No discovery outside the paired
//! control connection. Private addresses are not accepted by public paths.
use super::super::Call;
use super::*;
use std::net::Ipv4Addr;
use tokio::net::TcpSocket;
#[path = "wifi_direct.rs"]
mod wifi;
pub(super) use wifi::Radio;

type Tag = [u8; 16];
type Direct = Option<(Arc<Link>, u32)>;
type Lane = (usize, Channels);

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) struct Intro {
    try_local: bool,
    radio: bool,
    gateway: Option<Tag>,
    managed: Option<Tag>,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Offer {
    ip: Ipv4Addr,
    port: u16,
    cert: Vec<u8>,
}
impl std::fmt::Debug for Intro {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("local capability")
    }
}
impl std::fmt::Debug for Offer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("local candidate")
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Segment {
    index: u32,
    ip: [u8; 4],
    gateway: [u8; 4],
    dhcp: [u8; 4],
    dns: [u8; 4],
    mac: [u8; 6],
    prefix: u8,
    pad: u8,
}
const _: () = assert!(std::mem::size_of::<Segment>() == 28);
unsafe extern "C" {
    fn cn_segment(item: *mut Segment) -> i32;
    fn cn_near_route(local: *const u8, peer: *const u8, gw: *const u8, index: u32) -> u32;
}
fn host_address(ip: Ipv4Addr) -> bool {
    let [a, b, _, d] = ip.octets();
    (ip.is_private() || (a == 100 && (64..=127).contains(&b)))
        && connect_link::private_ip(net::owner(), d) != Some(ip)
        && !matches!(d, 0 | 255)
}
fn proof(conn: &Connection, purpose: &[u8], data: &[u8]) -> Result<Tag> {
    let mut value = [0; 16];
    conn.export_keying_material(&mut value, purpose, data)
        .map_err(|_| anyhow::anyhow!("无法验证本次连接"))?;
    Ok(value)
}
impl Segment {
    fn physical() -> Option<Self> {
        let (ip, index) = net::physical().v4?;
        if !host_address(ip) || index == 0 {
            return None;
        }
        let mut seg = Self {
            index,
            ip: ip.octets(),
            ..Self::default()
        };
        (unsafe { cn_segment(&mut seg) } == 1).then_some(seg)
    }
    fn current(host: bool) -> Option<Self> {
        #[cfg(test)]
        {
            let qa = udp_pair::QA.load(Ordering::Acquire);
            return matches!(qa, 8 | 9).then_some(Self {
                ip: [127, 0, 0, if host { 1 } else { 2 }],
                prefix: 24,
                mac: [2, 0, 0, 1, 2, 3],
                ..Self::default()
            });
        }
        #[cfg(not(test))]
        {
            let _ = host;
            Self::physical()
        }
    }
    fn introduction(&self, conn: &Connection, intro: &mut Intro, host: bool) -> Result<()> {
        // Compare ephemeral tags, never broadcast infrastructure identifiers.
        // Multiple routed VLANs can share a router or a campus DHCP/DNS pair.
        // Distinct host/guest contexts prevent just reflecting the remote tag.
        if self.mac != [0; 6] && self.mac[0] & 1 == 0 {
            let mut gateway = [0u8; 11];
            gateway[0] = u8::from(host);
            gateway[1..7].copy_from_slice(&self.mac);
            gateway[7..].copy_from_slice(&self.gateway);
            intro.gateway = Some(proof(conn, b"EXPORTER-Connect-Local-Gateway-v1", &gateway)?);
        }
        if self.dhcp != self.gateway
            && self.dns != self.gateway
            && self.dhcp != self.dns
            && host_address(self.dhcp.into())
            && host_address(self.dns.into())
        {
            let mut pair = [0u8; 9];
            pair[0] = u8::from(host);
            pair[1..5].copy_from_slice(&self.dhcp);
            pair[5..].copy_from_slice(&self.dns);
            intro.managed = Some(proof(conn, b"EXPORTER-Connect-Local-Site-v1", &pair)?);
        }
        Ok(())
    }
    fn allows(&self, other: Ipv4Addr) -> bool {
        if !(8..=30).contains(&self.prefix)
            || !host_address(other)
            || [self.ip, self.gateway, self.dhcp, self.dns].contains(&other.octets())
        {
            return false;
        }
        let mask = u32::MAX << (32 - self.prefix);
        let address = u32::from(other);
        let base = u32::from_be_bytes(self.ip) & mask;
        address != base && address != (base | !mask)
    }
}
impl Intro {
    fn supports(&self) -> bool {
        self.gateway.is_some() || self.managed.is_some()
    }
    fn compatible(&self, peer: &Self) -> bool {
        self.try_local
            && peer.try_local
            && ((self.gateway.is_some() && self.gateway == peer.gateway)
                || (self.managed.is_some() && self.managed == peer.managed))
    }
}
#[derive(Clone, Copy)]
enum Path {
    Local(Segment),
    Wireless(wifi::Pair),
}
impl Path {
    fn local(self) -> Ipv4Addr {
        match self {
            Self::Local(s) => s.ip.into(),
            Self::Wireless(p) => p.local,
        }
    }
    fn route(self) -> Route {
        match self {
            Self::Local(_) => Route::LanTcp,
            Self::Wireless(_) => Route::WifiDirect,
        }
    }
    fn interface(self, other: Ipv4Addr) -> Option<u32> {
        let ip = self.local();
        if ip == other {
            return None;
        }
        #[cfg(test)]
        if ip.is_loopback() && other.is_loopback() {
            return match self {
                Self::Wireless(p) if p.remote != other => None,
                _ => Some(0),
            };
        }
        let mut gateway = [0u8; 4];
        let index = match self {
            Self::Local(s) => {
                if !s.allows(other) {
                    return None;
                }
                let now = Segment::physical()?;
                if s.index != now.index
                    || s.gateway != now.gateway
                    || s.ip != now.ip
                    || s.prefix != now.prefix
                    || s.mac != now.mac
                    || s.dhcp != now.dhcp
                    || s.dns != now.dns
                {
                    return None;
                }
                gateway = s.gateway;
                s.index
            }
            Self::Wireless(p) => {
                if other != p.remote || !ip.is_private() || !other.is_private() {
                    return None;
                }
                0
            }
        };
        let n = unsafe {
            cn_near_route(
                ip.octets().as_ptr(),
                other.octets().as_ptr(),
                gateway.as_ptr(),
                index,
            )
        };
        (n != 0).then_some(n)
    }
}
fn local_port(port: u16) -> bool {
    port >= 49152
}
async fn local_listener(local: Ipv4Addr) -> Option<TcpListener> {
    // The Windows dynamic range may be customized, including to 1024..15000.
    // Never expand the remote port policy or change the system-wide range.
    // Bind directly to a random high port on this one local interface.
    use std::hash::{BuildHasher, RandomState};
    let rng = RandomState::new();
    for i in 0..8u32 {
        let port = 49152 | (rng.hash_one(i) as u16 & 0x3fff);
        if let Ok(listener) = TcpListener::bind((local, port)).await {
            return Some(listener);
        }
    }
    None
}

async fn dial(
    auth: auth::Auth,
    local: Ipv4Addr,
    index: u32,
    remote: SocketAddr,
    tag: Tag,
    activity: Arc<AtomicU32>,
    slot: usize,
) -> Result<Lane> {
    ensure!(local_port(remote.port()));
    let connect = async |quick: bool| -> Result<Tls> {
        let s = TcpSocket::new_v4()?;
        if index != 0 {
            connect_interface::set_interface(&s, index, false)?;
        }
        s.bind((local, 0).into())?;
        let mut stream = s.connect(remote).await?;
        ensure!(stream.local_addr()?.ip() == local && stream.peer_addr()? == remote);
        // No data to an unrelated LAN service: a Connect listener must
        // first prove knowledge of this encrypted rendezvous.
        let mut challenge = [0; 16];
        stream.read_exact(&mut challenge).await?;
        ensure!(challenge == tag);
        activity.fetch_or(1 << slot, Ordering::Relaxed);
        auth.simultaneous(stream, true, quick).await
    };
    let (quick, video) = tokio::try_join!(connect(true), connect(false))?;
    Ok((slot, Channels { quick, video }))
}
async fn accept(
    auth: auth::Auth,
    listener: TcpListener,
    peer: Ipv4Addr,
    tag: Tag,
    activity: Arc<AtomicU32>,
    slot: usize,
) -> Result<Lane> {
    let mut lanes = [None, None];
    let mut work = tokio::task::JoinSet::new();
    let mut count = 0;
    while lanes.iter().any(Option::is_none) {
        tokio::select! {
            a=listener.accept(),if count<8 && work.len()<4=>{
                let (mut stream,addr)=a?;
                count+=1;
                if addr.ip()!=peer{continue;}
                activity.fetch_or(1<<slot,Ordering::Relaxed);
                let auth=auth.clone();
                work.spawn(async move{
                    stream.set_nodelay(true)?;
                    stream.write_all(&tag).await?;
                    auth.accept_one(stream).await
                });
            }
            a=work.join_next(),if !work.is_empty()=>{
                if let Some(Ok(Ok((quick,s))))=a{
                    lanes[usize::from(!quick)].get_or_insert(s);
                }
            }
            else=>bail!("本地握手未通过")
        }
    }
    let [Some(quick), Some(video)] = lanes else {
        unreachable!()
    };
    Ok((slot, Channels { quick, video }))
}

fn activity_mask(slots: &[Option<Channels>; 2]) -> u8 {
    (slots[0].is_some() as u8) | ((slots[1].is_some() as u8) << 1)
}

async fn connect(
    w: &mut Pipe,
    host: bool,
    path: Path,
    conn: &Connection,
    mut trace: Trace<'_>,
    radio: Option<Radio>,
) -> Result<Direct> {
    let id = auth::Identity::new().ok();
    let local = path.local();
    let listener = local_listener(local).await;
    #[cfg(test)]
    let listener = listener.filter(|_| udp_pair::QA.load(Ordering::Acquire) != 9 || host);
    let port = listener
        .as_ref()
        .and_then(|v| v.local_addr().ok())
        .map_or(0, |a| a.port());
    let offer = id.as_ref().map(|id| Offer {
        ip: local,
        port,
        cert: id.cert.to_vec(),
    });
    super::super::write(w, Signal::LocalOffer(offer)).await?;
    let Signal::LocalOffer(remote) = timeout(IO, super::super::read(w)).await?? else {
        bail!("本地链路协商未完成")
    };
    let (Some(id), Some(peer)) = (id, remote) else {
        trace.outcome("setup");
        return Ok(None);
    };
    let scope = path.interface(peer.ip);
    let auth = id.pin(&peer.cert).ok();
    trace.info.local = u8::from(port != 0);
    trace.info.peer = u8::from(local_port(peer.port));
    let valid = scope.is_some()
        && auth.is_some()
        && (peer.port == 0 || local_port(peer.port))
        && (listener.is_some() || peer.port != 0);
    if paths::exchange(w, u8::from(valid)).await? == 0 {
        trace.outcome(if port == 0 && peer.port == 0 {
            "no_listener"
        } else {
            "no_route"
        });
        return Ok(None);
    }
    let auth = auth.context("无法验证端点")?;
    let index = scope.context("本地网卡已改变")?;
    let kind = u8::from(radio.is_some());
    let tag = |listener: bool| {
        proof(
            conn,
            b"EXPORTER-Connect-Local-Listener-v1",
            &[kind, u8::from(listener)],
        )
    };
    let mut work = tokio::task::JoinSet::new();
    let activity = Arc::new(AtomicU32::new(0));
    if let Some(listener) = listener {
        work.spawn(accept(
            auth.clone(),
            listener,
            peer.ip,
            tag(host)?,
            activity.clone(),
            usize::from(!host),
        ));
    }
    if peer.port != 0 {
        work.spawn(dial(
            auth,
            local,
            index,
            (peer.ip, peer.port).into(),
            tag(!host)?,
            activity.clone(),
            usize::from(host),
        ));
    }
    let mut slots: [Option<Channels>; 2] = [None, None];
    let mut end = Instant::now() + Duration::from_millis(if radio.is_some() { 1500 } else { 820 });
    while let Ok(Some(value)) = timeout(
        end.saturating_duration_since(Instant::now()),
        work.join_next(),
    )
    .await
    {
        #[cfg(test)]
        if let Ok(Err(ref e)) = value {
            eprintln!("NATIVE local test error {e:#}");
        }
        if let Ok(Ok((i, ch))) = value {
            slots[i] = Some(ch);
            end = end.min(Instant::now() + Duration::from_millis(65));
        }
    }
    drop(work);
    trace.info.rx = activity.load(Ordering::Relaxed) as u8;
    trace.info.ready = activity_mask(&slots);
    let common = paths::exchange(w, trace.info.ready).await?;
    trace.info.common = common;
    if common == 0 {
        trace.outcome(if trace.info.ready != 0 {
            "unmatched"
        } else if trace.info.rx != 0 {
            "handshake"
        } else {
            "no_reply"
        });
        return Ok(None);
    }
    let mut pair = slots[common.trailing_zeros() as usize]
        .take()
        .context("本地通道不可用")?;
    drop(slots);
    let speed = timeout(Duration::from_millis(1900), pair.probe(host))
        .await
        .ok()
        .and_then(Result::ok);
    let healthy = speed.is_some_and(|(kbps, rtt)| (host || kbps >= 6000) && rtt < 130);
    if paths::exchange(w, u8::from(healthy)).await? == 0 {
        trace.outcome(if speed.is_none() {
            "test_failed"
        } else if healthy {
            "peer_test_failed"
        } else {
            "slow"
        });
        return Ok(None);
    }
    let (kbps, ms) = speed.context("本地测速未完成")?;
    let route = path.route();
    let link = Link::start_io(pair, host, None, ms, route, None);
    if let Some(owner) = radio {
        let mut hold = link.state.radio.lock().unwrap_or_else(|e| e.into_inner());
        if link.live() {
            *hold = Some(owner);
        }
    }
    trace.route(route);
    Ok(Some((link, kbps)))
}

// A missing adapter or refusal on either end cancels the other end's
// discovery immediately. The framed control reader is cancellation-safe.
async fn radio(w: &mut Pipe, host: bool, call: &Call, conn: &Connection) -> Result<Direct> {
    let mut trace = Trace::new(&call.events, "wifi");
    let token = proof(conn, b"EXPORTER-Connect-WiFi-Direct-v1", b"one-call")?;
    call.events.send(crate::model::Event::Finding(
        call.id,
        "正在寻找附近设备，请核对 Windows 配对提示",
    ));
    let ready = wifi::open(host, token);
    tokio::pin!(ready);
    let read = async |wire: &mut Pipe| -> Result<bool> {
        let Signal::Radio(v) = timeout(Duration::from_secs(33), super::super::read(wire)).await??
        else {
            bail!("无线协商未完成")
        };
        Ok(v)
    };
    let (ours, early) = tokio::select! {
        result=&mut ready=>(result,None),
        peer=read(w)=>{
            let ok=peer?;
            let result=if ok {ready.await}else{Err("peer_test_failed")};
            (result,Some(ok))
        }
    };
    super::super::write(w, Signal::Radio(ours.is_ok())).await?;
    let other = match early {
        Some(ok) => ok,
        None => read(w).await?,
    };
    trace.info.local = u8::from(ours.is_ok());
    trace.info.peer = u8::from(other);
    let (owner, pair) = match ours {
        Err(reason) => {
            trace.outcome(reason);
            return Ok(None);
        }
        Ok(_) if !other => {
            trace.outcome("peer_test_failed");
            return Ok(None);
        }
        Ok(value) => value,
    };
    connect(w, host, Path::Wireless(pair), conn, trace, Some(owner)).await
}

pub(crate) async fn establish(
    w: &mut Pipe,
    host: bool,
    call: &Call,
    conn: &Connection,
) -> Result<Direct> {
    let wanted = call.guard.nearby_requested.load(Ordering::Acquire);
    let agreed = call.guard.nearby_agreed.load(Ordering::Acquire);
    let state = net::path(conn).0;
    let mut intro = Intro {
        try_local: !state.direct() && !call.prefs.system_network,
        radio: wanted && agreed && state != Route::Lan,
        gateway: None,
        managed: None,
    };
    let segment = if intro.try_local {
        Segment::current(host)
    } else {
        None
    };
    let mut expected = intro;
    if let Some(segment) = segment {
        segment.introduction(conn, &mut intro, host)?;
        segment.introduction(conn, &mut expected, !host)?;
    }
    super::super::write(w, Signal::LocalIntro(intro)).await?;
    let Signal::LocalIntro(peer) = timeout(IO, super::super::read(w)).await?? else {
        bail!("内网协商未完成")
    };
    let stopped = call.guard.stopped();
    ensure!(!stopped, "连接已结束");
    if crate::rules::nearby_allowed(wanted, agreed, peer.radio, state == Route::Lan, stopped) {
        if let Some(link) = radio(w, host, call, conn).await? {
            return Ok(Some(link));
        }
        call.events.send(crate::model::Event::Finding(
            call.id,
            "附近连接未就绪，正在自动选择其他线路",
        ));
    } else if wanted {
        let mut trace = Trace::new(&call.events, "wifi");
        trace.info.local = u8::from(intro.radio);
        trace.info.peer = u8::from(peer.radio);
        trace.outcome(if state == Route::Lan {
            "peer_direct"
        } else {
            "declined"
        });
    }
    let mut trace = Trace::new(&call.events, "local");
    trace.info.local = u8::from(intro.supports());
    trace.info.peer = u8::from(peer.supports());
    if !expected.compatible(&peer) {
        trace.outcome(if !intro.try_local || !peer.try_local {
            "superseded"
        } else if !intro.supports() {
            "no_local"
        } else if !peer.supports() {
            "no_peer"
        } else {
            "different"
        });
        return Ok(None);
    }
    call.events
        .send(crate::model::Event::Finding(call.id, "正在验证内网直连"));
    let path = Path::Local(segment.context("本地网络已改变")?);
    connect(w, host, path, conn, trace, None).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unrelated_networks_or_absent_evidence_never_match() {
        let mut a = Intro {
            try_local: true,
            radio: false,
            gateway: None,
            managed: None,
        };
        let mut b = a;
        assert!(!a.compatible(&b));
        a.gateway = Some([4; 16]);
        b.gateway = Some([6; 16]);
        assert!(!a.compatible(&b));
        b.managed = a.gateway;
        assert!(!a.compatible(&b));
        a.managed = Some([4; 16]);
        assert!(a.compatible(&b));
        a.try_local = false;
        assert!(!a.compatible(&b));
        b.gateway = a.gateway;
        assert!(!a.compatible(&b));
        a.try_local = true;
        a.managed = None;
        assert!(a.compatible(&b));
    }
    #[test]
    fn local_only_ephemeral_routes() {
        let seg = Segment {
            ip: [10, 22, 1, 31],
            gateway: [10, 22, 1, 1],
            dns: [10, 22, 1, 2],
            dhcp: [10, 22, 2, 3],
            prefix: 26,
            ..Default::default()
        };
        assert!(seg.allows([10, 22, 1, 27].into()));
        assert!(!seg.allows(connect_link::private_ip(net::owner(), 33).unwrap()));
        for ip in [
            [10, 22, 1, 0],
            [10, 22, 1, 63],
            [10, 22, 1, 1],
            [10, 22, 1, 2],
            [10, 22, 2, 3],
            [10, 22, 1, 31],
            [198, 18, 1, 1],
            [172, 32, 0, 1],
            [127, 0, 0, 1],
            [169, 254, 1, 23],
            [224, 1, 3, 4],
        ] {
            assert!(!seg.allows(ip.into()));
        }
        assert!(!local_port(443) && !local_port(49151) && local_port(49152) && local_port(65535));
        let wifi = Path::Wireless(wifi::Pair {
            local: [127, 0, 0, 1].into(),
            remote: [127, 0, 0, 2].into(),
        });
        assert_eq!(wifi.interface([127, 0, 0, 3].into()), None);
    }
    #[test]
    #[ignore = "Read only, selected local physical adapter. No traffic or addresses logged."]
    fn local_profile() {
        let seg = Segment::physical();
        eprintln!(
            "NATIVE local profile available={} gateway={} managed={}",
            seg.is_some(),
            seg.is_some_and(|v| v.mac != [0; 6]),
            seg.is_some_and(|v| v.dhcp != [0; 4] && v.dhcp != v.gateway)
        );
        if let Some(s) = seg {
            assert!(s.index != 0 && !s.allows(s.ip.into()) && !s.allows(s.gateway.into()));
        }
    }
}
