use super::*;

#[test]
fn update_failure_never_accepts_paths_or_free_form_errors() {
    for stage in UpdateStage::ALL {
        let line = format!("1797984558123 update_failed stage={stage} win32=32");
        assert_eq!(normalize(&line).as_ref(), Some(&line));
        assert!(pack(format!("{line}\n").as_bytes()).is_ok());
    }
    for bad in [
        "stage=fetch win32=5 extra=99",
        "stage=C:\\Games win32=0",
        "stage=replace win32=0005",
        "stage=verify win32=-5",
        "stage=launch win32=65536",
        "stage=backup win32=192.0.2.123",
        "stage=restore win32=5\nsecret",
        "stage=foo win32=0",
    ] {
        let line = format!("1797984558123 update_failed {bad}\n");
        assert!(normalize(&line).is_none());
        assert!(!canonical(&line));
    }
}

fn stats(video: &str) -> String {
    format!(
        "1797984558123 V4 rtt_ms=18 loss_permille=0 kbps=33000 {video} fps=88 encode_us=1450 decode_us=730 hw=1 hdr=0 pads=2 enhanced=1"
    )
}
#[test]
fn local_media_reports_use_enumerated_codes_only(){
    for (route,stage,outcome) in [("LanTcp","local","lan_tcp"),("WifiDirect","wifi","wifi")]{
        let stats=stats("1920x1080@60 HEVC AMD AMF").replace(" V4 ",&format!(" {route} "));
        let attempt=format!("1797984558111 direct stage={stage} local=1 peer=1 rx=3 ready=3 common=3 ms=70 result={outcome}");
        let text=format!("{attempt}\n{stats}\n");
        assert!(pack(text.as_bytes()).is_ok());
        for extra in [" ssid=example"," ip=10.0.0.1"," token=mock"," device=foo"," mac=000000000000"]{
            assert!(normalize(&format!("{attempt}{extra}")).is_none());
        }
    }
}
#[test]
fn v27_audio_removed_v28_roundtrip() {
    let suffix = " audio=send a_pkts=7 a_ok=2 a_late=0 a_gap=0 a_signal=0 a_io=0 a_live=9 a_fmt=48000x2 a_mute=0";
    for format in [
        "pending",
        "2560x1440@90 H.264 AMD AMF",
        "3840x2160@60 HEVC · HDR10 NVENC",
        "1920x1080@120 HEVC Intel QSV",
        "1280x720@30 H.264 OpenH264",
        "1920x1080@30 HEVC QSV 兼容",
        "1920x1080@30 HEVC 自动",
    ] {
        let line = stats(format);
        let raw = format!("{line}{suffix}\n");
        assert_eq!(normalize(&raw), Some(line.clone()));
        assert_eq!(normalize(&format!("{line}\r\n")), Some(line.clone()));
        assert_eq!(
            normalize(&format!("{line} a_mode=wasapi a_live=935 a_muted=12")),
            Some(line.clone())
        );
        assert_eq!(normalize(&line), Some(line.clone()));
        assert!(pack(raw.as_bytes()).is_err());
        assert!(pack(format!("{line}\n").as_bytes()).is_ok());
    }
}
#[test]
fn video_counters_are_optional_but_never_freeform() {
    let old = stats("2560x1440@60 HEVC AMD AMF");
    let row =
        format!("{old} target_kbps=25000 wire_kbps=14400 queue_ms=14 stalls=3 present_fps=57");
    assert_eq!(normalize(&row).as_ref(), Some(&row));
    assert!(pack(format!("{old}\n{row}\n").as_bytes()).is_ok());
    let tcp = row.replace(" V4 ", " Tcp ");
    assert_eq!(normalize(&tcp).as_ref(), Some(&tcp));
    assert!(pack(format!("{old}\n{tcp}\n").as_bytes()).is_ok());
    for bad in [
        tcp.replace(" Tcp ", " Tcp:10.4.5.6 "),
        format!("{tcp} ip=127.0.0.1"),
        "1797984558123 lan Tcp rtt_ms=33".into(),
        format!("{row} a_live=1"),
        format!("{row} text=test"),
        row.replace("stalls=3 ", ""),
        row.replace("=14 ", "=10001 "),
        row.replace("=25000", "=100001"),
        row.replace("=14400", "=192.0.2.123"),
        row.replace("=57", "=2001"),
        row.replace("stalls=3", "stalls=-1"),
    ] {
        assert!(normalize(&bad).is_none());
        assert!(!canonical(&format!("{bad}\n")));
    }
}
#[test]
fn reject_arbitrary_strings_addresses_network_extra_fields_and_incomplete_rows() {
    for bad in [
        "warning",
        "10.0.0.1",
        "node_offline",
        "chat 私人文字",
        "network v6_candidate=1 udp_confirmed=1 mapping_changed=1",
        "host_offer\nsecret",
        "update_failed",
        "stream_ready C:\\Windows",
        "lan 192.0.2.123 rtt_ms=12",
        "lan V6 rtt_ms=012",
        "lan V6 rtt_ms=-1",
        "lan Relay rtt_ms=1 token=key",
        "local_end\0",
    ] {
        let row = format!("1797984558123 {bad}");
        assert_eq!(normalize(&row), None);
        assert!(pack(format!("{row}\n").as_bytes()).is_err());
    }
    for bad in [
        stats("10x10@12 HEVC Intel QSV"),
        stats("pending test"),
        stats("pending").replace("hw=1", "hw=2"),
        stats("pending").replace("kbps=33000", "kbps=+1"),
        stats("pending").replace("enhanced=1", "enhanced=0 extra=1"),
        stats("pending") + " audio=secret",
        stats("pending") + " a_live=secret",
    ] {
        assert!(normalize(&bad).is_none());
    }
    for bad in [
        b"".as_slice(),
        b"1797984558123 stream_ready",
        b"1797984558123 stream_ready\r\n",
        b"1797984558123 host_offer\n\n",
        b"\xff\n",
    ] {
        assert!(pack(bad).is_err());
    }
    assert!(pack(&vec![b'a'; MAX_TEXT + 1]).is_err());
    let sent =
        b"1797984558123 viewer_offer\n1797984558124 stream_ready\n1797984558125 lan V6 rtt_ms=44\n";
    assert_eq!(pack(sent).unwrap(), pack(sent).unwrap());
}
