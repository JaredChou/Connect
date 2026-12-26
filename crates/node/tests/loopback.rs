
use connect_link::{Device, Notice, Request, Roster, directory::{Channel, sign_in}};
use iroh_base::SecretKey;
use std::{fs, net::TcpListener, process::{Command, Child}, time::Duration};
use tokio::time::{sleep, timeout};
use connect_link::{NodePolicy,PolicyResult};

async fn policy(w:&mut Channel, req:Request, status:PolicyResult)->NodePolicy{
    w.send(&req).await.unwrap();
    timeout(Duration::from_secs(3),async{
        loop{
            if let Notice::Policy{current,result}=w.recv::<Notice>().await.unwrap(){
                assert_eq!(status,result);return current;
            }
        }
    }).await.unwrap()
}

struct Node(Child);
impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn roster(wire: &mut Channel, ready: impl Fn(&Roster) -> bool) -> Roster {
    timeout(Duration::from_secs(5), async {
        loop {
            if let Notice::List(r) = wire.recv::<Notice>().await.unwrap() && ready(&r) { return r; }
        }
    }).await.unwrap()
}

#[tokio::test]
async fn real_tls_admit_revoke_and_shutdown() {
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let cmd = || {
        let mut c = Command::new(std::env::var_os("CONNECT_TEST_NODE_BIN").unwrap_or_else(||env!("CARGO_BIN_EXE_connect-node").into()));
        c.env("CONNECT_CONFIG", &config).env("CONNECT_DATA", tmp.path().join("data"))
            .env("RUNTIME_DIRECTORY", tmp.path().join("run"));
        c
    };
    assert!(cmd().arg("init").status().unwrap().success());
    let owner = SecretKey::generate();
    let guest = SecretKey::generate();
    fs::write(config.join("owner.pub"), owner.public().as_bytes()).unwrap();
    let cert = fs::read(config.join("node.der")).unwrap();
    let path = config.join("node.json");
    let mut cfg: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let addr = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    cfg["port"] = addr.port().into();
    cfg["quic_discovery"] = true.into();
    fs::write(&path, serde_json::to_vec(&cfg).unwrap()).unwrap();
    let mut node = Node(cmd().arg("serve").spawn().unwrap());
    for _ in 0..50 {
        if tokio::net::TcpStream::connect(addr).await.is_ok() { break; }
        assert!(node.0.try_wait().unwrap().is_none());
        sleep(Duration::from_millis(100)).await;
    }
    assert!(cmd().arg("health").status().unwrap().success());
    let device = |key: &SecretKey| Device { id: key.public(), name: "test".into(), computer: "test".into() };
    let mut a = sign_in(addr, &cert, device(&owner), &owner, 41).await.unwrap();
    let first = roster(&mut a, |_| true).await;
    assert!(first.admin && !first.node_updates);
    a.send(&Request::WatchNodeUpgrade).await.unwrap();
    timeout(Duration::from_secs(3), async {
        loop {
            if let Notice::NodeUpgrade { offer } = a.recv::<Notice>().await.unwrap() {
                assert!(offer.is_none());
                break;
            }
        }
    }).await.unwrap();
    a.send(&Request::ApplyNodeUpgrade { build: 9, sha256: "f".repeat(64) }).await.unwrap();
    assert!(matches!(timeout(Duration::from_secs(3), a.recv()).await.unwrap().unwrap(),
        Notice::NodeUpgradeResult { accepted: false }));
    let base=policy(&mut a,Request::ReadPolicy,PolicyResult::Read).await;
    let disabled=NodePolicy{allow_join:false,relay:false,rendezvous:false,..base};
    assert_eq!(policy(&mut a,Request::SetPolicy{expected:base,next:disabled},PolicyResult::Applied).await,disabled);
    assert_eq!(policy(&mut a,Request::SetPolicy{expected:base,next:base},PolicyResult::Conflict).await,disabled);
    let persisted:serde_json::Value=serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(persisted["allow_join"],false);
    let mut denied=sign_in(addr,&cert,device(&guest),&guest,41).await.unwrap();
    assert!(timeout(Duration::from_secs(3),denied.recv::<Notice>()).await.unwrap().is_err());
    assert_eq!(policy(&mut a,Request::SetPolicy{expected:disabled,next:base},PolicyResult::Applied).await,base);
    // A disabled report upload must consume the last partial frame, then parse Ping.
    let _=roster(&mut a, |r|r.admin && !r.accept_reports).await;
    let digest="a".repeat(64);
    a.send(&Request::UploadLogs{len:connect_link::CHUNK as u32+1,sha256:digest.clone()}).await.unwrap();
    a.send_bytes(vec![0;connect_link::CHUNK].into()).await.unwrap();
    a.send_bytes(vec![0].into()).await.unwrap();
    a.send(&Request::Ping).await.unwrap();
    assert!(matches!(timeout(Duration::from_secs(3),a.recv()).await.unwrap().unwrap(),Notice::LogsStored{sha256,accepted:false} if sha256==digest));
    assert!(matches!(timeout(Duration::from_secs(3),a.recv()).await.unwrap().unwrap(),Notice::Pong));
    #[cfg(unix)]
    {
        assert!(cmd().args(["policy","relay","off"]).status().unwrap().success());
        assert_eq!(unsafe{libc::kill(node.0.id() as i32,libc::SIGHUP)},0);
        sleep(Duration::from_millis(150)).await;
        let reloaded=policy(&mut a,Request::ReadPolicy,PolicyResult::Read).await;
        assert!(!reloaded.relay);
        assert_eq!(policy(&mut a,Request::SetPolicy{expected:reloaded,next:base},PolicyResult::Applied).await,base);
    }
    let mut b = sign_in(addr, &cert, device(&guest), &guest, 41).await.unwrap();
    assert!(!roster(&mut b, |_| true).await.allowed);
    roster(&mut a, |r| r.pending.len() == 1).await;
    a.send(&Request::Admit(guest.public())).await.unwrap();
    assert!(roster(&mut b, |r| r.allowed).await.valid_leases(guest.public()));
    b.send(&Request::WatchNodeUpgrade).await.unwrap();
    timeout(Duration::from_secs(3),async{
       while let Ok(n)=b.recv::<Notice>().await { assert!(!matches!(n,Notice::NodeUpgrade{..})); }
    }).await.unwrap();
    let mut b=sign_in(addr,&cert,device(&guest),&guest,41).await.unwrap();
    assert!(roster(&mut b,|r|r.allowed).await.valid_leases(guest.public()));
    b.send(&Request::SetPolicy{expected:base,next:disabled}).await.unwrap();
    timeout(Duration::from_secs(3),async{
       while let Ok(n)=b.recv::<Notice>().await { assert!(!matches!(n,Notice::Policy{..})); }
    }).await.unwrap();
    assert_eq!(policy(&mut a,Request::ReadPolicy,PolicyResult::Read).await,base);
    let mut b=sign_in(addr,&cert,device(&guest),&guest,41).await.unwrap();
    assert!(roster(&mut b,|r|r.allowed).await.valid_leases(guest.public()));
    a.send(&Request::Remove(guest.public())).await.unwrap();
    roster(&mut a, |r| r.peers.is_empty() && r.pending.is_empty() && r.offline.is_empty()).await;
    let members: std::collections::BTreeMap<connect_link::Id, u8> = serde_json::from_slice(
        &fs::read(tmp.path().join("data/members.json")).unwrap()).unwrap();
    assert!(!members.contains_key(&guest.public()));
    timeout(Duration::from_secs(4), async {
        while b.recv::<Notice>().await.is_ok() {}
    }).await.unwrap();
    let mut retry = sign_in(addr, &cert, device(&guest), &guest, 41).await.unwrap();
    assert!(!roster(&mut retry, |_| true).await.allowed);
    #[cfg(unix)]
    {
    assert_eq!(unsafe { libc::kill(node.0.id() as i32, libc::SIGTERM) }, 0);
    timeout(Duration::from_secs(10), async {
        loop {
            if let Some(status) = node.0.try_wait().unwrap() { assert!(status.success()); break; }
            sleep(Duration::from_millis(50)).await;
        }
    }).await.unwrap();
    }
}
