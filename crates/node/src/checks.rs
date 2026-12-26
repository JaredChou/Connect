

use super::{Id, Presence, Registry};
use anyhow::{Result, ensure};
use connect_link::{CHECK_BUILD, Check, CheckResult};
use iroh_relay::server::ConnectionId;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    sync::{mpsc, oneshot},
    time::timeout,
};

#[derive(Default)]
pub(super) struct Health {
    pub(super) tx: Option<mpsc::Sender<Job>>,
    pub(super) relays: HashSet<ConnectionId>,
    pub(super) relay_joins: u32,
    build: u64,
    logins: u32,
    since: Option<Instant>,
    seen: Option<Instant>,
    last_check: Option<Instant>,
    tcp: Option<(u32, u32)>,
}

#[cfg(target_os = "linux")]
fn tcp(s: &TcpStream) -> Option<(u32, u32)> {
    use std::os::fd::AsRawFd;

    let mut info = std::mem::MaybeUninit::<libc::tcp_info>::zeroed();
    let mut size = std::mem::size_of::<libc::tcp_info>() as libc::socklen_t;
    unsafe {
        if libc::getsockopt(
            s.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            info.as_mut_ptr().cast(),
            &mut size,
        ) != 0
            || (size as usize) < std::mem::offset_of!(libc::tcp_info, tcpi_total_retrans) + 4
        {
            return None;
        }
        let info = info.assume_init();
        Some((info.tcpi_rtt, info.tcpi_total_retrans))
    }
}
#[cfg(not(target_os = "linux"))]
fn tcp(_: &TcpStream) -> Option<(u32, u32)> {
    None
}

impl Presence {
    pub fn observe(&self, build: u64, socket: &TcpStream) -> Result<mpsc::Receiver<Job>> {
        let (tx, rx) = mpsc::channel(1);
        let mut state = self.registry.lock();
        ensure!(
            state.live.get(&self.id).is_some_and(|v| v.0 == self.ticket),
            "expired"
        );
        let h = state.health.entry(self.id).or_default();
        h.tx = Some(tx);
        h.build = build;
        h.logins = h.logins.saturating_add(1);
        h.since = Some(Instant::now());
        h.seen = h.since;
        h.tcp = tcp(socket);
        Ok(rx)
    }
    pub fn touch(&self, socket: &TcpStream) {
        let mut state = self.registry.lock();
        if state.live.get(&self.id).is_some_and(|v| v.0 == self.ticket) {
            if let Some(h) = state.health.get_mut(&self.id) {
                h.seen = Some(Instant::now());
                h.tcp = tcp(socket);
            }
        }
    }
}
pub struct Job {
    pub check: Check,
    ticket: u64,
    peer_ticket: Option<u64>,
    made: Instant,
    sent: Option<Instant>,
    ack: Option<oneshot::Sender<u32>>,
    answer: oneshot::Sender<CheckResult>,
}
impl Job {
    fn valid(&self, p: &Presence) -> bool {
        let s = p.registry.lock();
        let valid = |id: &Id, ticket: Option<u64>| {
            s.trusted.contains_key(id) && s.live.get(id).is_some_and(|v| Some(v.0) == ticket)
        };
        self.ticket == p.ticket
            && valid(&p.id, Some(p.ticket))
            && self
                .check
                .peer
                .is_none_or(|peer| valid(&peer, self.peer_ticket))
    }
    pub fn start(&mut self, p: &Presence) -> bool {
        if self.answer.is_closed() || self.made.elapsed() > Duration::from_secs(2) || !self.valid(p)
        {
            return false;
        }
        self.sent = Some(Instant::now());
        true
    }
    pub fn ack(&mut self) {
        if let (Some(tx), Some(t)) = (self.ack.take(), self.sent) {
            let _ = tx.send(t.elapsed().as_millis().clamp(1, 60000) as u32);
        }
    }
    pub fn finish(self, p: &Presence, r: CheckResult) {
        if self.ack.is_none()
            && self.valid(p)
            && self.check.pair == r.path.is_some()
            && r.path.is_none_or(|path| {
                path.sent <= 6
                    && path.echoes <= path.sent
                    && (path.echoes > 0) == path.min_ms.is_some()
            })
        {
            let _ = self.answer.send(r);
        }
    }
}
fn capable(h: &Health) -> bool {
    (CHECK_BUILD..=i32::MAX as u64).contains(&h.build) && h.tx.is_some()
}
pub(super) fn supports_pairs(h: &Health) -> bool {
    capable(h)
}
fn ago(s: Option<Instant>) -> Option<u64> {
    s.map(|t| t.elapsed().as_secs())
}
impl Registry {
    fn snapshot(&self, filter: [u8; 2]) -> Vec<Value> {
        let s = self.lock();
        let mut rows = Vec::new();
        for (id, n) in &s.trusted {
            if filter != [0, 0] && !filter.contains(n) {
                continue;
            }
            let mut row = json!({"device":n,"online":s.live.contains_key(id)});
            if let Some(h) = s.health.get(id) {
                row["last_seen_s"] = json!(ago(h.seen));
                row["logins"] = json!(h.logins);
                row["build"] = json!(h.build);
                if h.tx.is_some() {
                    row["session_s"] = json!(ago(h.since));
                    row["relay_up"] = json!(!h.relays.is_empty());
                    row["relay_joins"] = json!(h.relay_joins);
                    row["tcp_rtt_us"] = json!(h.tcp.map(|p| p.0));
                    row["tcp_retransmits"] = json!(h.tcp.map(|p| p.1));
                    row["supports_check"] = json!(capable(h));
                }
            }
            rows.push(row);
        }
        rows.sort_unstable_by_key(|r| r["device"].as_u64());
        rows
    }
    async fn inspect(&self, devices: [u8; 2]) -> Value {
        if devices == [0, 0] {
            return json!({"devices":self.snapshot(devices)});
        }
        if devices[0] < 2 || devices[0] == devices[1] {
            return json!({"error":"invalid_pair"});
        }
        let mut out = Vec::new();
        let mut tasks = Vec::new();
        {
            let mut s = self.lock();
            let lookup = |n| {
                s.trusted
                    .iter()
                    .find_map(|(id, &host)| (host == n).then_some(*id))
            };
            let ids = devices.map(lookup);
            if ids[0].is_none() || (devices[1] != 0 && ids[1].is_none()) {
                return json!({"error":"unknown_member"});
            }
            let online = ids.map(|id| id.filter(|id| s.live.contains_key(id)));
            let capable =
                online.map(|id| id.is_some_and(|id| s.health.get(&id).is_some_and(capable)));
            let simultaneous = capable.iter().all(|&v|v);
            if online.iter().flatten().any(|id| {
                s.health
                    .get(id)
                    .and_then(|h| h.last_check)
                    .is_some_and(|v| v.elapsed() < Duration::from_secs(15))
            }) {
                return json!({"error":"cooldown"});
            }
            s.round = s.round.wrapping_add(1).max(1);
            let round = s.round;
            for i in 0..2 {
                let n = devices[i];
                if n == 0 {
                    continue;
                }
                let Some(id) = online[i] else {
                    out.push(json!({"device":n,"status":"offline"}));
                    continue;
                };
                if !capable[i] {
                    out.push(json!({"device":n,"status":"needs_update"}));
                    continue;
                }
                let peer = online[1 - i];
                let (ack, got) = oneshot::channel();
                let (answer, rx) = oneshot::channel();
                let job = Job {
                    check: Check {
                        round,
                        peer,
                        pair: capable[1 - i],
                        simultaneous,
                    },
                    ticket: s.live[&id].0,
                    peer_ticket: peer.map(|id| s.live[&id].0),
                    made: Instant::now(),
                    sent: None,
                    ack: Some(ack),
                    answer,
                };
                let h = s.health.get_mut(&id).expect("checked");
                if h.tx.as_ref().is_some_and(|tx| tx.try_send(job).is_ok()) {
                    h.last_check = Some(Instant::now());
                    tasks.push((n, got, rx));
                } else {
                    out.push(json!({"device":n,"status":"busy"}))
                }
            }
        }
        let end = tokio::time::Instant::now() + Duration::from_secs(13);
        for (n, got, rx) in tasks {
            let ack = tokio::time::timeout_at(end, got)
                .await
                .ok()
                .and_then(Result::ok);
            let mut row = json!({"device":n,"control_ms":ack});
            match tokio::time::timeout_at(end, rx).await {
                Ok(Ok(result)) => {
                    row["status"] = json!("ok");
                    row["result"] = json!(result);
                }
                Ok(Err(_)) => row["status"] = json!("session_changed"),
                Err(_) => {
                    row["status"] = json!(if ack.is_some() {
                        "test_timeout"
                    } else {
                        "no_ack"
                    })
                }
            }
            out.push(row);
        }
        json!({"devices":self.snapshot(devices),"checks":out})
    }
}
async fn handle<S: AsyncRead + AsyncWrite + Unpin>(reg: &Registry, mut socket: S) -> Result<()> {
    let mut buf = [0; 2];
    timeout(Duration::from_secs(2), socket.read_exact(&mut buf)).await??;
    let response = reg.inspect(buf).await;
    timeout(
        Duration::from_secs(2),
        socket.write_all(&serde_json::to_vec(&response)?),
    )
    .await??;
    Ok(())
}
#[cfg(unix)]
pub async fn serve(reg: Arc<Registry>, dir: std::path::PathBuf) -> Result<()> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    ensure!(
        dir.metadata()?.permissions().mode() & 0o077 == 0,
        "runtime directory must be private"
    );
    let path = dir.join("check.sock");
    if let Ok(meta) = path.symlink_metadata() {
        ensure!(meta.file_type().is_socket());
        std::fs::remove_file(&path)?;
    }
    let l = tokio::net::UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            let _ = handle(&reg, s).await;
        }
    });
    Ok(())
}
#[cfg(all(windows, debug_assertions))]
pub async fn serve_fixture(reg: Arc<Registry>, dir: &std::path::Path) -> Result<()> {

    let l = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    std::fs::write(dir.join("checks.port"), l.local_addr()?.port().to_string())?;
    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            let _ = handle(&reg, s).await;
        }
    });
    Ok(())
}
