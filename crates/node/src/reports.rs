
use crate::registry::Presence;
use anyhow::{Result, ensure};
use connect_link::{
    CHUNK, Id, MAX_PEERS, Notice, Wire,
    reports::{MAX_PACKED, MAX_TEXT, canonical},
};
use flate2::{Compression, bufread::GzDecoder, write::GzEncoder};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::Semaphore,
    time::timeout,
};

const HISTORY: usize = 8 * 1024 * 1024;
const ARCHIVE: usize = HISTORY + 64 * 1024;
const KEEP: usize = 2 * MAX_PEERS;
const DISK: u64 = 64 * 1024 * 1024;
const AGE: Duration = Duration::from_secs(30 * 86400);
const STAGE: &str = ".upload-";
#[cfg(test)]
#[path = "report_tests.rs"]
mod tests;

#[derive(Default)]
struct Budget {
    by_device: HashMap<Id, (Instant, u8)>,
}
impl Budget {
    fn reserve(&mut self, id: Id, now: Instant) -> bool {
        self.by_device
            .retain(|_, (start, _)| now.duration_since(*start) < Duration::from_secs(60));
        if self
            .by_device
            .values()
            .map(|(_, n)| *n as usize)
            .sum::<usize>()
            >= 32
        {
            return false;
        }
        let (_, n) = self.by_device.entry(id).or_insert((now, 0));
        if *n >= 6 {
            return false;
        }
        *n += 1;
        true
    }
}
pub struct Reports {
    dir: PathBuf,
    budget: Mutex<Budget>,
    readers: Semaphore,
    writer: Arc<Semaphore>,
}
impl Reports {
    pub fn new(dir: PathBuf) -> Self {

        if fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
            let _ = prune(&dir, None, SystemTime::now());
        }
        Self {
            dir,
            budget: Mutex::new(Budget::default()),
            readers: Semaphore::new(4),
            writer: Arc::new(Semaphore::new(1)),
        }
    }
    pub async fn upload<T: AsyncRead + AsyncWrite + Unpin>(
        &self,
        wire: &mut Wire<T>,
        p: &Arc<Presence>,
        len: usize,
        sha256: String,
    ) -> Result<()> {
        p.authorized(|| Ok(()))?;
        ensure!(
            (1..=MAX_PACKED).contains(&len) && hex_id(&sha256),
            "invalid upload"
        );
        let permit = self.readers.try_acquire();
        if permit.is_err()
            || !self
                .budget
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reserve(p.id, Instant::now())
        {

            ack(wire, sha256, false).await?;
            anyhow::bail!("upload quota");
        }
        let _reader = permit?;
        let body = timeout(Duration::from_secs(25), read_body(wire, len)).await??;
        p.authorized(|| Ok(()))?;
        let writer = self.writer.clone().acquire_owned().await?;
        let expected = sha256.clone();
        let dir = self.dir.clone();
        let login = p.clone();


        let accepted = tokio::task::spawn_blocking(move || {
            let _writer = writer;
            store(&dir, &login, &body, &expected).is_ok()
        })
        .await
        .unwrap_or(false);
        ack(wire, sha256, accepted).await
    }
}
pub async fn decline<T: AsyncRead + AsyncWrite + Unpin>(
    wire: &mut Wire<T>, p: &Presence, len: usize, sha256: String,
) -> Result<()> {
    p.authorized(|| Ok(()))?;
    ensure!((1..=MAX_PACKED).contains(&len) && hex_id(&sha256));
    timeout(Duration::from_secs(25), async {
        let mut remaining = len;
        while remaining > 0 {
            let frame = wire.bytes().await?;
            ensure!(frame.len() == remaining.min(CHUNK), "invalid report frame");
            remaining -= frame.len();
        }
        Ok::<_,anyhow::Error>(())
    }).await??;
    ack(wire, sha256, false).await
}
async fn ack<T: AsyncRead + AsyncWrite + Unpin>(
    wire: &mut Wire<T>,
    sha256: String,
    accepted: bool,
) -> Result<()> {
    timeout(
        Duration::from_secs(5),
        wire.send(&Notice::LogsStored { sha256, accepted }),
    )
    .await?
}
async fn read_body<T: AsyncRead + AsyncWrite + Unpin>(
    wire: &mut Wire<T>,
    len: usize,
) -> Result<Vec<u8>> {
    let mut data = Vec::with_capacity(len);
    while data.len() < len {
        let chunk = wire.bytes().await?;
        ensure!(
            chunk.len() == (len - data.len()).min(CHUNK),
            "invalid report frame"
        );
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}
fn hex_id(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}
fn unpack(bytes: &[u8], limit: usize) -> Result<String> {


    ensure!(bytes.starts_with(&[0x1f, 0x8b, 8, 0]), "gzip header");
    let mut stream = GzDecoder::new(bytes);
    let mut text = String::with_capacity(bytes.len().min(limit));
    stream
        .by_ref()
        .take((limit + 1) as u64)
        .read_to_string(&mut text)?;
    ensure!(
        text.len() <= limit && stream.into_inner().is_empty() && canonical(&text),
        "invalid report"
    );
    Ok(text)
}
fn merge(previous: &str, incoming: &str, limit: usize) -> Option<String> {



    let mut wanted = HashSet::new();
    let mut rows: Vec<_> = incoming
        .lines()
        .filter(|line| wanted.insert(*line))
        .collect();
    for old in previous.lines() {
        wanted.remove(old);
    }
    if wanted.is_empty() {
        return None;
    }
    rows.retain(|line| wanted.contains(line));
    drop(wanted);
    rows.sort_by(|a, b| a[..13].cmp(&b[..13]));
    let mut rows = rows.into_iter().peekable();
    let mut out = String::with_capacity(previous.len() + incoming.len());
    let mut push = |line: &str| {
        out.push_str(line);
        out.push('\n');
    };
    for old in previous.lines() {
        while let Some(line) = rows.next_if(|line| line[..13] < old[..13]) {
            push(line);
        }
        push(old);
    }
    for line in rows {
        push(line);
    }
    if out.len() > limit {
        let start = out.len() - limit;
        let skip = out.as_bytes()[start - 1..]
            .iter()
            .position(|b| *b == b'\n')?;
        out.drain(..start + skip);
    }
    (out != previous).then_some(out)
}
fn store(dir: &Path, p: &Presence, body: &[u8], sha256: &str) -> Result<()> {
    p.authorized(|| Ok(()))?;
    ensure!(
        body.len() <= MAX_PACKED && hex::encode(Sha256::digest(body)) == sha256,
        "report hash"
    );
    let incoming = unpack(body, MAX_TEXT)?;
    prepare(dir)?;
    let dest = dir.join(format!("{}.log.gz", hex::encode(p.id.as_bytes())));
    let previous = match fs::symlink_metadata(&dest) {
        Ok(m) => {
            ensure!(m.is_file() && m.len() <= ARCHIVE as u64);
            let mut data = Vec::with_capacity(m.len() as usize);
            File::open(&dest)?
                .take(ARCHIVE as u64 + 1)
                .read_to_end(&mut data)?;
            ensure!(data.len() <= ARCHIVE);
            unpack(&data, HISTORY)?
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    if let Some(next) = merge(&previous, &incoming, HISTORY) {
        let mut tmp = tempfile::Builder::new()
            .prefix(STAGE)
            .rand_bytes(16)
            .tempfile_in(dir)?;
        let mut zip = GzEncoder::new(tmp.as_file_mut(), Compression::fast());
        zip.write_all(next.as_bytes())?;
        let file = zip.finish()?;
        let size = file.metadata()?.len();
        ensure!(size <= ARCHIVE as u64);
        file.sync_all()?;
        p.authorized(|| Ok(()))?;
        prune(dir, Some((&dest, tmp.path(), size)), SystemTime::now())?;
        p.authorized(|| {
            tmp.persist(&dest)?;
            Ok(())
        })?;
    } else {
        p.authorized(|| Ok(()))?;
    }
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Ok(())
}
fn prepare(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    let created = {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(dir)
    };
    #[cfg(not(unix))]
    let created = fs::create_dir(dir);
    match created {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e.into()),
        _ => (),
    }
    ensure!(
        fs::symlink_metadata(dir)?.is_dir(),
        "not a reports directory"
    );
    Ok(())
}
fn prune(dir: &Path, target: Option<(&Path, &Path, u64)>, now: SystemTime) -> Result<()> {
    let mut archives = Vec::new();
    let mut used = target.map_or(0, |x| x.2);
    let mut count = usize::from(target.is_some());
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if target.is_some_and(|(dest, tmp, _)| path == dest || path == tmp)
            || !entry.file_type()?.is_file()
        {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name
            .strip_prefix(STAGE)
            .is_some_and(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
        {
            fs::remove_file(path)?;
            continue;
        }
        if name.strip_suffix(".log.gz").is_none_or(|s| !hex_id(s)) {
            continue;
        }
        let meta = entry.metadata()?;
        let date = meta.modified()?;
        archives.push((date, path, meta.len()));
    }
    archives.sort_unstable_by_key(|(date, _, _)| std::cmp::Reverse(*date));
    for (date, path, size) in archives {
        if count >= KEEP
            || used.saturating_add(size) > DISK
            || now.duration_since(date).unwrap_or_default() > AGE
        {
            fs::remove_file(path)?;
        } else {
            count += 1;
            used += size;
        }
    }
    Ok(())
}
