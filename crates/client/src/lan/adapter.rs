//! A one-shot Windows helper owns Wintun. It never processes a remote command,
//! reads user preferences or has a network socket. The unprivileged process
//! owns the encrypted peer connection and all consent checks.
use super::{MTU, Pair};
use crate::{install, net};
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use connect_link::Wire;
use sha2::{Digest, Sha256};
use std::{
    ffi::{OsStr, c_void},
    fs::{self, File, OpenOptions},
    io::Write,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
    ptr::null_mut,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions},
    sync::mpsc,
    time::timeout,
};
use windows_sys::Win32::{
    Foundation::*,
    Storage::FileSystem::*,
    System::{LibraryLoader::*, Pipes::*, Threading::*},
    UI::{Shell::*, WindowsAndMessaging::SW_HIDE},
};

const BINARY: &[u8] = include_bytes!("../../../../build/wintun-sdk/wintun/bin/amd64/wintun.dll");
const DIGEST: &str = "e5da8447dc2c320edc0fc52fa01885c103de8c118481f683643cacc3220dafce";
pub const FLAG: &str = "--connect-adapter";
#[derive(Default)]
struct Consent {
    denied: AtomicBool,
    pending: AtomicBool,
}
static CONSENT: Consent = Consent {
    denied: AtomicBool::new(false),
    pending: AtomicBool::new(false),
};
impl Consent {
    fn begin(&self, automatic: bool) -> Result<Prompt<'_>> {
        ensure!(
            !self.pending.swap(true, Ordering::AcqRel),
            "虚拟网卡正在申请授权"
        );
        let prompt = Prompt(self);
        ensure!(
            !automatic || !self.denied.load(Ordering::Acquire),
            "没有获得虚拟网卡授权，请在设置中重新开启"
        );
        Ok(prompt)
    }
    fn retry(&self) {
        self.denied.store(false, Ordering::Release);
    }
}
struct Prompt<'a>(&'a Consent);
impl Prompt<'_> {
    fn answered(&self, granted: bool) {
        self.0.denied.store(!granted, Ordering::Release);
    }
}
impl Drop for Prompt<'_> {
    fn drop(&mut self) {
        self.0.pending.store(false, Ordering::Release);
    }
}
/// Called only after the user explicitly turns automatic networking back on.
pub fn retry_authorization() {
    CONSENT.retry();
}
fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}
fn pipe_name(tag: &str) -> String {
    format!(r"\\.\pipe\ConnectOpen-{tag}")
}
fn location(tag: &str) -> Result<PathBuf> {
    Ok(install::directory()?.join(format!(".ConnectOpen-LAN-{tag}.dll")))
}
fn verified(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    verify(file)
}
fn verify(mut file: File) -> Result<File> {
    let m = file.metadata()?;
    ensure!(m.is_file() && !m.is_symlink() && m.len() == BINARY.len() as u64);
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash)?;
    ensure!(
        hex::encode(hash.finalize()) == DIGEST,
        "虚拟网卡组件校验失败"
    );
    Ok(file)
}
fn remove_own_copy(path: &Path) -> Result<()> {
    // A live copy has a continuous no-delete sharing lease. Check the SDK
    // digest and remove through one exclusive handle to avoid path races.
    ensure!(matching(path));
    let file = OpenOptions::new()
        .access_mode(FILE_GENERIC_READ | DELETE)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let file = verify(file)?;
    let flag = FILE_DISPOSITION_INFO { DeleteFile: true };
    ensure!(
        unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileDispositionInfo,
                (&flag as *const FILE_DISPOSITION_INFO).cast(),
                std::mem::size_of_val(&flag) as u32,
            )
        } != 0
    );
    Ok(())
}
static CLEANING: std::sync::Mutex<Vec<std::thread::JoinHandle<()>>> =
    std::sync::Mutex::new(Vec::new());
pub fn drain() {
    let jobs = std::mem::take(&mut *CLEANING.lock().unwrap_or_else(|e| e.into_inner()));
    if jobs.is_empty() {
        return;
    }
    let started = std::time::Instant::now();
    for job in jobs {
        while !job.is_finished() && started.elapsed() < Duration::from_millis(1200) {
            std::thread::sleep(Duration::from_millis(15));
        }
        if job.is_finished() {
            let _ = job.join();
        }
    }
}
fn matching(path: &Path) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .and_then(|name| name.strip_prefix(".ConnectOpen-LAN-"))
        .and_then(|s| s.strip_suffix(".dll"))
        .is_some_and(|tag| {
            tag.len() == 32
                && tag
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}
fn cleanup(directory: &Path) {
    // Only exact generated names and the embedded SDK's digest are ours.
    let Ok(files) = fs::read_dir(directory) else {
        return;
    };
    for item in files.flatten() {
        let name = item.file_name();
        if !matching(Path::new(&name)) {
            continue;
        }
        let _ = remove_own_copy(&item.path());
    }
}
pub fn cleanup_stale() {
    if let Ok(dir) = install::directory() {
        cleanup(&dir);
    }
}
struct Helper {
    process: isize,
    pid: u32,
    dll: PathBuf,
    lease: Option<File>,
}
impl Drop for Helper {
    fn drop(&mut self) {
        let process = self.process;
        let dll = self.dll.clone();
        let lease = self.lease.take();
        let release = move || {
            if process != 0 {
                unsafe {
                    WaitForSingleObject(process as _, 15000);
                    CloseHandle(process as _);
                }
            }
            drop(lease);
            let _ = remove_own_copy(&dll);
        };
        if process == 0 {
            release()
        } else if let Ok(job) = std::thread::Builder::new()
            .name("Connect adapter cleanup".into())
            .spawn(release)
        {
            let mut jobs = CLEANING.lock().unwrap_or_else(|e| e.into_inner());
            jobs.retain(|j| !j.is_finished());
            jobs.push(job);
        } else {
            unsafe {
                CloseHandle(process as _);
            }
        }
    }
}
fn launch(tag: String, automatic: bool) -> Result<Helper> {
    let prompt = CONSENT.begin(automatic)?;
    let target = location(&tag)?;
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .share_mode(FILE_SHARE_READ)
        .open(&target)
        .context("程序目录不可写，无法加载虚拟网卡")?;
    let mut helper = Helper {
        process: 0,
        pid: 0,
        dll: target,
        lease: None,
    };
    file.write_all(BINARY)?;
    file.sync_all()?;
    let bridge = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&helper.dll)?;
    drop(file);
    helper.lease = Some(verified(&helper.dll)?);
    drop(bridge);
    let verb = wide(OsStr::new("runas"));
    let path = wide(std::env::current_exe()?.as_os_str());
    let args = wide(OsStr::new(&format!("{FLAG} {} {tag}", std::process::id())));
    let mut params = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: verb.as_ptr(),
        lpFile: path.as_ptr(),
        lpParameters: args.as_ptr(),
        nShow: SW_HIDE,
        ..Default::default()
    };
    unsafe {
        let ok = ShellExecuteExW(&mut params);
        prompt.answered(ok != 0 && !params.hProcess.is_null());
        ensure!(
            ok != 0 && !params.hProcess.is_null(),
            "没有获得虚拟网卡授权，普通串流仍可使用"
        );
        helper.process = params.hProcess as isize;
        helper.pid = GetProcessId(params.hProcess);
        ensure!(helper.pid != 0);
    }
    Ok(helper)
}
pub struct Local {
    pub stream: Wire<NamedPipeServer>,
    // Pipe closes first, so the helper can release the DLL and exit before cleanup.
    _helper: Helper,
}
pub(super) async fn open_mesh(pair: Pair) -> Result<(Wire<NamedPipeServer>, impl Send)> {
    let local = Local::start(pair, true).await?;
    Ok((local.stream, local._helper))
}
impl Local {
    pub async fn open(pair: Pair) -> Result<Self> {
        Self::start(pair, false).await
    }
    async fn start(pair: Pair, automatic: bool) -> Result<Self> {
        let tag = hex::encode(&iroh::SecretKey::generate().public().as_bytes()[..16]);
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .max_instances(1)
            .in_buffer_size(65536)
            .out_buffer_size(65536)
            .create(pipe_name(&tag))?;
        let helper = tokio::task::spawn_blocking(move || launch(tag, automatic)).await??;
        timeout(Duration::from_secs(10), server.connect())
            .await
            .context("网卡助手未启动")??;
        let mut pid = 0;
        ensure!(
            unsafe { GetNamedPipeClientProcessId(server.as_raw_handle(), &mut pid) } != 0
                && pid == helper.pid
        );
        let mut stream = Wire::with_limit(server, MTU);
        stream
            .send_bytes(Bytes::copy_from_slice(&pair.encode()))
            .await?;
        let result = timeout(Duration::from_secs(35), stream.bytes())
            .await
            .context("虚拟网卡创建超时")??;
        match result.as_ref() {
            [0] => Ok(Self {
                stream,
                _helper: helper,
            }),
            [2] => bail!("虚拟 IP 与现有网络冲突，未更改原有路由"),
            [3] => bail!("虚拟网卡组件无法加载"),
            [4] => bail!("虚拟网卡不可用，请检查 Windows 设备权限"),
            _ => bail!("无法添加专用虚拟地址，已取消组网"),
        }
    }
}
unsafe extern "C" {
    fn cn_peer(dev: *mut c_void, peer: u32, add: u32) -> u32;
    fn cn_open(path: *const u16, me: u32, peer: u32, mtu: u32, result: *mut *mut c_void) -> u32;
    fn cn_stop(dev: *mut c_void);
    fn cn_close(dev: *mut c_void);
    fn cn_read(dev: *mut c_void, dst: *mut u8, cap: u32) -> i32;
    fn cn_write(dev: *mut c_void, src: *const u8, len: u32) -> i32;
}
/// The helper admits a single local address and only the individual peer
/// octets that have a route on this interface. No other subnets are accepted.
struct Filter {
    local: std::net::Ipv4Addr,
    hosts: [AtomicBool; 256],
}
impl Filter {
    fn new(pair: Pair) -> Self {
        Self {
            local: pair.local,
            hosts: std::array::from_fn(|i| AtomicBool::new(i == pair.other.octets()[3] as usize)),
        }
    }
    fn pair(&self, host: u8) -> Option<Pair> {
        let other = connect_link::private_ip(net::owner(), host)?;
        (self.local != other && self.local.octets()[..3] == other.octets()[..3]).then_some(Pair {
            local: self.local,
            other,
        })
    }
    fn accepts(&self, packet: &[u8], outgoing: bool) -> bool {
        if packet.len() < 20 {
            return false;
        }
        let host = packet[if outgoing { 19 } else { 15 }] as usize;
        if !self.hosts[host].load(Ordering::Acquire) {
            return false;
        }
        let mut address = self.local.octets();
        address[3] = host as u8;
        let pair = Pair {
            local: self.local,
            other: address.into(),
        };
        if outgoing {
            pair.accepts(packet, None)
        } else {
            pair.reverse().accepts(packet, None)
        }
    }
}
struct Adapter(*mut c_void, Filter);
// Wintun allows a sender and receiver on the same session. Only Arc's last
// reference closes it. The stop event always precedes joining the receiver.
unsafe impl Send for Adapter {}
unsafe impl Sync for Adapter {}
impl Drop for Adapter {
    fn drop(&mut self) {
        unsafe {
            cn_close(self.0);
        }
    }
}
impl Adapter {
    fn change(&self, host: u8, add: bool) -> Result<u8> {
        let pair = self.1.pair(host).context("invalid host")?;
        let bit = &self.1.hosts[host as usize];
        if add && !bit.load(Ordering::Acquire) {
            ensure!(
                self.1
                    .hosts
                    .iter()
                    .filter(|v| v.load(Ordering::Acquire))
                    .count()
                    < connect_link::MAX_PEERS
            );
        }
        if !add {
            bit.store(false, Ordering::Release);
        }
        let status = unsafe { cn_peer(self.0, pair.other.into(), u32::from(add)) };
        if status == 0 && add {
            bit.store(true, Ordering::Release);
        }
        Ok(status as u8)
    }
    fn packets(&self, tx: mpsc::Sender<Bytes>) {
        use mpsc::error::TrySendError;
        let mut buf = [0; MTU];
        loop {
            let len = unsafe { cn_read(self.0, buf.as_mut_ptr(), MTU as u32) };
            if len <= 0 || len as usize > buf.len() {
                return;
            }
            let packet = &buf[..len as usize];
            if self.1.accepts(packet, true) {
                // The reader is the only producer. Keep blocking backpressure when full.
                match tx.try_reserve() {
                    Ok(slot) => slot.send(Bytes::copy_from_slice(packet)),
                    Err(TrySendError::Full(())) => {
                        if tx.blocking_send(Bytes::copy_from_slice(packet)).is_err() {
                            return;
                        }
                    }
                    Err(TrySendError::Closed(())) => return,
                }
            }
            if tx.is_closed() {
                return;
            }
        }
    }
}
fn parent_is_owner(pid: u32) -> Result<bool> {
    let mut buf = vec![0u16; 32768];
    let mut len = buf.len() as u32;
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        ensure!(!process.is_null());
        let ok = QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(process);
        ensure!(ok != 0);
    }
    Ok(
        Path::new(&String::from_utf16(&buf[..len as usize])?).canonicalize()?
            == std::env::current_exe()?.canonicalize()?,
    )
}
async fn child(pid: u32, tag: &str) -> Result<()> {
    let server = ClientOptions::new()
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(pipe_name(tag))?;
    let mut actual = 0;
    ensure!(
        unsafe { GetNamedPipeServerProcessId(server.as_raw_handle(), &mut actual) } != 0
            && pid == actual
            && parent_is_owner(pid)?
    );
    let mut pipe = Wire::with_limit(server, MTU);
    let ips = timeout(Duration::from_secs(8), pipe.bytes()).await??;
    let pair = Pair::decode(&ips, net::owner())?;
    let dll = location(tag)?;
    let guard = verified(&dll)?;
    // Resolve through the locked file, not a search path or the working directory.
    let mut buf = vec![0u16; 32768];
    let n = unsafe {
        GetFinalPathNameByHandleW(
            guard.as_raw_handle(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            VOLUME_NAME_DOS,
        )
    };
    ensure!(n > 0 && n < buf.len() as u32);
    let mut handle = null_mut();
    let status = unsafe {
        cn_open(
            buf.as_ptr(),
            pair.local.into(),
            pair.other.into(),
            MTU as u32,
            &mut handle,
        )
    };
    if status != 0 {
        pipe.send_bytes(Bytes::from(vec![status as u8])).await?;
        return Ok(());
    }
    let dev = Arc::new(Adapter(handle, Filter::new(pair)));
    let (tx, mut rx) = mpsc::channel(64);
    pipe.send_bytes(Bytes::from_static(&[0])).await?;
    let source = dev.clone();
    let worker = std::thread::Builder::new()
        .name("Connect LAN read".into())
        .spawn(move || source.packets(tx))?;
    let run = async {
        loop {
            tokio::select! {
                b=pipe.bytes()=>{
                    let b=b?;
                    if let [op @ (1|2),host]=b.as_ref(){
                        let status=dev.change(*host,*op==1)?;
                        timeout(Duration::from_secs(8),pipe.send_bytes(Bytes::copy_from_slice(&[*op,*host,status]))).await??;
                    }else if dev.1.accepts(&b,false){
                        ensure!(unsafe{cn_write(dev.0,b.as_ptr(),b.len()as u32)}>=0);
                    }
                }
                item=rx.recv()=>{
                    let Some(bytes)=item else{break};
                    timeout(Duration::from_secs(8),pipe.send_bytes(bytes)).await??;
                }
            }
        }
        Ok(())
    }
    .await;
    rx.close();
    unsafe {
        cn_stop(dev.0);
    }
    drop(rx);
    let _ = worker.join();
    drop(dev);
    drop(guard);
    run
}
pub fn elevated() -> Result<()> {
    unsafe {
        SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    }
    let args: Vec<_> = std::env::args().collect();
    ensure!(
        args.len() == 4
            && args[1] == FLAG
            && args[3].len() == 32
            && args[3].bytes().all(|b| b.is_ascii_hexdigit())
    );
    let pid = args[2].parse::<u32>()?;
    ensure!(pid > 0 && pid != std::process::id());
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?
        .block_on(child(pid, &args[3]))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cleanup_identifies_only_stale_copies() {
        let temp = tempfile::tempdir().unwrap();
        let p = |a: &str| temp.path().join(format!(".ConnectOpen-LAN-{a}.dll"));
        let old = p(&"4".repeat(32));
        let unknown = p(&"e".repeat(32));
        let keep = p("manual");
        fs::write(&old, BINARY).unwrap();
        fs::write(&unknown, b"other").unwrap();
        fs::write(&keep, BINARY).unwrap();
        let guard = verified(&old).unwrap();
        cleanup(temp.path());
        assert!(old.exists(), "live copy removed");
        drop(guard);
        cleanup(temp.path());
        assert!(!old.exists() && unknown.exists() && keep.exists());
    }
    #[test]
    fn denial_survives_reconnect_without_reprompting() {
        let permission = Consent::default();
        {
            let active = permission.begin(true).unwrap();
            assert!(permission.begin(true).is_err());
            active.answered(false);
        }
        for _ in 0..64 {
            assert!(permission.begin(true).is_err());
        }
        permission.retry();
        permission.begin(true).unwrap().answered(true);
        assert!(permission.begin(true).is_ok());
    }
    #[test]
    fn official_unmodified_dll() {
        assert_eq!(hex::encode(Sha256::digest(BINARY)), DIGEST);
    }
}
