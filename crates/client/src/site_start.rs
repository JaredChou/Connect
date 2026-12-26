//! Bootstrap only under the GUI's single-instance lock. No private keys are
//! written beside the program and an update cannot silently authorize a node.
use crate::{
    install, local_file, net,
    site::{self, File, Trust},
};
use anyhow::{Context, Result, ensure};
use connect_link::identity::{LOCAL_DEVICE, load_or_create};
use iroh::SecretKey;
use std::{io::Write, path::Path, ptr::null_mut};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

fn message(text: &str, flags: u32) -> i32 {
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    unsafe {
        MessageBoxW(
            null_mut(),
            wide(text).as_ptr(),
            wide("Connect · 节点配置").as_ptr(),
            flags | MB_SETFOREGROUND,
        )
    }
}
fn confirm(text: &str) -> bool {
    message(text, MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2) == IDYES
}

fn checked_key(previous: Option<&Trust>, key: SecretKey) -> Result<SecretKey> {
    if let Some(pin) = previous {
        ensure!(
            key.public().as_bytes() == &pin.device,
            "Windows 设备身份与原记录不符，请恢复原来的凭据。"
        );
    }
    Ok(key)
}

fn identity(previous: Option<&Trust>, allow_new: bool) -> Result<SecretKey> {
    let key = load_or_create(LOCAL_DEVICE, allow_new && previous.is_none())
        .context("无法读取原来的 Windows 身份。请使用首次设置时的 Windows 用户。")?;
    checked_key(previous, key)
}

pub fn restarting() -> bool {
    std::env::args_os()
        .nth(1)
        .is_some_and(|s| s.to_string_lossy().starts_with("--updated="))
}

fn for_restart(
    file: &File,
    previous: Option<&Trust>,
    read: impl FnOnce() -> Result<SecretKey>,
) -> Result<SecretKey> {
    file.checked(previous)?;
    checked_key(previous, read()?)
}

// This is a strictly read-only path, including on the first launch after
// replacement. Never prompt, export, enroll or create a fresh device here.
fn existing() -> Result<(site::Profile, SecretKey)> {
    let dir = install::directory()?;
    let file = File::load(&dir)?;
    let previous = Trust::read(&dir)?;
    let key = for_restart(&file, previous.as_ref(), || {
        load_or_create(LOCAL_DEVICE, false)
    })?;
    Ok((file.profile, key))
}

pub fn check_restart() -> Result<()> {
    existing().map(|_| ())
}

fn write_public(dir: &Path, create: impl FnOnce(bool) -> Result<SecretKey>) -> Result<bool> {
    let _guards = local_file::pin_local(dir)
        .context("请将 Connect.exe 解压到本地文件夹，再生成管理员公钥。")?;
    let path = dir.join("owner.pub");
    match local_file::snapshot(&path, 32, false) {
        Ok(bytes) => {
            ensure!(
                bytes == create(false)?.public().as_bytes(),
                "这里已有其他管理员的 owner.pub，未覆盖。"
            );
            return Ok(false);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => anyhow::bail!("无法核对已有的 owner.pub，未覆盖。"),
    }
    let key = create(true)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)
        .context("程序所在文件夹不可写，请换到自己的文件夹。")?;
    file.write_all(key.public().as_bytes())?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)
        .context("无法保存 owner.pub，未覆盖其他文件。")?;
    Ok(true)
}

fn export(dir: &Path, previous: Option<&Trust>) -> Result<()> {
    let created = write_public(dir, |allow| identity(previous, allow))?;
    let prefix = if created { "已生成" } else { "已核对" };
    message(
        &format!(
            "{prefix} Connect.exe 旁的 owner.pub。\n\n只将这个公钥上传到节点的 var/config/，再执行 bash start.sh export。\n把节点导出的 client.json 放回 Connect.exe 旁，重新打开即可。"
        ),
        MB_OK | MB_ICONINFORMATION,
    );
    Ok(())
}

fn authorize(
    site: &File,
    previous: Option<&Trust>,
    explicit: bool,
    ask: impl FnOnce(&str) -> bool,
) -> Result<bool> {
    match site.checked(previous) {
        Ok(()) => return Ok(true),
        Err(site::Error::Untrusted) => {}
        Err(site::Error::Changed) if explicit => {}
        Err(e) => return Err(e.into()),
    }
    let profile = &site.profile;
    let action = if previous.is_some() {
        "替换已信任的节点配置"
    } else {
        "信任这个节点"
    };
    let reports = if profile.reports {
        "\n若已开启诊断，未上传的诊断记录也可能发送到此节点。"
    } else {
        ""
    };
    Ok(ask(&format!(
        "是否{action}？\n\n{} · {}\nclient.json 的 SHA-256 前 16 位：{}\n\n请与服务器导出的文件核对。点击“是”后将向节点登记设备编号、昵称和电脑名。{reports}\n不确定来源请点“否”。",
        profile.label,
        profile.region,
        hex::encode(&site.digest[..8]),
    )))
}

pub fn prepare(restarting: bool) -> Result<Option<SecretKey>> {
    if restarting {
        let (profile, key) = existing()?;
        net::activate(profile)?;
        return Ok(Some(key));
    }
    let dir = install::directory()?;
    let previous = Trust::read(&dir)?;
    let arg = std::env::args_os().nth(1);
    if arg.as_deref() == Some(std::ffi::OsStr::new("--export-owner")) {
        export(&dir, previous.as_ref())?;
        return Ok(None);
    }
    let explicit = arg.as_deref() == Some(std::ffi::OsStr::new("--trust-node"));
    let file = match File::load(&dir) {
        Err(site::Error::Missing) if previous.is_none() && !explicit => {
            if confirm(
                "还没有找到 client.json。\n\n第一次搭建自己的节点？点击“是”，在程序旁生成管理员公钥 owner.pub。\n\n已有节点？点击“否”，把节点导出的 client.json 和 Connect.exe 放在同一文件夹，再打开。\n\n现在生成管理员公钥吗？",
            ) {
                export(&dir, None)?;
            }
            return Ok(None);
        }
        other => other?,
    };
    if !authorize(&file, previous.as_ref(), explicit, confirm)? {
        return Ok(None);
    }
    let key = identity(previous.as_ref(), true)?;
    if net::PORTABLE && previous.as_ref().is_none_or(|p| p.digest != file.digest) {
        Trust {
            digest: file.digest,
            device: *key.public().as_bytes(),
        }
        .save(&dir)?;
    }
    net::activate(file.profile)?;
    Ok(Some(key))
}

// The UAC helper must never establish trust or open the local credentials.
// Re-check the exact same profile before deriving virtual LAN addresses.
pub fn prepare_helper() -> Result<()> {
    net::activate(File::trusted(&install::directory()?)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn public_export_is_atomic_repeatable_and_never_overwrites_a_different_key() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let key = SecretKey::generate();
        let public = dir.join("owner.pub");
        assert!(
            write_public(dir, |allow| {
                assert!(allow);
                Ok(key.clone())
            })
            .unwrap()
        );
        assert_eq!(fs::read(&public).unwrap(), key.public().as_bytes());
        assert!(
            !write_public(dir, |allow| {
                assert!(!allow);
                Ok(key.clone())
            })
            .unwrap()
        );
        assert!(write_public(dir, |_| Ok(SecretKey::generate())).is_err());
        assert_eq!(fs::read(&public).unwrap(), key.public().as_bytes());
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
        fs::hard_link(&public, dir.join("alias")).unwrap();
        assert!(
            write_public(dir, |_| panic!(
                "unsafe file must fail before identity access"
            ))
            .is_err()
        );
    }

    #[test]
    fn changed_profile_and_unattended_restart_never_show_trust_dialog() {
        if !net::PORTABLE {
            return;
        }
        let file = File {
            profile: site::fixture(),
            digest: [3; 32],
        };
        let key = SecretKey::generate();
        let mut previous = Trust {
            digest: [2; 32],
            device: *key.public().as_bytes(),
        };
        assert!(for_restart(&file, None, || panic!("untrusted identity access")).is_err());
        assert!(for_restart(&file, Some(&previous), || panic!("changed identity access")).is_err());
        assert!(
            authorize(&file, Some(&previous), false, |_| panic!(
                "unexpected dialog"
            ))
            .is_err()
        );
        assert!(
            !authorize(&file, Some(&previous), true, |prompt| {
                assert!(!prompt.contains("127.0.0.1"));
                assert!(prompt.contains("替换已信任的节点配置"));
                false
            })
            .unwrap()
        );
        assert!(authorize(&file, None, false, |prompt| prompt.contains("信任这个节点")).unwrap());
        previous.digest = file.digest;
        assert!(
            authorize(&file, Some(&previous), false, |_| panic!(
                "unexpected dialog"
            ))
            .unwrap()
        );
        assert!(for_restart(&file, Some(&previous), || anyhow::bail!("missing identity")).is_err());
        assert!(for_restart(&file, Some(&previous), || Ok(SecretKey::generate())).is_err());
        assert!(for_restart(&file, Some(&previous), || Ok(key)).is_ok());
    }
}
