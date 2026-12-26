//! A verified image is inert until a matching confirmation. Each fetch
//! replaces a single private cache file, never the running executable.
use super::{OFFER_LIFETIME, State};
use anyhow::{Context, Result, ensure};
use connect_link::{
    MAX_UPDATE, SignedUpdate,
    official::{self, Asset::LinuxNode},
};
use std::{
    env, fs,
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use tokio::sync::watch;

const CACHE: &str = ".connect-node.release";
const MAX_MANIFEST: usize = 4096;

// Only use the fixed layout of an unprivileged, script-managed installation.
// In particular a copied binary or "start.sh run" never restarts systemd.
fn installation() -> Result<PathBuf> {
    let uid = unsafe { libc::geteuid() };
    ensure!(uid != 0, "use a non-root account for node updates");
    let exe = env::current_exe()?;
    let root = exe
        .parent()
        .and_then(Path::parent)
        .context("missing program directory")?;
    let bin = root.join("bin");
    let script = root.join("start.sh");
    ensure!(exe == bin.join("connect-node"), "expected bin/connect-node");
    for (item, directory) in [(root, true), (&bin, true), (&exe, false), (&script, false)] {
        let m = item.symlink_metadata()?;
        ensure!(
            m.uid() == uid
                && m.mode() & 0o022 == 0
                && if directory { m.is_dir() } else { m.is_file() },
            "node installation must be owned by the node user and not writable by others"
        );
    }
    Ok(script)
}

pub(super) fn managed_installation() -> Option<PathBuf> {
    if env::var_os("CONNECT_MANAGED").as_deref() != Some("1".as_ref())
        || env::var_os("CONNECT_AUTO_UPDATE")
            .as_deref()
            .is_some_and(|v| v != "1")
    {
        return None;
    }
    installation()
        .map_err(|e| eprintln!("Automatic node updates disabled: {e}"))
        .ok()
}

fn cache(script: &Path) -> Result<PathBuf> {
    Ok(script
        .parent()
        .context("missing installation")?
        .join("bin")
        .join(CACHE))
}

fn store(path: &Path, offer: &SignedUpdate, bytes: &[u8]) -> Result<()> {
    ensure!(offer.update.matches(bytes), "downloaded image changed");
    let manifest = serde_json::to_vec(offer)?;
    ensure!(manifest.len() <= MAX_MANIFEST);
    let dir = path.parent().context("missing cache directory")?;
    let mut output = tempfile::NamedTempFile::new_in(dir)?;
    output.write_all(&(manifest.len() as u32).to_be_bytes())?;
    output.write_all(&manifest)?;
    output.write_all(bytes)?;
    output.as_file().sync_all()?;
    output.persist(path)?;
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

fn read(path: &Path) -> Result<(SignedUpdate, Vec<u8>)> {
    let mut f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = f.metadata()?;
    ensure!(meta.is_file() && meta.len() <= (MAX_UPDATE + 4 + MAX_MANIFEST) as u64);
    let mut size = [0; 4];
    f.read_exact(&mut size)?;
    let size = u32::from_be_bytes(size) as usize;
    ensure!(size <= MAX_MANIFEST);
    let mut header = vec![0; size];
    f.read_exact(&mut header)?;
    let offer: SignedUpdate = serde_json::from_slice(&header)?;
    // Verify with the running build's built-in official key on *every* use.
    // The private, self-hosted Windows update key cannot authorize node code.
    official::verify(LinuxNode, &offer)?;
    ensure!(
        offer.update.len <= MAX_UPDATE as u64 && meta.len() == 4 + size as u64 + offer.update.len
    );
    let mut bytes = Vec::with_capacity(offer.update.len as usize);
    f.take(offer.update.len + 1).read_to_end(&mut bytes)?;
    ensure!(offer.update.matches(&bytes), "cached image changed");
    Ok((offer, bytes))
}

async fn prepare(script: &Path) -> Result<Option<SignedUpdate>> {
    let path = cache(script)?;
    let Some(offer) = official::latest(LinuxNode).await? else {
        return Ok(None);
    };
    official::verify(LinuxNode, &offer)?;
    let check = path.clone();
    if tokio::task::spawn_blocking(move || read(&check).ok().map(|(m, _)| m))
        .await?
        .as_ref()
        != Some(&offer)
    {
        let bytes = official::download(LinuxNode, &offer).await?;
        let signed = offer.clone();
        tokio::task::spawn_blocking(move || store(&path, &signed, &bytes)).await??;
    }
    Ok(Some(offer))
}

pub(super) async fn poll(script: PathBuf, state: watch::Sender<State>) {
    use tokio::time::sleep;
    sleep(Duration::from_secs(15)).await;
    loop {
        let result = prepare(&script).await;
        let delay = if result.is_ok() { 6 * 3600 } else { 3600 };
        if result.is_err() {
            eprintln!("Could not check the official node release; retaining the current version.");
        }
        state.send_if_modified(|s| {
            if s.applying {
                return false;
            }
            let next = match result {
                Ok(offer) => offer.map(|m| (m, Instant::now() + OFFER_LIFETIME)),
                Err(_) if s.available().is_some() => return false,
                Err(_) => None,
            };
            let changed = s.prepared.as_ref().map(|t| &t.0) != next.as_ref().map(|t| &t.0)
                || s.available().is_none() && next.is_some();
            s.prepared = next;
            changed
        });
        sleep(Duration::from_secs(delay)).await;
    }
}

// No shell command string or environment assignment comes from the network.
// The script verifies its parent PID and independently revalidates the cache
// using the old binary before stopping only this node.
pub(super) fn apply(
    script: &Path,
    offer: &SignedUpdate,
    state: watch::Sender<State>,
) -> Result<()> {
    ensure!(installation()? == script);
    official::verify(LinuxNode, offer)?;
    let mut worker = Command::new("/bin/bash")
        .arg("-p")
        .arg(script)
        .arg("__apply")
        .arg(offer.update.build.to_string())
        .arg(&offer.update.sha256)
        .stdin(Stdio::null())
        .spawn()?;
    // Do not wait for our own restart in the runtime's blocking pool.
    // A normal shutdown terminates this thread. If preflight fails first,
    // the operator can retry without restarting the current process.
    let _ = std::thread::Builder::new()
        .name("node-approval".into())
        .spawn(move || {
            let _ = worker.wait();
            state.send_modify(|s| s.applying = false);
        });
    Ok(())
}

pub async fn manage(cmd: &str, mut args: impl Iterator<Item = String>) -> Result<()> {
    if cmd == "version" {
        ensure!(args.next().is_none());
        println!("{} {}", official::BUILD, env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let script = installation()?;
    if cmd == "update-stage" {
        let local = args.next();
        ensure!(args.next().is_none());
        let prepared = if let Some(path) = local {
            let (offer, _, bytes) = official::bundle::local(Path::new(&path), LinuxNode)?;
            if offer.update.build <= official::BUILD {
                return Ok(());
            }
            official::verify(LinuxNode, &offer)?;
            store(&cache(&script)?, &offer, &bytes)?;
            Some(offer)
        } else {
            prepare(&script).await?
        };
        if let Some(m) = prepared {
            println!(
                "{} {} {}",
                m.update.build, m.update.version, m.update.sha256
            );
        }
        return Ok(());
    }
    ensure!(cmd == "update-image");
    let build: u64 = args.next().context("missing build")?.parse()?;
    let hash = args.next().context("missing digest")?;
    ensure!(args.next().is_none());
    let (m, bytes) = read(&cache(&script)?)?;
    ensure!(
        m.update.build == build && m.update.sha256 == hash,
        "release changed; check again"
    );
    std::io::stdout().lock().write_all(&bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_signing_keys_do_not_authorize_official_node_updates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CACHE);
        let body = b"test";
        let fake = connect_link::Update::for_binary(official::BUILD + 1, "0.1.1".into(), body)
            .sign(&iroh_base::SecretKey::generate())
            .unwrap();
        assert!(store(&path, &fake, b"changed").is_err());
        store(&path, &fake, body).unwrap();
        assert!(read(&path).is_err());
        fs::write(&path, u32::MAX.to_be_bytes()).unwrap();
        assert!(read(&path).is_err());
        let link = dir.path().join("symlink");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(read(&link).is_err());
    }
}
