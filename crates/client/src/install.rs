//! A single executable, one local preference file and a machine identity
//! managed by Windows. Never grant the relay the ability to sign a release.
use crate::{model::*, net, rules};
use anyhow::{Context, Result, bail, ensure};
pub use connect_link::reports::UpdateStage;
use connect_link::{MAX_UPDATE, SignedUpdate};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::windows::ffi::OsStrExt,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Command as Process,
    time::Duration,
};
use tempfile::{NamedTempFile, TempPath};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_SHARE_READ, GetDriveTypeW, GetLogicalDrives, MoveFileW,
};
#[cfg(test)]
const APP: &str = "Connect.exe";
const SETTINGS: &str = "Connect.settings.json";
const PREVIOUS: &str = ".Connect.previous";
const MAX_BACKUPS: u8 = 8;

// Only these two bounded fields leave the updater. In particular, an
// anyhow error can contain user-specific filesystem paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpdateFailure {
    pub stage: UpdateStage,
    pub win32: u16,
}
impl UpdateFailure {
    pub fn new(stage: UpdateStage) -> Self {
        Self { stage, win32: 0 }
    }
    pub fn from_err(err: &anyhow::Error, default: UpdateStage) -> Self {
        Self {
            stage: err
                .downcast_ref::<UpdateStage>()
                .copied()
                .unwrap_or(default),
            win32: err
                .chain()
                .filter_map(|e| e.downcast_ref::<io::Error>())
                .find_map(io::Error::raw_os_error)
                .and_then(|n| u16::try_from(n).ok())
                .unwrap_or(0),
        }
    }
    pub fn message(self) -> String {
        use UpdateStage::*;
        let task = match self.stage {
            Offer => "验证更新通知",
            Fetch => "下载更新",
            Stage => "写入临时文件",
            Unpack => "解压更新",
            Verify => "校验程序",
            Backup => "备份原程序",
            Replace => "替换程序",
            Launch => "启动新版",
            Restore => "恢复原程序",
        };
        let code = if self.win32 == 0 {
            String::new()
        } else {
            format!("（Windows {}）", self.win32)
        };
        let hint = match (self.stage, self.win32) {
            (Restore, _) => "请保留备份和数据文件夹，暂勿退出。",
            (Fetch, _) => "请检查网络后重试。",
            (_, 32 | 33 | 1224) => "文件被占用，请稍后重试。",
            (_, 5) => "请检查程序所在文件夹的写入权限。",
            (_, 39 | 112) => "请腾出磁盘空间后重试。",
            (_, 80 | 183) => "文件名冲突，请保留备份并检查程序目录。",
            _ => "原版本仍可使用，请稍后重试。",
        };
        format!("{task}失败{code}。{hint}")
    }
}
#[path="location.rs"]
mod paths;
pub use paths::{directory,data_path};
use paths::{DATA_FOLDER,locator};
fn remember(dir: &Path) -> Result<()> {
    if dir == directory()?.join(DATA_FOLDER) {
        use windows_sys::Win32::System::Registry::*;
        let (subkey, value) = locator()?;
        let res = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, subkey.as_ptr(), value.as_ptr()) };
        ensure!(matches!(res, 0 | 2 | 3), "无法更新数据目录");
        return Ok(());
    }
    use windows_sys::Win32::System::Registry::*;
    let (subkey, value) = locator()?;
    let wide: Vec<_> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let result = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value.as_ptr(),
            REG_SZ,
            wide.as_ptr().cast(),
            (wide.len() * 2) as u32,
        )
    };
    ensure!(result == 0, "无法记住数据文件夹");
    Ok(())
}
fn load_at(dir: &Path) -> Result<Prefs> {
    let path = dir.join(SETTINGS);
    if !path.try_exists()? {
        return Ok(Prefs::default());
    }
    ensure!(path.metadata()?.len() < 16_384);
    let prefs: Prefs = serde_json::from_slice(&fs::read(path)?)?;
    ensure!(connect_link::valid_label(&prefs.name, 16) && prefs.settings.valid());
    Ok(prefs)
}
pub fn load() -> Result<Prefs> {
    if let Some(dir) = data_path()? {
        load_at(&dir)
    } else {
        Ok(Prefs::default())
    }
}
pub fn save(prefs: &Prefs) -> Result<()> {
    save_at(&data_path()?.context("数据目录不可用")?, prefs)
}
fn save_at(dir: &Path, prefs: &Prefs) -> Result<()> {
    ensure!(
        connect_link::valid_label(&prefs.name, 16) && prefs.settings.valid(),
        "昵称需为 1 到 16 个可见字符"
    );
    let mut file = NamedTempFile::new_in(dir)?;
    file.write_all(&serde_json::to_vec(prefs)?)?;
    file.as_file_mut().sync_all()?;
    file.persist(dir.join(SETTINGS))?;
    Ok(())
}
pub fn folder(parent: &Path) -> PathBuf {
    if parent.file_name().is_some_and(|s| s == DATA_FOLDER) {
        parent.to_owned()
    } else {
        parent.join(DATA_FOLDER)
    }
}
pub fn default_path() -> Option<PathBuf> {
    let system = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    let local = directory().ok()?;
    let volume = local
        .to_string_lossy()
        .get(..2)
        .unwrap_or("")
        .to_ascii_uppercase();
    let drives = unsafe { GetLogicalDrives() };
    let mut first = None;
    for d in b'D'..=b'Z' {
        let letter = format!("{}:", d as char);
        if letter.eq_ignore_ascii_case(&system) || drives & (1u32 << (d - b'A')) == 0 {
            continue;
        }
        let root = format!("{letter}\\");
        let wide: Vec<_> = root.encode_utf16().chain(Some(0)).collect();
        if unsafe { GetDriveTypeW(wide.as_ptr()) } != 3 {
            continue;
        }
        if letter == volume {
            return Some(folder(&local));
        }
        if first.is_none() {
            first = Some(folder(Path::new(&root)));
        }
    }
    first
}
// A portable executable stays where the user put it. No executable is copied,
// no shortcut is made, and only the chosen data directory is created.
pub fn first_run(
    destination: &Path,
    id: connect_link::Id,
    chosen_theme: Option<bool>,
) -> Result<Prefs> {
    ensure!(
        destination.is_absolute() && destination.file_name().is_some_and(|s| s == DATA_FOLDER),
        "请选择本地数据文件夹"
    );
    if destination.try_exists()? {
        ensure!(
            destination.is_dir() && !destination.is_symlink(),
            "请选择其他数据文件夹"
        );
    } else {
        fs::create_dir(destination).context("该位置不可写，请换一个文件夹")?;
    }
    let mut prefs = load_at(destination).context("这个文件夹内已有无法读取的设置，请换一个位置")?;
    let fresh = prefs.name.is_empty();
    let theme_changed = chosen_theme.is_some_and(|dark| dark != prefs.dark);
    if let Some(dark) = chosen_theme {
        prefs.dark = dark;
    }
    if fresh {
        prefs.name = prefs
            .device(id)
            .computer
            .chars()
            .take(16)
            .collect::<String>()
            .trim()
            .to_string();
        if !connect_link::valid_label(&prefs.name, 16) {
            prefs.name = "我的电脑".into();
        }
    }
    if fresh || theme_changed {
        save_at(destination, &prefs)?;
    }
    remember(destination)?;
    Ok(prefs)
}
pub fn relocate(destination: &Path, prefs: &Prefs) -> Result<()> {
    let src = data_path()?.context("原数据文件夹不可用")?;
    if destination == src {
        return Ok(());
    }
    move_settings(&src, destination, prefs, remember)
}
fn move_settings(
    src: &Path,
    dest: &Path,
    p: &Prefs,
    switch: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    ensure!(
        dest.is_absolute() && dest.file_name().is_some_and(|s| s == DATA_FOLDER),
        "请选择本地数据文件夹"
    );
    ensure!(load_at(src)? == *p, "原设置已变更，请重新打开客户端");
    let created = !dest.try_exists()?;
    if created {
        fs::create_dir(dest).context("无法创建数据文件夹")?;
    }
    let result = (|| -> Result<()> {
        ensure!(dest.is_dir() && !dest.is_symlink(), "请选择本地数据文件夹");
        if src.canonicalize()? == dest.canonicalize()? {
            return Ok(());
        }
        let target = dest.join(SETTINGS);
        ensure!(
            !target.try_exists()?,
            "目标已有设置，未覆盖。请选择其他文件夹。"
        );
        let mut tmp = NamedTempFile::new_in(dest)?;
        let bytes = serde_json::to_vec(p)?;
        tmp.write_all(&bytes)?;
        tmp.as_file_mut().sync_all()?;
        tmp.persist_noclobber(&target)?;
        if let Err(e) = switch(dest) {
            if fs::read(&target).ok().as_deref() == Some(&bytes) {
                let _ = fs::remove_file(target);
            }
            return Err(e);
        }
        if load_at(src).ok().as_ref() == Some(p) {
            let _ = crate::diagnostics::clear(src);
            let _ = fs::remove_file(src.join(SETTINGS));
            let _ = fs::remove_dir(src);
        }
        Ok(())
    })();
    if result.is_err() && created {
        let _ = fs::remove_dir(dest);
    }
    result
}
fn digest(path: &Path) -> Result<String> {
    let mut f = File::open(path)?;
    ensure!(f.metadata()?.len() <= MAX_UPDATE as u64);
    let mut h = Sha256::new();
    std::io::copy(&mut f, &mut h)?;
    Ok(hex::encode(h.finalize()))
}
// Keep transient locks (indexers, background scanners) from breaking an
// otherwise valid update. Never retry a validation or process-exit failure.
fn retry_file<T>(mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for delay in [30, 70, 140, 250] {
        match op() {
            Err(e) if matches!(e.raw_os_error(), Some(5 | 32 | 33 | 1224)) => {
                std::thread::sleep(Duration::from_millis(delay));
            }
            result => return result,
        }
    }
    op()
}
fn move_new(src: &Path, dst: &Path) -> io::Result<()> {
    let wide = |p: &Path| {
        p.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>()
    };
    let (from, to) = (wide(src), wide(dst));
    retry_file(|| {
        // Unlike fs::rename on Windows, MoveFileW cannot replace a file
        // that appeared after we picked the destination.
        if unsafe { MoveFileW(from.as_ptr(), to.as_ptr()) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    })
}
fn backup_path(dir: &Path, slot: u8) -> PathBuf {
    if slot == 0 {
        dir.join(PREVIOUS)
    } else {
        dir.join(format!("{PREVIOUS}.{slot}"))
    }
}
fn backup(exe: &Path, dir: &Path, hash: &str) -> io::Result<(PathBuf, String)> {
    for slot in 0..=MAX_BACKUPS {
        let old = backup_path(dir, slot);
        if old == exe || old.symlink_metadata().is_ok() {
            continue;
        }
        match move_new(exe, &old) {
            Ok(()) => {
                let token = if slot == 0 {
                    hash.to_owned()
                } else {
                    format!("{hash}.{slot}")
                };
                return Ok((old, token));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::from_raw_os_error(183))
}
fn persist_new(path: TempPath, exe: &Path) -> io::Result<()> {
    let mut pending = Some(path);
    retry_file(|| {
        let path = pending
            .take()
            .expect("retry always recovers the temporary file");
        path.persist_noclobber(exe).map_err(|e| {
            pending = Some(e.path);
            e.error
        })
    })
}
fn launch(exe: &Path, arg: &str) -> Result<()> {
    if net::PORTABLE {
        let mut probe = Process::new(exe);
        probe.arg("--check-update-profile").current_dir(exe.parent().context("程序位置无效")?);
        let mut child = retry_file(|| probe.spawn())?;
        let start = std::time::Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
                ensure!(status.success(), "新版无法读取当前节点或身份");
                break;
            }
            if start.elapsed() >= Duration::from_secs(7) {
                let _ = child.kill();
                let _ = child.wait();
                bail!("新版启动检查超时");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let mut cmd = Process::new(exe);
    cmd.arg(arg)
        .current_dir(exe.parent().context("程序位置无效")?);
    let mut child = retry_file(|| cmd.spawn())?;
    std::thread::sleep(Duration::from_millis(160));
    if let Some(status) = child.try_wait()? {
        bail!("新版启动失败 ({status})")
    }
    Ok(())
}
pub async fn from_release(package: SignedUpdate, events: &Events) -> Result<Staged> {
    use connect_link::official::{self, Asset};
    ensure!(net::PORTABLE);
    official::verify(Asset::Windows, &package).context(UpdateStage::Offer)?;
    package.verify(official::key()?, build()).context(UpdateStage::Offer)?;
    let (archive, bytes) = official::windows_archive(&package, |p| {
        events.send(Event::Downloading(p));
    }).await.context(UpdateStage::Fetch)?;
    tokio::task::spawn_blocking(move || {
        let mut file = Download::begin(package, archive)?;
        for chunk in bytes.chunks(connect_link::CHUNK) {
            file.accept(chunk).context(UpdateStage::Stage)?;
        }
        drop(bytes);
        file.finish()
    }).await.context(UpdateStage::Unpack)?
}

pub struct Download {
    package: SignedUpdate,
    archive: SignedUpdate,
    file: NamedTempFile,
    hash: Sha256,
    received: u64,
}
fn temporary(dir: &Path) -> Result<NamedTempFile> {
    Ok(tempfile::Builder::new()
        .prefix(".Connect-")
        .rand_bytes(24)
        .suffix(".part")
        .tempfile_in(dir)?)
}
impl Download {
    pub fn begin(package: SignedUpdate, archive: SignedUpdate) -> Result<Self> {
        Self::create(
            package,
            archive,
            net::update_key()?,
            &directory().context(UpdateStage::Stage)?,
        )
    }
    fn create(
        package: SignedUpdate,
        archive: SignedUpdate,
        key: connect_link::Id,
        dir: &Path,
    ) -> Result<Self> {
        package
            .check_packed(&archive, key, build())
            .context(UpdateStage::Offer)?;
        let file = temporary(dir).context(UpdateStage::Stage)?;
        Ok(Self {
            package,
            archive,
            file,
            hash: Sha256::new(),
            received: 0,
        })
    }
    pub fn accept(&mut self, bytes: &[u8]) -> Result<u8> {
        ensure!(
            !bytes.is_empty()
                && bytes.len() <= connect_link::CHUNK
                && self.received + bytes.len() as u64 <= self.archive.update.len
        );
        self.file.write_all(bytes)?;
        self.hash.update(bytes);
        self.received += bytes.len() as u64;
        Ok((self.received * 98 / self.archive.update.len) as u8)
    }
    pub fn finish(mut self) -> Result<Staged> {
        use std::io::{BufReader, BufWriter, Seek};
        if self.received != self.archive.update.len
            || hex::encode(self.hash.finalize()) != self.archive.update.sha256
        {
            return Err(anyhow::anyhow!("压缩包内容不匹配")).context(UpdateStage::Verify);
        }
        self.file.rewind().context(UpdateStage::Unpack)?;
        let mut exe = temporary(self.file.path().parent().context("数据目录不可用")?)
            .context(UpdateStage::Stage)?;
        // Authenticate before decompression. No path names, no archive extraction,
        // one signed length and a bounded dictionary independent of host input.
        let stream =
            lzma_rust2::XzReader::new_mem_limit(BufReader::new(&mut self.file), false, 24 * 1024);
        let expected = self.package.update.len;
        {
            let mut out = BufWriter::with_capacity(64 * 1024, exe.as_file_mut());
            if std::io::copy(&mut stream.take(expected + 1), &mut out)
                .context(UpdateStage::Unpack)?
                != expected
            {
                return Err(anyhow::anyhow!("新版文件长度异常")).context(UpdateStage::Unpack);
            }
            out.flush().context(UpdateStage::Stage)?;
        }
        exe.as_file_mut().sync_all().context(UpdateStage::Stage)?;
        if digest(exe.path()).context(UpdateStage::Verify)? != self.package.update.sha256 {
            return Err(anyhow::anyhow!("还原的程序校验失败")).context(UpdateStage::Verify);
        }
        Ok(Staged {
            path: exe.into_temp_path(),
            package: self.package,
        })
    }
}
#[derive(Debug)]
pub struct Staged {
    pub path: TempPath,
    pub package: SignedUpdate,
}
impl Staged {
    pub fn apply(self, idle: bool) -> Result<()> {
        let exe = std::env::current_exe()?;
        if net::PORTABLE {
            crate::site_start::check_restart().context(UpdateStage::Verify)?;
            connect_link::official::verify(connect_link::official::Asset::Windows, &self.package)
                .context(UpdateStage::Verify)?;
        }
        self.apply_at(&exe, idle, net::update_key()?, launch)
    }
    fn apply_at(
        self,
        exe: &Path,
        idle: bool,
        key: connect_link::Id,
        start: impl FnOnce(&Path, &str) -> Result<()>,
    ) -> Result<()> {
        let pkg = &self.package;
        let dir = exe.parent().context("程序目录不可用")?;
        ensure!(self.path.parent() == Some(dir));
        let valid = pkg.verify(key, build()).is_ok();
        let mut head = [0u8; 2];
        File::open(&self.path)?.read_exact(&mut head)?;
        let matches = head == *b"MZ"
            && self.path.metadata()?.len() == pkg.update.len
            && digest(&self.path)? == pkg.update.sha256;
        ensure!(
            rules::install_allowed(valid, matches, idle, build(), pkg.update.build),
            "暂时无法安装或更新验证没有通过"
        );
        let old_hash = digest(exe).context(UpdateStage::Backup)?;
        let (old, token) = backup(exe, dir, &old_hash).context(UpdateStage::Backup)?;
        let mut installed = false;
        let result = (|| -> Result<()> {
            persist_new(self.path, exe).context(UpdateStage::Replace)?;
            installed = true;
            // Hold a read-only sharing handle across the recheck and launch.
            let guard = retry_file(|| {
                fs::OpenOptions::new()
                    .read(true)
                    .share_mode(FILE_SHARE_READ)
                    .open(exe)
            })
            .context(UpdateStage::Verify)?;
            ensure!(digest(exe)? == pkg.update.sha256, "更新校验失败");
            start(exe, &format!("--updated={token}")).context(UpdateStage::Launch)?;
            drop(guard);
            Ok(())
        })();
        if let Err(e) = result {
            (|| -> Result<()> {
                ensure!(!old.is_symlink() && digest(&old)? == old_hash);
                if installed && exe.try_exists()? {
                    ensure!(!exe.is_symlink() && digest(exe)? == pkg.update.sha256);
                    retry_file(|| fs::remove_file(exe))?;
                }
                move_new(&old, exe)?;
                Ok(())
            })()
            .context(UpdateStage::Restore)?;
            return Err(e);
        }
        Ok(())
    }
}
fn cleanup_target(dir: &Path, token: &str) -> Option<(PathBuf, String)> {
    let (hash, slot) = match token.split_once('.') {
        Some((hash, suffix)) => {
            let slot = suffix.parse::<u8>().ok()?;
            if !(1..=MAX_BACKUPS).contains(&slot) || suffix != slot.to_string() {
                return None;
            }
            (hash, slot)
        }
        None => (token, 0),
    };
    if hash.len() != 64 || !hash.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some((backup_path(dir, slot), hash.to_owned()))
}
fn clean_backup(old: &Path, hash: &str) {
    for _ in 0..80 {
        if !old.is_file() || old.is_symlink() || digest(old).as_deref().ok() != Some(hash) {
            return;
        }
        if fs::remove_file(old).is_ok() || !old.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}
pub fn cleanup_on_success() {
    let Some(token) = std::env::args()
        .nth(1)
        .and_then(|s| s.strip_prefix("--updated=").map(str::to_owned))
    else {
        return;
    };
    let Ok(dir) = directory() else { return };
    let Some((old, hash)) = cleanup_target(&dir, &token) else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("Connect update cleanup".into())
        .spawn(move || clean_backup(&old, &hash));
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn appearance_persists_without_restoring_retired_policies() -> Result<()> {
        let work = tempfile::tempdir()?;
        let dir = work.path();
        fs::write(dir.join(SETTINGS),br#"{"name":"QA","minimize_to_tray":false,"tray_online":false,"tcp_mapping":false,"auto_lan":false,"no_logs":true}"#)?;
        let mut p = load_at(dir)?;
        ensure!(!p.dark && !p.minimize_to_tray && !p.auto_lan && p.no_logs);
        for dark in [true, false, true] {
            p.dark = dark;
            save_at(dir, &p)?;
            ensure!(load_at(dir)? == p);
            let value: serde_json::Value = serde_json::from_slice(&fs::read(dir.join(SETTINGS))?)?;
            ensure!(value.get("tray_online").is_none() && value.get("tcp_mapping").is_none());
            ensure!(fs::read_dir(dir)?.count() == 1);
        }
        Ok(())
    }
    #[test]
    fn signed_bundle_cross_version_upgrade() -> Result<()> {
        // XZ preset 6 of "MZ" and 2046 zero bytes. Keep the encoder out of the client.
        let mut bytes = vec![0; 2048];
        bytes[..2].copy_from_slice(b"MZ");
        let archive = hex::decode(concat!(
            "fd377a585a000004e6d6b4460200210116000000742fe5a3e007ff00145d0026967c1bf8",
            "f003a8ff084b381fd5cdc0504c00000096e05e0c3afc961400013080100000007d34d026",
            "b1c467fb020000000004595a"
        ))?;
        let signer = iroh::SecretKey::generate();
        let next = build().checked_add(3).context("test build overflow")?;
        let package = connect_link::Update::for_binary(next, "test".into(), &bytes).sign(&signer)?;
        let packed = connect_link::Update::for_binary(next, package.packed_label(), &archive)
            .sign(&signer)?;
        exercise_bundle(package, packed, signer.public(), bytes, archive)
    }
    #[test]
    #[ignore = "Use connect-release temporary_release_bundle and a lower client test build in the same disposable TEMP"]
    fn temporary_release_upgrade() -> Result<()> {
        let dir = std::env::temp_dir().join("connect-release-test");
        let key = connect_link::Id::from_bytes(
            &fs::read(dir.join("updates.pub"))?.try_into().ok().context("test key")?,
        )?;
        exercise_bundle(
            serde_json::from_slice(&fs::read(dir.join("Connect.json"))?)?,
            serde_json::from_slice(&fs::read(dir.join("Connect.xz.json"))?)?,
            key,
            fs::read(dir.join(APP))?,
            fs::read(dir.join("Connect.xz"))?,
        )
    }
    fn exercise_bundle(
        exe_pkg: SignedUpdate,
        packed: SignedUpdate,
        key: connect_link::Id,
        bytes: Vec<u8>,
        mut archive: Vec<u8>,
    ) -> Result<()> {
        let version = exe_pkg.update.build;
        ensure!(version > build() && exe_pkg.update.matches(&bytes) && packed.update.matches(&archive));
        for current in [0, build(), version.saturating_sub(2), version.saturating_sub(1)] {
            exe_pkg.check_packed(&packed, key, current)?;
        }
        ensure!(exe_pkg.check_packed(&packed, key, version).is_err());
        let work = tempfile::tempdir()?;
        let exe = work.path().join(APP);
        let old = work.path().join(PREVIOUS);
        let data = work.path().join(DATA_FOLDER);
        fs::create_dir(&data)?;
        fs::write(data.join(SETTINGS), b"unchanged")?;
        fs::write(&exe, b"MZprevious")?;
        fs::write(&old, b"unrelated")?;
        let download = |body: &[u8]| -> Result<Staged> {
            let mut request = Download::create(exe_pkg.clone(), packed.clone(), key, work.path())?;
            for chunk in body.chunks(connect_link::CHUNK) {
                request.accept(chunk)?;
            }
            request.finish()
        };
        ensure!(Download::create(exe_pkg.clone(), packed.clone(),
            iroh::SecretKey::generate().public(), work.path()).is_err());
        archive[0] ^= 1;
        let corrupted = download(&archive).unwrap_err();
        ensure!(UpdateFailure::from_err(&corrupted, UpdateStage::Unpack).stage == UpdateStage::Verify);
        archive[0] ^= 1;
        let failure = download(&archive)?.apply_at(&exe, true, key, |path, _| {
            assert_eq!(fs::read(path)?, bytes);
            bail!("simulated startup failure")
        }).unwrap_err();
        ensure!(UpdateFailure::from_err(&failure, UpdateStage::Verify).stage == UpdateStage::Launch);
        ensure!(fs::read(&exe)? == b"MZprevious" && work.path().read_dir()?.count() == 3);
        let mut token = String::new();
        download(&archive)?.apply_at(&exe, true, key, |path, arg| {
            ensure!(exe_pkg.update.matches(&fs::read(path)?));
            token = arg
                .strip_prefix("--updated=")
                .context("cleanup argument")?
                .to_owned();
            Ok(())
        })?;
        let (backup, hash) = cleanup_target(work.path(), &token).context("backup")?;
        clean_backup(&backup, &hash);
        ensure!(fs::read(&old)? == b"unrelated" && fs::read(data.join(SETTINGS))? == b"unchanged");
        ensure!(work.path().read_dir()?.count() == 3);
        ensure!(fs::read(exe)? == bytes);
        eprintln!(
            "Build {version}: {} bytes verified, rollback, replacement, cleanup and settings preservation passed",
            bytes.len()
        );
        Ok(())
    }
    fn candidate(dir: &Path, key: &iroh::SecretKey) -> Result<Staged> {
        let bytes = b"MZnew";
        let mut tmp = temporary(dir)?;
        tmp.write_all(bytes)?;
        Ok(Staged {
            path: tmp.into_temp_path(),
            package: connect_link::Update::for_binary(build() + 3, "test".into(), bytes)
                .sign(key)?,
        })
    }
    #[test]
    fn stale_backup_never_blocks_upgrade_or_gets_removed() -> Result<()> {
        let d = tempfile::tempdir()?;
        let exe = d.path().join(APP);
        let leftover = d.path().join(PREVIOUS);
        fs::write(&exe, b"MZoriginal")?;
        fs::write(&leftover, b"do not touch")?;
        let key = iroh::SecretKey::generate();
        let mut token = String::new();
        candidate(d.path(), &key)?.apply_at(&exe, true, key.public(), |p, arg| {
            ensure!(fs::read(p)? == b"MZnew");
            token = arg.strip_prefix("--updated=").unwrap().to_owned();
            Ok(())
        })?;
        let (backup, hash) = cleanup_target(d.path(), &token).unwrap();
        assert_eq!(backup, backup_path(d.path(), 1));
        assert_eq!(fs::read(&backup)?, b"MZoriginal");
        assert_eq!(cleanup_target(d.path(), &hash).unwrap().0, leftover);
        for suffix in [".0", ".01", ".+1", ".9", "..", ".1/../Connect.exe"] {
            assert!(cleanup_target(d.path(), &format!("{hash}{suffix}")).is_none());
        }
        clean_backup(&backup, &"0".repeat(64));
        assert!(backup.is_file());
        clean_backup(&backup, &hash);
        assert!(!backup.exists());
        assert_eq!(fs::read(&leftover)?, b"do not touch");
        assert_eq!(d.path().read_dir()?.count(), 2);
        Ok(())
    }
    #[test]
    fn transient_and_persistent_windows_sharing_locks() -> Result<()> {
        let key = iroh::SecretKey::generate();
        for temporary_lock in [false, true] {
            let d = tempfile::tempdir()?;
            let exe = d.path().join(APP);
            fs::write(&exe, b"MZoriginal")?;
            let mut lock = Some(
                fs::OpenOptions::new()
                    .read(true)
                    .share_mode(FILE_SHARE_READ)
                    .open(&exe)?,
            );
            let unlock = temporary_lock.then(|| {
                let handle = lock.take();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(85));
                    drop(handle)
                })
            });
            let res = candidate(d.path(), &key)?.apply_at(&exe, true, key.public(), |_, _| Ok(()));
            if let Some(unlock) = unlock {
                unlock.join().unwrap();
                res?;
                assert_eq!(fs::read(&exe)?, b"MZnew");
                assert_eq!(fs::read(d.path().join(PREVIOUS))?, b"MZoriginal");
            } else {
                let error = UpdateFailure::from_err(&res.unwrap_err(), UpdateStage::Verify);
                assert_eq!(error.stage, UpdateStage::Backup);
                assert!(matches!(error.win32, 32 | 5 | 33 | 1224), "{error:?}");
                assert_eq!(fs::read(&exe)?, b"MZoriginal");
                assert_eq!(d.path().read_dir()?.count(), 1);
            }
        }
        Ok(())
    }
    #[test]
    fn launch_error_is_typed_and_rollback_does_not_touch_foreign_files() -> Result<()> {
        let d = tempfile::tempdir()?;
        let exe = d.path().join(APP);
        fs::write(&exe, b"MZoriginal")?;
        fs::write(d.path().join(PREVIOUS), b"old backup")?;
        let key = iroh::SecretKey::generate();
        let result = candidate(d.path(), &key)?.apply_at(&exe, true, key.public(), |_, _| {
            Err(io::Error::from_raw_os_error(5)).context("private path not for upload")
        });
        let error = UpdateFailure::from_err(&result.unwrap_err(), UpdateStage::Verify);
        assert_eq!(
            error,
            UpdateFailure {
                stage: UpdateStage::Launch,
                win32: 5
            }
        );
        assert!(!error.message().contains("private"));
        assert_eq!(fs::read(&exe)?, b"MZoriginal");
        assert_eq!(fs::read(d.path().join(PREVIOUS))?, b"old backup");
        assert_eq!(d.path().read_dir()?.count(), 2);
        assert!(move_new(&exe, &d.path().join(PREVIOUS)).is_err());
        assert_eq!(fs::read(d.path().join(PREVIOUS))?, b"old backup");
        Ok(())
    }
    #[test]
    fn preferences_keep_identity_out_of_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut prefs = Prefs {
            name: "测试".into(),
            ..Default::default()
        };
        save_at(temp.path(), &prefs)?;
        prefs.name = "小羽".into();
        prefs.access.mouse = true;
        save_at(temp.path(), &prefs)?;
        let json = fs::read(temp.path().join(SETTINGS))?;
        assert_eq!(serde_json::from_slice::<Prefs>(&json)?, prefs);
        assert_eq!(temp.path().read_dir()?.count(), 1);
        assert!(
            default_path()
                .iter()
                .all(|p| !p.to_string_lossy().to_ascii_uppercase().starts_with("C:"))
        );
        Ok(())
    }
    #[test]
    fn fail_safe_preference_migration() -> Result<()> {
        let d = tempfile::tempdir()?;
        let src = d.path().join("source");
        fs::create_dir(&src)?;
        let dst = d.path().join(DATA_FOLDER);
        let p = Prefs {
            name: "同屏".into(),
            ..Default::default()
        };
        save_at(&src, &p)?;
        fs::write(src.join("keep"), b"keep")?;
        assert!(move_settings(&src, &dst, &p, |_| bail!("location commit failed")).is_err());
        assert_eq!(load_at(&src)?, p);
        assert!(!dst.exists());
        fs::create_dir(&dst)?;
        save_at(&dst, &p)?;
        assert!(move_settings(&src, &dst, &p, |_| unreachable!()).is_err());
        fs::remove_file(dst.join(SETTINGS))?;
        move_settings(&src, &dst, &p, |_| Ok(()))?;
        assert_eq!(load_at(&dst)?, p);
        assert!(!src.join(SETTINGS).exists());
        assert_eq!(fs::read(src.join("keep"))?, b"keep");
        Ok(())
    }
    #[test]
    fn signed_launch_failure_restores_original() -> Result<()> {
        for case in 0..4 {
            let dir = tempfile::tempdir()?;
            let exe = dir.path().join(APP);
            fs::write(&exe, b"MZold")?;
            let key = iroh::SecretKey::generate();
            let bytes = b"MZimproved";
            let sign =
                connect_link::Update::for_binary(build() + 1, "0.2.0".into(), bytes).sign(&key)?;
            let mut f = NamedTempFile::new_in(dir.path())?;
            f.write_all(if case == 0 { b"MZtampered" } else { bytes })?;
            let mut ran = false;
            let res = Staged {
                path: f.into_temp_path(),
                package: sign,
            }
            .apply_at(&exe, case != 1, key.public(), |p, arg| {
                ran = true;
                assert_eq!(fs::read(p)?, bytes);
                assert!(arg.starts_with("--updated="));
                if case == 2 {
                    bail!("startup failed")
                }
                Ok(())
            });
            assert_eq!(res.is_ok(), case == 3);
            assert_eq!(ran, case >= 2);
            if case == 3 {
                assert_eq!(fs::read(dir.path().join(PREVIOUS))?, b"MZold");
            } else {
                assert_eq!(fs::read(&exe)?, b"MZold");
                assert_eq!(dir.path().read_dir()?.count(), 1);
            }
        }
        Ok(())
    }
    #[test]
    fn corrupted_or_busy_never_install() -> Result<()> {
        for case in 0..3 {
            let d = tempfile::tempdir()?;
            let exe = d.path().join(APP);
            let keep = b"MZoriginal";
            fs::write(&exe, keep)?;
            let mut f = NamedTempFile::new_in(d.path())?;
            f.write_all(b"MZtampered")?;
            let data = if case != 1 {
                b"MZtampered" as &[u8]
            } else {
                b"MZexpected"
            };
            let signer = iroh::SecretKey::generate();
            let key = if case == 0 { iroh::SecretKey::generate().public() } else { signer.public() };
            let package = connect_link::Update::for_binary(build() + 1, "test".into(), data)
                .sign(&signer)?;
            let stage = Staged {
                path: f.into_temp_path(),
                package,
            };
            assert!(
                stage
                    .apply_at(&exe, case != 2, key, |_, _| unreachable!())
                    .is_err()
            );
            assert_eq!(&fs::read(exe)?, keep);
            assert_eq!(d.path().read_dir()?.count(), 1);
        }
        Ok(())
    }
}
