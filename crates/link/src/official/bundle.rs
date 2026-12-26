//! The first three entries in Connect-Update.zip are stored, in order, with
//! ASCII names and no extra fields. Only these fixed byte ranges are read.
//! No path or extraction instruction is taken from the ZIP directory.
use super::{Asset, Id, SignedUpdate, check, key};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

pub const NAME: &str = "Connect-Update.zip";
pub const INDEX_SIZE: usize = 4096;
const LOCAL: usize = 30;
pub(super) const PREFIX: usize = LOCAL + "index.json".len() + INDEX_SIZE;
pub(super) const LIMIT: usize = 3 * crate::MAX_UPDATE;
const WIN: &str = "Connect.xz";
const LINUX: &str = "connect-node.gz";

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Index {
    pub windows: SignedUpdate,
    pub xz: SignedUpdate,
    pub node: SignedUpdate,
    pub gzip: SignedUpdate,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Span {
    pub start: usize,
    pub len: usize,
}
pub(super) const FIRST: Span = Span {
    start: 0,
    len: PREFIX,
};

fn entry<'a>(data: &'a [u8], name: &str, len: usize) -> Result<&'a [u8]> {
    let base = LOCAL + name.len();
    ensure!(
        data.len() == base + len && data.starts_with(b"PK\x03\x04"),
        "not a Connect update"
    );
    ensure!(
        data[6..10] == [0; 4]
            && data[26..28] == (name.len() as u16).to_le_bytes()
            && data[28..30] == [0; 2]
            && &data[LOCAL..base] == name.as_bytes(),
        "wrong bundle layout"
    );
    let size = (len as u32).to_le_bytes();
    ensure!(
        data[18..22] == size && data[22..26] == size,
        "wrong member length"
    );
    Ok(&data[base..])
}

impl Index {
    fn verify(&self, publisher: Id) -> Result<()> {
        check(Asset::Windows, &self.windows, publisher)?;
        self.windows.check_packed(&self.xz, publisher, 0)?;
        check(Asset::LinuxNode, &self.node, publisher)?;
        check(Asset::LinuxGzip, &self.gzip, publisher)?;
        for file in [&self.node, &self.gzip] {
            ensure!(
                file.update.version == self.windows.update.version
                    && file.update.build == self.windows.update.build,
                "mixed release"
            );
        }
        ensure!(self.gzip.update.len < self.node.update.len);
        Ok(())
    }
    pub fn encode(&self) -> Result<Vec<u8>> {
        self.verify(key()?)?;
        let mut json = serde_json::to_vec(self)?;
        ensure!(json.len() <= INDEX_SIZE);
        json.resize(INDEX_SIZE, b' ');
        Ok(json)
    }
    pub(super) fn decode(data: &[u8]) -> Result<Self> {
        let index: Self = serde_json::from_slice(entry(data, "index.json", INDEX_SIZE)?)?;
        index.verify(key()?)?;
        Ok(index)
    }
    pub(super) fn offer(&self, kind: Asset) -> Result<&SignedUpdate> {
        Ok(match kind {
            Asset::Windows => &self.windows,
            Asset::LinuxNode => &self.node,
            _ => anyhow::bail!("not an automatic update target"),
        })
    }
    pub(super) fn span(&self, kind: Asset) -> Result<Span> {
        let windows = LOCAL + WIN.len() + self.xz.update.len as usize;
        Ok(match kind {
            Asset::Windows => Span {
                start: PREFIX,
                len: windows,
            },
            Asset::LinuxNode => Span {
                start: PREFIX + windows,
                len: LOCAL + LINUX.len() + self.gzip.update.len as usize,
            },
            _ => anyhow::bail!("not an automatic update target"),
        })
    }
    pub(super) fn payload(&self, kind: Asset, mut member: Vec<u8>) -> Result<Vec<u8>> {
        let (file, name) = match kind {
            Asset::Windows => (&self.xz, WIN),
            Asset::LinuxNode => (&self.gzip, LINUX),
            _ => anyhow::bail!("not an automatic update target"),
        };
        let payload = entry(&member, name, file.update.len as usize)?;
        ensure!(file.update.matches(payload), "corrupt release data");
        if kind == Asset::Windows {
            member.drain(..LOCAL + name.len());
            return Ok(member);
        }
        // Authenticate compressed bytes first. Limit expansion independently
        // and verify the executable again before passing it to the installer.
        let mut bytes = Vec::with_capacity(self.node.update.len as usize);
        flate2::read::GzDecoder::new(payload)
            .take(self.node.update.len + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            self.node.update.matches(&bytes),
            "unpacked node digest mismatch"
        );
        Ok(bytes)
    }
}

/// Offline import accepts only a local regular file, never a ZIP path.
pub fn local(path: &Path, kind: Asset) -> Result<(SignedUpdate, SignedUpdate, Vec<u8>)> {
    let meta = path.symlink_metadata()?;
    ensure!(meta.is_file() && meta.len() <= LIMIT as u64);
    let mut f = File::open(path)?;
    let mut prefix = [0u8; PREFIX];
    f.read_exact(&mut prefix)?;
    let index = Index::decode(&prefix)?;
    let span = index.span(kind)?;
    f.seek(SeekFrom::Start(span.start as u64))?;
    let mut buffer = vec![0; span.len];
    f.read_exact(&mut buffer)?;
    let body = index.payload(kind, buffer)?;
    let packed = if kind == Asset::Windows {
        index.xz.clone()
    } else {
        index.gzip.clone()
    };
    Ok((index.offer(kind)?.clone(), packed, body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SecretKey, Update, official::sign};
    use std::io::Write;

    fn wrap(name: &str, body: &[u8]) -> Vec<u8> {
        let mut raw = vec![0; LOCAL];
        raw[..4].copy_from_slice(b"PK\x03\x04");
        raw[18..22].copy_from_slice(&(body.len() as u32).to_le_bytes());
        raw[22..26].copy_from_slice(&(body.len() as u32).to_le_bytes());
        raw[26..28].copy_from_slice(&(name.len() as u16).to_le_bytes());
        raw.extend_from_slice(name.as_bytes());
        raw.extend_from_slice(body);
        raw
    }

    #[test]
    fn no_cross_target_reads_or_arbitrary_extraction() -> Result<()> {
        let signer = SecretKey::generate();
        let sign_one =
            |kind, bytes: &[u8]| sign(kind, Update::for_binary(9, "0.2.0".into(), bytes), &signer);
        let windows = sign_one(Asset::Windows, b"windows")?;
        let xz = Update::for_binary(9, windows.packed_label(), b"xz").sign(&signer)?;
        let node = sign_one(Asset::LinuxNode, &[8; 1024])?;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&[8; 1024])?;
        let packed = gz.finish()?;
        let gzip = sign_one(Asset::LinuxGzip, &packed)?;
        let mut index = Index {
            windows,
            xz,
            node,
            gzip,
        };
        index.verify(signer.public())?;
        let win = wrap(WIN, b"xz");
        let linux = wrap(LINUX, &packed);
        assert_eq!(index.span(Asset::LinuxNode)?.start, PREFIX + win.len());
        assert_eq!(index.payload(Asset::LinuxNode, linux.clone())?, [8; 1024]);
        assert_eq!(index.payload(Asset::Windows, win.clone())?, b"xz");
        assert!(index.payload(Asset::Windows, linux).is_err());
        assert!(index.payload(Asset::Windows, wrap(WIN, b"zz")).is_err());
        assert!(
            index
                .payload(Asset::Windows, wrap("../evil.xx", b"xz"))
                .is_err()
        );
        let mut encrypted = win.clone();
        encrypted[6] = 1;
        assert!(index.payload(Asset::Windows, encrypted).is_err());
        for n in 0..win.len() {
            assert!(index.payload(Asset::Windows, win[..n].to_vec()).is_err());
        }
        index.node = sign(
            Asset::LinuxNode,
            Update::for_binary(10, "0.2.1".into(), &[8; 1024]),
            &signer,
        )?;
        assert!(index.verify(signer.public()).is_err());
        Ok(())
    }
}
