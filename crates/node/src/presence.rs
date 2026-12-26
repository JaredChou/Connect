use crate::registry::{Presence, Registry};
use crate::reports::Reports;
use anyhow::{Result, ensure};
use bytes::Bytes;
use connect_link::{CHUNK, EXPORT, Id, Notice, Request, SignIn, SignedUpdate, Update, Wire};
use iroh_relay::server::RelayService;
use sha2::{Digest, Sha256};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    fs::File,
    io::{AsyncRead, AsyncReadExt, AsyncWrite},
    net::TcpStream,
    time::{Instant, timeout},
};
use tokio_rustls::server::TlsStream;

type Channel = Wire<TlsStream<TcpStream>>;
const FETCH_INTERVAL: Duration = Duration::from_secs(10);
const UNAVAILABLE: &str = "节点上的更新暂不可用，请稍后重试";



async fn checked_file(path: PathBuf, update: Update) -> Result<File> {
    tokio::task::spawn_blocking(move || {
        use std::io::{Read, Seek};
        let mut file = std::fs::File::open(path)?;
        let metadata = file.metadata()?;
        ensure!(metadata.is_file() && metadata.len() == update.len);
        let mut hash = Sha256::new();
        let count = std::io::copy(&mut (&mut file).take(update.len + 1), &mut hash)?;
        ensure!(count == update.len && hex::encode(hash.finalize()) == update.sha256);
        file.rewind()?;
        Ok(File::from_std(file))
    })
    .await?
}

#[derive(Clone)]
pub struct Updates {
    pub published: tokio::sync::watch::Receiver<()>,
    pub directory: PathBuf,
    pub signer: Option<Id>,
    pub node: Arc<crate::upgrade::Manager>,
}
impl Updates {
    pub async fn latest(&self) -> Result<Option<SignedUpdate>> {
        let Some(signer) = self.signer else { return Ok(None) };
        let path = self.directory.join("Connect.json");
        if !path.try_exists()? {
            return Ok(None);
        }
        ensure!(
            tokio::fs::metadata(&path).await?.len() < 4096,
            "invalid manifest"
        );
        let signed: SignedUpdate = serde_json::from_slice(&tokio::fs::read(&path).await?)?;
        signed.verify(signer, 0)?;
        Ok(Some(signed))
    }
    pub async fn announce(&self, wire: &mut Channel, build: u64) -> Result<()> {
        match self.latest().await {
            Ok(Some(pkg)) if pkg.update.build > build => wire.send(&Notice::Update(pkg)).await,
            Ok(_) => wire.send(&Notice::Current).await,
            Err(_) => wire.send(&Notice::Warning(UNAVAILABLE.into())).await,
        }
    }

    async fn prepare(&self, package: &SignedUpdate, packed: bool) -> Result<(Notice, File, usize)> {
        let (name, update, notice) = if packed {
            let path = self.directory.join("Connect.xz.json");
            ensure!(tokio::fs::metadata(&path).await?.len() < 4096);
            let archive: SignedUpdate = serde_json::from_slice(&tokio::fs::read(path).await?)?;
            package.check_packed(&archive, self.signer.ok_or_else(|| anyhow::anyhow!("updates disabled"))?, 0)?;
            (
                "Connect.xz",
                archive.update.clone(),
                Notice::Packed(archive),
            )
        } else {
            (
                "Connect.exe",
                package.update.clone(),
                Notice::Sending(package.update.build),
            )
        };
        let len = update.len as usize;
        let file = checked_file(self.directory.join(name), update).await?;
        Ok((notice, file, len))
    }

    async fn deliver<T: AsyncRead + AsyncWrite + Unpin>(
        &self,
        wire: &mut Wire<T>,
        login: &Presence,
        installed: u64,
        want: u64,
        packed: bool,
        last_fetch: &mut Option<(u64, Instant)>,
    ) -> Result<()> {
        let package = match self.latest().await {
            Ok(Some(pkg)) if pkg.update.build > installed => pkg,
            Ok(_) => return wire.send(&Notice::Current).await,
            Err(_) => return wire.send(&Notice::Warning(UNAVAILABLE.into())).await,
        };
        if package.update.build > want {
            return wire.send(&Notice::Update(package)).await;
        }
        if package.update.build != want {
            return wire.send(&Notice::Warning(UNAVAILABLE.into())).await;
        }


        if last_fetch.is_some_and(|(version, at)| version == want && at.elapsed() < FETCH_INTERVAL)
        {
            return wire
                .send(&Notice::Warning("请稍等 10 秒再重试更新".into()))
                .await;
        }
        *last_fetch = Some((want, Instant::now()));
        let prepared = timeout(Duration::from_secs(10), self.prepare(&package, packed)).await;


        match self.latest().await {
            Ok(Some(new)) if new.update.build > want => {
                return wire.send(&Notice::Update(new)).await;
            }
            Ok(Some(current)) if current == package => {}
            _ => return wire.send(&Notice::Warning(UNAVAILABLE.into())).await,
        }
        let Ok(Ok((notice, mut f, mut left))) = prepared else {
            return wire.send(&Notice::Warning(UNAVAILABLE.into())).await;
        };


        login.authorized(|| Ok(()))?;
        wire.send(&notice).await?;
        while left != 0 {
            let mut chunk = vec![0; left.min(CHUNK)];
            f.read_exact(&mut chunk).await?;
            left -= chunk.len();
            login.authorized(|| Ok(()))?;
            wire.send_bytes(Bytes::from(chunk)).await?;
        }
        Ok(())
    }
}

pub async fn handle(
    tls: TlsStream<TcpStream>,
    reg: Arc<Registry>,
    relay: RelayService,
    updates: Updates,
    reports: Option<Arc<Reports>>,
    rates: Arc<std::sync::Mutex<crate::Rates>>,
) -> Result<()> {
    let binding = tls
        .get_ref()
        .1
        .export_keying_material([0; 32], EXPORT, None)?;
    let mut wire = Wire::new(tls);
    let login: SignIn = timeout(Duration::from_secs(5), wire.recv()).await??;
    login.check(binding)?;
    let mut changes = reg.watch();
    let p = Arc::new(reg.register(login.device)?);
    let id = p.id;
    let result = run(
        &mut wire,
        &p,
        &mut changes,
        &relay,
        updates,
        reports.as_deref(),
        login.build,
        &rates,
    )
    .await;
    drop(p);
    if !reg.allowed(id) {
        relay.clients().disconnect(id, None);
    }
    result
}
async fn run(
    wire: &mut Channel,
    p: &Arc<Presence>,
    changes: &mut tokio::sync::watch::Receiver<u64>,
    relay: &RelayService,
    updates: Updates,
    reports: Option<&Reports>,
    build: u64,
    rates: &std::sync::Mutex<crate::Rates>,
) -> Result<()> {
    let reg = &p.registry;
    let mut checks = p.observe(build, wire.transport().get_ref().0)?;
    let mut pending: Option<crate::registry::checks::Job> = None;
    let mut published = updates.published.clone();
    let mut upgrades = updates.node.session();
    published.borrow_and_update();
    let mut announced = false;
    let mut refresh = true;
    let mut budget = 24u32;
    let mut epoch = Instant::now();
    let mut last_fetch = None;
    let mut deadline = Instant::now() + Duration::from_secs(65);
    loop {
        if refresh {
            let Some(mut list) = reg.list(p) else {
                let _ = wire
                    .send(&Notice::Warning("这台电脑已被移出或在别处登录".into()))
                    .await;
                return Ok(());
            };
            let allowed = list.allowed;
            list.node_updates = allowed && list.admin && updates.node.enabled();
            timeout(Duration::from_secs(6), wire.send(&Notice::List(list))).await??;
            if allowed && !announced {
                if let Ok(addr) = wire.transport().get_ref().0.peer_addr() {
                    rates
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .credit(addr.ip(), p.id);
                }
                timeout(Duration::from_secs(6), updates.announce(wire, build)).await??;
                announced = true;
            }
            refresh = false;
        }
        let req: Request = tokio::select! {
            _=tokio::time::sleep_until(deadline)=>anyhow::bail!("presence timeout"),
            change=upgrades.changed()=>{
                change?;
                let message = upgrades.announcement(p)?;
                timeout(Duration::from_secs(6), wire.send(&message)).await??;
                continue;
            },
            release=published.changed()=>{
                release?;
                if reg.allowed(p.id)&&reg.list(p).is_some_and(|roster|roster.allowed){
                    timeout(Duration::from_secs(6),updates.announce(wire,build)).await??;
                }
                continue
            },
            changed=changes.changed()=>{changed?; refresh=true; continue;},
            Some(mut job)=checks.recv()=>{
                if job.start(p) {
                    timeout(Duration::from_secs(3),wire.send(&Notice::Diagnose(job.check))).await??;
                    pending=Some(job);
                }
                continue
            },
            msg=wire.recv()=>msg?,
        };
        if epoch.elapsed() >= Duration::from_secs(10) {
            budget = 24;
            epoch = Instant::now();
        }
        ensure!(budget > 0, "message rate");
        budget -= 1;
        deadline = Instant::now() + Duration::from_secs(65);
        p.touch(wire.transport().get_ref().0);
        match req {
            Request::WatchNodeUpgrade => {
                let message = upgrades.announcement(p)?;
                timeout(Duration::from_secs(6), wire.send(&message)).await??;
            }
            Request::ApplyNodeUpgrade { build, sha256 } => {
                let accepted = upgrades.approve(p, &updates.node, build, &sha256)?;
                timeout(Duration::from_secs(6), wire.send(&Notice::NodeUpgradeResult { accepted })).await??;
            }
            Request::ReadPolicy | Request::SetPolicy { .. } => {
                let change=match req {
                    Request::SetPolicy{expected,next}=>Some((expected,next)),
                    _=>None,
                };
                let login=p.clone();
                let reply=tokio::task::spawn_blocking(move||login.manage(change)).await??;
                timeout(Duration::from_secs(5),wire.send(&reply)).await??;
            }
            Request::Pair(peer, on) => {
                if reg.select_pair(p, peer, on).is_err() {
                    wire.send(&Notice::Warning("组网状态已变化，请重新选择设备".into()))
                        .await?;
                }
            }
            Request::CheckAck(round) => {
                if let Some(j) = pending.as_mut().filter(|j| j.check.round == round) {
                    j.ack();
                }
            }
            Request::Checked(round, result) => {
                if pending.as_ref().is_some_and(|j| j.check.round == round) {
                    if let Some(j) = pending.take() {
                        j.finish(p, result);
                    }
                }
            }
            Request::Ping => timeout(Duration::from_secs(5), wire.send(&Notice::Pong)).await??,
            Request::Rename(name) => reg.rename(p, name)?,
            Request::Admit(id) => {
                if reg.update_member(p, id, true).is_err() {
                    wire.send(&Notice::Warning("设备已离线或列表已满".into()))
                        .await?;
                }
            }
            Request::Remove(id) => {
                reg.update_member(p, id, false)?;
                relay.clients().disconnect(id, None);
            }
            Request::Check if reg.allowed(p.id) => updates.announce(wire, build).await?,
            Request::UploadLogs { len, sha256 } => {
                if let Some(reports) = reports.filter(|_|reg.policy().reports) {
                    reports.upload(wire, p, len as usize, sha256).await?;
                } else {
                    // Clients send the frames immediately; consume them before resuming JSON.
                    crate::reports::decline(wire, p, len as usize, sha256).await?;
                }
                deadline = Instant::now() + Duration::from_secs(65);
            }
            Request::Fetch(want) | Request::FetchPacked(want)
                if reg.list(p).is_some_and(|r| r.allowed) =>
            {
                timeout(
                    Duration::from_secs(150),
                    updates.deliver(
                        wire,
                        p,
                        build,
                        want,
                        matches!(req, Request::FetchPacked(_)),
                        &mut last_fetch,
                    ),
                )
                .await??;
                deadline = Instant::now() + Duration::from_secs(65);
            }
            _ => anyhow::bail!("unexpected request"),
        }
    }
}

#[cfg(test)]
#[path = "presence_tests.rs"]
mod tests;
