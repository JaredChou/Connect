// Validate the exported profile before compiling the client. Never embed private keys.
use rustls::{RootCertStore, client::danger::ServerCertVerifier, pki_types::{CertificateDer, ServerName, UnixTime}};
use std::{env, fs, net::SocketAddr, path::PathBuf, sync::Arc};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Site {
    format: u32,
    address: SocketAddr,
    owner: String,
    updates: Option<String>,
    certificate: String,
    discovery: bool,
    reports: bool,
    rendezvous: bool,
    #[serde(default)]
    label: String,
    #[serde(default)]
    region: String,
}

fn key(value: &str) -> [u8; 32] {
    let mut bytes = [0; 32];
    hex::decode_to_slice(value, &mut bytes).expect("profile key must be 32 bytes of hex");
    assert_ne!(bytes, [0; 32], "invalid zero public key");
    iroh_base::PublicKey::from_bytes(&bytes).expect("invalid public key");
    bytes
}

pub fn generate() {
    println!("cargo:rerun-if-env-changed=CONNECT_PROFILE");
    println!("cargo:rerun-if-changed=../client/src/site_build.rs");
    let path = env::var_os("CONNECT_PROFILE").map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("../../build/site/client.json"));
    println!("cargo:rerun-if-changed={}", path.display());
    let bytes = fs::read(&path).expect("missing client.json: export a profile from the Linux server first");
    assert!(bytes.len() <= 65536, "oversized profile");
    let site: Site = serde_json::from_slice(&bytes).expect("invalid client.json");
    let addr = site.address;
    assert!(site.format == 1 && addr.is_ipv4() && addr.port() != 0 && !addr.ip().is_unspecified()
        && !addr.ip().is_multicast(), "unsupported profile or address");
    let owner = key(&site.owner);
    let signer = site.updates.as_deref().map(key);
    assert!(signer != Some(owner), "update key must be separate");
    let cert = CertificateDer::from(hex::decode(&site.certificate).expect("invalid certificate encoding"));
    let mut roots = RootCertStore::empty();
    roots.add(cert.clone()).expect("invalid root");
    // Certificate-only validation, no client handshake or key exchange here.
    #[allow(deprecated)]
    let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
        Arc::new(roots), Arc::new(rustls::crypto::ring::default_provider())).build().unwrap();
    verifier.verify_server_cert(&cert, &[],
        &ServerName::IpAddress(addr.ip().into()), &[], UnixTime::now()).expect("profile certificate expired or IP mismatch");
    let label=if site.label.is_empty() {"Connect"}else{site.label.as_str()};
    let region=if site.region.is_empty() {"自建节点"}else{site.region.as_str()};
    for text in [label,region] {
        assert!(text.chars().count()<=24 && text.chars().all(|c|c.is_alphanumeric()||" -_".contains(c)),
            "invalid node label or region");
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("node.der"), cert.as_ref()).unwrap();
    // Only parsed, typed values are interpolated in the generated Rust source.
    fs::write(out.join("node_site.rs"), format!(
        "pub const NODE_LABEL: &str = {label:?};\npub const NODE_REGION: &str = {region:?};\npub const NODE_ADDRESS: &str = \"{addr}\";\npub const OWNER: [u8; 32] = {owner:?};\n\
         pub const SIGNER: Option<[u8; 32]> = {signer:?};\npub const DISCOVERY: bool = {};\n\
         pub const REPORTS: bool = {};\npub const RENDEZVOUS_ENABLED: bool = {};\n",
        site.discovery, site.reports, site.rendezvous)).unwrap();
}
