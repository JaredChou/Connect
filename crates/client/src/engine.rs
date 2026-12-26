use crate::{
    install::{Download, Staged, UpdateFailure, UpdateStage},
    lan,
    media::Source,
    model::*,
    net,
    peer_latency::Probes,
    session::{Call, Start},
};
use anyhow::{Context, Result, ensure};
use connect_link::{
    Device, Id, NodePolicy, Notice, PolicyResult, Request, Roster, SignedUpdate, directory::Channel,
};
use iroh::{Endpoint, SecretKey, Watcher as _, endpoint::Connection};
use std::{
    future::pending,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use tokio::{
    sync::mpsc,
    task::{JoinHandle, JoinSet},
    time::{MissedTickBehavior, interval, timeout},
};

// One service per client. The Windows callbacks keep no pointer to the
// service, its runtime, or the transient MIB rows owned by the OS.
mod network_changes {
    use std::{
        ffi::c_void,
        ptr::{null, null_mut},
    };
    use windows_sys::Win32::{
        Foundation::HANDLE,
        NetworkManagement::IpHelper::{
            CancelMibChangeNotify2, MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE,
            MIB_UNICASTIPADDRESS_ROW, NotifyIpInterfaceChange, NotifyUnicastIpAddressChange,
        },
        Networking::WinSock::AF_UNSPEC,
    };

    pub(super) static CHANGED: tokio::sync::Notify = tokio::sync::Notify::const_new();
    unsafe extern "system" fn changed<T>(_: *const c_void, _: *const T, _: MIB_NOTIFICATION_TYPE) {
        CHANGED.notify_one();
    }
    pub(super) struct Watch([HANDLE; 2]);
    impl Watch {
        pub(super) fn open() -> Self {
            let mut handles = [null_mut(); 2];
            // A failed registration leaves a null handle. The ordinary
            // heartbeat still checks the preferred physical interface.
            unsafe {
                NotifyIpInterfaceChange(
                    AF_UNSPEC,
                    Some(changed::<MIB_IPINTERFACE_ROW>),
                    null(),
                    false,
                    &mut handles[0],
                );
                NotifyUnicastIpAddressChange(
                    AF_UNSPEC,
                    Some(changed::<MIB_UNICASTIPADDRESS_ROW>),
                    null(),
                    false,
                    &mut handles[1],
                );
            }
            Self(handles)
        }
    }
    impl Drop for Watch {
        fn drop(&mut self) {
            for handle in self.0 {
                if !handle.is_null() {
                    // Deregister on the service thread, never in a callback.
                    unsafe {
                        CancelMibChangeNotify2(handle);
                    }
                }
            }
        }
    }
    #[tokio::test]
    async fn receives_and_unregisters_network_notifications() {
        let watch = Watch::open();
        assert!(watch.0.iter().all(|handle| !handle.is_null()));
        // Exercise both callbacks without changing any Windows addresses.
        unsafe {
            changed::<MIB_IPINTERFACE_ROW>(null(), null(), 0);
            changed::<MIB_UNICASTIPADDRESS_ROW>(null(), null(), 0);
        }
        tokio::time::timeout(std::time::Duration::from_secs(1), CHANGED.notified())
            .await
            .expect("missing network event");
        drop(watch);
    }
}
const NETWORK_SETTLE: Duration = Duration::from_millis(320);

fn published_v6(addr: &std::net::SocketAddr) -> bool {
    matches!(addr, std::net::SocketAddr::V6(a) if (a.ip().segments()[0] & 0xe000) == 0x2000)
}

pub struct Background {
    tx: mpsc::Sender<Command>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    join: Option<thread::JoinHandle<()>>,
}
impl Background {
    #[cfg(test)]
    pub fn capture_commands() -> (Self, mpsc::Receiver<Command>) {
        let (tx, commands) = mpsc::channel(4);
        (
            Self {
                tx,
                stop: None,
                join: None,
            },
            commands,
        )
    }
    pub fn open(key: SecretKey, events: Events) -> Result<Self> {
        let (tx, commands) = mpsc::channel(48);
        let (stop, finished) = tokio::sync::oneshot::channel();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(6)
            .thread_name("Connect network")
            .enable_all()
            .build()?;
        let join = thread::Builder::new()
            .name("Connect service".into())
            .spawn(move || {
                runtime.block_on(Service::new(key, events, commands).run(finished));
                runtime.shutdown_timeout(Duration::from_millis(1200));
            })?;
        Ok(Self {
            tx,
            stop: Some(stop),
            join: Some(join),
        })
    }
    pub fn send(&self, cmd: Command) -> bool {
        self.tx.try_send(cmd).is_ok()
    }
}
impl Drop for Background {
    fn drop(&mut self) {
        if let Some(cancel) = self.stop.take() {
            let _ = cancel.send(());
        }
        if let Some(join) = self.join.take() {
            let start = Instant::now();
            while !join.is_finished() && start.elapsed() < Duration::from_millis(1300) {
                thread::sleep(Duration::from_millis(25));
            }
            if join.is_finished() {
                let _ = join.join();
            }
        }
    }
}
struct Running {
    guard: Arc<Guard>,
    peer: Id,
    task: JoinHandle<()>,
}
impl Drop for Running {
    fn drop(&mut self) {
        self.guard.stop();
    }
}
struct Service {
    key: SecretKey,
    prefs: Prefs,
    roster: Roster,
    policy_tickets: std::collections::VecDeque<u64>,
    cached_release: Option<SignedUpdate>,
    node_offer: Option<SignedUpdate>,
    events: Events,
    commands: mpsc::Receiver<Command>,
    ep: Option<Endpoint>,
    incoming: JoinSet<Option<Connection>>,
    active: Option<Running>,
    tunnel: Option<lan::Task>,
    mesh: Option<lan::Mesh>,
    probes: Probes,
    checks: crate::path_check::Checks,
    serial: u64,
    exit: bool,
    blocked: bool,
    last_request: Option<Instant>,
    last_manual: Option<Instant>,
    failed_plan: Option<(connect_interface::Preference, Instant)>,
    network_label: &'static str,
    reachability: Option<(bool, bool, bool)>,
}
impl Service {
    fn new(key: SecretKey, events: Events, commands: mpsc::Receiver<Command>) -> Self {
        Self {
            key,
            events,
            commands,
            prefs: Default::default(),
            roster: Default::default(),
            policy_tickets: Default::default(),
            cached_release: None,
            node_offer: None,
            ep: None,
            incoming: JoinSet::new(),
            active: None,
            tunnel: None,
            mesh: None,
            probes: Probes::default(),
            checks: Default::default(),
            serial: 0,
            exit: false,
            blocked: false,
            last_request: None,
            last_manual: None,
            failed_plan: None,
            network_label: "",
            reachability: None,
        }
    }
    fn alert(&self, s: &str) {
        self.events.send(Event::Alert(s.into()));
    }
    fn busy(&mut self) -> bool {
        if self
            .active
            .as_ref()
            .is_some_and(|r| r.task.is_finished())
        {
            self.active = None;
        }
        self.active.is_some()
    }
    fn network_busy(&self) -> bool {
        self.tunnel.is_some() || self.mesh.as_ref().is_some_and(lan::Mesh::busy)
    }
    fn set_preferences(&mut self, prefs: Prefs) {
        if !self.prefs.auto_lan && prefs.auto_lan {
            lan::adapter::retry_authorization();
        }
        if self.prefs.system_network != prefs.system_network {
            self.failed_plan = None;
        }
        self.prefs = prefs;
    }
    fn can_rebind(&mut self) -> bool {
        // An always-on mesh is automatically recreated on the new interface.
        // A stream or a legacy manually negotiated link must stay in place.
        !self.busy() && self.tunnel.is_none()
    }
    fn needs_rebind(&mut self) -> bool {
        self.can_rebind() && self.preferred() != connect_interface::selected()
    }
    fn disconnect_peers(&mut self) {
        self.checks.cancel();
        self.probes.clear();
        self.mesh = None;
        self.incoming = JoinSet::new();
        self.reachability = None;
    }
    fn sync_peers(&mut self) {
        self.checks.reconcile(&self.roster);
        let Some(ep) = self.ep.as_ref().filter(|_| self.roster.allowed) else {
            self.disconnect_peers();
            return;
        };
        let manual = self.tunnel.as_ref().map(|t| t.link.device.id);
        let selected = self.roster.selected(ep.id());
        if self.prefs.auto_lan && manual.is_none() && !selected.peers.is_empty() {
            self.mesh
                .get_or_insert_with(|| lan::Mesh::new(ep.clone(), self.events.clone()))
                .configure(&selected);
        } else {
            self.mesh = None;
        }
        self.probes
            .configure(ep, &selected, &self.events, manual, |id| {
                self.mesh.as_ref().and_then(|mesh| mesh.watch(id))
            });
    }
    fn network(&mut self, peer: Device, conn: Option<Connection>) {
        let Some(ep) = self.ep.clone() else { return };
        let ips = match (
            self.roster.address(net::owner(), ep.id()),
            self.roster.address(net::owner(), peer.id),
        ) {
            (Some(local), Some(other)) if local != other => lan::Pair { local, other },
            _ => {
                self.alert("暂未分配虚拟 IP");
                return;
            }
        };
        // Never create a second adapter for a legacy manual link.
        self.mesh = None;
        self.serial += 1;
        self.tunnel = Some(lan::start(
            self.serial,
            ep,
            peer,
            ips,
            conn,
            self.events.clone(),
        ));
        self.sync_peers();
    }
    fn launch(&mut self, peer: Device, start: Start, access: Access, nearby: bool) {
        self.serial += 1;
        let guard = Arc::new(Guard::default());
        if nearby {
            guard.nearby_requested.store(true, std::sync::atomic::Ordering::Release);
            guard.nearby_agreed.store(true, std::sync::atomic::Ordering::Release);
        }
        let id = peer.id;
        let call = Call {
            id: self.serial,
            pair_key:Some(self.key.clone()),
            peer,
            prefs: Prefs {
                access,
                ..self.prefs.clone()
            },
            events: self.events.clone(),
            guard: guard.clone(),
            source: Source::Desktop,
            #[cfg(test)]
            test_display: None,
        };
        let task = tokio::spawn(call.run(start));
        self.active = Some(Running {
            guard,
            peer: id,
            task,
        });
    }
    fn preferred(&self) -> connect_interface::Preference {
        if self.prefs.system_network {
            return Default::default();
        }
        let plan = net::physical();
        if self
            .failed_plan
            .is_some_and(|(bad, since)| plan == bad && since.elapsed() < Duration::from_secs(180))
        {
            return Default::default();
        }
        plan
    }
    fn show_network(&mut self) {
        let status = if !self.prefs.system_network
            && connect_interface::selected() == Default::default()
            && self
                .failed_plan
                .is_some_and(|(_, since)| since.elapsed() < Duration::from_secs(180))
        {
            "物理网卡暂不可用，沿用系统网络"
        } else {
            net::current_network(self.prefs.system_network)
        };
        if status != self.network_label {
            self.network_label = status;
            self.events.send(Event::Network(status));
        }
    }
    fn report_network(&mut self) {
        let Some(ep) = self.ep.as_ref().filter(|_| self.roster.allowed) else {
            return;
        };
        let Some(report) = ep.net_report().get() else {
            return;
        };
        // Publish only capability flags. An advertised IPv6 address is a
        // candidate, not proof that a specific remote peer can reach us.
        let ipv6 = ep.addr().ip_addrs().any(published_v6);
        let udp = report.udp_v4 || report.udp_v6;
        let varies = report.mapping_varies_by_dest_ipv4 == Some(true);
        let state = (ipv6, udp, varies);
        if self.reachability != Some(state) {
            self.reachability = Some(state);
            self.events.send(Event::Reachability { ipv6, udp, varies });
        }
    }
    async fn select_network(&mut self) {
        if !self.can_rebind() {
            return;
        }
        let plan = self.preferred();
        if plan != connect_interface::selected() {
            self.disconnect_peers();
            if let Some(ep) = self.ep.take() {
                let _ = timeout(Duration::from_millis(800), ep.close()).await;
            }
        }
        connect_interface::select(plan);
    }
    async fn run(mut self, shutdown: tokio::sync::oneshot::Receiver<()>) {
        tokio::select! {
            biased;
            _=shutdown=>{},
            _=self.serve()=>{},
        }
        self.disconnect_peers();
        if let Some(ref call) = self.active {
            call.guard.stop();
        }
        if let Some(ref net) = self.tunnel {
            net.link.stop();
        }
        let _ = timeout(Duration::from_millis(460), async {
            if let Some(mut net) = self.tunnel.take() {
                let _ = (&mut net.job).await;
            }
            if let Some(mut call) = self.active.take() {
                let _ = (&mut call.task).await;
            }
        })
        .await;
        if let Some(ep) = self.ep.take() {
            let _ = timeout(Duration::from_millis(500), ep.close()).await;
        }
    }
    async fn serve(&mut self) {
        let _watch = network_changes::Watch::open();
        if net::PORTABLE && !cfg!(test) {
            let events = self.events.clone();
            tokio::spawn(async move {
                // No device identity or node information is attached to a public GET.
                tokio::time::sleep(Duration::from_secs(8)).await;
                loop {
                    let check = connect_link::official::latest(connect_link::official::Asset::Windows).await;
                    let next = if check.is_err() { 30 * 60 } else { 6 * 3600 };
                    if let Ok(Some(pkg)) = check && pkg.update.build > build() {
                        events.send(Event::Update(pkg));
                    }
                    tokio::time::sleep(Duration::from_secs(next)).await;
                }
            });
        }
        let mut retry = 0;
        while !self.exit {
            if self.prefs.name.is_empty() || retry > 0 || self.blocked {
                let sleep = if !self.prefs.name.is_empty() && !self.blocked {
                    Duration::from_secs(retry)
                } else {
                    Duration::from_secs(86400)
                };
                tokio::select! {
                    command=self.commands.recv()=>match command{
                        Some(Command::Prefs(p))=>{self.set_preferences(p);continue}
                        Some(Command::GoOnline(p))=>{self.set_preferences(p);self.blocked=false;}
                        Some(Command::Retry)=>{self.failed_plan=None;self.blocked=false;}
                        Some(Command::Exit)|None=>break,
                        Some(Command::UploadLogs(_))=>{self.events.send(Event::LogUpload(UploadResult::Failed));continue}
                        Some(Command::Policy(p))=>{self.events.send(Event::Policy(p.ticket,None));continue}
                        Some(Command::ApplyNodeUpgrade { .. })=>{self.events.send(Event::NodeUpgradeResult(false));continue}
                        Some(Command::Download(pkg)) if net::PORTABLE=>{self.official_download(pkg,false);continue}
                        Some(Command::DownloadManual(pkg)) if net::PORTABLE=>{self.official_download(pkg,true);continue}
                        Some(Command::Download(_)|Command::DownloadManual(_))=>{self.events.send(Event::UpdateError(UpdateFailure::new(UpdateStage::Fetch)));continue}
                        Some(_)=>{self.alert("正在重新连接节点");continue}
                    },
                    _=tokio::time::sleep(sleep)=>{}
                    _=network_changes::CHANGED.notified(),if retry>0&&!self.blocked&&!self.prefs.name.is_empty()=>{
                        tokio::time::sleep(NETWORK_SETTLE).await;
                    }
                }
            }
            if self.prefs.name.is_empty() || self.blocked {
                continue;
            }
            self.events.send(Event::Connecting);
            self.network_label = "";
            self.select_network().await;
            let me = self.prefs.device(self.key.public());
            let mut reconnect = false;
            if let Ok(mut wire) = net::login(me, &self.key, build()).await {
                retry = 0;
                reconnect = self.connected(&mut wire).await.is_ok();
            }
            if self.exit {
                break;
            }
            self.disconnect_peers();
            self.events.send(Event::Offline);
            retry = if reconnect {
                0
            } else if retry == 0 {
                2
            } else {
                (retry * 2).min(30)
            };
        }
    }
    async fn configure(&mut self, roster: Roster) -> Result<()> {
        ensure!(
            roster.peers.len() <= connect_link::MAX_PEERS
                && roster.pending.len() <= 8
                && roster
                    .peers
                    .iter()
                    .chain(&roster.pending)
                    .all(Device::valid)
        );
        ensure!(!roster.admin || net::owner() == self.key.public());
        ensure!(roster.valid_leases(self.key.public()));
        ensure!(roster.valid_members(self.key.public()));
        if let Some(current) = &self.tunnel {
            if !roster.allowed
                || !roster
                    .peers
                    .iter()
                    .any(|peer| peer.id == current.link.device.id)
                || roster.address(net::owner(), self.key.public()) != Some(current.link.ips.local)
                || roster.address(net::owner(), current.link.device.id)
                    != Some(current.link.ips.other)
            {
                current.link.stop();
            }
        }
        if let Some(current) = &self.active {
            if !roster.allowed || !roster.peers.iter().any(|peer| peer.id == current.peer) {
                current.guard.stop();
            }
        }
        if roster.allowed && self.ep.is_none() {
            let mut ep = net::bind(self.key.clone(), true).await;
            if ep.is_err() && connect_interface::selected() != Default::default() {
                self.failed_plan = Some((connect_interface::selected(), Instant::now()));
                connect_interface::select(Default::default());
                ep = net::bind(self.key.clone(), true).await;
            }
            self.ep = Some(ep?);
        } else if !roster.allowed {
            self.disconnect_peers();
            if let Some(ep) = self.ep.take() {
                tokio::spawn(async move {
                    ep.close().await;
                });
            }
        }
        self.show_network();
        self.events.send(Event::Online(roster.clone()));
        net::TCP_RENDEZVOUS.store(roster.allowed && roster.tcp_rendezvous, std::sync::atomic::Ordering::Relaxed);
        self.roster = roster;
        self.sync_peers();
        self.report_network();
        Ok(())
    }
    fn handshake(&mut self, incoming: iroh::endpoint::Incoming) {
        // Each peer may be testing the small RTT ALPN while its mesh is
        // connecting. Leave room for media and a legacy network request.
        let limit = 2 * self.roster.peers.len().min(connect_link::MAX_PEERS) + 3;
        if !self.roster.allowed || self.roster.peers.is_empty() || self.incoming.len() >= limit {
            incoming.refuse();
            return;
        }
        self.incoming.spawn(async move {
            timeout(Duration::from_secs(6), async { incoming.await })
                .await
                .ok()?
                .ok()
        });
    }
    fn dispatch(&mut self, conn: Connection) {
        // Recheck membership after the handshake, not only at admission.
        let Some(peer) = self
            .roster
            .peers
            .iter()
            .find(|p| p.id == conn.remote_id() && self.roster.allowed)
            .cloned()
        else {
            conn.close(1u32.into(), b"not available");
            return;
        };
        // Neither background protocol can consume an interactive request's
        // cooldown or create a screen capture/input sink.
        if conn.alpn() == net::CHECK {
            self.checks.incoming(conn, &self.key);
            return;
        }
        if conn.alpn() == net::RTT {
            self.probes.incoming(conn);
            return;
        }
        if conn.alpn() == net::AUTO {
            if let Some(mesh) = &mut self.mesh {
                mesh.incoming(conn);
            } else {
                conn.close(1u32.into(), b"not available");
            }
            return;
        }
        let ready = |last: Option<Instant>| {
            last.is_none_or(|when| when.elapsed() >= Duration::from_secs(1))
        };
        if conn.alpn() == connect_link::NETWORK
            && ready(self.last_manual)
            && !self.network_busy()
            && self.active.as_ref().is_none_or(|s| s.peer == peer.id)
        {
            self.last_manual = Some(Instant::now());
            self.network(peer, Some(conn));
            return;
        }
        if (conn.alpn() == connect_link::SESSION || net::protected_media(conn.alpn()))
            && ready(self.last_request)
            && !self.busy()
            && self
                .tunnel
                .as_ref()
                .is_none_or(|t| t.link.device.id == peer.id)
        {
            self.last_request = Some(Instant::now());
            self.launch(peer, Start::Incoming(conn), self.prefs.access, false);
            return;
        }
        conn.close(1u32.into(), b"not available");
    }
    fn policy_reply(&mut self, current: NodePolicy, result: PolicyResult) {
        if let Some(ticket) = self.policy_tickets.pop_front() {
            let reply = (self.roster.allowed && self.roster.admin).then_some((current, result));
            self.events.send(Event::Policy(ticket, reply));
        }
    }
    async fn connected(&mut self, wire: &mut Channel) -> Result<()> {
        self.policy_tickets.clear();
        self.node_offer = None;
        self.cached_release = None;
        let mut watching = false;
        let mut ping = interval(Duration::from_secs(15));
        ping.set_missed_tick_behavior(MissedTickBehavior::Skip);
        ping.tick().await;
        let mut heard = Instant::now();
        let mut pending_ping = None;
        let mut first = false;
        let mut recheck = None;
        loop {
            tokio::select! {
                cmd=self.commands.recv()=>match cmd{
                    None|Some(Command::Exit)=>{self.exit=true;return Ok(())}
                    Some(Command::Retry)=>{self.failed_plan=None;return Ok(())},
                    Some(Command::GoOnline(p))|Some(Command::Prefs(p))=>{
                        if self.prefs.name!=p.name{wire.send(&Request::Rename(p.name.clone())).await?;}
                        let changed=self.prefs.system_network!=p.system_network;
                        let regroup=self.prefs.auto_lan!=p.auto_lan;
                        self.set_preferences(p);
                        if changed&&self.can_rebind(){return Ok(())}
                        if first&&regroup{self.sync_peers();}
                    }
                    Some(Command::Pair(id,on)) if first && self.roster.allowed && self.prefs.auto_lan
                        && self.roster.background.is_some() && self.roster.peers.iter().any(|p|p.id==id)=>{
                        wire.send(&Request::Pair(id,on)).await?;
                    }
                    Some(Command::Manage(id,add)) if first&&self.roster.admin=>{
                        if !add {
                            self.probes.revoke(id);
                            if let Some(mesh)=&mut self.mesh{mesh.revoke(id);}
                            self.roster.peers.retain(|p|p.id!=id);
                            self.roster.leases.remove(&id);
                            self.checks.reconcile(&self.roster);
                        }
                        if !add{if let Some(t)=self.tunnel.as_ref().filter(|t|t.link.device.id==id){t.link.stop();}}
                        if !add&&self.active.as_ref().is_some_and(|r|r.peer==id){if let Some(r)=&self.active{r.guard.stop();}}
                        wire.send(&if add{Request::Admit(id)}else{Request::Remove(id)}).await?;
                    }
                    Some(Command::Policy(p))=>{
                        // A suspended PC or a large download can leave this
                        // command in the queue after the editor timed out.
                        if !first || !self.roster.allowed || !self.roster.admin
                            || self.key.public()!=net::owner() || Instant::now()>=p.expires
                            || self.policy_tickets.len()>=4 {
                            self.events.send(Event::Policy(p.ticket,None));
                            continue;
                        }
                        let request=match p.change {
                            None=>Request::ReadPolicy,
                            Some((expected,next))=>Request::SetPolicy{expected,next},
                        };
                        tokio::time::timeout_at(p.expires.into(),wire.send(&request)).await??;
                        self.policy_tickets.push_back(p.ticket);
                    }
                    Some(Command::ApplyNodeUpgrade { offer, expires })=>{
                        if !first || !watching || !self.upgrade_admin()
                            || self.node_offer.as_ref()!=Some(&offer) || Instant::now()>=expires
                            || self.busy() || self.tunnel.is_some() {
                            self.events.send(Event::NodeUpgradeResult(false));
                            continue;
                        }
                        self.node_offer = None;
                        let req = Request::ApplyNodeUpgrade { build:offer.update.build, sha256:offer.update.sha256 };
                        tokio::time::timeout_at(expires.into(),wire.send(&req)).await??;
                    }
                    Some(Command::Download(pkg))=>{
                        if self.download(wire,pkg,false,first).await? {heard=Instant::now();pending_ping=None;}
                    }
                    Some(Command::DownloadManual(pkg))=>{
                        if self.download(wire,pkg,true,first).await? {heard=Instant::now();pending_ping=None;}
                    }
                    Some(Command::UploadLogs(base))=>{
                        if !first || !self.roster.allowed || !reports_allowed(&self.roster)
                            || self.prefs.no_logs || self.busy() || self.tunnel.is_some() {
                            self.events.send(Event::LogUpload(UploadResult::Failed));
                            continue;
                        }
                        match timeout(Duration::from_secs(28), self.upload_logs(wire,base)).await {
                            Ok(Ok(outcome)) => {
                                self.events.send(Event::LogUpload(outcome));
                                heard=Instant::now();
                                pending_ping=None;
                            }
                            _ => {
                                // Never resume parsing presence messages in a half-sent upload.
                                self.events.send(Event::LogUpload(UploadResult::Failed));
                                anyhow::bail!("log transfer interrupted");
                            }
                        }
                    }
                    Some(Command::Lan(peer))=>{
                        if !first||!self.roster.allowed||!self.roster.peers.contains(&peer)||self.network_busy()||
                            self.active.as_ref().is_some_and(|s|s.peer!=peer.id){
                            self.alert("设备不可用或已有其他组网连接");continue
                        }
                        self.network(peer,None);
                    }
                    Some(Command::Dial(peer,host,access,nearby))=>{
                        if !first||!self.roster.allowed||!self.roster.peers.contains(&peer)||self.busy()||self.tunnel.as_ref().is_some_and(|t|t.link.device.id!=peer.id){
                            self.alert("对方已离线或连接正在使用中");continue
                        }
                        if let Some(ep)=self.ep.clone(){
                            self.launch(peer,Start::Dial(ep,host),access,nearby);
                        }
                    }
                    _=>{}
                },
                Some(reply)=self.checks.next()=>{
                    timeout(Duration::from_secs(4), wire.send(&reply)).await??;
                }
                msg=wire.recv::<Notice>()=>{
                    heard=Instant::now();
                    match msg?{
                        Notice::Diagnose(test)=>{
                            if let Some(ep)=self.ep.as_ref().filter(|_|first && self.roster.allowed){
                                let mesh=self.mesh.as_ref().map(lan::Mesh::diagnostics).unwrap_or_default();
                                if self.checks.start(test,ep,&self.roster,mesh,self.prefs.auto_lan,self.tunnel.is_some()){
                                    timeout(Duration::from_secs(4),wire.send(&Request::CheckAck(test.round))).await??;
                                }
                            }
                        }
                        Notice::List(list)=>{
                            self.configure(list).await?;
                            if !first {pending_ping=Some(Instant::now());wire.send(&Request::Ping).await?;}
                            first=true;
                            if self.upgrade_admin() && !watching {
                                timeout(Duration::from_secs(5),wire.send(&Request::WatchNodeUpgrade)).await??;
                                watching=true;
                            }
                        }
                        Notice::NodeUpgrade{offer}=>self.node_available(offer),
                        Notice::NodeUpgradeResult{accepted}=>self.node_reply(accepted),
                        Notice::Pong=>{
                            if let Some(t)=pending_ping.take(){self.events.send(Event::NodeRtt((t.elapsed().as_millis()as u32).clamp(1,9999)));}
                            self.report_network();
                        }
                        Notice::Warning(s)=>{
                            self.alert(&s);
                            if s.contains("移出"){
                                self.blocked=true;
                                self.active=None;
                                self.configure(Roster::default()).await?;return Ok(())
                            }
                        }
                        Notice::Current=>{},
                        Notice::Policy{current,result}=>self.policy_reply(current,result),
                        Notice::Update(pkg)=>self.node_package(pkg),
                        Notice::Sending(_)|Notice::Packed(_)|Notice::LogsStored{..}=>anyhow::bail!("unrequested data"),
                    }
                }
                _=network_changes::CHANGED.notified(),if !self.prefs.system_network=>{
                    // DHCP, IPv6 and interface events often arrive in a burst.
                    // Creating our own virtual adapter must not restart a mesh.
                    recheck=Some(tokio::time::Instant::now()+NETWORK_SETTLE);
                }
                _=async {
                    match recheck {
                        Some(due)=>tokio::time::sleep_until(due).await,
                        None=>pending::<()>().await,
                    }
                }=>{
                    recheck=None;
                    if self.needs_rebind(){return Ok(())}
                }
                _=ping.tick()=>{
                    ensure!(heard.elapsed()<Duration::from_secs(46));
                    if self.needs_rebind(){return Ok(())}
                    self.show_network();
                    pending_ping=Some(Instant::now());
                    timeout(Duration::from_secs(6),wire.send(&Request::Ping)).await??;
                }
                _=async{
                    if let Some(call)=self.active.as_mut(){let _=(&mut call.task).await;}
                    else{pending::<()>().await}
                }=>{
                    // Release Guard (including realtime and direct links) even
                    // when there's no new command or network check yet.
                    self.active=None;
                }
                _=async{
                    if let Some(t)=self.tunnel.as_mut(){let _=(&mut t.job).await;}
                    else{pending::<()>().await}
                }=>{
                    self.tunnel=None;
                    if self.needs_rebind(){return Ok(())}
                    if first{self.sync_peers();}
                }
                received=async{
                    if let Some(ep)=&self.ep{ep.accept().await}else{pending().await}
                },if first&&self.roster.allowed=>{
                    self.handshake(received.context("endpoint closed")?);
                }
                accepted=self.incoming.join_next(),if first&&!self.incoming.is_empty()=>{
                    if let Some(Ok(Some(conn)))=accepted{
                        self.dispatch(conn);
                    }
                }
            }
        }
    }
    async fn upload_logs(
        &mut self,
        wire: &mut Channel,
        base: std::path::PathBuf,
    ) -> Result<UploadResult> {
        use crate::diagnostics;
        let dir = base.clone();
        let batch: diagnostics::Batch =
            match tokio::task::spawn_blocking(move || diagnostics::prepare(&dir)).await {
                Ok(Ok(Some(batch))) => batch,
                Ok(Ok(None)) => return Ok(UploadResult::Empty),
                _ => return Ok(UploadResult::Failed),
            };
        ensure!((1..=connect_link::reports::MAX_PACKED).contains(&batch.body.len()));
        // The directory is already pinned and device-authenticated. No
        // client file path, device label or destination is sent on the wire.
        wire.send(&Request::UploadLogs {
            len: u32::try_from(batch.body.len())?,
            sha256: batch.sha256.clone(),
        })
        .await?;
        for chunk in batch.body.chunks(connect_link::CHUNK) {
            wire.send_bytes(bytes::Bytes::copy_from_slice(chunk))
                .await?;
        }
        loop {
            match wire.recv::<Notice>().await? {
                Notice::LogsStored { sha256, accepted } => {
                    if !crate::rules::receipt_accepted(accepted, sha256 == batch.sha256) {
                        ensure!(sha256 == batch.sha256, "wrong upload receipt");
                        return Ok(UploadResult::Failed);
                    }
                    break;
                }
                Notice::Pong | Notice::Current | Notice::Diagnose(_) => {}
                Notice::NodeUpgrade { offer } => self.node_available(offer),
                Notice::NodeUpgradeResult { accepted } => self.node_reply(accepted),
                Notice::Policy { current, result } => self.policy_reply(current, result),
                Notice::List(list) => {
                    self.configure(list).await?;
                    ensure!(self.roster.allowed, "membership ended");
                }
                Notice::Update(pkg) => self.node_package(pkg),
                _ => anyhow::bail!("log transfer rejected"),
            }
        }
        Ok(
            match tokio::task::spawn_blocking(move || diagnostics::acknowledge(&base, &batch)).await
            {
                Ok(Ok(())) => UploadResult::Stored,
                _ => UploadResult::ReceiptFailed,
            },
        )
    }
    fn upgrade_admin(&self) -> bool {
        self.roster.admin && self.roster.allowed && self.roster.node_updates && self.key.public() == net::owner()
    }

    fn node_available(&mut self, candidate: Option<SignedUpdate>) {
        use connect_link::official::{authenticate, Asset};
        if !self.upgrade_admin() { return; }
        self.node_offer = candidate.filter(|p| authenticate(Asset::LinuxNode, p).is_ok());
        self.events.send(Event::NodeUpgrade(self.node_offer.clone()));
    }

    fn node_reply(&mut self, accepted: bool) {
        if self.upgrade_admin() {
            self.events.send(Event::NodeUpgradeResult(accepted));
        }
    }

    fn node_package(&mut self, pkg: SignedUpdate) {
        if !net::update_key().is_ok_and(|key| pkg.verify(key, build()).is_ok()) {
            return;
        }
        if net::PORTABLE && !cfg!(test) {
            if connect_link::official::authenticate(connect_link::official::Asset::Windows, &pkg).is_err() {
                return;
            }
            self.cached_release = Some(pkg.clone());
        }
        self.events.send(Event::Update(pkg));
    }

    // Public downloads run outside the presence loop. A failed CDN should not
    // stop approvals, input, network probes or the pinned directory heartbeat.
    fn official_download(&mut self, pkg: SignedUpdate, manual: bool) {
        if !self.can_update(manual) {
            self.events.send(Event::DownloadDeferred);
            return;
        }
        let events = self.events.clone();
        tokio::spawn(async move {
            let result = crate::install::from_release(pkg, &events).await;
            match result {
                Ok(staged) => events.send(Event::Staged(staged, manual)),
                Err(err) => events.send(Event::UpdateError(UpdateFailure::from_err(&err, UpdateStage::Fetch))),
            }
        });
    }
    async fn download(
        &mut self,
        wire: &mut Channel,
        pkg: SignedUpdate,
        manual: bool,
        ready: bool,
    ) -> Result<bool> {
        if net::PORTABLE && !cfg!(test) && self.cached_release.as_ref() != Some(&pkg) {
            self.official_download(pkg, manual);
            return Ok(false);
        }
        if !ready || !self.roster.allowed {
            self.events
                .send(Event::UpdateError(UpdateFailure::new(UpdateStage::Fetch)));
            return Ok(false);
        }
        if !self.can_update(manual) {
            self.events.send(Event::DownloadDeferred);
            return Ok(false);
        }
        // Downloading a manually requested update leaves all mesh workers up.
        // Only the UI's normal shutdown after verification may tear them down.
        match timeout(Duration::from_secs(145), self.fetch(wire, pkg.clone())).await {
            Ok(Ok(Some(staged))) => self.events.send(Event::Staged(staged, manual)),
            broken if net::PORTABLE && !cfg!(test) => {
                // Discard the possibly partial transfer. A new login gets a fresh stream.
                self.cached_release = None;
                self.official_download(pkg, manual);
                if !matches!(broken, Ok(Ok(None))) { anyhow::bail!("cache transfer interrupted"); }
            }
            Ok(Ok(None)) => self
                .events
                .send(Event::UpdateError(UpdateFailure::new(UpdateStage::Fetch))),
            other => {
                let failure = match other {
                    Ok(Err(err)) => UpdateFailure::from_err(&err, UpdateStage::Fetch),
                    _ => UpdateFailure::new(UpdateStage::Fetch),
                };
                self.events.send(Event::UpdateError(failure));
                anyhow::bail!("update interrupted");
            }
        }
        Ok(true)
    }
    fn can_update(&mut self, manual: bool) -> bool {
        may_update(
            manual,
            self.busy(),
            self.tunnel.is_some(),
            self.mesh.as_ref().is_some_and(lan::Mesh::busy),
        )
    }
    async fn fetch(&mut self, wire: &mut Channel, mut pkg: SignedUpdate) -> Result<Option<Staged>> {
        let key = net::update_key().context(UpdateStage::Offer)?;
        pkg.verify(key, build())
            .context(UpdateStage::Offer)?;
        wire.send(&Request::FetchPacked(pkg.update.build)).await?;
        let archive = loop {
            match wire.recv::<Notice>().await? {
                Notice::Packed(a) if a.update.build == pkg.update.build => break a,
                Notice::Update(newer) if newer.update.build > pkg.update.build => {
                    newer
                        .verify(key, pkg.update.build)
                        .context(UpdateStage::Offer)?;
                    pkg = newer;
                    wire.send(&Request::FetchPacked(pkg.update.build)).await?;
                }
                Notice::Current | Notice::Warning(_) => return Ok(None),
                Notice::Pong | Notice::Update(_) | Notice::Diagnose(_) => {}
                Notice::NodeUpgrade { offer } => self.node_available(offer),
                Notice::NodeUpgradeResult { accepted } => self.node_reply(accepted),
                Notice::Policy { current, result } => self.policy_reply(current, result),
                Notice::List(list) => {
                    self.configure(list).await?;
                    ensure!(self.roster.allowed);
                }
                _ => anyhow::bail!("download refused"),
            }
        };
        let mut remaining = archive.update.len;
        let mut file = Download::begin(pkg, archive)?;
        let mut last = 0;
        while remaining > 0 {
            let bytes = timeout(Duration::from_secs(20), wire.bytes()).await??;
            let pct = file.accept(&bytes).context(UpdateStage::Stage)?;
            remaining = remaining
                .checked_sub(bytes.len() as u64)
                .context("too much data")?;
            if pct >= last + 3 {
                self.events.send(Event::Downloading(pct));
                last = pct;
            }
        }
        tokio::task::spawn_blocking(move || file.finish().map(Some))
            .await
            .context(UpdateStage::Unpack)?
    }
}

fn may_update(manual: bool, stream: bool, tunnel: bool, mesh: bool) -> bool {
    !stream && !tunnel && (manual || !mesh)
}

#[cfg(test)]
#[path = "check_integration.rs"]
mod check_integration;
#[cfg(test)]
mod tests {
    use super::*;
    use iroh::{EndpointAddr, RelayMode, endpoint::presets};
    use std::net::Ipv4Addr;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "Requires scripts/isolated-tests.py. Loopback only."]
    async fn live_report_receipts() -> Result<()> {
        use crate::diagnostics;
        use std::{fs, io::Write, time::SystemTime};
        async fn roster(w: &mut Channel, f: impl Fn(&Roster) -> bool) -> Result<()> {
            timeout(Duration::from_secs(8), async {
                loop {
                    match w.recv::<Notice>().await? {
                        Notice::List(r) if f(&r) => return Ok::<_, anyhow::Error>(()),
                        Notice::Warning(_) => anyhow::bail!("membership not available"),
                        _ => (),
                    }
                }
            })
            .await?
        }
        let owner = net::isolated::require()?;
        let root = &net::isolated::SITE.get().context("isolated QA")?.root;
        let base = tempfile::tempdir_in(root)?;
        ensure!(owner.public() == net::owner());
        let guest = SecretKey::generate();
        let id = guest.public();
        let d = |id: Id| Device {
            id,
            name: "诊断测试".into(),
            computer: "Connect QA".into(),
        };
        let mut admin = net::login(d(owner.public()), &owner, u64::MAX).await?;
        roster(&mut admin, |r| r.admin && r.allowed).await?;
        let mut wire = net::login(d(id), &guest, u64::MAX).await?;
        roster(&mut wire, |r| !r.allowed).await?;
        roster(&mut admin, |r| r.pending.iter().any(|p| p.id == id)).await?;
        let (tx, _rx) = crossbeam_channel::bounded(32);
        let mut service = Service::new(guest, Events { tx, hwnd: 0 }, mpsc::channel(1).1);
        service.prefs.auto_lan = false;
        let t = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_millis();
        let file = diagnostics::folder(base.path())?.join(format!("connect-{t:016}.log"));
        // The loopback runner verifies the resulting gzip, then deletes the fixture.
        fs::write(
            root.join("report-fixture.txt"),
            format!("{} {t}", hex::encode(id.as_bytes())),
        )?;
        admin.send(&Request::Admit(id)).await?;
        let tested=timeout(Duration::from_secs(32),async {
            roster(&mut wire,|r|r.allowed).await?;
            let header=format!("Connect local diagnostics v2\n{t} viewer_offer\n{t} stream_ready\n");
            fs::write(&file,format!("{header}{t} V4 rtt_ms=34 loss_permille=31 kbps=8000 1280x720@60 HEVC AMD AMF fps=60 encode_us=2085 decode_us=301 hw=1 hdr=0 pads=0 enhanced=0 audio=send a_pkts=90\n{t} private invalid diagnosis\n"))?;
            for trial in 0..4 {
                if trial==1 {
                    // Receipt lost after store. Repeat the exact original transfer.
                    fs::remove_file(file.parent().unwrap().join(".connect-shared-v1"))?;
                } else if trial==2 {
                    writeln!(fs::OpenOptions::new().append(true).open(&file)?,"{} peer_end",t+1)?;
                } else if trial==3 {
                    // An update while idle must be shareable without a new call.
                    let mut log = fs::OpenOptions::new().append(true).open(&file)?;
                    writeln!(log,"{} update_failed stage=backup win32=32",t+2)?;
                    writeln!(log,"{} update_failed stage=backup win32=5 path=PRIVATE",t+3)?;
                }
                ensure!(diagnostics::pending(base.path()).context("pre-upload pending scan")?);
                let result=service.upload_logs(&mut wire,base.path().to_owned()).await.context("send test package")?;
                ensure!(result==UploadResult::Stored,"upload {trial} outcome {result:?}");
                ensure!(!diagnostics::pending(base.path()).context("post-upload receipt scan")?);
                ensure!(service.upload_logs(&mut wire,base.path().to_owned()).await?==UploadResult::Empty);
            }
            wire.send(&Request::Ping).await?;
            ensure!(matches!(wire.recv::<Notice>().await?,Notice::Pong));
            eprintln!("Synthetic reports: accepted, replayed after receipt loss, incremented, no pending batch, TLS session usable");
            Ok::<_,anyhow::Error>(())
        }).await;
        admin.send(&Request::Remove(id)).await?;
        roster(&mut admin, |r| {
            !r.peers.iter().any(|p| p.id == id) && !r.offline.contains(&id)
        })
        .await?;
        tested?
    }

    async fn local(key: SecretKey) -> Result<Endpoint> {
        Ok(Endpoint::builder(presets::Minimal)
            .secret_key(key)
            .relay_mode(RelayMode::Disabled)
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::LOCALHOST, 0))?
            .alpns(
                [
                    net::RTT,
                    net::AUTO,
                    net::MEDIA5,
                    net::MEDIA4,
                    net::MEDIA3,
                    net::MEDIA2,
                    connect_link::SESSION,
                    connect_link::NETWORK,
                ]
                .into_iter()
                .map(<[u8]>::to_vec)
                .collect(),
            )
            .bind()
            .await?)
    }

    #[test]
    fn only_public_ipv6_candidates_are_reported() {
        for (ip, expected) in [
            ("127.0.0.1:1", false),
            ("[::1]:1", false),
            ("[fe80::1]:1", false),
            ("[fd01::1]:1", false),
            ("[1fff::1]:1", false),
            ("[2000::1]:1", true),
            ("[3fff::1]:1", true),
            ("[4000::1]:1", false),
        ] {
            assert_eq!(published_v6(&ip.parse().unwrap()), expected);
        }
    }

    #[test]
    fn updates_respect_interactive_connections() {
        for manual in [false, true] {
            for mesh in [false, true] {
                assert!(!may_update(manual, true, false, mesh));
                assert!(!may_update(manual, false, true, mesh));
                assert!(!may_update(manual, true, true, mesh));
            }
            assert!(may_update(manual, false, false, false));
        }
        assert!(!may_update(false, false, false, true));
        assert!(may_update(true, false, false, true));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_revokes_mesh_members_and_closes_endpoint() -> Result<()> {
        let a = SecretKey::generate();
        let b = SecretKey::generate();
        // Keep the listener only. No dial, real network or adapter creation.
        let (me, other) = if a.public() > b.public() {
            (a, b.public())
        } else {
            (b, a.public())
        };
        let ep = local(me.clone()).await?;
        let (tx, rx) = crossbeam_channel::bounded(32);
        let mut service = Service::new(me, Events { tx, hwnd: 0 }, mpsc::channel(1).1);
        service.prefs.auto_lan = true;
        service.ep = Some(ep.clone());
        service.roster = Roster {
            allowed: true,
            peers: vec![Device {
                id: other,
                name: "QA".into(),
                computer: "Loopback".into(),
            }],
            leases: [(ep.id(), 3), (other, 4)].into_iter().collect(),
            ..Default::default()
        };
        service.sync_peers();
        let mesh = service.mesh.as_ref().context("missing mesh")?;
        let mut state = mesh.watch(other).context("unregistered peer")?;
        ensure!(!mesh.busy() && !*state.borrow());
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let _ = stop.send(());
        timeout(Duration::from_secs(2), service.run(stopped)).await?;
        timeout(Duration::from_secs(1), async {
            while state.changed().await.is_ok() {
                ensure!(!*state.borrow());
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        ensure!(ep.is_closed());
        ensure!(
            rx.try_iter()
                .any(|e| matches!(e, Event::Mesh(id, None) if id == other))
        );
        Ok(())
    }

    // Create only isolated identities and loopback transports. No Ready or
    // Consent messages, therefore no display, input or real adapter startup.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_probe_mesh_and_stream_admission() -> Result<()> {
        let a = SecretKey::generate();
        let b = SecretKey::generate();
        let (a, b) = if a.public() < b.public() {
            (a, b)
        } else {
            (b, a)
        };
        let (dial, accept) = tokio::try_join!(local(a), local(b.clone()))?;
        let addr = EndpointAddr::new(accept.id()).with_ip_addr(accept.bound_sockets()[0]);
        let (tx, rx) = crossbeam_channel::bounded(32);
        let mut service = Service::new(b, Events { tx, hwnd: 0 }, mpsc::channel(1).1);
        service.prefs.auto_lan = false;
        service.ep = Some(accept.clone());
        service.roster = Roster {
            allowed: true,
            peers: vec![Device {
                id: dial.id(),
                name: "QA".into(),
                computer: "Loopback".into(),
            }],
            leases: [(accept.id(), 3), (dial.id(), 4)].into_iter().collect(),
            ..Default::default()
        };
        service.sync_peers();
        let mut open = JoinSet::new();
        for protocol in [net::RTT, net::AUTO, net::MEDIA3, connect_link::NETWORK] {
            let (ep, target) = (dial.clone(), addr.clone());
            open.spawn(async move { ep.connect(target, protocol).await });
        }
        let mut cons = Vec::new();
        timeout(Duration::from_secs(5), async {
            for _ in 0..4 {
                service.handshake(accept.accept().await.context("incoming")?);
            }
            while let Some(out) = open.join_next().await {
                cons.push(out??);
            }
            while let Some(inc) = service.incoming.join_next().await {
                let conn = inc?.context("denied handshake")?;
                service.dispatch(conn);
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        ensure!(service.active.as_ref().is_some_and(|c| c.peer == dial.id()));
        ensure!(
            service
                .tunnel
                .as_ref()
                .is_some_and(|t| t.link.device.id == dial.id())
        );
        ensure!(service.mesh.is_none());
        let auto = cons
            .iter()
            .find(|c| c.alpn() == net::AUTO)
            .context("mesh")?;
        timeout(Duration::from_secs(1), auto.closed()).await?;
        for event in rx.try_iter() {
            ensure!(!matches!(
                event,
                Event::Offer(_) | Event::Established(..) | Event::LanOffer(_) | Event::Mesh(..)
            ));
        }
        // Remove a peer even if a new handshake completed just beforehand.
        service.active = None;
        service.tunnel = None;
        service.last_request = None;
        let (out, inc) = timeout(Duration::from_secs(3), async {
            let peer =
                async { Ok::<_, anyhow::Error>(dial.connect(addr, connect_link::SESSION).await?) };
            let listener =
                async { Ok::<_, anyhow::Error>(accept.accept().await.context("incoming")?.await?) };
            tokio::try_join!(peer, listener)
        })
        .await??;
        service.roster.peers.clear();
        service.dispatch(inc);
        timeout(Duration::from_secs(1), out.closed()).await?;
        ensure!(service.active.is_none());
        service.disconnect_peers();
        tokio::join!(dial.close(), accept.close());
        Ok(())
    }
}
