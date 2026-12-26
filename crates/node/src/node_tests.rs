use super::{Rates, Registry, config::{Paths, Settings}};
use connect_link::{Device, PORT};
use iroh_base::SecretKey;
use std::{fs, net::Ipv4Addr, path::Path};

fn paths(dir: &Path) -> Paths {
    Paths { config: dir.join("config"), data: dir.join("data"), runtime: dir.join("run") }
}
fn device() -> Device {
    Device { id: SecretKey::generate().public(), name: "test".into(), computer: "PC".into() }
}

#[test]
fn init_is_repeatable_and_fails_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let p = paths(tmp.path());
    p.init(None).unwrap();
    let cfg = p.settings().unwrap();
    assert_eq!(cfg.port, PORT);
    assert!(cfg.listen_ip.is_loopback() && !cfg.reports && !cfg.updates && !cfg.diagnostics);
    let key = p.config.join("tls.key");
    let original = fs::read(&key).unwrap();
    p.init(None).unwrap();
    assert_eq!(original, fs::read(&key).unwrap());
    assert!(p.init(Some(Ipv4Addr::new(192, 0, 2, 1))).is_err());
    assert!(p.export(&cfg, None, None).is_err());
    fs::remove_file(&key).unwrap();
    assert!(p.init(None).is_err());
}

#[test]
fn public_profile_and_owner_pin() {
    let tmp = tempfile::tempdir().unwrap();
    let p = paths(tmp.path());
    p.init(Some(Ipv4Addr::new(192, 0, 2, 10))).unwrap();
    let mut cfg = p.settings().unwrap();
    let owner = device().id;
    fs::write(p.config.join("owner.pub"), owner.as_bytes()).unwrap();
    let lock = p.lock_data(&cfg).unwrap();
    assert!(p.lock_data(&cfg).is_err());
    assert!(!p.data.join("owner.pub").exists());
    p.pin_owner(Some(owner)).unwrap();
    assert!(p.pin_owner(Some(device().id)).is_err());
    drop(lock);
    assert!(cfg.listen_ip.is_unspecified());
    p.export(&cfg, Some(owner), None).unwrap();
    let profile: serde_json::Value = serde_json::from_slice(&fs::read(p.config.join("client.json")).unwrap()).unwrap();
    assert_eq!(profile["owner"], hex::encode(owner.as_bytes()));
    assert_eq!(profile["address"], "192.0.2.10:4433");
    assert!(profile["updates"].is_null() && profile.get("key").is_none());
    cfg.updates = true;
    assert!(p.keys(&cfg).is_err());
    cfg.updates = false;
    fs::write(p.config.join("owner.pub"), device().id.as_bytes()).unwrap();
    assert!(p.keys(&cfg).is_err());
    cfg.public_ip = Ipv4Addr::new(192, 0, 2, 11);
    assert!(p.check_certificate(&cfg).is_err());
}

#[test]
fn invalid_settings_are_not_silently_ignored() {
    let mut v: serde_json::Value = serde_json::from_str(include_str!("../node.example.json")).unwrap();
    v["typo"] = true.into();
    assert!(serde_json::from_value::<Settings>(v.clone()).is_err());
    v.as_object_mut().unwrap().remove("typo");
    let mut cfg: Settings = serde_json::from_value(v).unwrap();
    cfg.port = 0;
    assert!(cfg.validate().is_err());
    cfg.port = PORT;
    cfg.max_connections = 0;
    assert!(cfg.validate().is_err());
}

#[test]
fn enrollment_requires_owner_and_survives_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("members.json");
    let admin = device();
    let member = device();
    let open = |owner, join| Registry::open(owner, path.clone(), join, true).unwrap();
    assert!(open(None, true).register(admin.clone()).is_err());
    let reg = open(Some(admin.id), true);
    let old = reg.register(admin.clone()).unwrap();
    let login = reg.register(admin.clone()).unwrap();
    let guest = reg.register(member.clone()).unwrap();
    assert!(!reg.allowed(guest.id));
    assert_eq!(reg.list(&login).unwrap().pending, vec![member.clone()]);
    assert!(reg.update_member(&old, guest.id, true).is_err());
    assert!(reg.update_member(&guest, guest.id, true).is_err());
    reg.update_member(&login, guest.id, true).unwrap();
    let lease = reg.list(&guest).unwrap().leases[&guest.id];
    let next = open(Some(admin.id), false);
    assert!(next.register(device()).is_err());
    let new_guest = next.register(member).unwrap();
    assert_eq!(next.list(&new_guest).unwrap().leases[&guest.id], lease);
    next.update_member(&next.register(admin).unwrap(), guest.id, false).unwrap();
    assert!(new_guest.authorized(|| Ok(())).is_err());
}

#[test]
fn unauthenticated_connection_budget_is_bounded() {
    let mut r = Rates::default();
    let ip = Ipv4Addr::LOCALHOST.into();
    assert!((0..48).all(|_| r.admit(ip)));
    assert!(!r.admit(ip));
    r.credit(ip, device().id);
    assert!(r.admit(ip));
}
