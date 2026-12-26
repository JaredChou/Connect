
mod publication;
use anyhow::{Context, Result, ensure};
use connect_link::{
    Update,
    identity::{LOCAL_DEVICE, load_or_create},
};
use iroh_base::{PublicKey, SecretKey};
use std::{env, fs, io::{Read, Write}, path::Path};
const SIGNER: &str = "Connect.Open/windows-signing/v1";

const PUBLISHER: &str = "Connect.Open/JaredChou-Connect-official-releases/v1";
fn profile_keys(profile: &[u8], owner: &[u8], updates: &[u8]) -> Result<PublicKey> {
    ensure!(profile.len() <= 65536, "oversized client profile");
    let site: serde_json::Value = serde_json::from_slice(profile)?;
    ensure!(site["format"].as_u64() == Some(1), "unsupported client profile");
    let check = |field: &str, local: &[u8]| -> Result<PublicKey> {
        let value = site[field].as_str().with_context(|| format!("missing {field} public key"))?;
        let mut raw = [0; 32];
        hex::decode_to_slice(value, &mut raw)?;
        ensure!(raw != [0; 32] && local == raw, "client profile does not match {field}.pub");
        Ok(PublicKey::from_bytes(&raw)?)
    };
    let owner = check("owner", owner)?;
    let signer = check("updates", updates)?;
    ensure!(signer != owner, "owner and update keys must be different");
    Ok(signer)
}

fn pack(bytes: &[u8], build: u64) -> Result<Vec<u8>> {
    ensure!((64..=connect_link::MAX_UPDATE).contains(&bytes.len()) && bytes.starts_with(b"MZ"));
    let pe = u32::from_le_bytes(bytes[60..64].try_into()?) as usize;
    ensure!(bytes.get(pe..pe + 6) == Some(&b"PE\0\0\x64\x86"[..]), "expected AMD64 PE");
    let marker = format!("Connect/windows-x64/build/{build}/end");
    ensure!(build > 0 && bytes.windows(marker.len()).any(|s| s == marker.as_bytes()), "build tag mismatch");
    let mut xz = lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::with_preset(6))?;
    xz.write_all(bytes)?;
    let packed = xz.finish()?;
    ensure!(packed.len() < bytes.len(), "compression did not reduce package size");
    let mut result = Vec::new();
    lzma_rust2::XzReader::new_mem_limit(packed.as_slice(), false, 24 * 1024)
        .take(bytes.len() as u64 + 1).read_to_end(&mut result)?;
    ensure!(bytes == result.as_slice(), "archive does not round-trip");
    Ok(packed)
}

fn sign(
    root: &Path,
    profile: &Path,
    exe: &Path,
    build: u64,
    version: String,
    load_signer: impl FnOnce() -> Result<SecretKey>,
) -> Result<()> {
    // Check the same profile that selected the client's trust roots before
    // opening the credential store or producing either manifest.
    let key = profile_keys(
        &fs::read(profile)?,
        &fs::read(root.join("owner.pub"))?,
        &fs::read(root.join("updates.pub"))?,
    )?;
    let signer = load_signer()?;
    ensure!(signer.public() == key, "signing credential does not match updates.pub");
    let bytes = fs::read(exe)?;
    let packed = pack(&bytes, build)?;
    let package = Update::for_binary(build, version, &bytes).sign(&signer)?;
    package.verify(key, 0)?;
    let zip = Update::for_binary(build, package.packed_label(), &packed).sign(&signer)?;
    package.check_packed(&zip, key, 0)?;
    ensure!(fs::read(exe)? == bytes, "executable changed during verification");
    fs::write(exe.with_extension("xz"), &packed)?;
    fs::write(exe.with_extension("xz.json"), serde_json::to_vec(&zip)?)?;
    fs::write(exe.with_extension("json"), serde_json::to_vec(&package)?)?;
    println!("Signed build {build}, {} bytes, {} compressed, SHA256 {}",
        bytes.len(), packed.len(), package.update.sha256);
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args().collect();
    let root = Path::new("build/site");
    match args.get(1).map(String::as_str) {
        Some("sign-official") => {
            ensure!(args.len() == 3);
            publication::bundle(Path::new(&args[2]))?;
        }
        Some("publisher-key") => {
            ensure!(args.len() == 2);
            let public = load_or_create(PUBLISHER, true)?.public();
            println!("Publisher public key: {}", hex::encode(public.as_bytes()));
        }
        Some("init") => {
            fs::create_dir_all(root)?;
            for (filename, target) in [("owner.pub", LOCAL_DEVICE), ("updates.pub", SIGNER)] {
                let path = root.join(filename);
                let key = load_or_create(target, !path.exists())?;
                if path.exists() {
                    ensure!(
                        fs::read(&path)? == key.public().as_bytes(),
                        "existing public key does not match"
                    );
                } else {
                    fs::write(path, key.public().as_bytes())?;
                }
            }
            println!("Windows identity and update verification keys ready");
        }
        Some("sign") => {
            let exe = Path::new(args.get(2).context("exe")?);
            let build: u64 = args.get(3).context("build number")?.parse()?;
            let version = args.get(4).context("version")?.to_owned();
            let profile = Path::new(args.get(5).context("client profile required")?);
            sign(root, profile, exe, build, version, || load_or_create(SIGNER, false))?;
        }
        _ => anyhow::bail!("expected init, sign, publisher-key or sign-official"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(owner: PublicKey, signer: PublicKey) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "format": 1, "owner": hex::encode(owner.as_bytes()),
            "updates": hex::encode(signer.as_bytes())
        })).unwrap()
    }

    #[test]
    fn both_profile_keys_must_match_the_site() -> Result<()> {
        let owner = SecretKey::generate().public();
        let signer = SecretKey::generate().public();
        let other = SecretKey::generate().public();
        let check = |bytes: &[u8]| profile_keys(bytes, owner.as_bytes(), signer.as_bytes());
        assert_eq!(check(&profile(owner, signer))?, signer);
        assert!(check(&profile(other, signer)).is_err());
        assert!(check(&profile(owner, other)).is_err());
        assert!(check(&profile(signer, owner)).is_err());
        assert!(profile_keys(&profile(owner, owner), owner.as_bytes(), owner.as_bytes()).is_err());
        let mut disabled: serde_json::Value = serde_json::from_slice(&profile(owner, signer))?;
        disabled["updates"] = serde_json::Value::Null;
        assert!(check(&serde_json::to_vec(&disabled)?).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "Set CONNECT_TEST_BINARY to a local bin/<build>/Connect.exe in a disposable TEMP"]
    fn temporary_release_bundle() -> Result<()> {
        let path = env::var_os("CONNECT_TEST_BINARY").context("missing test binary")?;
        let source = Path::new(&path);
        let build = source.parent().and_then(Path::file_name).and_then(|p| p.to_str())
            .context("expected bin/<build>/Connect.exe")?.parse()?;
        let root = env::temp_dir().join("connect-release-test");
        fs::create_dir(&root)?;
        let exe = root.join("Connect.exe");
        fs::copy(source, &exe)?;
        let owner = SecretKey::generate().public();
        let signer = SecretKey::generate();
        fs::write(root.join("owner.pub"), owner.as_bytes())?;
        fs::write(root.join("updates.pub"), signer.public().as_bytes())?;
        let site = root.join("client.json");
        fs::write(&site, profile(owner, signer.public()))?;
        ensure!(sign(&root, &site, &exe, build, "test".into(), || Ok(SecretKey::generate())).is_err());
        ensure!(!exe.with_extension("json").exists());
        sign(&root, &site, &exe, build, "test".into(), || Ok(signer))
    }
}
