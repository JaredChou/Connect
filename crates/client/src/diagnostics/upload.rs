//! Incremental reports after a session. The receipt stays local and
//! records only a log generation, its acknowledged byte count and prefix hash.
use super::{HEADER, KEEP, LIMIT, LOGS, WEEK, normal, now, owned};
use anyhow::{Result, ensure};
use connect_link::reports::{MAX_PACKED, MAX_TEXT, normalize, pack};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::{Component, Path, PathBuf, Prefix},
    sync::{Mutex, MutexGuard},
};
use tempfile::NamedTempFile;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
};

const RECEIPT: &str = ".connect-shared-v1";
const MAGIC: &[u8] = b"Connect local receipt v1\n";
const MAX_RECEIPT: u64 = 2048;
static SERIAL: Mutex<()> = Mutex::new(());
pub(super) fn lock() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
// Inspect the opened handle too. Do not follow a link exchanged between
// listing the directory and opening a file, or read another file's hardlink.
pub(super) fn open_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || !normal(&meta) {
        return Err(invalid());
    }
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.nNumberOfLinks != 1 {
        return Err(invalid());
    }
    Ok(file)
}

fn pin(path: &Path) -> io::Result<File> {
    let dir = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let meta = dir.metadata()?;
    if !meta.is_dir() || !normal(&meta) {
        return Err(invalid());
    }
    Ok(dir)
}

// Hold each directory against replacement during a snapshot, including any
// parents of the data directory. Never traverse a junction or network share.
// Checking availability must never create a missing log directory.
struct Directory {
    root: PathBuf,
    _parents: Vec<File>,
    _logs: File,
}
impl Directory {
    fn existing(base: &Path) -> io::Result<Option<Self>> {
        if !base.is_absolute() {
            return Err(invalid());
        }
        let mut current = PathBuf::new();
        let mut parents = Vec::new();
        for part in base.components() {
            current.push(part);
            match part {
                Component::Prefix(p)
                    if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) => {}
                Component::RootDir => {}
                Component::Normal(_) => match pin(&current) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                    result => parents.push(result?),
                },
                _ => return Err(invalid()),
            }
        }
        let root = base.join(LOGS);
        match pin(&root) {
            Ok(logs) => Ok(Some(Self {
                root,
                _parents: parents,
                _logs: logs,
            })),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    fn files(&self) -> io::Result<Vec<(u64, PathBuf)>> {
        let stamp = now();
        let mut list = Vec::with_capacity(KEEP + 1);
        for item in fs::read_dir(&self.root)? {
            let item = item?;
            let meta = item.metadata()?;
            if !meta.is_file() || !normal(&meta) || meta.len() > LIMIT {
                continue;
            }
            let path = item.path();
            let Some(created) = owned(&path) else {
                continue;
            };
            if created > stamp.saturating_add(60_000)
                || stamp.saturating_sub(created) >= WEEK * 1000
            {
                continue;
            }
            list.push((created, path));
            list.sort_unstable_by_key(|x| x.0);
            if list.len() > KEEP {
                list.remove(0);
            }
        }
        Ok(list)
    }
}

pub fn clear(base: &Path) -> io::Result<()> {
    if let Some(dir) = Directory::existing(base)? {
        super::prune(&dir.root, 0, now())?;
        drop(dir._logs);
        // Leave a non-empty folder in place if it holds foreign files.
        let _ = fs::remove_dir(dir.root);
    }
    Ok(())
}

// Read a fixed-size snapshot. Bytes appended during this read stay pending.
fn snapshot(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let f = match open_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let len = f.metadata()?.len();
    if len > LIMIT {
        return Ok(None);
    }
    let mut data = Vec::with_capacity(len as usize);
    f.take(len).read_to_end(&mut data)?;
    if !data.starts_with(HEADER) {
        return Ok(None);
    }
    let Some(end) = data.iter().rposition(|b| *b == b'\n') else {
        return Ok(None);
    };
    data.truncate(end + 1);
    Ok(Some(data))
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    end: usize,
    sha256: [u8; 32],
}
impl Cursor {
    fn valid(&self, data: &[u8]) -> bool {
        self.end >= HEADER.len()
            && self.end <= data.len()
            && data[self.end - 1] == b'\n'
            && <[u8; 32]>::from(Sha256::digest(&data[..self.end])) == self.sha256
    }
}
type Ledger = BTreeMap<u64, Cursor>;
fn receipt(root: &Path) -> io::Result<Option<Ledger>> {
    let mut f = match open_file(&root.join(RECEIPT)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    if f.metadata()?.len() > MAX_RECEIPT {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    (&mut f).take(MAX_RECEIPT + 1).read_to_end(&mut bytes)?;
    let rows: Ledger = serde_json::from_slice(bytes.strip_prefix(MAGIC).ok_or_else(invalid)?)
        .map_err(|_| invalid())?;
    if rows.is_empty()
        || rows.len() > KEEP
        || rows
            .values()
            .any(|v| v.end > LIMIT as usize || v.end < HEADER.len())
    {
        return Err(invalid());
    }
    Ok(Some(rows))
}
pub(super) fn prune_receipt(root: &Path, stamp: u64, clear: bool) -> io::Result<()> {
    let mut ledger = match receipt(root) {
        Ok(Some(ledger)) => ledger,
        // Preserve unrelated files, including lookalikes in the reserved slot.
        Ok(None) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => return Ok(()),
        Err(e) => return Err(e),
    };
    let count = ledger.len();
    ledger.retain(|created, _| {
        !clear
            && stamp.saturating_sub(*created) < WEEK * 1000
            && !fs::symlink_metadata(root.join(format!("connect-{created:016}.log")))
                .is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
    });
    if ledger.is_empty() {
        fs::remove_file(root.join(RECEIPT))
    } else if ledger.len() != count {
        save_receipt(root, &ledger, true)
    } else {
        Ok(())
    }
}

#[derive(Default)]
struct Plain {
    text: Vec<u8>,
    through: Ledger,
}
fn scan(base: &Path, first_only: bool) -> Result<Option<Plain>> {
    let _guard = lock();
    let mut result = Plain::default();
    let mut connection = false;
    let Some(dir) = Directory::existing(base)? else {
        return Ok(None);
    };
    let previous = receipt(&dir.root)?.unwrap_or_default();
    for (created, path) in dir.files()? {
        let Some(data) = snapshot(&path)? else {
            continue;
        };
        let start = previous
            .get(&created)
            .filter(|c| c.valid(&data))
            .map_or(HEADER.len(), |c| c.end);
        let before = result.text.len();
        for raw in data[start..].split_inclusive(|b| *b == b'\n') {
            let Some(line) = std::str::from_utf8(raw).ok().and_then(normalize) else {
                continue;
            };
            // An update failure can happen while idle. A prior receipt
            // proves connection history without forcing another session.
            let eligible = match line.split_once(' ').map(|(_, kind)| kind) {
                Some("pad_error" | "video_error") | None => false,
                Some(kind) if kind.starts_with("update_failed ") => !previous.is_empty(),
                Some(_) => true,
            };
            if eligible {
                connection = true;
                if first_only {
                    return Ok(Some(result));
                }
            }
            if first_only {
                continue;
            }
            ensure!(
                result.text.len() + line.len() < MAX_TEXT,
                "连接记录超出上限"
            );
            result.text.extend_from_slice(line.as_bytes());
            result.text.push(b'\n');
        }
        if result.text.len() != before {
            result.through.insert(
                created,
                Cursor {
                    end: data.len(),
                    sha256: Sha256::digest(&data).into(),
                },
            );
        }
    }
    Ok(connection.then_some(result))
}

pub struct Batch {
    pub body: Vec<u8>,
    pub sha256: String,
    through: Ledger,
}
impl std::fmt::Debug for Batch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Batch")
            .field("bytes", &self.body.len())
            .finish_non_exhaustive()
    }
}
pub fn pending(base: &Path) -> Result<bool> {
    Ok(scan(base, true)?.is_some())
}
pub fn prepare(base: &Path) -> Result<Option<Batch>> {
    let Some(plain) = scan(base, false)? else {
        return Ok(None);
    };
    let body = pack(&plain.text)?;
    ensure!(body.len() <= MAX_PACKED);
    Ok(Some(Batch {
        sha256: hex::encode(Sha256::digest(&body)),
        body,
        through: plain.through,
    }))
}

/// Called only after checking the server's positive acknowledgement against
/// the exact compressed body. Never advance past unsubmitted trailing rows.
pub fn acknowledge(base: &Path, batch: &Batch) -> Result<()> {
    ensure!(
        hex::encode(Sha256::digest(&batch.body)) == batch.sha256,
        "日志包校验不符"
    );
    let _guard = lock();
    let Some(dir) = Directory::existing(base)? else {
        return Ok(());
    };
    let previous = receipt(&dir.root)?;
    let mut next = Ledger::new();
    for (stamp, path) in dir.files()? {
        let Some(data) = snapshot(&path)? else {
            continue;
        };
        // Ignore deleted, expired, truncated or replaced files and never let
        // a late acknowledgement regress a more recent one.
        let old = previous.as_ref().and_then(|p| p.get(&stamp));
        if let Some(cursor) = old
            .into_iter()
            .chain(batch.through.get(&stamp))
            .filter(|c| c.valid(&data))
            .max_by_key(|c| c.end)
        {
            next.insert(stamp, cursor.clone());
        }
    }
    if next.is_empty() {
        return Ok(());
    }
    save_receipt(&dir.root, &next, previous.is_some())?;
    Ok(())
}

fn save_receipt(root: &Path, ledger: &Ledger, replace: bool) -> io::Result<()> {
    let mut file = NamedTempFile::new_in(root)?;
    file.write_all(MAGIC)?;
    serde_json::to_writer(&mut file, ledger).map_err(io::Error::other)?;
    file.as_file_mut().sync_all()?;
    let target = root.join(RECEIPT);
    if replace {
        file.persist(target)?;
    } else {
        file.persist_noclobber(target)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{Trace, folder, prune};
    use super::*;
    use crate::{lan::Stage, model::Event, net::Route};
    use std::os::windows::fs::{symlink_dir, symlink_file};
    const FIRST: &str = "1797984558123 stream_ready\n";
    const LAST: &str = "1797984558124 local_end\n";
    const LAN: &str = "1797984558125 lan V4 rtt_ms=10\n";

    fn temp() -> io::Result<tempfile::TempDir> {
        tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR"))
    }
    fn log(base: &Path, stamp: u64, text: &str) -> io::Result<PathBuf> {
        let path = folder(base)?.join(format!("connect-{stamp:016}.log"));
        let mut file = File::create(&path)?;
        file.write_all(HEADER)?;
        file.write_all(text.as_bytes())?;
        Ok(path)
    }
    fn append(path: &Path, text: &str) -> io::Result<()> {
        OpenOptions::new()
            .append(true)
            .open(path)?
            .write_all(text.as_bytes())
    }
    fn check(base: &Path, expected: &str) -> Result<Batch> {
        ensure!(pending(base)?);
        let batch = prepare(base)?.ok_or_else(invalid)?;
        ensure!(batch.body == pack(expected.as_bytes())?);
        ensure!(batch.sha256 == hex::encode(Sha256::digest(&batch.body)));
        Ok(batch)
    }

    #[test]
    fn automatic_upload_excludes_legacy_local_files() -> Result<()> {
        let tmp = temp()?;
        let old = log(tmp.path(), now() - 2, FIRST)?;
        fs::write(&old, [super::super::MANUAL, FIRST.as_bytes()].concat())?;
        ensure!(!pending(tmp.path())?);
        log(tmp.path(), now(), FIRST)?;
        let batch = check(tmp.path(), FIRST)?;
        acknowledge(tmp.path(), &batch)?;
        ensure!(old.exists() && !pending(tmp.path())?);
        Ok(())
    }
    #[test]
    fn only_stream_and_manual_lan_enable_upload_across_restart() -> Result<()> {
        let tmp = temp()?;
        let base = tmp.path();
        ensure!(!pending(base)? && !base.join(LOGS).exists());
        let quiet = |trace: &mut Trace| {
            let id = iroh::SecretKey::generate().public();
            for e in [
                Event::Offline,
                Event::Connecting,
                Event::Reachability {
                    ipv6: true,
                    udp: true,
                    varies: false,
                },
                Event::Mesh(id, Some(Stage::Up(Route::V4, 15))),
                Event::Mesh(id, None),
                Event::PeerRtt(id, Some((Route::V6, 15))),
                Event::Alert("手柄错误".into()),
                Event::Alert("画面错误".into()),
                Event::Chat(5, "私密内容".into()),
                Event::Typing(5, true),
            ] {
                trace.record(base, &e);
            }
            trace.flush();
        };
        let mut trace = Trace::default();
        quiet(&mut trace);
        ensure!(!pending(base)? && prepare(base)?.is_none());
        trace.record(base, &Event::LanStage(1, Stage::Up(Route::V4, 14)));
        trace.flush();
        let batch = prepare(base)?.ok_or_else(invalid)?;
        ensure!(pending(base)?);
        acknowledge(base, &batch)?;
        ensure!(!pending(base)?);
        drop(trace);
        let mut restarted = Trace::default();
        quiet(&mut restarted);
        ensure!(!pending(base)?);
        restarted.record(base, &Event::End(2, "已结束串流".into()));
        restarted.flush();
        ensure!(pending(base)?);
        Ok(())
    }

    #[test]
    fn update_failure_requires_history_and_can_be_submitted_once_when_idle() -> Result<()> {
        let tmp = temp()?;
        let base = tmp.path();
        let t = now() - 3;
        let failure = "1797984558123 update_failed stage=backup win32=32\n";
        let path = log(base, t, failure)?;
        ensure!(!pending(base)? && prepare(base)?.is_none());
        append(&path, FIRST)?;
        let mixed = check(base, &format!("{failure}{FIRST}"))?;
        acknowledge(base, &mixed)?;
        ensure!(!pending(base)?);
        append(
            &path,
            "1797984558124 update_failed stage=backup win32=5 file=private\n",
        )?;
        ensure!(!pending(base)?);
        append(&path, failure)?;
        let retry = check(base, failure)?;
        acknowledge(base, &retry)?;
        ensure!(!pending(base)? && prepare(base)?.is_none());
        Ok(())
    }

    #[test]
    fn typed_hardware_errors_need_new_connection_history() -> Result<()> {
        let tmp = temp()?;
        let base = tmp.path();
        let t = now() - 3;
        let notices = "1797984558122 pad_error\n1797984558123 video_error\n";
        log(base, t, notices)?;
        ensure!(!pending(base)? && prepare(base)?.is_none());
        let path = log(base, t + 1, FIRST)?;
        let mixed = check(base, &format!("{notices}{FIRST}"))?;
        acknowledge(base, &mixed)?;
        append(&path, notices)?;
        ensure!(!pending(base)? && prepare(base)?.is_none());
        append(&path, LAN)?;
        check(base, &format!("{notices}{LAN}"))?;
        Ok(())
    }

    #[test]
    fn legacy_sound_and_untrusted_lines_never_reach_the_package() -> Result<()> {
        let tmp = temp()?;
        let base = tmp.path();
        let metrics = "1797984558123 V4 rtt_ms=18 loss_permille=0 kbps=33000 2560x1440@90 H.264 AMD AMF fps=88 encode_us=1450 decode_us=730 hw=1 hdr=0 pads=2 enhanced=1";
        let old = " audio=send a_pkts=40 a_ok=39 a_late=1 a_gap=0 a_signal=2 a_io=5 a_live=9 a_fmt=48000x2 a_mute=0";
        let excluded = "1797984558124 stream_ready 10.0.0.1\n1797984558125 message=private\n1797984558126 device=private\n1797984558127 node_offline\n1797984558128 network v6_candidate=1 udp_confirmed=0 mapping_changed=1\n";
        let path = log(
            base,
            now(),
            &format!("{FIRST}{metrics}{old}\r\n{excluded}{metrics} a_mode=secret\n{LAN}"),
        )?;
        OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(&[0xff, 0xfe, 10])?;
        let batch = check(base, &format!("{FIRST}{metrics}\n{LAN}"))?;
        ensure!(!format!("{batch:?}").contains(&batch.sha256));
        acknowledge(base, &batch)?;
        ensure!(!pending(base)?);
        Ok(())
    }

    #[test]
    fn failed_partial_and_out_of_order_acks_are_safe() -> Result<()> {
        let tmp = temp()?;
        let base = tmp.path();
        let path = log(base, now(), FIRST)?;
        let mut failed = check(base, FIRST)?;
        failed.body[0] ^= 1;
        ensure!(acknowledge(base, &failed).is_err());
        ensure!(!base.join(LOGS).join(RECEIPT).exists());
        let first = check(base, FIRST)?;
        append(&path, LAST.trim_end())?;
        acknowledge(base, &first)?;
        ensure!(!pending(base)?);
        append(&path, "\n")?;
        let last = check(base, LAST)?;
        append(&path, LAN)?;
        acknowledge(base, &last)?;
        let late = check(base, LAN)?;
        acknowledge(base, &late)?;
        acknowledge(base, &first)?;
        ensure!(!pending(base)? && prepare(base)?.is_none());
        clear(base)?;
        ensure!(!base.join(LOGS).exists());
        acknowledge(base, &late)?;
        ensure!(!base.join(LOGS).exists());
        Ok(())
    }

    #[test]
    fn rotation_expiry_and_replaced_generation() -> Result<()> {
        let tmp = temp()?;
        let base = tmp.path();
        let t = now() - 10;
        let old = log(base, t - WEEK * 1000, FIRST)?;
        ensure!(!pending(base)?);
        let first = log(base, t, FIRST)?;
        let batch = check(base, FIRST)?;
        log(base, t, LAST)?;
        acknowledge(base, &batch)?;
        let next = check(base, LAST)?;
        acknowledge(base, &next)?;
        for i in 1..=KEEP as u64 {
            log(base, t + i, &format!("{} lan_end\n", t + i))?;
        }
        let dir = folder(base)?;
        prune(&dir, KEEP, now())?;
        ensure!(!old.exists() && !first.exists() && !dir.join(RECEIPT).exists());
        let canonical = (1..=KEEP as u64)
            .map(|i| format!("{} lan_end\n", t + i))
            .collect::<String>();
        let rotated = check(base, &canonical)?;
        acknowledge(base, &rotated)?;
        ensure!(!pending(base)? && receipt(&dir)?.unwrap().len() == KEEP);
        Ok(())
    }

    #[test]
    #[ignore = "requires temporary local NTFS junction fixture"]
    fn check_ntfs_junction() -> Result<()> {
        let base =
            PathBuf::from(std::env::var_os("CONNECT_LOCAL_QA_JUNCTION").ok_or_else(invalid)?);
        ensure!(!normal(&fs::symlink_metadata(base.join(LOGS))?));
        for path in [base.clone(), base.join(LOGS), base.join(LOGS).join("inner")] {
            ensure!(pending(&path).is_err() && prepare(&path).is_err());
        }
        Ok(())
    }

    #[test]
    fn reject_unknown_oversized_and_linked_files() -> Result<()> {
        let tmp = temp()?;
        let base = tmp.path();
        let dir = folder(base)?;
        let stamp = now() - 5;
        let foreign = dir.join("note.log");
        fs::write(&foreign, [HEADER, FIRST.as_bytes()].concat())?;
        let canonical = |n: u64| dir.join(format!("connect-{:016}.log", stamp + n));
        fs::write(canonical(1), FIRST)?;
        fs::hard_link(&foreign, canonical(2))?;
        let oversized = log(base, stamp + 3, FIRST)?;
        OpenOptions::new()
            .write(true)
            .open(&oversized)?
            .set_len(LIMIT + 1)?;
        let link = symlink_file(&foreign, canonical(4)).is_ok();
        ensure!(!pending(base)? && prepare(base)?.is_none());
        fs::write(dir.join(RECEIPT), b"unrelated")?;
        ensure!(prepare(base).is_err());
        clear(base)?;
        ensure!(foreign.is_file() && canonical(1).is_file() && canonical(2).is_file());
        ensure!(fs::read(dir.join(RECEIPT))? == b"unrelated");
        let alt = temp()?;
        let junction = symlink_dir(&dir, alt.path().join(LOGS)).is_ok();
        if junction {
            ensure!(prepare(alt.path()).is_err())
        }
        eprintln!(
            "hard link rejected, file symlink available={link}, directory symlink available={junction}"
        );
        Ok(())
    }
}
