//! One validated profile per process. A portable profile is trusted only after
//! approval in the desktop app, scoped to this Windows user and program folder.
#[path = "site_profile.rs"]
mod profile;
use crate::local_file::{pin_local, snapshot};
pub use profile::Profile;
use sha2::{Digest, Sha256};
use std::{io, path::Path};
use windows_sys::Win32::System::Registry::*;

const EMBEDDED: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/node_site.bin"));
pub const PORTABLE: bool = EMBEDDED.is_empty();
const TRUST_KEY: &str = "Software\\ConnectOpen\\TrustedNodes";

pub struct File {
    pub profile: Profile,
    pub digest: [u8; 32],
}
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum Error {
    Missing,
    Storage,
    Invalid(&'static str),
    Registry,
    Untrusted,
    Changed,
}
impl Error {
    pub fn code(self) -> &'static str {
        match self {
            Self::Missing => "profile_missing",
            Self::Storage => "profile_unreadable",
            Self::Invalid(_) => "profile_invalid",
            Self::Registry => "profile_trust_unavailable",
            Self::Untrusted => "profile_untrusted",
            Self::Changed => "profile_changed",
        }
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str("缺少 client.json。请将节点导出的配置放在 Connect.exe 旁再打开。"),
            Self::Storage => f.write_str("无法读取 client.json。请将程序和原始配置放在同一本地文件夹，不要使用链接或共享目录。"),
            Self::Invalid(reason) => write!(f,"无法使用节点配置。{reason}。请重新导出 client.json。"),
            Self::Registry => f.write_str("无法读取或保存本机信任记录。请使用原来的 Windows 用户并检查用户权限。"),
            Self::Untrusted => f.write_str("请先打开 Connect.exe，核对并确认节点配置。"),
            Self::Changed => f.write_str("client.json 与上次确认的配置不同，已停止连接。请恢复原文件。若确实要更换，请核对来源并在程序文件夹运行 .\\Connect.exe --trust-node。"),
        }
    }
}
impl std::error::Error for Error {}

impl File {
    fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let profile = Profile::parse(bytes).map_err(Error::Invalid)?;
        Ok(Self {
            profile,
            digest: Sha256::digest(bytes).into(),
        })
    }
    fn external(dir: &Path) -> Result<Self, Error> {
        let _guard = pin_local(dir).map_err(|_| Error::Storage)?;
        let bytes = snapshot(&dir.join("client.json"), profile::MAX_PROFILE as u64, false)
            .map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => Error::Missing,
                _ => Error::Storage,
            })?;
        let mut file = Self::parse(&bytes)?;
        // An admin may also export a key for their private build. It must
        // never become a source of update trust in a general-purpose build.
        file.profile.signer = None;
        Ok(file)
    }
    pub fn load(dir: &Path) -> Result<Self, Error> {
        if PORTABLE {
            Self::external(dir)
        } else {
            Self::parse(EMBEDDED)
        }
    }
    pub fn checked(&self, previous: Option<&Trust>) -> Result<(), Error> {
        if PORTABLE {
            verify_pin(&self.digest, previous)?;
        }
        Ok(())
    }
    pub fn trusted(dir: &Path) -> Result<Profile, Error> {
        let site = Self::load(dir)?;
        site.checked(Trust::read(dir)?.as_ref())?;
        Ok(site.profile)
    }
}

fn verify_pin(digest: &[u8; 32], previous: Option<&Trust>) -> Result<(), Error> {
    let pinned = previous.ok_or(Error::Untrusted)?;
    if pinned.digest != *digest {
        return Err(Error::Changed);
    }
    Ok(())
}

pub struct Trust {
    pub digest: [u8; 32],
    pub device: [u8; 32],
}
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
fn registry_names(dir: &Path) -> Result<(Vec<u16>, Vec<u16>), Error> {
    let dir = dir.to_str().ok_or(Error::Storage)?.to_lowercase();
    let key = hex::encode(Sha256::digest(dir.as_bytes()));
    Ok((wide(TRUST_KEY), wide(&key)))
}
impl Trust {
    pub fn read(dir: &Path) -> Result<Option<Self>, Error> {
        if !PORTABLE {
            return Ok(None);
        }
        let (subkey, value) = registry_names(dir)?;
        let mut record = [0u8; 64];
        let mut len = record.len() as u32;
        let result = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_BINARY,
                std::ptr::null_mut(),
                record.as_mut_ptr().cast(),
                &mut len,
            )
        };
        match result {
            0 if len == 64 => Ok(Some(Self {
                digest: record[..32].try_into().unwrap(),
                device: record[32..].try_into().unwrap(),
            })),
            2 | 3 => Ok(None),
            _ => Err(Error::Registry),
        }
    }
    pub fn save(&self, dir: &Path) -> Result<(), Error> {
        let (subkey, value) = registry_names(dir)?;
        let record = [self.digest, self.device].concat();
        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                value.as_ptr(),
                REG_BINARY,
                record.as_ptr().cast(),
                record.len() as u32,
            )
        };
        if status != 0 {
            return Err(Error::Registry);
        }
        Ok(())
    }
}

#[cfg(test)]
pub fn fixture() -> Profile {
    let site = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    Profile {
        address: "127.0.0.1:4433".parse().unwrap(),
        owner: iroh_base::SecretKey::generate().public(),
        signer: Some(iroh_base::SecretKey::generate().public()),
        certificate: site.cert.der().to_vec(),
        discovery: true,
        reports: false,
        rendezvous: true,
        label: "Connect".into(),
        region: "自建节点".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn valid_export_round_trip_and_pin_change() {
        let fixture = fixture();
        let bytes = fixture.encode();
        let file = File::parse(&bytes).unwrap();
        assert_eq!(file.profile.address, fixture.address);
        assert_eq!(file.profile.owner, fixture.owner);
        assert_eq!(file.profile.signer, fixture.signer);
        assert_eq!(file.profile.certificate, fixture.certificate);
        assert_eq!(file.profile.encode(), bytes);
        let pin = Trust {
            digest: file.digest,
            device: [7; 32],
        };
        assert_eq!(verify_pin(&file.digest, None), Err(Error::Untrusted));
        assert_eq!(verify_pin(&file.digest, Some(&pin)), Ok(()));
        let mut other = fixture;
        other.reports = true;
        let changed = File::parse(&other.encode()).unwrap();
        assert_eq!(verify_pin(&changed.digest, Some(&pin)), Err(Error::Changed));
    }

    #[test]
    fn profile_rejects_unknown_fields_wrong_roots_addresses_and_labels() {
        let fixture = fixture();
        let base: serde_json::Value = serde_json::from_slice(&fixture.encode()).unwrap();
        for (field, value) in [
            ("format", serde_json::json!(2)),
            ("private", serde_json::json!("never embed extra fields")),
            ("address", serde_json::json!("127.0.0.2:4433")),
            ("address", serde_json::json!("127.0.0.1:0")),
            ("owner", serde_json::json!("00".repeat(32))),
            ("updates", base["owner"].clone()),
            ("certificate", serde_json::json!("00")),
            ("label", serde_json::json!("fake\nnode")),
            ("region", serde_json::json!("A".repeat(25))),
        ] {
            let mut invalid = base.clone();
            invalid[field] = value;
            assert!(File::parse(&serde_json::to_vec(&invalid).unwrap()).is_err());
        }
    }

    #[test]
    fn local_profile_is_bounded_and_never_follows_links() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert!(matches!(File::external(dir), Err(Error::Missing)));
        let path = dir.join("client.json");
        let fixture = fixture().encode();
        fs::write(&path, &fixture).unwrap();
        assert!(File::external(dir).unwrap().profile.signer.is_none());
        fs::hard_link(&path, dir.join("another")).unwrap();
        assert!(matches!(File::external(dir), Err(Error::Storage)));
        fs::remove_file(&path).unwrap();
        fs::write(&path, vec![0; profile::MAX_PROFILE + 1]).unwrap();
        assert!(matches!(File::external(dir), Err(Error::Storage)));
        assert!(matches!(
            File::external(Path::new(r"\\invalid\directory")),
            Err(Error::Storage)
        ));
    }
}
