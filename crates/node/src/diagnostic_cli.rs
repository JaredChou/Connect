//! Local client of the existing two-byte check.sock protocol. No new listener.
use crate::config::Paths;
use serde_json::{Value, json};
use std::{ffi::OsString, io::Write, process::ExitCode};

#[cfg(any(target_os = "linux", test))]
use {
    std::time::Duration,
    tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
};

type Failure = (u8, &'static str, &'static str);
type Result<T> = std::result::Result<T, Failure>;
const USAGE: Failure = (
    2,
    "invalid_arguments",
    "Use devices or diagnose <device1> <device2> with two distinct numbers from 2 to 254.",
);
const DISABLED: Failure = (
    3,
    "diagnostics_disabled",
    "Set diagnostics to true in node.json and restart the node to enable local diagnostics.",
);

pub async fn run(paths: &Paths, diagnose: bool, args: impl Iterator<Item = OsString>) -> ExitCode {
    let (code, response) = match query(paths, diagnose, args).await {
        Ok(v) => (0, v),
        Err((code, error, hint)) => (code, json!({"error":error,"hint":hint})),
    };
    if writeln!(std::io::stdout().lock(), "{response}").is_err() {
        return ExitCode::from(4);
    }
    ExitCode::from(code)
}

fn pair(diagnose: bool, mut args: impl Iterator<Item = OsString>) -> Result<[u8; 2]> {
    fn number(arg: OsString) -> Result<u8> {
        let s = arg.to_str().ok_or(USAGE)?;
        if s.len() > 3 || s.starts_with('0') || !s.bytes().all(|c| c.is_ascii_digit()) {
            return Err(USAGE);
        }
        s.parse::<u8>()
            .ok()
            .filter(|n| (2..=254).contains(n))
            .ok_or(USAGE)
    }
    let ids = if diagnose {
        let a = number(args.next().ok_or(USAGE)?)?;
        let b = number(args.next().ok_or(USAGE)?)?;
        if a == b {
            return Err(USAGE);
        }
        [a, b]
    } else {
        [0, 0]
    };
    if args.next().is_some() {
        return Err(USAGE);
    }
    Ok(ids)
}

async fn query(
    paths: &Paths,
    diagnose: bool,
    args: impl Iterator<Item = OsString>,
) -> Result<Value> {
    let ids = pair(diagnose, args)?;
    let cfg = paths
        .settings()
        .map_err(|_| (3, "invalid_config", "Check CONNECT_CONFIG and node.json."))?;
    if !cfg.diagnostics {
        return Err(DISABLED);
    }
    #[cfg(target_os = "linux")]
    {
        let stream = connect(&paths.runtime).await?;
        // The existing node waits up to 13 seconds for both devices.
        exchange(
            stream,
            ids,
            Duration::from_secs(if diagnose { 17 } else { 4 }),
        )
        .await
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = ids;
        Err((
            3,
            "linux_only",
            "Run this command as the node user on Linux.",
        ))
    }
}

#[cfg(target_os = "linux")]
async fn connect(runtime: &std::path::Path) -> Result<tokio::net::UnixStream> {
    use std::{
        fs,
        os::{
            fd::AsRawFd,
            unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
        },
    };
    const DIR: Failure = (
        3,
        "unsafe_runtime",
        "Run as the node user and check RUNTIME_DIRECTORY ownership and mode 0700.",
    );
    const SOCKET: Failure = (
        3,
        "unsafe_socket",
        "Expected a private mode 0600 check.sock owned by the node user.",
    );
    const DOWN: Failure = (
        3,
        "node_unavailable",
        "Check whether the node is running with diagnostics enabled and the same runtime directory.",
    );
    // Anchor the lookup at an open directory. Replacing or renaming any parent
    // after the checks cannot redirect the connection to a different tree.
    let uid = unsafe { libc::geteuid() };
    let dir = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(runtime)
        .map_err(|_| DIR)?;
    let meta = dir.metadata().map_err(|_| DIR)?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o7777 != 0o700 {
        return Err(DIR);
    }
    let path = format!("/proc/self/fd/{}/check.sock", dir.as_raw_fd());
    let socket = || {
        let m = fs::symlink_metadata(&path).map_err(|_| DOWN)?;
        if !m.file_type().is_socket()
            || m.uid() != uid
            || m.mode() & 0o7777 != 0o600
            || m.nlink() != 1
        {
            return Err(SOCKET);
        }
        Ok((m.dev(), m.ino()))
    };
    let before = socket()?;
    let stream = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::net::UnixStream::connect(&path),
    )
    .await
    .map_err(|_| TIMEOUT)?
    .map_err(|_| DOWN)?;
    if stream.peer_cred().map_err(|_| SOCKET)?.uid() != uid || socket()? != before {
        return Err(SOCKET);
    }
    Ok(stream)
}

#[cfg(any(target_os = "linux", test))]
const TIMEOUT: Failure = (
    4,
    "diagnostic_timeout",
    "Node busy or unresponsive. Retry after the current check completes.",
);
#[cfg(any(target_os = "linux", test))]
const INVALID: Failure = (
    4,
    "invalid_reply",
    "Unexpected local diagnostic response. Check the node and CLI versions.",
);
#[cfg(any(target_os = "linux", test))]
const LIMIT: usize = 16 * 1024;

#[cfg(any(target_os = "linux", test))]
async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(
    mut socket: S,
    ids: [u8; 2],
    wait: Duration,
) -> Result<Value> {
    tokio::time::timeout(wait, async {
        socket.write_all(&ids).await.map_err(|_| INVALID)?;
        let mut bytes = Vec::new();
        socket
            .take(LIMIT as u64 + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| INVALID)?;
        if bytes.len() > LIMIT {
            return Err(INVALID);
        }
        reply(&bytes, ids)
    })
    .await
    .map_err(|_| TIMEOUT)?
}

// Never relay arbitrary text from a local socket to a terminal or AI.
#[cfg(any(target_os = "linux", test))]
fn reply(bytes: &[u8], ids: [u8; 2]) -> Result<Value> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| INVALID)?;
    let object = value.as_object().ok_or(INVALID)?;
    if let Some(error) = value["error"].as_str() {
        return Err(match error {
            "unknown_member" => (
                5,
                "unknown_member",
                "Use devices to find the assigned numbers of approved devices.",
            ),
            "cooldown" => (
                5,
                "cooldown",
                "Wait at least 15 seconds between checks of the same device.",
            ),
            "invalid_pair" => USAGE,
            _ => INVALID,
        });
    }
    let devices = value["devices"].as_array().ok_or(INVALID)?;
    let paired = ids != [0, 0];
    if object.len() != if paired { 2 } else { 1 } || devices.len() > connect_link::MAX_PEERS {
        return Err(INVALID);
    }
    let id = |row: &Value| {
        row["device"]
            .as_u64()
            .filter(|n| (2..=254).contains(n))
            .map(|n| n as u8)
            .filter(|n| !paired || ids.contains(n))
            .ok_or(INVALID)
    };
    let mut seen = std::collections::BTreeSet::new();
    for row in devices {
        if !seen.insert(id(row)?) || !row["online"].is_boolean() {
            return Err(INVALID);
        }
        for (key, v) in row.as_object().ok_or(INVALID)? {
            let valid = match key.as_str() {
                "device" | "online" => true,
                "relay_up" | "supports_check" => v.is_boolean(),
                "last_seen_s" | "session_s" | "tcp_rtt_us" | "tcp_retransmits" => {
                    v.is_null() || v.is_u64()
                }
                "logins" | "build" | "relay_joins" => v.is_u64(),
                _ => false,
            };
            if !valid {
                return Err(INVALID);
            }
        }
    }
    if paired {
        seen.clear();
        let checks = value["checks"].as_array().ok_or(INVALID)?;
        if checks.len() != 2 {
            return Err(INVALID);
        }
        for row in checks {
            if !seen.insert(id(row)?) {
                return Err(INVALID);
            }
            let fields = row.as_object().ok_or(INVALID)?;
            if fields
                .keys()
                .any(|k| !matches!(k.as_str(), "device" | "control_ms" | "status" | "result"))
                || !(row["control_ms"].is_null()
                    || row["control_ms"]
                        .as_u64()
                        .is_some_and(|n| (1..=60_000).contains(&n)))
            {
                return Err(INVALID);
            }
            match row["status"].as_str() {
                Some("ok") => {
                    let result: connect_link::CheckResult =
                        serde_json::from_value(row["result"].clone()).map_err(|_| INVALID)?;
                    if json!(result) != row["result"] {
                        return Err(INVALID);
                    }
                }
                Some(
                    "offline" | "needs_update" | "busy" | "session_changed" | "test_timeout"
                    | "no_ack",
                ) if !fields.contains_key("result") => {}
                _ => return Err(INVALID),
            }
        }
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn settings(tmp: &tempfile::TempDir, enabled: bool) -> Paths {
        let paths = Paths {
            config: tmp.path().join("config"),
            data: tmp.path().join("data"),
            runtime: tmp.path().join("run"),
        };
        fs::create_dir(&paths.config).unwrap();
        let mut cfg: Value = serde_json::from_str(include_str!("../node.example.json")).unwrap();
        assert_eq!(cfg["diagnostics"], false);
        cfg["diagnostics"] = json!(enabled);
        fs::write(paths.config.join("node.json"), cfg.to_string()).unwrap();
        paths
    }

    #[test]
    fn only_distinct_assigned_numbers() {
        assert_eq!(pair(false, std::iter::empty()), Ok([0, 0]));
        assert_eq!(
            pair(true, ["2".into(), "254".into()].into_iter()),
            Ok([2, 254])
        );
        for s in [
            "", "+2", "-3", " 2", "02", "1", "0", "255", "256", "3", "2.0", "２",
        ] {
            assert_eq!(pair(true, [s.into(), "3".into()].into_iter()), Err(USAGE));
        }
        assert_eq!(pair(true, ["2".into()].into_iter()), Err(USAGE));
        assert_eq!(pair(false, ["2".into()].into_iter()), Err(USAGE));
        assert_eq!(
            pair(true, ["2".into(), "3".into(), "4".into()].into_iter()),
            Err(USAGE)
        );
    }

    #[tokio::test]
    async fn disabled_by_default_and_does_not_initialize() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = settings(&tmp, false);
        assert_eq!(
            query(&paths, false, std::iter::empty()).await,
            Err(DISABLED)
        );
        assert!(!paths.data.exists() && !paths.runtime.exists());
    }

    #[tokio::test]
    async fn bounded_wire_and_deadline() {
        let (client, mut server) = tokio::io::duplex(64);
        let send = async {
            let mut ids = [0; 2];
            server.read_exact(&mut ids).await.unwrap();
            assert_eq!(ids, [2, 3]);
            server
                .write_all(br#"{"error":"unknown_member"}"#)
                .await
                .unwrap();
            server.shutdown().await.unwrap();
        };
        let (result, ()) = tokio::join!(exchange(client, [2, 3], Duration::from_secs(1)), send);
        assert_eq!(result.unwrap_err().1, "unknown_member");
        let (client, mut server) = tokio::io::duplex(LIMIT + 2);
        server.write_all(&vec![b' '; LIMIT + 1]).await.unwrap();
        assert_eq!(
            exchange(client, [0, 0], Duration::from_secs(1)).await,
            Err(INVALID)
        );
        let (client, _stalled) = tokio::io::duplex(32);
        assert_eq!(
            exchange(client, [0, 0], Duration::from_millis(20)).await,
            Err(TIMEOUT)
        );
    }

    #[test]
    fn strict_response_shape() {
        let devices =
            json!([{"device":5,"online":false},{"device":9,"online":true,"tcp_rtt_us":1200}]);
        let ok = json!({"devices":devices,"checks":[{"device":9,"status":"test_timeout","control_ms":120},{"device":5,"status":"offline"}]});
        assert_eq!(reply(ok.to_string().as_bytes(), [5, 9]).unwrap(), ok);
        assert_eq!(reply(ok.to_string().as_bytes(), [2, 3]), Err(INVALID));
        assert_eq!(reply(ok.to_string().as_bytes(), [0, 0]), Err(INVALID));
        assert_eq!(
            reply(br#"{"error":"cooldown"}"#, [5, 9]).unwrap_err().1,
            "cooldown"
        );
        for msg in [
            r#"{"devices":[{"device":2,"online":true,"name":"PRIVATE"}]}"#,
            r#"{"devices":[{"device":2,"online":true},{"device":2,"online":false}]}"#,
            r#"{"devices":[{"device":1,"online":true}]}"#,
            r#"{"devices":[{"device":2,"online":true,"build":"PRIVATE"}]}"#,
            r#"{"error":"PRIVATE"}"#,
            r#"{"devices":[]}"#,
        ] {
            if msg == r#"{"devices":[]}"# {
                assert_eq!(
                    reply(msg.as_bytes(), [0, 0]).unwrap(),
                    json!({"devices":[]})
                );
            } else {
                assert_eq!(reply(msg.as_bytes(), [0, 0]), Err(INVALID));
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_socket_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let paths = settings(&tmp, true);
        let runtime = &paths.runtime;
        let socket = runtime.join("check.sock");
        let dir = tmp.path().join("other");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&dir, runtime).unwrap();
        assert_eq!(connect(runtime).await.unwrap_err().1, "unsafe_runtime");
        fs::remove_file(runtime).unwrap();
        fs::create_dir(runtime).unwrap();
        fs::set_permissions(runtime, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(connect(runtime).await.unwrap_err().1, "unsafe_runtime");
        fs::set_permissions(runtime, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(connect(runtime).await.unwrap_err().1, "node_unavailable");
        symlink(&dir, &socket).unwrap();
        assert_eq!(connect(runtime).await.unwrap_err().1, "unsafe_socket");
        fs::remove_file(&socket).unwrap();
        let _listener = tokio::net::UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o660)).unwrap();
        assert_eq!(connect(runtime).await.unwrap_err().1, "unsafe_socket");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_socket_pair_round_trip() {
        use crate::registry::{Presence, Registry, checks};
        use connect_link::{CHECK_BUILD, CheckResult, Device, LanCheck, PathCheck};
        use std::os::unix::fs::PermissionsExt;
        use tokio::net::{TcpListener, TcpStream};

        // Real local server + registry, two disposable identities and mock device replies.
        async fn answer(p: &Presence, mut rx: tokio::sync::mpsc::Receiver<checks::Job>) {
            let mut job = rx.recv().await.unwrap();
            assert!(job.check.pair && job.check.simultaneous && job.start(p));
            job.ack();
            job.finish(
                p,
                CheckResult {
                    udp_ms: Some(5),
                    relay_connected: true,
                    auto_lan: true,
                    lan: LanCheck::Ready,
                    virtual_ping_ms: Some(2),
                    path: Some(PathCheck {
                        connected: true,
                        sent: 2,
                        echoes: 2,
                        min_ms: Some(2),
                        direct_echo: true,
                        ..PathCheck::default()
                    }),
                },
            );
        }
        let tmp = tempfile::tempdir().unwrap();
        let paths = settings(&tmp, true);
        fs::create_dir(&paths.runtime).unwrap();
        fs::set_permissions(&paths.runtime, fs::Permissions::from_mode(0o700)).unwrap();
        let device = || Device {
            id: iroh_base::SecretKey::generate().public(),
            name: "PRIVATE".into(),
            computer: "PRIVATE".into(),
        };
        let owner = device();
        let reg =
            Registry::open(Some(owner.id), tmp.path().join("members.json"), true, true).unwrap();
        let a = reg.register(owner).unwrap();
        let b = reg.register(device()).unwrap();
        reg.update_member(&a, b.id, true).unwrap();
        let leases = reg.list(&a).unwrap().leases;
        let ids = [leases[&a.id], leases[&b.id]];
        let args = || ids.into_iter().map(|n| OsString::from(n.to_string()));
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let (left, right) = tokio::join!(
            TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        let (left, right) = (left.unwrap(), right.unwrap().0);
        let rx_a = a.observe(CHECK_BUILD, &left).unwrap();
        let rx_b = b.observe(CHECK_BUILD, &right).unwrap();
        checks::serve(reg, paths.runtime.clone()).await.unwrap();
        let list = query(&paths, false, std::iter::empty()).await.unwrap();
        assert_eq!(list["devices"].as_array().unwrap().len(), 2);
        assert!(!list.to_string().contains("PRIVATE"));
        let (result, (), ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                query(&paths, true, args()),
                answer(&a, rx_a),
                answer(&b, rx_b)
            )
        })
        .await
        .unwrap();
        let result = result.unwrap();
        for row in result["checks"].as_array().unwrap() {
            assert_eq!(row["status"], "ok");
            assert_eq!(row["result"]["path"]["echoes"], 2);
        }
        assert_eq!(query(&paths, true, args()).await.unwrap_err().1, "cooldown");
    }
}
