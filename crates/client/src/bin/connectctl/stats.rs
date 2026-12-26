//! Take a bounded, read-only snapshot. No calls into the GUI's logger or uploader.
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
    time::{SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, GetDriveTypeW, GetFileInformationByHandle,
};

const HEADER: &[u8] = b"Connect local diagnostics v2\n";
const LIMIT: u64 = 512 * 1024;
const WEEK_MS: u64 = 7 * 86_400_000;

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn normal(meta: &fs::Metadata) -> bool {
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
}

pub fn regular(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && normal(&m))
}

fn pin(dir: &Path) -> io::Result<File> {
    let f = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)?;
    let meta = f.metadata()?;
    if !meta.is_dir() || !normal(&meta) {
        return Err(invalid());
    }
    Ok(f)
}

// Keep directory handles until the read completes. Never traverse junctions,
// UNC names, mapped network drives, or parent-directory references.
pub fn pin_local(dir: &Path) -> io::Result<Vec<File>> {
    let mut parts = dir.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return Err(invalid());
    };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
        return Err(invalid());
    };
    if !matches!(parts.next(), Some(Component::RootDir)) {
        return Err(invalid());
    }
    let root = [letter as u16, b':' as u16, b'\\' as u16, 0];
    // DRIVE_REMOVABLE or DRIVE_FIXED.
    if !matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3) {
        return Err(invalid());
    }
    let mut path = PathBuf::from(prefix.as_os_str());
    path.push(r"\");
    let mut dirs = Vec::new();
    for part in parts {
        let Component::Normal(name) = part else {
            return Err(invalid());
        };
        path.push(name);
        dirs.push(pin(&path)?);
    }
    Ok(dirs)
}

fn snapshot(path: &Path, session: &mut Session) -> io::Result<bool> {
    let f = OpenOptions::new()
        .read(true)
        // Rotation must remain possible while we hold this specific file.
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = f.metadata()?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if !meta.is_file()
        || !normal(&meta)
        || meta.len() > LIMIT
        || unsafe { GetFileInformationByHandle(f.as_raw_handle(), &mut info) } == 0
        || info.nNumberOfLinks != 1
    {
        return Err(invalid());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    f.take(meta.len()).read_to_end(&mut bytes)?;
    let Some(rows) = bytes.strip_prefix(HEADER) else {
        return Ok(false);
    };
    for row in rows.split_inclusive(|&c| c == b'\n') {
        if let Some(line) = row.strip_suffix(b"\n")
            && line.len() <= 1024
            && let Ok(text) = std::str::from_utf8(line)
        {
            session.observe(text);
        }
    }
    Ok(true)
}

fn generation(path: &Path, now: u64) -> Option<u64> {
    let name = path
        .file_name()?
        .to_str()?
        .strip_prefix("connect-")?
        .strip_suffix(".log")?;
    if name.len() != 16 || !name.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n = name.parse().ok()?;
    (n <= now.saturating_add(60_000) && now.saturating_sub(n) < WEEK_MS).then_some(n)
}

pub fn read(data: &Path) -> io::Result<Value> {
    let logs = data.join("Logs");
    let _logs = match pin(&logs) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(json!({"state":"no_logs"})),
        result => result?,
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| invalid())?
        .as_millis() as u64;
    let mut recent = BTreeMap::new();
    for (i, entry) in fs::read_dir(logs)?.enumerate() {
        if i >= 512 {
            return Err(invalid());
        }
        let path = entry?.path();
        if let Some(n) = generation(&path, now) {
            recent.insert(n, path);
            if recent.len() > 4 {
                recent.pop_first();
            }
        }
    }
    let mut session = Session::default();
    let mut any = false;
    for path in recent.into_values() {
        match snapshot(&path, &mut session) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue, // rotation
            result => any |= result?,
        }
    }
    if !any {
        return Ok(json!({"state":"no_logs"}));
    }
    Ok(session.summary())
}

#[derive(Default)]
struct Session {
    role: Option<&'static str>,
    ready: bool,
    end: Option<&'static str>,
    direct: BTreeMap<String, String>,
    routes: BTreeMap<&'static str, u32>,
    last: Option<&'static str>,
    format: Option<Video>,
    bitrate: Vec<u32>,
    wire: Vec<u32>,
    target: Vec<u32>,
    rtt: Vec<u32>,
    queue: Vec<u32>,
    fps: Vec<u32>,
    presented: Vec<u32>,
    encode: Vec<u32>,
    decode: Vec<u32>,
    peak_loss: Option<u32>,
    stalls: Option<u64>,
}

#[derive(serde::Serialize)]
struct Video {
    width: u32,
    height: u32,
    fps: u32,
    codec: &'static str,
}

impl Video {
    fn parse(size: &str, codec: Option<&str>) -> Option<Self> {
        let (resolution, fps) = size.split_once('@')?;
        let (width, height) = resolution.split_once('x')?;
        Some(Self {
            width: width.parse().ok()?,
            height: height.parse().ok()?,
            fps: fps.parse().ok()?,
            codec: match codec? {
                "HEVC" => "hevc",
                "H.264" => "h264",
                _ => return None,
            },
        })
    }
}

fn percentile(sorted: &[u32], p: usize) -> Option<u32> {
    sorted
        .get((sorted.len() * p).div_ceil(100).saturating_sub(1))
        .copied()
}

impl Session {
    fn observe(&mut self, text: &str) {
        // The shared grammar rejects free text, malformed numbers and tails.
        // Keep only stream events, normalized tags and selected counters.
        let Some(clean) = connect_link::reports::normalize(text) else {
            return;
        };
        let mut words = clean.split(' ').skip(1);
        let Some(event) = words.next() else { return };
        let route = match event {
            "host_offer" | "viewer_offer" => {
                *self = Self {
                    role: Some(if event == "host_offer" {
                        "host"
                    } else {
                        "viewer"
                    }),
                    ..Self::default()
                };
                return;
            }
            "stream_ready" => {
                if self.ready || self.end.is_some() {
                    *self = Self::default();
                }
                self.ready = true;
                return;
            }
            "local_end" => return self.end = Some("local_end"),
            "peer_end" => return self.end = Some("peer_end"),
            "declined" => return self.end = Some("declined"),
            "link_closed" => return self.end = Some("link_closed"),
            "timeout" => return self.end = Some("timeout"),
            "stream_stopped" => return self.end = Some("stream_stopped"),
            "direct" => {
                if self.end.is_none()
                    && let Some(stage) = words.next().and_then(|s| s.strip_prefix("stage="))
                    && let Some(result) = words.last().and_then(|s| s.strip_prefix("result="))
                {
                    self.direct.insert(stage.into(), result.into());
                }
                return;
            }
            "Relay" => "relay",
            "V4" => "udp_v4",
            "V6" => "udp_v6",
            "Lan" => "lan",
            "Tcp" => "tcp",
            "LanTcp" => "lan_tcp",
            "WifiDirect" => "wifi_direct",
            "Probing" => "probing",
            _ => return,
        };
        if self.end.is_some() {
            return;
        }
        self.last = Some(route);
        *self.routes.entry(route).or_default() += 1;
        let mut words = words.peekable();
        while let Some(part) = words.next() {
            if part.contains('@') {
                self.format = Video::parse(part, words.peek().copied());
                continue;
            }
            let Some((key, value)) = part.split_once('=') else {
                continue;
            };
            let Ok(n) = value.parse::<u32>() else {
                continue;
            };
            match key {
                "kbps" => self.bitrate.push(n),
                "wire_kbps" => self.wire.push(n),
                "target_kbps" if n > 0 => self.target.push(n),
                "encode_us" if n > 0 => self.encode.push(n),
                "decode_us" if n > 0 => self.decode.push(n),
                "rtt_ms" if n > 0 => self.rtt.push(n),
                "fps" => self.fps.push(n),
                "present_fps" => self.presented.push(n),
                "queue_ms" => self.queue.push(n),
                "stalls" => *self.stalls.get_or_insert(0) += u64::from(n),
                // Dedicated TCP channels have no valid QUIC loss measurement.
                "loss_permille" if matches!(route, "relay" | "udp_v4" | "udp_v6" | "lan") => {
                    self.peak_loss = Some(self.peak_loss.unwrap_or_default().max(n));
                }
                _ => {}
            }
        }
    }

    fn summary(mut self) -> Value {
        if self.role.is_none()
            && !self.ready
            && self.end.is_none()
            && self.last.is_none()
            && self.direct.is_empty()
        {
            return json!({"state":"no_session"});
        }
        for samples in [
            &mut self.bitrate,
            &mut self.wire,
            &mut self.encode,
            &mut self.decode,
            &mut self.target,
            &mut self.rtt,
            &mut self.queue,
            &mut self.fps,
            &mut self.presented,
        ] {
            samples.sort_unstable();
        }
        json!({
            "state":"recorded", "role":self.role, "ready_seen":self.ready, "end":self.end,
            "direct":self.direct, "routes":self.routes, "last_route":self.last,
            "samples":self.bitrate.len(), "last_format":self.format,
            "kbps_p50":percentile(&self.bitrate, 50), "kbps_p95":percentile(&self.bitrate, 95),
            "target_kbps_p50":percentile(&self.target, 50),
            "wire_kbps_p50":percentile(&self.wire, 50),
            "encode_us_p95":percentile(&self.encode, 95), "decode_us_p95":percentile(&self.decode, 95),
            "rtt_ms_p50":percentile(&self.rtt, 50), "rtt_ms_p95":percentile(&self.rtt, 95),
            "queue_ms_p95":percentile(&self.queue, 95), "peak_loss_permille":self.peak_loss,
            "fps_p50":percentile(&self.fps, 50), "present_fps_p50":percentile(&self.presented, 50),
            "stalls":self.stalls,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "1800000000001 Relay rtt_ms=94 loss_permille=7 kbps=2100 1920x1080@60 HEVC AMD AMF fps=27 encode_us=1500 decode_us=0 hw=1 hdr=0 pads=0 enhanced=0";
    const NEW: &str = "1800000000002 LanTcp rtt_ms=12 loss_permille=0 kbps=15500 1920x1080@60 H.264 NVENC fps=59 encode_us=1500 decode_us=0 hw=1 hdr=0 pads=0 enhanced=0 target_kbps=20000 wire_kbps=15900 queue_ms=8 stalls=2 present_fps=58";
    const ATTEMPT: &str = "1800000000001 direct stage=udp local=1 peer=1 rx=0 ready=0 common=0 ms=201 result=no_reply";
    const OFFER: &str = "1800000000001 viewer_offer";

    #[test]
    fn newest_attempt_wins_and_older_samples_do_not_leak() {
        let mut s = Session::default();
        for line in [
            "1800000000001 host_offer",
            OLD,
            "1800000000001 local_end",
            OFFER,
            ATTEMPT,
            "1800000000001 stream_ready",
            NEW,
            "1800000000002 peer_end",
        ] {
            s.observe(line);
        }
        let summary = s.summary();
        assert_eq!(summary["role"], "viewer");
        assert_eq!(summary["end"], "peer_end");
        assert_eq!(summary["ready_seen"], true);
        assert_eq!(summary["direct"]["udp"], "no_reply");
        assert_eq!(summary["routes"], json!({"lan_tcp":1}));
        assert_eq!(summary["last_route"], "lan_tcp");
        assert_eq!(summary["rtt_ms_p95"], 12);
        assert_eq!(summary["stalls"], 2);
        assert_eq!(summary["present_fps_p50"], 58);
        assert_eq!(summary["target_kbps_p50"], 20000);
        assert_eq!(summary["wire_kbps_p50"], 15900);
        assert_eq!(
            summary["last_format"],
            json!({"width":1920,"height":1080,"fps":60,"codec":"h264"})
        );
        assert_eq!(summary["encode_us_p95"], 1500);
        assert!(summary["decode_us_p95"].is_null());
        assert!(summary["peak_loss_permille"].is_null());
    }

    #[test]
    fn reject_unknown_text_and_discard_audio_device_details() {
        let mut s = Session::default();
        s.observe(&format!("{NEW} PRIVATE"));
        s.observe(&ATTEMPT.replace("no_reply", "PRIVATE"));
        s.observe("1800000000001 chat PRIVATE");
        s.observe(&format!("{OLD} audio=recv a_pkts=4196"));
        let summary = s.summary();
        assert_eq!(summary["samples"], 1);
        assert_eq!(summary["peak_loss_permille"], 7);
        assert!(summary["queue_ms_p95"].is_null());
        for private in ["PRIVATE", "1800000000001", "audio", "4196", "AMD", "NVENC"] {
            assert!(!summary.to_string().contains(private));
        }
    }

    #[test]
    fn bounded_rotation_and_incomplete_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join(crate::location::DATA_FOLDER);
        let logs = data.join("Logs");
        fs::create_dir_all(&logs).unwrap();
        let _guard = pin_local(&data).unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let log = |age: u128| logs.join(format!("connect-{:016}.log", now - age));
        let write = |age: u128, text: &str| {
            fs::write(log(age), [HEADER, text.as_bytes()].concat()).unwrap();
        };
        write(4, "1800000000001 host_offer\n");
        write(3, &format!("{OLD}\n"));
        write(2, &format!("{NEW}\n"));
        write(1, OFFER); // still being appended
        fs::write(log(0), format!("{OFFER}\n")).unwrap(); // no owned header
        fs::write(
            logs.join("extra.log"),
            [HEADER, OFFER.as_bytes(), b"\n"].concat(),
        )
        .unwrap();
        let result = read(&data).unwrap();
        assert_eq!(result["samples"], 2);
        assert_eq!(result["kbps_p50"], 2100);
        assert_eq!(result["kbps_p95"], 15500);
        assert_eq!(result["last_route"], "lan_tcp");
        assert!(result["role"].is_null());
        assert!(generation(&log(WEEK_MS as u128), now as u64).is_none());
    }

    #[test]
    fn no_untrusted_paths_or_hard_links() {
        assert!(pin_local(Path::new(r"\\invalid\share\ConnectOpenData")).is_err());
        assert!(pin_local(Path::new(r"..\ConnectOpenData")).is_err());
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("source");
        let alias = tmp.path().join("alias");
        fs::write(&file, [HEADER, OLD.as_bytes(), b"\n"].concat()).unwrap();
        fs::hard_link(&file, &alias).unwrap();
        let mut s = Session::default();
        assert!(snapshot(&alias, &mut s).is_err());
        assert_eq!(s.summary()["state"], "no_session");
    }
}
