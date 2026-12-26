//! Exercise the script's switch and rollback against a real private loopback
//! node. A local fixture supplies images in place of the two GitHub commands.
//! No network release, production key, service manager or root privilege needed.
#![cfg(target_os = "linux")]

use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    net::TcpListener,
    path::PathBuf,
    process::{Command, Output, Stdio},
};

struct Node(tempfile::TempDir);
impl Node {
    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new("/bin/bash");
        c.arg("-p").arg("start.sh").args(args);
        self.isolate(c)
    }
    fn isolate(&self, mut c: Command) -> Command {
        c.current_dir(self.0.path())
            .env_remove("CONNECT_HOME")
            .env_remove("CONNECT_DATA")
            .env_remove("CONNECT_CONFIG")
            .env_remove("RUNTIME_DIRECTORY")
            .env("CONNECT_AUTO_UPDATE", "0");
        c
    }
    fn ok(&self, arg: &str) -> String {
        let out = self.command(&[arg]).output().unwrap();
        assert!(out.status.success(), "{arg}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }
    fn update(&self, answer: &str) -> Output {
        // util-linux's script supplies a real terminal; pipes alone must fail.
        let mut c = Command::new("timeout");
        c.args([
            "30",
            "script",
            "-qec",
            "/bin/bash -p start.sh update",
            "/dev/null",
        ])
        .env("SHELL", "/bin/bash");
        let mut child = self
            .isolate(c)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{answer}").unwrap();
        child.wait_with_output().unwrap()
    }
}
impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.command(&["stop"]).output();
    }
}

#[test]
fn script_requires_consent_and_restores_a_healthy_node() {
    let node = Node(tempfile::tempdir().unwrap());
    let root = node.0.path();
    fs::create_dir(root.join("bin")).unwrap();
    let source = PathBuf::from(
        std::env::var_os("CONNECT_TEST_NODE_BIN")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_connect-node").into()),
    );
    let bin = root.join("bin/connect-node");
    fs::copy(&source, &bin).unwrap();
    let script = include_str!("../../../start.sh");
    let stage = r#"output=$("$bin" update-stage)"#;
    let extract = r#"timeout 10 "$bin" update-image "$build" "$sha""#;
    assert!(script.contains(stage) && script.contains(extract));
    let fixture = script
        .replace(stage, "output=$(cat staged-info)")
        .replace(extract, "cat staged-image");
    fs::write(root.join("start.sh"), fixture).unwrap();
    node.ok("init");
    let config = root.join("var/config/node.json");
    let mut cfg: serde_json::Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    cfg["port"] = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
        .into();
    cfg["quic_discovery"] = false.into();
    fs::write(&config, serde_json::to_vec(&cfg).unwrap()).unwrap();
    let cert = root.join("var/config/node.der");
    let original_cert = fs::read(&cert).unwrap();
    let pid = || fs::read_to_string(root.join("var/run/node.pid")).unwrap();
    let stage_image = |body: &[u8]| {
        let digest = hex::encode(Sha256::digest(body));
        let version = node.ok("version");
        fs::write(
            root.join("staged-info"),
            format!("{} {digest}", version.trim()),
        )
        .unwrap();
        fs::write(root.join("staged-image"), body).unwrap();
        digest
    };
    node.ok("start");
    let before = pid();
    let mut image = fs::read(&source).unwrap();
    image.extend_from_slice(b"test fixture");
    let hash = stage_image(&image);
    node.ok("update-check");
    assert!(!node.command(&["update"]).output().unwrap().status.success());
    assert!(node.update("no").status.success());
    assert!(
        !node
            .command(&["__apply", "1", &hash])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(pid(), before);
    fs::write(root.join("staged-image"), b"corrupt").unwrap();
    assert!(!node.update("YES").status.success());
    assert_eq!(pid(), before);
    stage_image(&image);
    let replaced = node.update("YES");
    assert!(replaced.status.success(), "{replaced:?}");
    assert_ne!(pid(), before);
    assert_eq!(hex::encode(Sha256::digest(fs::read(&bin).unwrap())), hash);
    node.ok("status");
    let good = pid();
    let failure = format!(
        "#!/bin/bash\ncase $1 in\nversion) echo {};;\ncheck) exit 0;;\n*) exit 1;;\nesac\n",
        node.ok("version").trim()
    );
    stage_image(failure.as_bytes());
    assert!(!node.update("YES").status.success());
    assert_ne!(pid(), good);
    assert_eq!(hex::encode(Sha256::digest(fs::read(&bin).unwrap())), hash);
    assert_eq!(fs::read(cert).unwrap(), original_cert);
    assert_eq!(fs::read_dir(root.join("bin")).unwrap().count(), 1);
    node.ok("status");
}
