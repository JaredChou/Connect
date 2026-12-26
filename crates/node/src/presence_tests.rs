use super::*;
use iroh_base::SecretKey;
use std::fs;

#[tokio::test]
async fn disabled_or_wrong_signer_cannot_offer_updates() {
    let tmp = tempfile::tempdir().unwrap();
    let key = SecretKey::generate();
    let body = b"MZ test";
    let pkg = Update::for_binary(42, "1.0".into(), body).sign(&key).unwrap();
    fs::write(tmp.path().join("Connect.json"), serde_json::to_vec(&pkg).unwrap()).unwrap();
    let mut releases = Updates { published: tokio::sync::watch::channel(()).1,
        directory: tmp.path().into(), signer: None, node: crate::upgrade::Manager::start(false) };
    assert!(releases.latest().await.unwrap().is_none());
    releases.signer = Some(SecretKey::generate().public());
    assert!(releases.latest().await.is_err());
    releases.signer = Some(key.public());
    assert_eq!(releases.latest().await.unwrap(), Some(pkg.clone()));
    fs::write(tmp.path().join("Connect.exe"), b"MZ fake").unwrap();
    assert!(releases.prepare(&pkg, false).await.is_err());
    fs::write(tmp.path().join("Connect.exe"), body).unwrap();
    assert!(releases.prepare(&pkg, false).await.is_ok());
}
