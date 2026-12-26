//! Shared privacy boundary for incremental connection diagnostics.
//! Never pack arbitrary local lines. The node independently repeats validation.
use anyhow::{Result, ensure};
use flate2::{Compression, write::GzEncoder};
use std::io::Write;

pub const MAX_TEXT: usize = 2 * 1024 * 1024;
pub const MAX_PACKED: usize = MAX_TEXT;

// The same bounded list is used by the updater, local exporter and node.
// Never put a path, an exception string or a command line on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateStage {
    Offer,
    Fetch,
    Stage,
    Unpack,
    Verify,
    Backup,
    Replace,
    Launch,
    Restore,
}
impl UpdateStage {
    pub const ALL: [Self; 9] = [
        Self::Offer,
        Self::Fetch,
        Self::Stage,
        Self::Unpack,
        Self::Verify,
        Self::Backup,
        Self::Replace,
        Self::Launch,
        Self::Restore,
    ];
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Offer => "offer",
            Self::Fetch => "fetch",
            Self::Stage => "stage",
            Self::Unpack => "unpack",
            Self::Verify => "verify",
            Self::Backup => "backup",
            Self::Replace => "replace",
            Self::Launch => "launch",
            Self::Restore => "restore",
        }
    }
}
impl std::fmt::Display for UpdateStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.tag())
    }
}

fn number(s: &str, max: u32) -> Option<u32> {
    if s.len() > 10 || s.starts_with('+') || (s.len() > 1 && s.starts_with('0')) {
        return None;
    }
    s.parse::<u32>().ok().filter(|x| *x <= max)
}
fn field(s: &str, prefix: &str, max: u32) -> Option<()> {
    number(s.strip_prefix(prefix)?, max).map(|_| ())
}
fn route(s: &str) -> bool {
    matches!(s, "V4" | "V6" | "Probing" | "Lan" | "Relay")
}
fn video(s: &str) -> Option<()> {
    if s == "pending" {
        return Some(());
    }
    let (size, labels) = s.split_once(' ')?;
    let (res, hz) = size.split_once('@')?;
    let (w, h) = res.split_once('x')?;
    let (w, h, hz) = (number(w, 3840)?, number(h, 3840)?, number(hz, 144)?);
    if w < 240 || h < 144 || w.min(h) > 2160 || (w | h) & 1 != 0 || hz < 10 {
        return None;
    }
    let encoder = labels
        .strip_prefix("HEVC · HDR10 ")
        .or_else(|| labels.strip_prefix("HEVC "))
        .or_else(|| labels.strip_prefix("H.264 "))?;
    matches!(
        encoder,
        "AMD AMF" | "NVENC" | "Intel QSV" | "OpenH264" | "QSV 兼容" | "自动"
    )
    .then_some(())
}

// Legacy counters may appear only at the end of a typed stats row, never
// inside a notice, codec or encoder. None of these fields are transmitted.
fn old_sound(s: &str) -> Option<()> {
    let (k, v) = s.split_once('=')?;
    match k {
        "audio" | "a_mode" => matches!(
            v,
            "init" | "send" | "wasapi" | "shared" | "off" | "recv" | "none" | "-" | ""
        )
        .then_some(()),
        "a_fmt" => {
            let (rate, ch) = v.split_once('x')?;
            number(rate, u32::MAX)?;
            number(ch, u32::MAX)?;
            Some(())
        }
        "a_pkts" | "a_ok" | "a_late" | "a_gap" | "a_signal" | "a_io" | "a_live" | "a_mute"
        | "a_muted" => number(v, u32::MAX).map(|_| ()),
        _ => None,
    }
}
fn canonical_prefix(line: &str) -> Option<&str> {
    if line.len() > 1024 {
        return None;
    }
    let (stamp, body) = line.split_once(' ')?;
    if stamp.len() != 13 || stamp.starts_with('0') || !stamp.bytes().all(|n| n.is_ascii_digit()) {
        return None;
    }
    if matches!(
        body,
        "host_offer"
            | "viewer_offer"
            | "stream_ready"
            | "local_end"
            | "peer_end"
            | "declined"
            | "link_closed"
            | "timeout"
            | "stream_stopped"
            | "lan_offer"
            | "lan_adapter"
            | "lan_end"
            | "pad_error"
            | "video_error"
    ) {
        return Some(line);
    }
    if let Some(details) = body.strip_prefix("update_failed stage=") {
        let (stage, os) = details.split_once(" win32=")?;
        UpdateStage::ALL
            .iter()
            .any(|s| s.tag() == stage)
            .then_some(())?;
        number(os, u16::MAX as u32)?;
        return Some(line);
    }
    if let Some(details) = body.strip_prefix("direct stage=") {
        let mut parts = details.split(' ');
        if !matches!(parts.next()?, "iroh" | "udp" | "tcp" | "map" | "media" | "sim" | "local" | "wifi") {
            return None;
        }
        // Two bits per address family pair. The handshake masks additionally
        // distinguish the initiator. No arbitrary strings, ports or addresses.
        for key in ["local=", "peer="] {
            field(parts.next()?, key, 3)?;
        }
        for key in ["rx=", "ready=", "common="] {
            field(parts.next()?, key, 15)?;
        }
        field(parts.next()?, "ms=", 60_000)?;
        let reason = parts.next()?.strip_prefix("result=")?;
        if !matches!(reason, "v4" | "v6" | "lan" | "tcp" | "relay" | "probe" | "legacy"
            | "no_local" | "no_peer" | "no_family" | "no_listener" | "no_map"
            | "no_reply" | "handshake" | "unmatched" | "test_failed" | "peer_test_failed"
            | "superseded" | "negotiation" | "setup" | "timeout" | "peer_direct" | "bind" | "unpaired"
            | "lan_tcp" | "wifi" | "different" | "no_route" | "unavailable" | "not_found" | "declined" | "pairing" | "slow") {
            return None;
        }
        return parts.next().is_none().then_some(line);
    }
    if let Some(lan) = body.strip_prefix("lan ") {
        let (kind, rtt) = lan.split_once(' ')?;
        field(rtt, "rtt_ms=", 60_000)?;
        return route(kind).then_some(line);
    }
    let mut head = body.splitn(5, ' ');
    let media_route = head.next()?;
    if !matches!(media_route,"Tcp" | "LanTcp" | "WifiDirect") && !route(media_route) {
        return None;
    }
    field(head.next()?, "rtt_ms=", 60_000)?;
    field(head.next()?, "loss_permille=", 1000)?;
    field(head.next()?, "kbps=", 2_000_000)?;
    let (format, counters) = head.next()?.split_once(" fps=")?;
    video(format)?;
    let mut tail = counters.splitn(8, ' ');
    number(tail.next()?, 2000)?;
    field(tail.next()?, "encode_us=", 60_000_000)?;
    field(tail.next()?, "decode_us=", 60_000_000)?;
    field(tail.next()?, "hw=", 1)?;
    field(tail.next()?, "hdr=", 1)?;
    field(tail.next()?, "pads=", 16)?;
    field(tail.next()?, "enhanced=", 1)?;
    if let Some(sound) = tail.next() {
        // v31 video-only extension. Require the complete, ordered tuple.
        // Older senders still use the exact v28 row, or a local audio tail
        // which is stripped before transmission.
        if sound.starts_with("target_kbps=") {
            let mut counters = sound.split(' ');
            field(counters.next()?, "target_kbps=", 100_000)?;
            field(counters.next()?, "wire_kbps=", 2_000_000)?;
            field(counters.next()?, "queue_ms=", 10_000)?;
            field(counters.next()?, "stalls=", 60_000)?;
            field(counters.next()?, "present_fps=", 2000)?;
            return counters.next().is_none().then_some(line);
        }
        for part in sound.split(' ') {
            old_sound(part)?;
        }
        return Some(&line[..line.len() - sound.len() - 1]);
    }
    Some(line)
}
/// Accept a single log row and return its shareable form without a newline.
pub fn normalize(line: &str) -> Option<String> {
    let line = line.strip_suffix('\n').unwrap_or(line);
    canonical_prefix(line.strip_suffix('\r').unwrap_or(line)).map(str::to_owned)
}
/// Parse only complete, previously normalized batches. Reject rather than
/// partially acknowledge a malformed batch or silently discard any rows.
pub fn canonical(text: &str) -> bool {
    text.ends_with('\n')
        && text
            .split_terminator('\n')
            .all(|line| canonical_prefix(line) == Some(line))
}
pub fn pack(text: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        text.len() <= MAX_TEXT && canonical(std::str::from_utf8(text)?),
        "invalid report"
    );
    let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
    gz.write_all(text)?;
    let data = gz.finish()?;
    ensure!(data.len() <= MAX_PACKED, "report too large");
    Ok(data)
}
#[cfg(test)]
#[path = "report_tests.rs"]
mod tests;
