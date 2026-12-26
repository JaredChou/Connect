//! Enabled explicitly by scripts/isolated-tests.py. Missing fixtures fail closed.
use super::*;
use anyhow::Context;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::OnceLock,
};
pub struct Site {
    pub addr: SocketAddr,
    pub cert: Vec<u8>,
    pub owner: Id,
    pub signer: Id,
    pub root: PathBuf,
}
pub static SITE: OnceLock<Site> = OnceLock::new();
pub static RELAY_LAB: OnceLock<u16> = OnceLock::new();
pub fn require() -> Result<SecretKey> {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../build/tmp")
        .canonicalize()?;
    let root = PathBuf::from(std::env::var_os("CONNECT_ISOLATED_QA").context(
        "No isolated loopback node. Run scripts/isolated-tests.py. Refusing cloud access.",
    )?)
    .canonicalize()?;
    ensure!(
        root.parent() == Some(base.as_path())
            && root
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("connect-loopback-"))
    );
    let config = root.join("config");
    let port: u16 = fs::read_to_string(root.join("port"))?.trim().parse()?;
    ensure!(port >= 1024 && port != connect_link::PORT && fs::read(config.join("address"))? == b"127.0.0.1");
    let key = SecretKey::from_bytes(
        &fs::read(root.join("owner.test"))?
            .try_into()
            .ok()
            .context("invalid test key")?,
    );
    let signer = Id::from_bytes(
        &fs::read(config.join("updates.pub"))?
            .try_into()
            .ok()
            .context("invalid test signer")?,
    )?;
    ensure!(key.public().as_bytes() == fs::read(config.join("owner.pub"))?.as_slice());
    let cert = fs::read(config.join("node.der"))?;
    let site = SITE.get_or_init(|| Site {
        addr: ([127, 0, 0, 1], port).into(),
        cert,
        owner: key.public(),
        signer,
        root: root.clone(),
    });
    ensure!(
        site.root == root
            && site.owner == key.public()
            && site.addr.port() == port
            && site.addr.ip().is_loopback()
    );
    Ok(key)
}
