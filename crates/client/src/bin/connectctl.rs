//! Read-only local diagnostics. Keep this a console program separate from the GUI.
#[path = "../local_file.rs"]
mod local_file;
#[allow(dead_code)]
#[path = "../location.rs"]
mod location;
#[path = "connectctl/ping.rs"]
mod ping;
#[path = "connectctl/stats.rs"]
mod stats;

#[allow(dead_code)]
#[path = "../site.rs"]
mod site;

use serde_json::{Value, json};
use std::{ffi::OsString, io::Write, path::Path, process::ExitCode};

const HELP: &str = "\
Connect 本地只读诊断
  connectctl status            检查同目录客户端、数据目录和节点配置
  connectctl stats             汇总本机最近一次串流记录
  connectctl ping              通过 TLS 1.3 请求配套节点的 /ping
  connectctl doctor --offline  合并本机检查，不联系节点
  connectctl doctor            合并本机检查和节点探测
  connectctl help              查看此帮助

诊断只输出一行 JSON。程序不启动客户端、不登录、不发送日志。
退出码 0 完成，2 参数错误，3 本机检查失败，4 TCP 失败，5 TLS 失败，
6 节点响应异常，7 诊断工具内部错误。";

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Help,
    Status,
    Stats,
    Ping,
    Doctor { offline: bool },
}

fn parse(args: &[OsString]) -> Option<Command> {
    match args {
        [] => Some(Command::Help),
        [s] => match s.to_str()? {
            "-h" | "--help" | "help" => Some(Command::Help),
            "status" => Some(Command::Status),
            "stats" => Some(Command::Stats),
            "ping" => Some(Command::Ping),
            "doctor" => Some(Command::Doctor { offline: false }),
            _ => None,
        },
        [s, flag] if s == "doctor" && flag == "--offline" => {
            Some(Command::Doctor { offline: true })
        }
        _ => None,
    }
}

fn local(out: &mut Value, with_stats: bool) -> Result<(), &'static str> {
    let exe = std::env::current_exe().map_err(|_| "unknown_location")?;
    let dir = exe.parent().ok_or("unknown_location")?;
    let _dir = stats::pin_local(dir).map_err(|_| "client_directory_unavailable")?;
    let data = location::remembered().map_err(|_| "location_unavailable")?;
    let local = inspect(out, dir, data.as_deref(), with_stats);
    let profile = profile_status(out, dir);
    local.and(profile)
}

fn profile_status(out: &mut Value, dir: &Path) -> Result<(), &'static str> {
    let mode = if site::PORTABLE {
        "portable"
    } else {
        "embedded"
    };
    let node = &mut out["client"]["profile"];
    *node = json!({"mode":mode});
    let profile = site::File::trusted(dir).map_err(|err| {
        node["state"] = json!(err.code());
        err.code()
    })?;
    *node = json!({
        "mode": mode, "state": "ready",
        "discovery": profile.discovery,
        "reports": profile.reports,
        "rendezvous": profile.rendezvous,
    });
    Ok(())
}

fn inspect(
    out: &mut Value,
    dir: &Path,
    data: Option<&Path>,
    with_stats: bool,
) -> Result<(), &'static str> {
    let adjacent = stats::regular(&dir.join("Connect.exe"));
    out["client"] = json!({"adjacent": adjacent});
    if !adjacent {
        return Err("missing_client");
    }
    let fallback = dir.join(location::DATA_FOLDER);
    let fallback_missing = data.is_none()
        && match std::fs::symlink_metadata(&fallback) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => return Err("data_directory_unavailable"),
            Ok(_) => false,
        };
    if fallback_missing {
        out["client"]["data"] = json!("not_configured");
        if with_stats {
            out["stats"] = json!({"state":"no_logs"});
        }
        return Ok(());
    }
    let data = data.unwrap_or(&fallback);
    if data.file_name().is_none_or(|s| s != location::DATA_FOLDER) {
        return Err("invalid_location");
    }
    let _data = stats::pin_local(data).map_err(|_| "data_directory_unavailable")?;
    out["client"]["data"] = json!(if data.parent() == Some(dir) {
        "adjacent"
    } else {
        "custom"
    });
    let configured = stats::regular(&data.join(location::SETTINGS));
    out["client"]["settings_present"] = json!(configured);
    if with_stats {
        out["stats"] = if configured {
            stats::read(data).map_err(|_| "logs_unavailable")?
        } else {
            json!({"state":"no_logs"})
        };
    }
    Ok(())
}

fn run(args: &[OsString]) -> (u8, String) {
    dispatch(args, local, ping::run)
}

fn dispatch(
    args: &[OsString],
    inspect_local: impl FnOnce(&mut Value, bool) -> Result<(), &'static str>,
    probe_node: impl FnOnce() -> (u8, Value),
) -> (u8, String) {
    let cmd = parse(args);
    let mut out = json!({"schema":1});
    let mut code = 0;
    match cmd {
        Some(Command::Help) => return (0, HELP.to_owned()),
        None => {
            code = 2;
            out["error"] = json!("invalid_arguments");
        }
        Some(cmd) => {
            if cmd != Command::Ping
                && let Err(reason) = inspect_local(&mut out, cmd != Command::Status)
            {
                code = 3;
                out["local_error"] = json!(reason);
            }
            if matches!(cmd, Command::Ping | Command::Doctor { offline: false }) {
                let (result, probe) = probe_node();
                if code == 0 {
                    code = result;
                }
                out["node"] = probe;
            }
        }
    }
    out["exit"] = json!(code);
    (code, out.to_string())
}

fn main() -> ExitCode {
    std::hint::black_box(concat!("Connect/cli-x64/build/", env!("CONNECT_BUILD"), "/end"));
    std::hint::black_box(concat!("Connect/site/", env!("CONNECT_SITE_MODE"), "/end"));
    // Never print panic payloads, OS messages, paths, or user-supplied arguments.
    std::panic::set_hook(Box::new(|_| {}));
    let result = std::panic::catch_unwind(|| {
        let args: Vec<_> = std::env::args_os().skip(1).take(3).collect();
        run(&args)
    });
    let (code, text) =
        result.unwrap_or_else(|_| (7, r#"{"schema":1,"exit":7,"error":"internal"}"#.to_owned()));
    if writeln!(std::io::stdout().lock(), "{text}").is_err() {
        return ExitCode::from(7);
    }
    ExitCode::from(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn strict_commands_and_no_argument_echo() {
        assert_eq!(
            parse(&["doctor".into(), "--offline".into()]),
            Some(Command::Doctor { offline: true })
        );
        assert_eq!(parse(&["help".into()]), Some(Command::Help));
        for name in ["send", "ping", "doctor", "status", "stats"] {
            let (code, out) = run(&[name.into(), "PRIVATE".into()]);
            assert_eq!(code, 2);
            assert!(!out.contains("PRIVATE"));
            assert!(!out.contains("node"));
        }
    }

    #[test]
    fn fixture_does_not_read_settings_or_create_logs() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let mut out = json!({});
        assert_eq!(inspect(&mut out, base, None, true), Err("missing_client"));
        fs::write(base.join("Connect.exe"), []).unwrap();
        let data = base.join(location::DATA_FOLDER);
        fs::create_dir(&data).unwrap();
        fs::write(data.join(location::SETTINGS), [0xff, 0xfe]).unwrap();
        inspect(&mut out, base, Some(&data), true).unwrap();
        assert_eq!(out["client"]["settings_present"], true);
        assert_eq!(out["stats"]["state"], "no_logs");
        assert!(!data.join("Logs").exists());
        assert!(!out.to_string().contains(&base.display().to_string()));
    }

    #[test]
    fn offline_commands_use_only_the_fixture_and_do_not_change_files() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let data = base.join(location::DATA_FOLDER);
        let logs = data.join("Logs");
        let settings = data.join(location::SETTINGS);
        fs::create_dir_all(&logs).unwrap();
        fs::write(base.join("Connect.exe"), []).unwrap();
        fs::write(&settings, b"PRIVATE invalid settings").unwrap();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let log = logs.join(format!("connect-{stamp:016}.log"));
        let content = format!(
            "Connect local diagnostics v2\n{stamp} viewer_offer\n{stamp} stream_ready\n\
            {stamp} private PRIVATE\n\
            {stamp} Relay rtt_ms=52 loss_permille=7 kbps=21750 1920x1080@60 HEVC NVENC \
            fps=57 encode_us=0 decode_us=7100 hw=1 hdr=0 pads=0 enhanced=0 \
            target_kbps=24500 wire_kbps=23000 queue_ms=2 stalls=1 present_fps=56\n\
            {stamp} peer_end\n"
        );
        fs::write(&log, &content).unwrap();
        let check = |args: &[OsString]| {
            let (exit, line) = dispatch(
                args,
                |out, stats| inspect(out, base, None, stats),
                || panic!("offline query attempted a network probe"),
            );
            assert_eq!(exit, 0);
            assert_eq!(line.lines().count(), 1);
            for private in [
                "PRIVATE",
                "NVENC",
                &stamp.to_string(),
                &base.display().to_string(),
            ] {
                assert!(!line.contains(private));
            }
            let result: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(result["schema"], 1);
            assert!(result.get("node").is_none());
            result
        };
        let result = check(&["doctor".into(), "--offline".into()]);
        assert_eq!(check(&["stats".into()]), result);
        assert!(check(&["status".into()]).get("stats").is_none());
        let s = &result["stats"];
        assert_eq!(s["samples"], 1);
        assert_eq!(s["kbps_p50"], 21750);
        assert_eq!(s["last_route"], "relay");
        assert_eq!(s["decode_us_p95"], 7100);
        assert_eq!(s["last_format"]["width"], 1920);
        assert_eq!(s["end"], "peer_end");
        assert_eq!(fs::read_to_string(&log).unwrap(), content);
        assert_eq!(fs::read(&settings).unwrap(), b"PRIVATE invalid settings");
        assert_eq!(fs::read_dir(&logs).unwrap().count(), 1);
    }

    #[test]
    fn doctor_reports_both_failures_and_ping_does_not_read_local_files() {
        let fake_node = || (4, json!({"ok":false,"error":"tcp_timeout"}));
        let (exit, line) = dispatch(&["doctor".into()], |_, _| Err("missing_client"), fake_node);
        assert_eq!(exit, 3);
        let result: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(result["node"]["error"], "tcp_timeout");
        assert_eq!(result["local_error"], "missing_client");
        let (exit, _) = dispatch(
            &["ping".into()],
            |_, _| panic!("unexpected local read"),
            fake_node,
        );
        assert_eq!(exit, 4);
    }
}
