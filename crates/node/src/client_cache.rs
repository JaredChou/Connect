//! A single verified Windows archive shared by authorized members. Never
//! place it in a public HTTP directory or accept uploads from client peers.
use anyhow::{Result, ensure};
use connect_link::{
    Id, SignedUpdate,
    official::{self, Asset::Windows},
};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

pub const DIR: &str = "windows-cache";

fn bounded(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let meta = path.symlink_metadata()?;
    ensure!(meta.is_file() && meta.len() <= limit as u64);
    let mut bytes = Vec::new();
    File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit);
    Ok(bytes)
}
fn meta(dir: &Path, name: &str) -> Result<SignedUpdate> {
    Ok(serde_json::from_slice(&bounded(&dir.join(name), 4096)?)?)
}
fn valid(dir: &Path, offer: &SignedUpdate, key: Id) -> bool {
    (|| -> Result<()> {
        let current = meta(dir, "Connect.json")?;
        ensure!(&current == offer);
        let packed = meta(dir, "Connect.xz.json")?;
        current.check_packed(&packed, key, 0)?;
        let bytes = bounded(&dir.join("Connect.xz"), packed.update.len as usize)?;
        ensure!(packed.update.matches(&bytes));
        Ok(())
    })()
    .is_ok()
}
fn save(
    dir: &Path,
    offer: &SignedUpdate,
    packed: &SignedUpdate,
    bytes: &[u8],
    key: Id,
) -> Result<()> {
    offer.check_packed(packed, key, 0)?;
    ensure!(packed.update.matches(bytes), "bad Windows archive");
    fs::create_dir_all(dir)?;
    ensure!(dir.symlink_metadata()?.is_dir());
    // The offline importer and the background worker run in separate processes.
    // Take the lock before comparing versions so a slow transfer cannot roll back.
    let guard = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(".cache.lock"))?;
    guard.try_lock()?;
    if let Ok(previous) = meta(dir, "Connect.json")
        && previous.verify(key, 0).is_ok()
    {
        ensure!(
            previous.update.build < offer.update.build || previous == *offer,
            "refusing to replace a newer or conflicting cached release"
        );
    }
    let write = |name: &str, data: &[u8]| -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(data)?;
        file.as_file().sync_all()?;
        file.persist(dir.join(name))?;
        Ok(())
    };
    // Publish the executable manifest last. Existing readers re-check the
    // manifest and the bytes, so a partial update can only cause a retry.
    write("Connect.xz", bytes)?;
    write("Connect.xz.json", &serde_json::to_vec(packed)?)?;
    write("Connect.json", &serde_json::to_vec(offer)?)?;
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Ok(())
}

pub fn import(source: &Path, dir: &Path) -> Result<()> {
    if source.symlink_metadata()?.is_file() {
        let (offer, packed, bytes) = official::bundle::local(source, Windows)?;
        return save(dir, &offer, &packed, &bytes, official::key()?);
    }
    let offer = meta(source, "Connect.json")?;
    official::authenticate(Windows, &offer)?;
    let packed = meta(source, "Connect.xz.json")?;
    let key = official::key()?;
    offer.check_packed(&packed, key, 0)?;
    let bytes = bounded(&source.join("Connect.xz"), packed.update.len as usize)?;
    save(dir, &offer, &packed, &bytes, key)
}

async fn refresh(dir: PathBuf) -> Result<bool> {
    let offer = official::current(Windows).await?;
    let key = official::key()?;
    let copy = (dir.clone(), offer.clone());
    if tokio::task::spawn_blocking(move || valid(&copy.0, &copy.1, key)).await? {
        return Ok(false);
    }
    let (packed, bytes) = official::windows_archive(&offer, |_| {}).await?;
    tokio::task::spawn_blocking(move || save(&dir, &offer, &packed, &bytes, key)).await??;
    Ok(true)
}
pub fn run(dir: PathBuf, signal: tokio::sync::watch::Sender<()>) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(27)).await;
        loop {
            let outcome = refresh(dir.clone()).await;
            if let Ok(true) = outcome {
                signal.send_replace(());
            }
            let seconds = if outcome.is_err() { 3600 } else { 6 * 3600 };
            tokio::time::sleep(Duration::from_secs(seconds)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cache_authentication_and_partial_writes() -> Result<()> {
        let key = iroh_base::SecretKey::generate();
        let dir = tempfile::tempdir()?;
        let dir = dir.path();
        let bundle = |build| -> Result<_> {
            let offer =
                connect_link::Update::for_binary(build, "0.1.0".into(), b"Windows").sign(&key)?;
            let packed =
                connect_link::Update::for_binary(build, offer.packed_label(), b"XZ").sign(&key)?;
            Ok((offer, packed))
        };
        let (v1, p1) = bundle(1)?;
        let (v2, p2) = bundle(2)?;
        save(dir, &v2, &p2, b"XZ", key.public())?;
        assert!(valid(dir, &v2, key.public()));
        {
            let guard = File::open(dir.join(".cache.lock"))?;
            guard.try_lock()?;
            assert!(save(dir, &v2, &p2, b"XZ", key.public()).is_err());
        }
        assert!(save(dir, &v1, &p1, b"XZ", key.public()).is_err());
        assert!(save(dir, &v2, &p2, b"ZZ", key.public()).is_err());
        assert!(save(dir, &v2, &p1, b"XZ", key.public()).is_err());
        assert!(valid(dir, &v2, key.public()));
        assert!(import(dir, dir).is_err());
        fs::write(dir.join("Connect.xz"), b"X")?;
        assert!(!valid(dir, &v2, key.public()));
        save(dir, &v2, &p2, b"XZ", key.public())?;
        assert!(valid(dir, &v2, key.public()));
        Ok(())
    }
}
