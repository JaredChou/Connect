//! Generated keys only. Never read the user's SSH password or other credentials.
use anyhow::{Context, Result, ensure};
use iroh_base::SecretKey;
use windows_sys::Win32::{
    Foundation::{ERROR_NOT_FOUND, GetLastError},
    Security::Credentials::*,
};
use zeroize::Zeroize;

pub const LOCAL_DEVICE: &str = "Connect.Open/this-device/v1";

pub fn load_or_create(target: &str, allow_new: bool) -> Result<SecretKey> {
    let mut name: Vec<u16> = target.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let mut ptr = std::ptr::null_mut();
        if CredReadW(name.as_ptr(), CRED_TYPE_GENERIC, 0, &mut ptr) != 0 {
            let cred = &*ptr;
            let key = if cred.CredentialBlobSize == 32 && !cred.CredentialBlob.is_null() {
                let bytes = std::slice::from_raw_parts_mut(cred.CredentialBlob, 32);
                let key = SecretKey::from_bytes((&*bytes).try_into().unwrap());
                bytes.zeroize();
                Some(key)
            } else {
                None
            };
            CredFree(ptr.cast());
            return key.context("设备密钥格式不正确");
        }
        let err = GetLastError();
        ensure!(
            err == ERROR_NOT_FOUND && allow_new,
            "无法读取本机身份 ({err})"
        );
        let key = SecretKey::generate();
        let mut bytes = key.to_bytes();
        let mut user: Vec<u16> = "Connect\0".encode_utf16().collect();
        let cred = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: name.as_mut_ptr(),
            UserName: user.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            CredentialBlob: bytes.as_mut_ptr(),
            CredentialBlobSize: bytes.len() as u32,
            ..Default::default()
        };
        let ok = CredWriteW(&cred, 0);
        let err = GetLastError();
        bytes.zeroize();
        ensure!(ok != 0, "设备密钥保存失败 ({err})");
        Ok(key)
    }
}
