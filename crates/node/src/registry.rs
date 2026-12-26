use anyhow::{Result, ensure};
use connect_link::{Device, Id, MAX_PEERS, Roster, valid_label};
use iroh_relay::server::{Access, AccessControl, ClientRequest};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};
use tokio::sync::watch;
#[path = "checks.rs"]
pub mod checks;

#[derive(Default)]
struct Devices {
    trusted: BTreeMap<Id, u8>,
    history: BTreeMap<Id, Device>,
    history_dirty: bool,
    live: BTreeMap<Id, (u64, Device)>,
    health: BTreeMap<Id, checks::Health>,
    links: BTreeSet<(Id, Id)>,
    round: u64,
    next: u64,
}
fn pair(a: Id, b: Id) -> (Id, Id) {
    (a.min(b), a.max(b))
}
impl Devices {
    fn refresh_links(&mut self) {
        let online: BTreeSet<_> = self
            .live
            .keys()
            .filter(|k| self.trusted.contains_key(*k))
            .copied()
            .collect();
        self.links
            .retain(|(a, b)| online.contains(a) && online.contains(b));
        if online.len() <= connect_link::AUTO_GROUP {
            for a in &online {
                for b in &online {
                    if a < b {
                        self.links.insert((*a, *b));
                    }
                }
            }
        }
    }
}
pub struct Registry {
    owner: Option<Id>,
    policy: std::sync::RwLock<connect_link::NodePolicy>,
    settings: std::sync::OnceLock<(crate::config::Paths,crate::config::Settings)>,
    devices: Mutex<Devices>,
    store: PathBuf,
    events: watch::Sender<u64>,
}
pub struct Presence {
    pub id: Id,
    ticket: u64,
    pub(crate) registry: Arc<Registry>,
}
impl Presence {
    pub fn administrator<T>(&self, commit: impl FnOnce() -> Result<T>) -> Result<T> {
        ensure!(Some(self.id) == self.registry.owner, "administrator required");
        self.authorized(commit)
    }

    pub fn manage(&self, change: Option<(connect_link::NodePolicy,connect_link::NodePolicy)>) -> Result<connect_link::Notice> {
        use connect_link::{Notice,PolicyResult as Status};
        self.administrator(||{
            let r=&self.registry;
            let mut current=r.policy.write().unwrap_or_else(|e|e.into_inner());
            let result=if let Some((expected,next))=change {
                let (paths,base)=r.settings.get().ok_or_else(||anyhow::anyhow!("node settings unavailable"))?;
                let mut cfg=base.clone();
                cfg.apply(*current);
                if *current!=expected {
                    Status::Conflict
                }else if paths.save_policy(&cfg,next).is_err() {
                    Status::Unavailable
                }else{
                    *current=next;
                    r.changed();
                    Status::Applied
                }
            }else{Status::Read};
            Ok(Notice::Policy{current:*current,result})
        })
    }


    pub fn authorized<T>(&self, commit: impl FnOnce() -> Result<T>) -> Result<T> {
        let state = self.registry.lock();
        ensure!(
            state.trusted.contains_key(&self.id)
                && state.live.get(&self.id).is_some_and(|v| v.0 == self.ticket),
            "expired login"
        );
        commit()
    }
}
impl Drop for Presence {
    fn drop(&mut self) {
        let mut state = self.registry.lock();
        if state.live.get(&self.id).is_some_and(|d| d.0 == self.ticket) {
            state.live.remove(&self.id);
            state.refresh_links();
            if state.trusted.contains_key(&self.id) {
                if let Some(h) = state.health.get_mut(&self.id) {
                    h.tx = None;
                }
            } else {
                state.health.remove(&self.id);
            }
            self.registry.changed();
        }
    }
}
impl std::fmt::Debug for Registry {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("Private network")
    }
}
fn lease(map: &mut BTreeMap<Id, u8>, id: Id) -> Result<()> {
    if map.contains_key(&id) {
        return Ok(());
    }
    let start = (u16::from_le_bytes([id.as_bytes()[2], id.as_bytes()[3]]) as usize) % 253;
    for offset in 0..253 {
        let n = (2 + (start + offset) % 253) as u8;
        if !map.values().any(|&v| v == n) {
            map.insert(id, n);
            return Ok(());
        }
    }
    anyhow::bail!("no address available")
}
impl Registry {


    fn remember(&self, state: &mut Devices, id: Id) {
        if Some(id) == self.owner {
            return;
        }
        if state.trusted.contains_key(&id) {
            let Some((_, device)) = state.live.get(&id) else {
                return;
            };
            if !state.history_dirty && state.history.get(&id) == Some(device) {
                return;
            }
            state.history.insert(id, device.clone());
        } else if state.history.remove(&id).is_none() && !state.history_dirty {
            return;
        }
        let path = self.store.with_extension("profiles.json");
        let tmp = self.store.with_extension("profiles.new");
        let saved = (|| -> Result<()> {
            fs::write(&tmp, serde_json::to_vec(&state.history)?)?;
            fs::rename(&tmp, &path)?;
            Ok(())
        })();
        state.history_dirty = saved.is_err();
        if state.history_dirty {
            let _ = fs::remove_file(tmp);
            eprintln!("Could not persist device labels");
        }
    }
    pub fn open(owner: Option<Id>, store: PathBuf, allow_join: bool, relay: bool) -> Result<Arc<Self>> {
        ensure!(owner.is_some() || !store.try_exists()?, "members exist but owner.pub is missing");
        let mut trusted: BTreeMap<Id, u8> = match fs::read(&store) {
            Ok(bytes) => {
                if let Ok(map) = serde_json::from_slice(&bytes) {
                    map
                } else {
                    let old: BTreeSet<Id> = serde_json::from_slice(&bytes)?;
                    let mut map = BTreeMap::new();
                    lease(&mut map, owner.ok_or_else(|| anyhow::anyhow!("missing owner"))?)?;
                    for id in old {
                        lease(&mut map, id)?;
                    }
                    map
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e.into()),
        };
        if let Some(owner) = owner {
            lease(&mut trusted, owner)?;
        }
        let mut used = BTreeSet::new();
        ensure!(
            trusted.len() <= MAX_PEERS
                && trusted
                    .values()
                    .all(|v| (2..=254).contains(v) && used.insert(*v)),
            "invalid network membership"
        );
        let profiles = store.with_extension("profiles.json");
        let mut history: BTreeMap<Id, Device> = fs::metadata(&profiles)
            .ok()
            .filter(|info| info.is_file() && info.len() <= 32 * 1024)
            .and_then(|_| fs::read(&profiles).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        history
            .retain(|id, d| Some(*id) != owner && trusted.contains_key(id) && *id == d.id && d.valid());
        Ok(Arc::new(Self {
            owner,
            policy: std::sync::RwLock::new(connect_link::NodePolicy{allow_join, relay, rendezvous:true, reports:true}),
            settings: std::sync::OnceLock::new(),
            devices: Mutex::new(Devices {
                trusted,
                history,
                ..Default::default()
            }),
            store,
            events: watch::channel(0).0,
        }))
    }
    pub fn initialize(&self, paths:crate::config::Paths, cfg:crate::config::Settings)->Result<()> {
        let flags=cfg.policy();
        ensure!(self.settings.set((paths,cfg)).is_ok());
        *self.policy.write().unwrap_or_else(|e|e.into_inner())=flags;
        Ok(())
    }
    pub fn policy(&self)->connect_link::NodePolicy {
        *self.policy.read().unwrap_or_else(|e|e.into_inner())
    }
    #[cfg(unix)]
    pub fn reload(&self)->Result<()> {
        let (paths,initial)=self.settings.get().ok_or_else(||anyhow::anyhow!("missing configuration"))?;
        let mut live=self.policy.write().unwrap_or_else(|e|e.into_inner());
        let _lock=paths.edit_lock()?;
        let cfg=paths.settings()?;
        let mut allowed=initial.clone();
        allowed.apply(cfg.policy());
        ensure!(allowed==cfg,"listener, capacity, diagnostics or update settings require restart");
        *live=cfg.policy();
        self.changed();
        Ok(())
    }
    fn lock(&self) -> MutexGuard<'_, Devices> {
        self.devices.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn changed(&self) {
        self.events.send_modify(|v| *v = v.wrapping_add(1));
    }
    pub fn watch(&self) -> watch::Receiver<u64> {
        self.events.subscribe()
    }
    pub fn register(self: &Arc<Self>, device: Device) -> Result<Presence> {
        let id = device.id;
        let mut state = self.lock();
        ensure!(device.valid(), "name");
        if !state.trusted.contains_key(&id) {
            ensure!(self.owner.is_some() && self.policy().allow_join, "enrollment disabled");
            ensure!(
                state
                    .live
                    .keys()
                    .filter(|k| !state.trusted.contains_key(*k))
                    .count()
                    < 8,
                "pending capacity"
            );
        }
        state.next += 1;
        let ticket = state.next;
        if let Some(h) = state.health.get_mut(&id) {
            h.tx = None;
        }
        state.live.insert(id, (ticket, device));
        self.remember(&mut state, id);
        state.refresh_links();
        self.changed();
        Ok(Presence {
            id,
            ticket,
            registry: self.clone(),
        })
    }
    pub fn select_pair(&self, p: &Presence, id: Id, connect: bool) -> Result<()> {
        let mut s = self.lock();
        ensure!(
            id != p.id
                && s.live.get(&p.id).is_some_and(|x| x.0 == p.ticket)
                && s.trusted.contains_key(&p.id)
                && s.trusted.contains_key(&id)
                && s.live.contains_key(&id)
        );
        ensure!(
            s.live.keys().filter(|k| s.trusted.contains_key(*k)).count() > connect_link::AUTO_GROUP
        );
        let edge = pair(p.id, id);
        if if connect {
            s.links.insert(edge)
        } else {
            s.links.remove(&edge)
        } {
            self.changed();
        }
        Ok(())
    }
    pub fn allowed(&self, id: Id) -> bool {
        let state = self.lock();
        state.trusted.contains_key(&id) && state.live.contains_key(&id)
    }
    pub fn update_member(&self, source: &Presence, id: Id, admit: bool) -> Result<()> {
        let mut state = self.lock();
        ensure!(
            Some(source.id) == self.owner
                && state
                    .live
                    .get(&source.id)
                    .is_some_and(|p| p.0 == source.ticket)
                && Some(id) != self.owner,
            "only owner can edit members"
        );
        let mut next = state.trusted.clone();
        if admit {
            ensure!(
                self.policy().allow_join && state.live.contains_key(&id) && next.len() < MAX_PEERS,
                "request expired"
            );
            lease(&mut next, id)?;
        } else {
            next.remove(&id);
        }
        let tmp = self.store.with_extension("new");
        fs::write(&tmp, serde_json::to_vec(&next)?)?;
        fs::rename(&tmp, &self.store)?;
        state.trusted = next;
        self.remember(&mut state, id);
        if !admit {
            state.live.remove(&id);
            state.health.remove(&id);
        }
        state.refresh_links();
        self.changed();
        Ok(())
    }
    pub fn rename(&self, p: &Presence, name: String) -> Result<()> {
        ensure!(valid_label(&name, 16), "name");
        let mut state = self.lock();
        let Some((_, d)) = state.live.get_mut(&p.id).filter(|v| v.0 == p.ticket) else {
            anyhow::bail!("expired")
        };
        if d.name != name {
            d.name = name;
            self.remember(&mut state, p.id);
            self.changed();
        }
        Ok(())
    }
    pub fn list(&self, p: &Presence) -> Option<Roster> {
        let state = self.lock();
        if state.live.get(&p.id)?.0 != p.ticket {
            return None;
        }
        let mut list = Roster {
            accept_reports: self.policy().reports && state.trusted.contains_key(&p.id),
            tcp_rendezvous: self.policy().rendezvous && state.trusted.contains_key(&p.id),
            admin: Some(p.id) == self.owner,
            allowed: state.trusted.contains_key(&p.id),
            ..Default::default()
        };
        if list.allowed {
            list.leases.insert(p.id, state.trusted[&p.id]);
            for (id, (_, device)) in &state.live {
                if *id == p.id {
                    continue;
                }
                if state.trusted.contains_key(id) {
                    list.peers.push(device.clone());
                    list.leases.insert(*id, state.trusted[id]);
                } else if list.admin {
                    list.pending.push(device.clone());
                }
            }
            if list.peers.len() >= connect_link::AUTO_GROUP
                && state.health.get(&p.id).is_some_and(checks::supports_pairs)
            {
                list.background = Some(
                    list.peers
                        .iter()
                        .filter(|d| state.links.contains(&pair(p.id, d.id)))
                        .map(|p| p.id)
                        .collect(),
                );
            }
            if list.admin {
                list.offline = state
                    .trusted
                    .keys()
                    .filter(|id| !state.live.contains_key(*id))
                    .copied()
                    .collect();
                list.offline_details = list
                    .offline
                    .iter()
                    .map(|id| connect_link::Member {
                        id: *id,
                        host: state.trusted.get(id).copied(),
                        device: state.history.get(id).cloned(),
                    })
                    .collect();
            }
        }
        Some(list)
    }
}
impl AccessControl for Registry {
    async fn on_connect(&self, req: &ClientRequest) -> Access {
        let id = req.endpoint_id();
        let mut state = self.lock();
        if self.policy().relay && state.trusted.contains_key(&id) && state.live.contains_key(&id) {
            let h = state.health.entry(id).or_default();
            h.relays.insert(req.connection_id());
            h.relay_joins = h.relay_joins.saturating_add(1);
            Access::Allow
        } else {
            Access::Deny { reason: None }
        }
    }
    fn on_disconnect(&self, id: Id, conn: iroh_relay::server::ConnectionId) {
        if let Some(h) = self.lock().health.get_mut(&id) {
            h.relays.remove(&conn);
        }
    }
}
