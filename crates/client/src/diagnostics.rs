//! Only typed counters and categories cross this boundary. Never serialize raw events.
mod upload;
use crate::{
    lan::Stage,
    model::{Event, Metrics},
    net::Route,
};
use crossbeam_channel::{Receiver, Sender, bounded};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};
pub use upload::{Batch, acknowledge, clear, pending, prepare};
// Pre-upgrade files remain local and eligible for normal expiry only.
const MANUAL: &[u8] = b"Connect local diagnostics v1\n";
const HEADER: &[u8] = b"Connect local diagnostics v2\n";
const LIMIT: u64 = 512 * 1024;
const WEEK: u64 = 7 * 86400;
const KEEP: usize = 4;
const LOGS: &str = "Logs";
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
fn normal(m: &fs::Metadata) -> bool {
    m.file_attributes() & 0x400 == 0
}
pub fn folder(base: &Path) -> io::Result<PathBuf> {
    let root = base.join(LOGS);
    if !fs::symlink_metadata(base).is_ok_and(|m| m.is_dir() && normal(&m)) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if !root.try_exists()? {
        fs::create_dir(&root)?;
    }
    if !fs::symlink_metadata(&root).is_ok_and(|m| m.is_dir() && normal(&m)) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(root)
}
fn owned(p: &Path) -> Option<u64> {
    let name = p
        .file_name()?
        .to_str()?
        .strip_prefix("connect-")?
        .strip_suffix(".log")?;
    if name.len() != 16 || !name.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let mut first = [0u8; HEADER.len()];
    upload::open_file(p).ok()?.read_exact(&mut first).ok()?;
    if first != HEADER && first != MANUAL {
        return None;
    }
    name.parse().ok()
}
fn prune(dir: &Path, keep: usize, stamp: u64) -> io::Result<()> {
    let _guard = upload::lock();
    let mut list: Vec<_> = fs::read_dir(dir)?
        .filter_map(|item| {
            let p = item.ok()?.path();
            Some((owned(&p)?, p))
        })
        .collect();
    list.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
    for (i, (created, path)) in list.into_iter().enumerate() {
        if i >= keep
            || stamp.saturating_sub(created) >= WEEK * 1000
            || path.metadata()?.len() > LIMIT
        {
            fs::remove_file(path)?;
        }
    }
    upload::prune_receipt(dir, stamp, keep == 0)
}
#[derive(Debug, Clone, Copy)]
enum Row {
    Notice(&'static str),
    Update(crate::install::UpdateFailure),
    Stats(Metrics),
    Lan(Route, u32),
    Reachability(bool, bool, bool),
    Direct(crate::session::tcp::Attempt),
}
fn row(e: &Event) -> Option<Row> {
    Some(match e {
        Event::Offer(h) => Row::Notice(if h.hosting {
            "host_offer"
        } else {
            "viewer_offer"
        }),
        Event::Established(..) => Row::Notice("stream_ready"),
        Event::Stats(_, m) => Row::Stats(Metrics {
            audio: Default::default(),
            ..*m
        }),
        Event::End(_, reason) => Row::Notice(match reason.as_str() {
            "已结束串流" => "local_end",
            "对方结束了串流" => "peer_end",
            "对方没有接受本次串流" => "declined",
            "连接已结束" => "link_closed",
            s if s.contains("超时") || s.contains("无响应") => "timeout",
            _ => "stream_stopped",
        }),
        Event::Reachability { ipv6, udp, varies } => Row::Reachability(*ipv6, *udp, *varies),
        Event::Direct(report) => Row::Direct(*report),
        Event::LanOffer(_) => Row::Notice("lan_offer"),
        Event::LanStage(_, Stage::Adapter) => Row::Notice("lan_adapter"),
        Event::LanStage(_, Stage::Up(route, rtt)) => Row::Lan(*route, *rtt),
        Event::LanEnd(..) => Row::Notice("lan_end"),
        Event::Offline => Row::Notice("node_offline"),
        Event::UpdateError(f) => Row::Update(*f),
        Event::Alert(s) if s.contains("声音") => return None,
        Event::Alert(s) => Row::Notice(if s.contains("手柄") {
            "pad_error"
        } else if s.contains("编码") || s.contains("画面") {
            "video_error"
        } else {
            "warning"
        }),
        _ => return None,
    })
}
fn line(t: u64, row: Row) -> String {
    match row {
        Row::Notice(code) => format!("{t} {code}\n"),
        Row::Direct(d) => format!(
            "{t} direct stage={} local={} peer={} rx={} ready={} common={} ms={} result={}\n",
            d.stage, d.local, d.peer, d.rx, d.ready, d.common, d.ms, d.result
        ),
        Row::Update(f) => format!("{t} update_failed stage={} win32={}\n", f.stage, f.win32),
        Row::Lan(route, rtt) => format!("{t} lan {route:?} rtt_ms={rtt}\n"),
        Row::Reachability(v6, udp, nat) => format!(
            "{t} network v6_candidate={} udp_confirmed={} mapping_changed={}\n",
            v6 as u8, udp as u8, nat as u8
        ),
        Row::Stats(m) => {
            let format = m.format.map_or_else(
                || "pending".to_owned(),
                |f| {
                    format!(
                        "{}x{}@{} {} {}",
                        f.width,
                        f.height,
                        f.fps,
                        f.codec(),
                        f.encoder()
                    )
                },
            );
            let mut row = format!(
                "{t} {:?} rtt_ms={} loss_permille={} kbps={} {format} fps={} encode_us={} decode_us={} hw={} hdr={} pads={} enhanced={}",
                m.route,
                m.rtt,
                m.loss,
                m.kbps,
                m.fps,
                m.encode_us,
                m.decode_us,
                m.hardware as u8,
                m.hdr as u8,
                m.pads,
                m.effect as u8
            );
            if let Some(d) = m.delivery {
                use std::fmt::Write;
                let _ = write!(
                    &mut row,
                    " target_kbps={} wire_kbps={} queue_ms={} stalls={} present_fps={}",
                    m.format.map_or(0, |f| f.kbps),
                    d.wire_kbps,
                    d.queue_ms,
                    d.stalls,
                    d.present_fps
                );
            }
            row.push('\n');
            // A separate, local-only status record for the controller route.
            // The server whitelist rejects this line. Never capture pad data.
            if m.pad_status != 0 {
                use std::fmt::Write;
                let _ = writeln!(&mut row, "{t} pad_status flags={}", m.pad_status);
            }
            row
        }
    }
}
enum Sample {
    Record(u64, Row),
    Flush(Sender<()>),
}
fn run(base: PathBuf, rx: Receiver<Sample>) -> io::Result<()> {
    let mut file: Option<File> = None;
    let mut dir = None;
    let mut size = 0u64;
    let mut born = 0;
    if base.join(LOGS).is_dir() {
        prune(&folder(&base)?, KEEP, now())?;
    }
    while let Ok(sample) = rx.recv() {
        let (at, record) = match sample {
            Sample::Record(at, record) => (at, record),
            Sample::Flush(done) => {
                if let Some(f) = &mut file {
                    f.flush()?;
                }
                let _ = done.send(());
                continue;
            }
        };
        let text = line(at, record);
        if file.is_none() || size + text.len() as u64 > LIMIT || at.saturating_sub(born) >= 86400000
        {
            drop(file.take());
            let root = folder(&base)?;
            prune(&root, KEEP - 1, at)?;
            born = at;
            let mut next = loop {
                let path = root.join(format!("connect-{born:016}.log"));
                match File::create_new(path) {
                    Ok(f) => break f,
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists && born < at + 64 => {
                        born += 1
                    }
                    Err(e) => return Err(e),
                }
            };
            next.write_all(HEADER)?;
            file = Some(next);
            size = HEADER.len() as u64;
            dir = Some(root);
        }
        if let Some(f) = &mut file {
            f.write_all(text.as_bytes())?;
            size += text.len() as u64;
        }
        if let Some(root) = dir.as_ref().filter(|_| size % 32768 < text.len() as u64) {
            prune(root, KEEP, at)?;
        }
    }
    Ok(())
}
#[derive(Default)]
pub struct Trace {
    worker: Option<(Sender<Sample>, thread::JoinHandle<()>)>,
}
impl Trace {
    pub fn clean_start(&mut self, base: &Path) {
        let path = base.to_owned();
        let _ = thread::Builder::new()
            .name("Connect cleanup".into())
            .spawn(move || {
                if path.join(LOGS).is_dir()
                    && let Ok(dir) = folder(&path)
                {
                    let _ = prune(&dir, KEEP, now());
                }
            });
    }
    pub fn record(&mut self, base: &Path, e: &Event) {
        let Some(record) = row(e) else { return };
        if self.worker.as_ref().is_some_and(|(_, h)| h.is_finished()) {
            self.stop();
        }
        if self.worker.is_none() {
            let (tx, rx) = bounded(64);
            let dir = base.to_owned();
            if let Ok(handle) =
                thread::Builder::new()
                    .name("Connect logs".into())
                    .spawn(move || {
                        let _ = run(dir, rx);
                    })
            {
                self.worker = Some((tx, handle));
            }
        }
        if let Some((tx, _)) = &self.worker {
            let _ = tx.try_send(Sample::Record(now(), record));
        }
    }
    /// Wait for every previously queued event without rotating or reopening
    /// the active file. Used only before checking or preparing a report.
    pub fn flush_ticket(&self) -> Option<Receiver<()>> {
        if let Some((tx, _)) = &self.worker {
            let (done, drained) = bounded(1);
            if tx.try_send(Sample::Flush(done)).is_ok() {
                return Some(drained);
            }
        }
        None
    }
    #[cfg(test)]
    pub fn flush(&mut self) {
        if let Some(rx) = self.flush_ticket() {
            let _ = rx.recv();
        }
    }
    pub fn stop(&mut self) {
        if let Some((tx, thread)) = self.worker.take() {
            drop(tx);
            let _ = thread.join();
        }
    }
}
impl Drop for Trace {
    fn drop(&mut self) {
        self.stop();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn update_diagnostic_never_serializes_an_error_string() {
        use crate::install::{UpdateFailure, UpdateStage};
        let error = anyhow::Error::new(io::Error::from_raw_os_error(32))
            .context("private user and path")
            .context(UpdateStage::Backup);
        let event = Event::UpdateError(UpdateFailure::from_err(&error, UpdateStage::Verify));
        let text = line(1797984558123, row(&event).unwrap());
        assert_eq!(text, "1797984558123 update_failed stage=backup win32=32\n");
        assert!(connect_link::reports::canonical(&text));
        let other = anyhow::anyhow!("private user and path");
        assert_eq!(UpdateFailure::from_err(&other, UpdateStage::Fetch).win32, 0);
    }
    #[test]
    fn bounded_private_logs_preserve_unknown_files() -> io::Result<()> {
        let base = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR"))?;
        let dir = folder(base.path())?;
        let foreign = dir.join("connect-0000000000000000.log");
        fs::write(&foreign, "personal")?;
        let old = dir.join("connect-0000000000000001.log");
        fs::write(&old, HEADER)?;
        assert!(row(&Event::Chat(45, "never saved".into())).is_none());
        assert!(row(&Event::Typing(45, true)).is_none());
        assert!(row(&Event::Alert("声音设备不可用".into())).is_none());
        let mut m = Metrics::default();
        let stripped = line(1, Row::Stats(m));
        m.audio.mode = "wasapi";
        m.audio.active = 935;
        m.audio.muted = 12;
        assert_eq!(stripped, line(1, Row::Stats(m)));
        assert!(!stripped.contains("audio") && !stripped.contains("a_live"));
        m.delivery = Some(crate::model::Delivery {
            wire_kbps: 20100,
            queue_ms: 6,
            stalls: 1,
            present_fps: 59,
        });
        let shared = line(1797984558123, row(&Event::Stats(45, m)).unwrap());
        assert!(connect_link::reports::canonical(&shared));
        assert!(
            shared.ends_with("target_kbps=0 wire_kbps=20100 queue_ms=6 stalls=1 present_fps=59\n")
        );
        assert!(!shared.contains("wasapi") && !shared.contains("a_live"));
        m.pad_status = 0x33;
        let local = line(1797984558123, row(&Event::Stats(45, m)).unwrap());
        assert!(local.starts_with(&shared));
        assert!(local.contains("pad_status flags=51"));
        assert_eq!(
            local
                .lines()
                .filter_map(connect_link::reports::normalize)
                .collect::<Vec<_>>(),
            [shared.trim_end()]
        );
        assert!(!connect_link::reports::canonical(&local));
        let private = line(
            0,
            row(&Event::Alert("never saved 10.0.0.1".into())).unwrap(),
        );
        assert!(!private.contains("never") && !private.contains("10.0.0.1"));
        let (tx, rx) = bounded(64);
        let path = base.path().to_owned();
        let child = thread::spawn(move || run(path, rx));
        let start = now();
        for n in 0..24000 {
            tx.send(Sample::Record(start + n, Row::Stats(Default::default())))
                .unwrap();
        }
        drop(tx);
        child.join().unwrap()?;
        let logs: Vec<_> = fs::read_dir(&dir)?
            .flatten()
            .map(|x| x.path())
            .filter(|p| owned(p).is_some())
            .collect();
        assert_eq!(logs.len(), KEEP);
        assert!(logs.iter().all(|p| p.metadata().unwrap().len() <= LIMIT));
        assert!(!old.exists());
        clear(base.path())?;
        assert!(foreign.exists());
        assert_eq!(fs::read_dir(dir)?.count(), 1);
        Ok(())
    }
}
