use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
pub(crate) const SETTINGS: &str = "Connect.settings.json";
pub fn directory() -> Result<PathBuf> {
    Ok(std::env::current_exe()?
        .parent()
        .context("程序目录不可用")?
        .to_owned())
}
pub(crate) const DATA_FOLDER: &str = "ConnectOpenData";
pub(crate) fn locator() -> Result<(Vec<u16>, Vec<u16>)> {
    let dir = directory()?.to_string_lossy().to_lowercase();
    let name = hex::encode(Sha256::digest(dir.as_bytes()));
    Ok((
        "Software\\ConnectOpen\\Locations"
            .encode_utf16()
            .chain(Some(0))
            .collect(),
        name.encode_utf16().chain(Some(0)).collect(),
    ))
}
// Resolve only the registry pointer. A diagnostic reader can validate every
// directory before even querying file attributes at a fallback path.
pub(crate) fn remembered() -> Result<Option<PathBuf>> {
    use windows_sys::Win32::System::Registry::*;
    let (subkey, value) = locator()?;
    let mut out = vec![0u16; 32768];
    let mut len = (out.len() * 2) as u32;
    let ok = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            out.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if ok == 0 {
        ensure!((4..=65536).contains(&len) && len % 2 == 0);
        return decode(&out[..len as usize / 2]).map(Some);
    }
    Ok(None)
}

fn decode(wide: &[u16]) -> Result<PathBuf> {
    let text = wide.strip_suffix(&[0]).context("数据目录不可用")?;
    ensure!(!text.contains(&0));
    let dir = PathBuf::from(String::from_utf16(text)?);
    ensure!(dir.is_absolute() && dir.file_name().is_some_and(|s| s == DATA_FOLDER));
    Ok(dir)
}

pub fn data_path() -> Result<Option<PathBuf>> {
    if let Some(dir) = remembered()? {
        return Ok(Some(dir));
    }
    let local = directory()?.join(DATA_FOLDER);
    Ok(local.join(SETTINGS).is_file().then_some(local))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validate_location_without_touching_registry_or_disk() {
        let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        let dir = r"D:\测试\ConnectOpenData";
        assert_eq!(decode(&wide(dir)).unwrap(), PathBuf::from(dir));
        assert!(decode(&wide("ConnectOpenData")).is_err());
        assert!(decode(&wide(r"D:\Other")).is_err());
        assert!(decode(&wide("D:\\invalid\0\\ConnectOpenData")).is_err());
        assert!(decode(&[0xd800, 0]).is_err());
    }
}
