//! Only unbound builds may enter the public release channel.
use super::{PUBLISHER, load_or_create, pack};
use anyhow::{Result, ensure};
use connect_link::{
    MAX_UPDATE, Update,
    official::{self, Asset, BUILD, VERSION},
};
use std::{fs, path::Path};

fn contains(bytes: &[u8], text: &str) -> bool {
    bytes
        .windows(text.len())
        .any(|slice| slice == text.as_bytes())
}

fn verify_input(kind: Asset, bytes: &[u8]) -> Result<()> {
    ensure!((64..=MAX_UPDATE).contains(&bytes.len()));
    if kind == Asset::LinuxNode {
        ensure!(
            &bytes[..6] == b"\x7fELF\x02\x01" && bytes[18..20] == [0x3e, 0],
            "expected x86_64 ELF"
        );
        ensure!(
            contains(bytes, official::LINUX_MARKER)
                && contains(
                    bytes,
                    &format!("Connect/node-linux-x64/version/{VERSION}/end")
                ),
            "wrong Linux build"
        );
    } else {
        let pe = u32::from_le_bytes(bytes[60..64].try_into()?) as usize;
        ensure!(bytes.starts_with(b"MZ") && bytes.get(pe..pe + 6) == Some(&b"PE\0\0\x64\x86"[..]));
        ensure!(
            contains(bytes, "Connect/site/portable/end")
                && !contains(bytes, "Connect/site/embedded/end"),
            "only unbound executables may be published"
        );
        let target = if kind == Asset::Windows {
            "windows-x64"
        } else {
            "cli-x64"
        };
        ensure!(
            contains(bytes, &format!("Connect/{target}/build/{BUILD}/end")),
            "wrong Windows build"
        );
    }
    Ok(())
}

pub(super) fn bundle(dir: &Path) -> Result<()> {
    ensure!(dir.symlink_metadata()?.is_dir());
    let mut inputs = Vec::new();
    for asset in [Asset::Windows, Asset::WindowsCli, Asset::LinuxNode] {
        let path = dir.join(asset.name());
        let meta = path.symlink_metadata()?;
        ensure!(meta.is_file() && meta.len() <= MAX_UPDATE as u64);
        let bytes = fs::read(path)?;
        verify_input(asset, &bytes)?;
        inputs.push((asset, bytes));
    }
    let key = load_or_create(PUBLISHER, false)?;
    ensure!(
        key.public() == official::key()?,
        "unexpected publisher identity"
    );
    let mut out = Vec::new();
    for (asset, bytes) in &inputs {
        let signed = official::sign(
            *asset,
            Update::for_binary(BUILD, VERSION.into(), bytes),
            &key,
        )?;
        official::authenticate(*asset, &signed)?;
        ensure!(signed.update.matches(bytes));
        if *asset == Asset::Windows {
            let archive = pack(bytes, BUILD)?;
            let packed = Update::for_binary(BUILD, signed.packed_label(), &archive).sign(&key)?;
            signed.check_packed(&packed, key.public(), 0)?;
            out.push(("Connect.xz", archive));
            out.push(("Connect.xz.json", serde_json::to_vec(&packed)?));
        }
        out.push((asset.manifest(), serde_json::to_vec(&signed)?));
    }
    let get = |name: &str| -> Result<&[u8]> {
        out.iter()
            .find(|(f, _)| *f == name)
            .map(|(_, data)| data.as_slice())
            .ok_or_else(|| anyhow::anyhow!("missing signed file"))
    };
    let node = inputs.iter().find(|row| row.0 == Asset::LinuxNode).unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    std::io::Write::write_all(&mut gz, &node.1)?;
    let compressed = gz.finish()?;
    let gzip = official::sign(
        Asset::LinuxGzip,
        Update::for_binary(BUILD, VERSION.into(), &compressed),
        &key,
    )?;
    let index = official::bundle::Index {
        windows: serde_json::from_slice(get("Connect.json")?)?,
        xz: serde_json::from_slice(get("Connect.xz.json")?)?,
        node: serde_json::from_slice(get("connect-node.json")?)?,
        gzip,
    };
    out.push(("index.json", index.encode()?));
    out.push(("connect-node.gz", compressed));
    for (asset, bytes) in inputs {
        ensure!(
            fs::read(dir.join(asset.name()))? == bytes,
            "release input changed"
        );
    }
    for (file, _) in &out {
        ensure!(
            matches!(dir.join(file).symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
            "publish into a fresh staging directory"
        );
    }
    for (file, content) in out {
        use std::io::Write;
        let mut f = fs::File::create_new(dir.join(file))?;
        f.write_all(&content)?;
        f.sync_all()?;
        println!("{file}: {} bytes", content.len());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuse_embedded_or_wrong_target() {
        let mut pe = vec![0u8; 64];
        pe[..2].copy_from_slice(b"MZ");
        pe[60] = 64;
        pe.extend_from_slice(b"PE\0\0\x64\x86");
        pe.extend_from_slice(format!("Connect/cli-x64/build/{BUILD}/end").as_bytes());
        assert!(verify_input(Asset::WindowsCli, &pe).is_err());
        pe.extend_from_slice(b"Connect/site/portable/end");
        assert!(verify_input(Asset::WindowsCli, &pe).is_ok());
        assert!(verify_input(Asset::Windows, &pe).is_err());
        assert!(verify_input(Asset::LinuxNode, &pe).is_err());
        pe.extend_from_slice(b"Connect/site/embedded/end");
        assert!(verify_input(Asset::WindowsCli, &pe).is_err());
    }
}
