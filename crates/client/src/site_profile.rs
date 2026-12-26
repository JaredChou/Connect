//! Parse the same exported client.json during a private build and on a portable launch.
//! Errors deliberately omit file contents, addresses and public keys.
use iroh_base::PublicKey;
use rustls::{
    RootCertStore,
    client::danger::ServerCertVerifier,
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use std::{net::SocketAddrV4, sync::Arc};

pub const MAX_PROFILE: usize = 65_536;

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Export {
    format: u32,
    address: SocketAddrV4,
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

pub struct Profile {
    pub address: SocketAddrV4,
    pub owner: PublicKey,
    pub signer: Option<PublicKey>,
    pub certificate: Vec<u8>,
    pub discovery: bool,
    pub reports: bool,
    pub rendezvous: bool,
    pub label: String,
    pub region: String,
}

fn key(value: &str) -> Result<PublicKey, &'static str> {
    let mut raw = [0; 32];
    hex::decode_to_slice(value, &mut raw).map_err(|_| "公钥格式无效")?;
    if raw == [0; 32] {
        return Err("公钥不能为空");
    }
    PublicKey::from_bytes(&raw).map_err(|_| "公钥无效")
}

fn label(text: String, fallback: &str) -> Result<String, &'static str> {
    if text.is_empty() {
        return Ok(fallback.into());
    }
    if text.chars().count() > 24
        || text.trim().is_empty()
        || !text
            .chars()
            .all(|c| c.is_alphanumeric() || " -_".contains(c))
    {
        return Err("节点名称或地区无效");
    }
    Ok(text)
}

impl Profile {
    pub fn parse(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.len() > MAX_PROFILE {
            return Err("配置文件过大");
        }
        let site: Export = serde_json::from_slice(bytes).map_err(|_| "配置文件格式无效")?;
        let addr = site.address;
        if site.format != 1
            || addr.port() == 0
            || addr.ip().is_unspecified()
            || addr.ip().is_multicast()
            || addr.ip().is_broadcast()
        {
            return Err("版本或节点地址无效");
        }
        let owner = key(&site.owner)?;
        let signer = site.updates.as_deref().map(key).transpose()?;
        if signer == Some(owner) {
            return Err("管理员和更新签名不能共用公钥");
        }
        let certificate = hex::decode(&site.certificate).map_err(|_| "节点证书格式无效")?;
        let cert = CertificateDer::from(certificate.as_slice());
        let mut roots = RootCertStore::empty();
        roots.add(cert.clone()).map_err(|_| "节点证书无效")?;
        #[allow(deprecated)]
        let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
            Arc::new(roots),
            Arc::new(rustls::crypto::ring::default_provider()),
        )
        .build()
        .map_err(|_| "无法检查节点证书")?;
        verifier
            .verify_server_cert(
                &cert,
                &[],
                &ServerName::IpAddress((*addr.ip()).into()),
                &[],
                UnixTime::now(),
            )
            .map_err(|_| "证书与地址不符或不在有效期内，请核对系统时间")?;
        Ok(Self {
            address: addr,
            owner,
            signer,
            certificate,
            discovery: site.discovery,
            reports: site.reports,
            rendezvous: site.rendezvous,
            label: label(site.label, "Connect")?,
            region: label(site.region, "自建节点")?,
        })
    }

    // Only fields that passed validation may be included in a private build.
    #[allow(dead_code)]
    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(&Export {
            format: 1,
            address: self.address,
            owner: hex::encode(self.owner.as_bytes()),
            updates: self.signer.map(|k| hex::encode(k.as_bytes())),
            certificate: hex::encode(&self.certificate),
            discovery: self.discovery,
            reports: self.reports,
            rendezvous: self.rendezvous,
            label: self.label.clone(),
            region: self.region.clone(),
        })
        .expect("serializing an exported profile")
    }
}
