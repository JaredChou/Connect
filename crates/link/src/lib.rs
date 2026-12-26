//! Bounded control messages. The cloud never receives a session's media keys.
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use iroh_base::{PublicKey, SecretKey, Signature};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::codec::{Framed, LengthDelimitedCodec};

pub mod directory;
#[cfg(windows)]
pub mod identity;
pub mod reports;
pub mod official;

pub const DIRECTORY: &[u8] = b"connect-presence/1";
pub const SESSION: &[u8] = b"connect-session/1";
pub const NETWORK: &[u8] = b"connect-lan/1";
pub const EXPORT: &[u8] = b"EXPORTER-Connect-Presence-v1";
pub const RENDEZVOUS: &[u8] = b"connect-pair-tcp/1";
pub const PAIR_BIND: &[u8] = b"EXPORTER-Connect-Rendezvous-v1";

/// Each participant signs its connection to the pinned node. Neither
/// participant supplies a target IP or port. Only the observed source can
/// be returned, and only after the other participant matches the ticket.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairTicket {
    pub id: Id,
    pub peer: Id,
    pub round: [u8; 32],
    pub lane: u8,
    proof: String,
}
impl PairTicket {
    fn signed(&self, binding: [u8; 32]) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(PAIR_BIND);
        h.update(binding);
        h.update(self.id.as_bytes());
        h.update(self.peer.as_bytes());
        h.update(self.round);
        h.update([self.lane]);
        h.finalize().into()
    }
    pub fn new(key: &SecretKey, peer: Id, round: [u8; 32], lane: u8, binding: [u8; 32]) -> Self {
        let mut pair = Self { id:key.public(), peer, round, lane, proof:String::new() };
        pair.proof = hex::encode(key.sign(&pair.signed(binding)).to_bytes());
        pair
    }
    pub fn check(&self, binding: [u8; 32]) -> Result<()> {
        ensure!(self.id!=self.peer && self.lane<2 && self.round != [0;32]);
        self.id.verify(&self.signed(binding), &signature(&self.proof)?)?;
        Ok(())
    }
}
pub const PORT: u16 = 4433;
pub const MAX_UPDATE: usize = 48 * 1024 * 1024;
pub const CHUNK: usize = 48 * 1024;
pub const MAX_PEERS: usize = 16;
pub const CHECK_BUILD: u64 = 1;
pub const AUTO_GROUP: usize = 6;
pub type Id = PublicKey;

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct Device {
    pub id: Id,
    pub name: String,
    pub computer: String,
}

pub fn valid_label(label: &str, limit: usize) -> bool {
    let n = label.chars().count();
    (1..=limit).contains(&n) && label.trim()==label &&
    label.chars().all(|c| !c.is_control() && !matches!(c, '\u{ad}'|'\u{61c}'|'\u{200b}'..='\u{200f}'|'\u{2028}'..='\u{202e}'|'\u{2060}'..='\u{206f}'|'\u{feff}'))
}
impl Device {
    pub fn valid(&self) -> bool {
        valid_label(&self.name, 16) && valid_label(&self.computer, 63)
    }
    pub fn badge(&self) -> String {
        let s = hex::encode_upper(&self.id.as_bytes()[..5]);
        format!("{}-{}", &s[..5], &s[5..])
    }
}
#[derive(Serialize, Deserialize, Clone)]
pub struct SignIn {
    pub device: Device,
    pub proof: String,
    pub build: u64,
}
impl SignIn {
    pub fn new(key: &SecretKey, device: Device, build: u64, channel: [u8; 32]) -> Self {
        Self {
            device,
            proof: hex::encode(key.sign(&channel).to_bytes()),
            build,
        }
    }
    pub fn check(&self, channel: [u8; 32]) -> Result<()> {
        ensure!(self.device.valid(), "invalid device name");
        self.device.id.verify(&channel, &signature(&self.proof)?)?;
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Clone, Default, PartialEq, Eq, Debug)]
pub struct Roster {
    pub allowed: bool,
    pub admin: bool,
    /// Only the node owner may subscribe, and only for a managed installation.
    #[serde(default)]
    pub node_updates: bool,
    #[serde(default)]
    pub accept_reports: bool,
    #[serde(default)]
    pub tcp_rendezvous: bool,
    pub peers: Vec<Device>,
    pub pending: Vec<Device>,
    pub offline: Vec<Id>,
    // Historical names are owner-only display data. They never authorize
    // connections or allocate addresses, even if this field is absent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub offline_details: Vec<Member>,
    // The node assigns a stable final octet to each admitted device, independent of display names.
    #[serde(default)]
    pub leases: std::collections::BTreeMap<Id, u8>,
    // Sparse groups still advertise the complete address book. Only these
    // peers should keep background RTT / auto-LAN connections alive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<std::collections::BTreeSet<Id>>,
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub id: Id,
    pub host: Option<u8>,
    pub device: Option<Device>,
}
pub fn private_ip(owner: Id, host: u8) -> Option<std::net::Ipv4Addr> {
    if !(2..=254).contains(&host) {
        return None;
    }
    let key = owner.as_bytes();
    Some(std::net::Ipv4Addr::new(
        100,
        108 + (key[1] & 3),
        key[0],
        host,
    ))
}
impl Roster {
    pub fn member(&self, id: Id) -> Option<Member> {
        if !self.admin || !self.allowed {
            return None;
        }
        if let Some(d) = self.peers.iter().find(|d| d.id == id) {
            return Some(Member {
                id,
                host: self.leases.get(&id).copied(),
                device: Some(d.clone()),
            });
        }
        if !self.offline.contains(&id) {
            return None;
        }
        Some(
            self.offline_details
                .iter()
                .find(|m| m.id == id)
                .cloned()
                .unwrap_or(Member {
                    id,
                    host: None,
                    device: None,
                }),
        )
    }
    pub fn valid_members(&self, me: Id) -> bool {
        if self.offline.is_empty() && self.offline_details.is_empty() {
            return true;
        }
        if !self.allowed
            || !self.admin
            || self.peers.len() + self.offline.len() >= MAX_PEERS
            || self.offline_details.len() > self.offline.len()
        {
            return false;
        }
        let mut unseen = std::collections::BTreeSet::new();
        let mut used: std::collections::BTreeSet<u8> = self.leases.values().copied().collect();
        self.offline
            .iter()
            .all(|id| *id != me && !self.leases.contains_key(id) && unseen.insert(*id))
            && self.offline_details.iter().all(|m| {
                unseen.remove(&m.id)
                    && m.host
                        .is_some_and(|h| (2..=254).contains(&h) && used.insert(h))
                    && m.device.as_ref().is_none_or(|d| d.id == m.id && d.valid())
            })
    }
    pub fn wants(&self, id: Id) -> bool {
        self.background
            .as_ref()
            .is_none_or(|peers| peers.contains(&id))
    }
    pub fn selected(&self, me: Id) -> Self {
        let mut r = self.clone();
        r.peers.retain(|p| self.wants(p.id));
        r.leases.retain(|id, _| *id == me || self.wants(*id));
        r
    }
    pub fn address(&self, owner: Id, id: Id) -> Option<std::net::Ipv4Addr> {
        if !self.allowed {
            return None;
        }
        private_ip(owner, *self.leases.get(&id)?)
    }
    pub fn valid_leases(&self, me: Id) -> bool {
        if !self.allowed {
            return self.leases.is_empty();
        }
        let mut used = [false; 256];
        self.leases.len() == self.peers.len() + 1
            && self.leases.contains_key(&me)
            && self
                .peers
                .iter()
                .all(|p| p.id != me && self.leases.contains_key(&p.id))
            && self.leases.values().all(|&ip| {
                (2..=254).contains(&ip) && !std::mem::replace(&mut used[ip as usize], true)
            })
    }
}
// No free-form payload, destination address, file name or command is accepted.
// The peer must also be in the recipient's current authenticated roster.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Check {
    pub round: u64,
    pub peer: Option<Id>,
    pub pair: bool,
    #[serde(default)]
    pub simultaneous: bool,
}
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanCheck {
    OnDemand,
    Disabled,
    Manual,
    NoPeer,
    Offline,
    Waiting,
    Adapter,
    Denied,
    AdapterError,
    Conflict,
    Ready,
    Timeout,
    Busy,
}
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PathCheck {
    pub connected: bool,
    pub sent: u8,
    pub echoes: u8,
    pub min_ms: Option<u32>,
    pub direct_echo: bool,
    pub relay_echo: bool,
    pub relay_exchange: bool,
    // Optional on earlier builds. No socket addresses or stable network IDs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidates: Option<CandidateCheck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcp_open: Option<OpenCheck>,
}
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenCheck {
    pub matched: u8,
    pub bound: u8,
    pub connected: u8,
    pub verified: u8,
    pub changed_port: u8,
    pub echo_ms: Option<u32>,
}
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CandidateCheck {
    pub public_v4: bool,
    pub public_v6: bool,
    pub peer_v4: bool,
    pub peer_v6: bool,
    pub mapping_varies: Option<bool>,
}
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckResult {
    pub udp_ms: Option<u32>,
    pub relay_connected: bool,
    pub auto_lan: bool,
    pub lan: LanCheck,
    pub virtual_ping_ms: Option<u32>,
    pub path: Option<PathCheck>,
}
#[derive(Serialize, Deserialize, Clone)]
pub enum Request {
    ReadPolicy,
    SetPolicy { expected: NodePolicy, next: NodePolicy },
    /// Explicit subscription keeps older clients from receiving unknown variants.
    WatchNodeUpgrade,
    /// Approve only the exact, locally staged, verified node image we were shown.
    ApplyNodeUpgrade { build: u64, sha256: String },
    Pair(Id, bool),
    Ping,
    CheckAck(u64),
    Checked(u64, CheckResult),
    Rename(String),
    Admit(Id),
    Remove(Id),
    Fetch(u64),
    FetchPacked(u64),
    Check,
    UploadLogs { len: u32, sha256: String },
}
#[derive(Serialize, Deserialize, Clone)]
pub enum Notice {
    Policy { current: NodePolicy, result: PolicyResult },
    NodeUpgrade { offer: Option<SignedUpdate> },
    NodeUpgradeResult { accepted: bool },
    Diagnose(Check),
    List(Roster),
    Update(SignedUpdate),
    Sending(u64),
    Packed(SignedUpdate),
    Current,
    Warning(String),
    Pong,
    LogsStored { sha256: String, accepted: bool },
}
/// Deliberately excludes file paths, IP addresses, credentials, executable
/// updates and listener configuration. No arbitrary RPC or shell commands.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(deny_unknown_fields)]
pub struct NodePolicy {
    pub allow_join: bool,
    pub relay: bool,
    pub rendezvous: bool,
    pub reports: bool,
}
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum PolicyResult { Read, Applied, Conflict, Unavailable }
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(deny_unknown_fields)]
pub struct Update {
    pub build: u64,
    pub version: String,
    pub len: u64,
    pub sha256: String,
}
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(deny_unknown_fields)]
pub struct SignedUpdate {
    pub update: Update,
    pub signature: String,
}

impl Update {
    pub fn for_binary(build: u64, version: String, body: &[u8]) -> Self {
        Self {
            build,
            version,
            len: body.len() as u64,
            sha256: hex::encode(Sha256::digest(body)),
        }
    }
    fn payload(&self) -> Result<Vec<u8>> {
        ensure!(
            self.len > 0
                && self.len <= MAX_UPDATE as u64
                && self.build > 0
                && self.sha256.len() == 64
                && self.sha256.bytes().all(|x| x.is_ascii_hexdigit())
                && (1..=32).contains(&self.version.len())
                && self
                    .version
                    .bytes()
                    .all(|x| x.is_ascii_alphanumeric() || b".-".contains(&x)),
            "release bounds"
        );
        let mut msg = b"Connect release / windows-x86_64 / v1\0".to_vec();
        serde_json::to_writer(&mut msg, self)?;
        Ok(msg)
    }
    pub fn sign(self, key: &SecretKey) -> Result<SignedUpdate> {
        let signature = hex::encode(key.sign(&self.payload()?).to_bytes());
        Ok(SignedUpdate {
            update: self,
            signature,
        })
    }
    pub fn matches(&self, bytes: &[u8]) -> bool {
        bytes.len() as u64 == self.len && self.sha256 == hex::encode(Sha256::digest(bytes))
    }
}
impl SignedUpdate {
    pub fn packed_label(&self) -> String {
        format!(
            "xz.{}",
            self.update.sha256.chars().take(26).collect::<String>()
        )
    }
    pub fn check_packed(&self, archive: &Self, key: Id, current: u64) -> Result<()> {
        self.verify(key, current)?;
        archive.verify(key, current)?;
        ensure!(
            self.update.build == archive.update.build
                && archive.update.version == self.packed_label()
                && archive.update.len < self.update.len,
            "archive mismatch"
        );
        Ok(())
    }
    pub fn verify(&self, key: Id, current: u64) -> Result<()> {
        ensure!(self.update.build > current, "build rollback rejected");
        key.verify(&self.update.payload()?, &signature(&self.signature)?)?;
        Ok(())
    }
}
fn signature(sig: &str) -> Result<Signature> {
    let mut raw = [0; 64];
    hex::decode_to_slice(sig, &mut raw)?;
    Ok(Signature::from_bytes(&raw))
}

pub struct Wire<T>(Framed<T, LengthDelimitedCodec>);
impl<T: AsyncWrite + AsyncRead + Unpin> Wire<T> {
    pub fn transport(&self) -> &T {
        self.0.get_ref()
    }
    pub fn new(io: T) -> Self {
        Self::with_limit(io, 64 * 1024)
    }
    pub fn with_limit(io: T, limit: usize) -> Self {
        let codec = LengthDelimitedCodec::builder()
            .max_frame_length(limit)
            .new_codec();
        Self(Framed::with_capacity(io, codec, 1024))
    }
    pub async fn send<V: Serialize>(&mut self, msg: &V) -> Result<()> {
        self.send_bytes(serde_json::to_vec(msg)?.into()).await
    }
    pub async fn recv<V: DeserializeOwned>(&mut self) -> Result<V> {
        Ok(serde_json::from_slice(&self.bytes().await?)?)
    }
    pub async fn send_bytes(&mut self, b: Bytes) -> Result<()> {
        self.0.send(b).await?;
        Ok(())
    }
    pub async fn bytes(&mut self) -> Result<Bytes> {
        Ok(self.0.next().await.context("closed")??.freeze())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pair_requires_the_same_channel_peer_and_role() {
        let key = SecretKey::generate();
        let other = SecretKey::generate();
        let mut v = PairTicket::new(&key, other.public(), [9;32], 0, [8;32]);
        assert!(v.check([8;32]).is_ok());
        assert!(v.check([1;32]).is_err());
        v.lane=1;
        assert!(v.check([8;32]).is_err());
        v.lane=0;
        v.peer=key.public();
        assert!(v.check([8;32]).is_err());
    }
    #[test]
    fn messages_have_session_proof() {
        let key = SecretKey::generate();
        let login = SignIn::new(
            &key,
            Device {
                id: key.public(),
                name: "小鱼".into(),
                computer: "DESKTOP-01".into(),
            },
            1,
            [1; 32],
        );
        assert!(login.check([1; 32]).is_ok());
        assert!(login.check([2; 32]).is_err());
        let mut fake = login;
        fake.device.id = SecretKey::generate().public();
        assert!(fake.check([1; 32]).is_err());
    }
    #[test]
    fn release_is_bound_to_build_and_content() {
        let k = SecretKey::generate();
        let mut package = Update::for_binary(2, "0.2".into(), b"windows")
            .sign(&k)
            .unwrap();
        assert!(package.verify(k.public(), 1).is_ok());
        assert!(package.verify(k.public(), 2).is_err());
        assert!(!package.update.matches(b"windoWs"));
        assert!(package.verify(SecretKey::generate().public(), 1).is_err());
        package.update.build = 3;
        assert!(package.verify(k.public(), 1).is_err());
    }
    #[test]
    fn display_names_cannot_fake_another_row() {
        for name in [
            " ",
            "\n",
            "x\u{202e}xyz",
            "abc\u{200b}",
            "转\n行",
            "12345678901234567",
        ] {
            assert!(!valid_label(name, 16));
        }
        assert!(valid_label("晴 · 雪", 16));
    }
    #[tokio::test]
    async fn frame_bound_checked_before_allocation() {
        use tokio::io::AsyncWriteExt;
        let (mut tx, rx) = tokio::io::duplex(64);
        tx.write_u32(u32::MAX).await.unwrap();
        assert!(Wire::new(rx).bytes().await.is_err());
    }
}
