use anyhow::{Context, Result, ensure};
use connect_link::Id;
use rustls::{RootCertStore, client::danger::ServerCertVerifier, pki_types::{CertificateDer, ServerName, UnixTime}};
use serde::{Deserialize, Serialize};
use std::{env, fs, io::Write, net::{Ipv4Addr, SocketAddr}, path::{Path, PathBuf}, sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub public_ip: Ipv4Addr,
    pub listen_ip: Ipv4Addr,
    pub port: u16,
    pub allow_join: bool,
    pub relay: bool,
    pub quic_discovery: bool,
    pub rendezvous: bool,
    pub diagnostics: bool,
    pub reports: bool,
    pub updates: bool,
    pub max_connections: usize,
    pub relay_bytes_per_second: u32,
    pub relay_burst_bytes: u32,
}

impl Settings {
    pub fn policy(&self) -> connect_link::NodePolicy {
        connect_link::NodePolicy { allow_join:self.allow_join, relay:self.relay,
            rendezvous:self.rendezvous, reports:self.reports }
    }
    pub fn apply(&mut self, p: connect_link::NodePolicy) {
        self.allow_join=p.allow_join;
        self.relay=p.relay;
        self.rendezvous=p.rendezvous;
        self.reports=p.reports;
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(!self.public_ip.is_unspecified() && !self.public_ip.is_multicast()
            && !self.public_ip.is_broadcast(), "public_ip must be a unicast IPv4 address");
        ensure!(!self.listen_ip.is_multicast() && !self.listen_ip.is_broadcast(), "invalid listen_ip");
        ensure!(self.public_ip.is_loopback() == self.listen_ip.is_loopback(),
            "loopback public_ip requires loopback listen_ip and vice versa");
        ensure!(self.port != 0, "port must be 1..65535");
        // 16 members + 8 pending logins must still leave room for handshakes and health checks.
        ensure!((32..=4096).contains(&self.max_connections), "max_connections must be 32..4096");
        ensure!(self.relay_bytes_per_second > 0 && self.relay_burst_bytes >= 65536,
            "relay rate must be positive and burst >= 65536 bytes");
        Ok(())
    }
    pub fn bind(&self) -> SocketAddr { (self.listen_ip, self.port).into() }
    pub fn address(&self) -> SocketAddr { (self.public_ip, self.port).into() }
    fn server_name(&self) -> ServerName<'static> { ServerName::IpAddress(self.address().ip().into()) }
}

#[derive(Clone)]
pub struct Paths {
    pub config: PathBuf,
    pub data: PathBuf,
    pub runtime: PathBuf,
}

fn private_dir(dir: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    ensure!(dir.symlink_metadata()?.is_dir(), "expected a directory: {}", dir.display());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(dir.metadata()?.permissions().mode() & 0o077 == 0,
            "{} must be private (chmod 700)", dir.display());
    }
    Ok(())
}

// New secrets are never overwritten, including on interrupted initialization.
fn create(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().context("no parent")?)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(path)?;
    Ok(())
}

pub fn public(path: &Path) -> Result<Option<Id>> {
    if !path.try_exists()? { return Ok(None); }
    let bytes: [u8; 32] = fs::read(path)?.try_into().ok().context("public key must be 32 raw bytes")?;
    ensure!(bytes != [0; 32], "zero public key");
    Ok(Some(Id::from_bytes(&bytes)?))
}

impl Paths {
    pub fn from_env() -> Self {
        let path = |name: &str, default: &str| PathBuf::from(env::var_os(name).unwrap_or_else(|| default.into()));
        Self {
            config: path("CONNECT_CONFIG", "/etc/connect-node"),
            data: path("CONNECT_DATA", "/var/lib/connect-node"),
            runtime: path("RUNTIME_DIRECTORY", "/run/connect-node"),
        }
    }

    pub fn settings(&self) -> Result<Settings> {
        let path = self.config.join("node.json");
        let meta = path.symlink_metadata().context("node.json unavailable; run init first")?;
        ensure!(meta.is_file() && meta.len() <= 16384, "invalid node.json");
        let cfg: Settings = serde_json::from_slice(&fs::read(&path)
            .with_context(|| format!("{} not found; run init first", path.display()))?)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn save_policy(&self, expected: &Settings, policy: connect_link::NodePolicy) -> Result<Settings> {
        let _lock = self.edit_lock()?;
        let mut cfg = self.settings()?;
        ensure!(&cfg == expected, "configuration changed; reload first");
        cfg.apply(policy);
        cfg.validate()?;
        let mut temp = tempfile::NamedTempFile::new_in(&self.config)?;
        serde_json::to_writer_pretty(&mut temp,&cfg)?;
        temp.write_all(b"\n")?;
        temp.as_file().sync_all()?;
        ensure!(&self.settings()? == expected,"concurrent edit");
        temp.persist(self.config.join("node.json"))?;
        #[cfg(unix)]
        fs::File::open(&self.config)?.sync_all()?;
        Ok(cfg)
    }
    pub fn edit_lock(&self) -> Result<fs::File> {
        private_dir(&self.config)?;
        let f=fs::OpenOptions::new().create(true).truncate(false).write(true).open(self.config.join("settings.lock"))?;
        f.try_lock().context("configuration is being updated")?;
        Ok(f)
    }
    pub fn init(&self, ip: Option<Ipv4Addr>) -> Result<()> {
        private_dir(&self.config)?;
        private_dir(&self.data)?;
        let settings = self.config.join("node.json");
        if !settings.try_exists()? {
            let mut cfg: Settings = serde_json::from_str(include_str!("../node.example.json"))?;
            let legacy = self.config.join("address");
            if let Some(ip) = ip.or(if legacy.try_exists()? {
                Some(fs::read_to_string(legacy)?.trim().parse()?)
            } else { None }) {
                cfg.public_ip = ip;
                cfg.listen_ip = if ip.is_loopback() { ip } else { Ipv4Addr::UNSPECIFIED };
            }
            cfg.validate()?;
            create(&settings, &serde_json::to_vec_pretty(&cfg)?)?;
        }
        let cfg = self.settings()?;
        ensure!(ip.is_none_or(|ip| ip == cfg.public_ip), "init cannot change an existing public_ip");
        let cert = self.config.join("node.der");
        let key = self.config.join("tls.key");
        ensure!(cert.try_exists()? == key.try_exists()?, "incomplete TLS identity; restore both node.der and tls.key");
        if !cert.try_exists()? {
            let identity = rcgen::generate_simple_self_signed(vec![cfg.public_ip.to_string()])?;
            create(&key, &identity.signing_key.serialize_der())?;
            create(&cert, identity.cert.der().as_ref())?;
        }
        self.check_certificate(&cfg)?;
        super::configure(&self.config)?;
        Ok(())
    }

    fn roots(&self) -> Result<RootCertStore> {
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from(fs::read(self.config.join("node.der"))?))?;
        Ok(roots)
    }

    pub fn check_certificate(&self, cfg: &Settings) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let key = self.config.join("tls.key").symlink_metadata()?;
            ensure!(key.is_file() && key.permissions().mode() & 0o077 == 0, "tls.key must be a private file (chmod 600)");
        }
        let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
            Arc::new(self.roots()?), iroh_relay::tls::default_provider()).build()?;
        let cert = CertificateDer::from(fs::read(self.config.join("node.der"))?);
        verifier.verify_server_cert(&cert, &[], &cfg.server_name(), &[], UnixTime::now())
            .context("node.der expired or does not match public_ip; restore or intentionally rotate the TLS pair")?;
        Ok(())
    }

    pub fn keys(&self, cfg: &Settings) -> Result<(Option<Id>, Option<Id>)> {
        let owner = public(&self.config.join("owner.pub"))?;
        let signer = public(&self.config.join("updates.pub"))?;
        ensure!(!cfg.updates || signer.is_some(), "updates requires updates.pub");
        ensure!(owner.is_none() || owner != signer, "use different owner and signing keys");
        let pinned = self.data.join("owner.pub");
        if pinned.try_exists()? {
            ensure!(public(&pinned)? == owner, "owner.pub changed or missing; restore the original owner");
        }
        Ok((owner, signer))
    }

    pub fn lock_data(&self, cfg: &Settings) -> Result<fs::File> {
        private_dir(&self.data)?;
        if cfg.diagnostics { private_dir(&self.runtime)?; }
        let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(self.data.join("node.lock"))?;
        lock.try_lock().context("data directory already in use")?;
        Ok(lock)
    }

    pub fn pin_owner(&self, owner: Option<Id>) -> Result<()> {
        let pinned = self.data.join("owner.pub");
        if pinned.try_exists()? {
            ensure!(public(&pinned)? == owner, "unexpected owner change");
        } else if let Some(id) = owner {
            create(&pinned, id.as_bytes())?;
        }
        Ok(())
    }

    pub fn export(&self, cfg: &Settings, owner: Option<Id>, signer: Option<Id>) -> Result<()> {
        let owner = owner.context("copy the administrator's owner.pub to the configuration directory first")?;
        let profile = serde_json::json!({
            "format": 1, "address": cfg.address(), "certificate": hex::encode(fs::read(self.config.join("node.der"))?),
            "owner": hex::encode(owner.as_bytes()), "updates": signer.map(|id| hex::encode(id.as_bytes())),
            "label":"Connect", "region":"自建节点",
            "discovery": cfg.quic_discovery, "reports": cfg.reports, "rendezvous": cfg.rendezvous,
        });
        let mut f = tempfile::NamedTempFile::new_in(&self.config)?;
        serde_json::to_writer_pretty(&mut f, &profile)?;
        f.as_file().sync_all()?;
        f.persist(self.config.join("client.json"))?;
        Ok(())
    }

    pub async fn health(&self, cfg: &Settings) -> Result<()> {
        let mut tls = rustls::ClientConfig::builder_with_provider(iroh_relay::tls::default_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_root_certificates(self.roots()?).with_no_client_auth();
        tls.alpn_protocols = vec![b"http/1.1".to_vec()];
        let ip = if cfg.listen_ip.is_unspecified() { Ipv4Addr::LOCALHOST } else { cfg.listen_ip };
        tokio::time::timeout(Duration::from_secs(4), async {
            let tcp = tokio::net::TcpStream::connect((ip, cfg.port)).await?;
            let mut stream = tokio_rustls::TlsConnector::from(Arc::new(tls)).connect(cfg.server_name(), tcp).await?;
            stream.write_all(format!("GET /ping HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n", cfg.address()).as_bytes()).await?;
            let mut status = [0; 13];
            stream.read_exact(&mut status).await?;
            ensure!(&status == b"HTTP/1.1 200 ", "ping failed");
            Ok::<_, anyhow::Error>(())
        }).await??;
        println!("healthy: TLS /ping {}", cfg.address());
        Ok(())
    }
}
