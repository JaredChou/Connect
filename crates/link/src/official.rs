//! Public distributions use an offline publisher identity distinct from every
//! node owner. The origin can supply bytes, but cannot select a binary to run.
use crate::{Id, SecretKey, SignedUpdate, Update, signature};
use anyhow::{Context, Result, ensure};
use reqwest::{Client, Url, redirect};
use std::time::Duration;

macro_rules! public_build {
    ($number:literal) => {
        pub const BUILD: u64 = $number;
        pub const LINUX_MARKER: &str =
            concat!("Connect/node-linux-x64/build/", stringify!($number), "/end");
    };
}
public_build!(1);
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const PUBLISHER: &str = "ce4d54aaa13f8a4e6c1fd4ef963992390753fd88a399d1bbf396ea95f0638943";
const REPO: &str = "https://github.com/JaredChou/Connect/releases";
const MAX_MANIFEST: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Asset {
    Windows,
    WindowsCli,
    LinuxNode,
}

impl Asset {
    pub fn name(self) -> &'static str {
        match self {
            Self::Windows => "Connect.exe",
            Self::WindowsCli => "connectctl.exe",
            Self::LinuxNode => "connect-node",
        }
    }
    pub fn manifest(self) -> &'static str {
        match self {
            Self::Windows => "Connect.json",
            Self::WindowsCli => "connectctl.json",
            Self::LinuxNode => "connect-node.json",
        }
    }
    // Preserve the original Windows update domain for the existing XZ
    // transfer protocol. Signing the same bytes for any other target must
    // produce a different assertion.
    fn payload(self, update: &Update) -> Result<Vec<u8>> {
        let legacy = update.payload()?;
        Ok(match self {
            Self::Windows => legacy,
            Self::WindowsCli => {
                [b"Connect CLI / windows-x86_64 / v1\0".as_slice(), &legacy].concat()
            }
            Self::LinuxNode => [b"Connect node / linux-x86_64 / v1\0".as_slice(), &legacy].concat(),
        })
    }
}

pub fn key() -> Result<Id> {
    let mut bytes = [0u8; 32];
    hex::decode_to_slice(PUBLISHER, &mut bytes)?;
    Ok(Id::from_bytes(&bytes)?)
}

fn valid_version(s: &str) -> bool {
    let mut fields = s.split('.');
    (0..3).all(|_| {
        fields.next().is_some_and(|field| {
            field.len() <= 9 && field.parse::<u32>().is_ok_and(|n| n.to_string() == field)
        })
    }) && fields.next().is_none()
}

pub fn sign(asset: Asset, update: Update, signer: &SecretKey) -> Result<SignedUpdate> {
    ensure!(
        valid_version(&update.version),
        "expected a stable x.y.z version"
    );
    let signature = hex::encode(signer.sign(&asset.payload(&update)?).to_bytes());
    Ok(SignedUpdate { update, signature })
}

fn check(asset: Asset, offer: &SignedUpdate, public: Id) -> Result<()> {
    ensure!(
        valid_version(&offer.update.version),
        "invalid official release version"
    );
    public.verify(
        &asset.payload(&offer.update)?,
        &signature(&offer.signature)?,
    )?;
    Ok(())
}

pub fn authenticate(asset: Asset, offer: &SignedUpdate) -> Result<()> {
    check(asset, offer, key()?)
}

pub fn verify(asset: Asset, offer: &SignedUpdate) -> Result<()> {
    authenticate(asset, offer)?;
    ensure!(offer.update.build > BUILD, "not a newer build");
    Ok(())
}

fn base(s: &str) -> Result<Url> {
    let mut url = Url::parse(s)?;
    ensure!(
        url.scheme() == "https"
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "expected an HTTPS mirror directory without credentials or query"
    );
    if !url.path().ends_with('/') {
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid mirror directory"))?
            .push("");
    }
    Ok(url)
}

fn sources() -> Vec<Url> {
    let mut result = vec![base(REPO).unwrap()];
    if let Ok(s) = std::env::var("CONNECT_UPDATE_MIRROR")
        && let Ok(other) = base(s.trim())
        && !result.contains(&other)
    {
        result.push(other);
    }
    result
}

fn endpoint(root: &Url, version: Option<&str>, file: &str) -> Result<Url> {
    ensure!(
        file.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
            && !file.starts_with('.')
    );
    let path = match version {
        Some(v) => {
            ensure!(valid_version(v));
            format!("download/v{v}/{file}")
        }
        None => format!("latest/download/{file}"),
    };
    Ok(root.join(&path)?)
}

fn http(root: &Url) -> Result<Client> {
    let _ = iroh_relay::tls::default_provider()
        .as_ref()
        .clone()
        .install_default();
    let origin = root.origin();
    let github = root.as_str() == format!("{REPO}/");
    Ok(Client::builder()
        .user_agent("Connect-Release/1")
        .https_only(true)
        .no_proxy()
        .connect_timeout(Duration::from_secs(6))
        .read_timeout(Duration::from_secs(15))
        .pool_max_idle_per_host(0)
        .redirect(redirect::Policy::custom(move |attempt| {
            let url = attempt.url();
            let same = url.origin() == origin;
            let cdn = github
                && matches!(
                    url.host_str(),
                    Some(
                        "release-assets.githubusercontent.com"
                            | "objects.githubusercontent.com"
                            | "github-releases.githubusercontent.com"
                    )
                )
                && url.port().is_none();
            if attempt.previous().len() < 5
                && (same || cdn)
                && url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
            {
                attempt.follow()
            } else {
                attempt.error("untrusted release redirect")
            }
        }))
        .build()?)
}

async fn read(
    client: &Client,
    url: Url,
    max: usize,
    mut progress: impl FnMut(u8),
) -> Result<Vec<u8>> {
    ensure!((1..=crate::MAX_UPDATE).contains(&max));
    let seconds = if max <= MAX_MANIFEST { 12 } else { 120 };
    let mut response = client
        .get(url)
        .timeout(Duration::from_secs(seconds))
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    ensure!(
        response.status() == reqwest::StatusCode::OK,
        "release HTTP {}",
        response.status()
    );
    ensure!(
        response.content_length().is_none_or(|n| n <= max as u64),
        "release too large"
    );
    let mut bytes = Vec::with_capacity(max);
    let mut last = 0;
    while let Some(part) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        ensure!(part.len() <= max - bytes.len(), "release too large");
        bytes.extend_from_slice(&part);
        let percent = (98 * bytes.len() / max) as u8;
        if percent > last {
            last = percent;
            progress(percent);
        }
    }
    ensure!(!bytes.is_empty(), "empty release");
    Ok(bytes)
}

async fn manifest(root: &Url, asset: Asset) -> Result<SignedUpdate> {
    let url = endpoint(root, None, asset.manifest())?;
    let bytes = read(&http(root)?, url, MAX_MANIFEST, |_| {}).await?;
    let offer = serde_json::from_slice(&bytes)?;
    authenticate(asset, &offer)?;
    Ok(offer)
}

pub async fn current(asset: Asset) -> Result<SignedUpdate> {
    let mut error = None;
    for root in sources() {
        match manifest(&root, asset).await {
            Ok(offer) => return Ok(offer),
            Err(e) => error = Some(e),
        }
    }
    Err(error.context("no release source")?)
}

pub async fn latest(asset: Asset) -> Result<Option<SignedUpdate>> {
    Ok(Some(current(asset).await?).filter(|s| s.update.build > BUILD))
}

pub async fn download(asset: Asset, offer: &SignedUpdate) -> Result<Vec<u8>> {
    verify(asset, offer)?;
    let mut error = None;
    for root in sources() {
        let url = endpoint(&root, Some(&offer.update.version), asset.name())?;
        match read(&http(&root)?, url, offer.update.len as usize, |_| {}).await {
            Ok(bytes) if offer.update.matches(&bytes) => return Ok(bytes),
            Ok(_) => error = Some(anyhow::anyhow!("release digest mismatch")),
            Err(e) => error = Some(e),
        }
    }
    Err(error.context("no release source")?)
}

async fn archive(
    root: &Url,
    offer: &SignedUpdate,
    progress: &mut impl FnMut(u8),
) -> Result<(SignedUpdate, Vec<u8>)> {
    let client = http(root)?;
    let url = |name| endpoint(root, Some(&offer.update.version), name);
    let meta = read(&client, url("Connect.xz.json")?, MAX_MANIFEST, |_| {}).await?;
    let packed: SignedUpdate = serde_json::from_slice(&meta)?;
    offer.check_packed(&packed, key()?, 0)?;
    let bytes = read(
        &client,
        url("Connect.xz")?,
        packed.update.len as usize,
        progress,
    )
    .await?;
    ensure!(
        packed.update.matches(&bytes),
        "compressed release digest mismatch"
    );
    Ok((packed, bytes))
}

/// Also used by a node mirroring the Windows package. Its build counter
/// is independent of the version installed on each Windows computer.
pub async fn windows_archive(
    offer: &SignedUpdate,
    mut progress: impl FnMut(u8),
) -> Result<(SignedUpdate, Vec<u8>)> {
    authenticate(Asset::Windows, offer)?;
    let mut error = None;
    for root in sources() {
        match archive(&root, offer, &mut progress).await {
            Ok(pair) => return Ok(pair),
            Err(e) => error = Some(e),
        }
    }
    Err(error.context("no release source")?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    #[ignore = "contacts the public release service, no local credentials"]
    async fn live_signed_release() -> Result<()> {
        for kind in [Asset::Windows, Asset::LinuxNode, Asset::WindowsCli] {
            let offer = current(kind).await?;
            ensure!(offer.update.build >= BUILD);
            if kind == Asset::Windows {
                let (packed, bytes) = windows_archive(&offer, |_| {}).await?;
                ensure!(packed.update.matches(&bytes));
            } else {
                let mut passed = false;
                for root in sources() {
                    let url = endpoint(&root, Some(&offer.update.version), kind.name())?;
                    if let Ok(body) =
                        read(&http(&root)?, url, offer.update.len as usize, |_| {}).await
                        && offer.update.matches(&body)
                    {
                        passed = true;
                        break;
                    }
                }
                ensure!(passed);
            }
            println!("{kind:?} {} signed bytes verified", offer.update.len);
        }
        Ok(())
    }

    #[test]
    fn every_signed_artifact_has_exactly_one_target() -> Result<()> {
        let k = SecretKey::generate();
        let all = [Asset::Windows, Asset::LinuxNode, Asset::WindowsCli];
        for kind in all {
            let mut proof = sign(kind, Update::for_binary(2, "0.1.1".into(), b"same"), &k)?;
            for other in all {
                assert_eq!(check(other, &proof, k.public()).is_ok(), kind == other);
            }
            assert!(authenticate(kind, &proof).is_err());
            proof.update.build += 1;
            assert!(check(kind, &proof, k.public()).is_err());
        }
        Ok(())
    }
    #[test]
    fn mirror_is_a_fixed_https_directory() -> Result<()> {
        for bad in [
            "http://cdn.test/",
            "file:///tmp/",
            "https://a:b@cdn.test/",
            "https://test/a?q=1",
        ] {
            assert!(base(bad).is_err());
        }
        let root = base("https://cdn.test/Connect")?;
        assert_eq!(
            endpoint(&root, Some("0.1.1"), "Connect.xz")?.as_str(),
            "https://cdn.test/Connect/download/v0.1.1/Connect.xz"
        );
        assert_eq!(
            endpoint(&root, None, "Connect.json")?.as_str(),
            "https://cdn.test/Connect/latest/download/Connect.json"
        );
        for bad in [
            "1.2",
            "1.2.3.0",
            "1..3",
            "1.0.03",
            "1.2.-1",
            "../q",
            "1.2.3-beta",
            "+1.2.3",
        ] {
            assert!(!valid_version(bad));
        }
        assert!(endpoint(&root, Some("0.1.1"), "../malformed").is_err());
        Ok(())
    }
}
