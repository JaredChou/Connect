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
public_build!(3);
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const PUBLISHER: &str = "ce4d54aaa13f8a4e6c1fd4ef963992390753fd88a399d1bbf396ea95f0638943";
const REPO: &str = "https://github.com/JaredChou/Connect/releases";
pub mod bundle;
use bundle::{Index, Span};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Asset {
    Windows,
    WindowsCli,
    LinuxNode,
    LinuxGzip,
}

impl Asset {
    pub fn name(self) -> &'static str {
        match self {
            Self::Windows => "Connect.exe",
            Self::WindowsCli => "connectctl.exe",
            Self::LinuxNode => "connect-node",
            Self::LinuxGzip => "connect-node.gz",
        }
    }
    pub fn manifest(self) -> &'static str {
        match self {
            Self::Windows => "Connect.json",
            Self::WindowsCli => "connectctl.json",
            Self::LinuxNode => "connect-node.json",
            Self::LinuxGzip => "connect-node.gz.json",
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
            Self::LinuxGzip => [
                b"Connect node gzip / linux-x86_64 / v1\0".as_slice(),
                &legacy,
            ]
            .concat(),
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
        // Release traffic follows the system HTTPS settings independently
        // of the physical interface chosen for latency-sensitive streaming.
        .https_only(true)
        .connect_timeout(Duration::from_secs(14))
        .read_timeout(Duration::from_secs(22))
        // Keep a single connection for the latest -> tagged redirect and for
        // the manifest -> archive pair. The short-lived client owns the pool.
        .pool_max_idle_per_host(1)
        .pool_idle_timeout(Duration::from_secs(15))
        .redirect(redirect::Policy::custom(move |attempt| {
            let url = attempt.url();
            #[cfg(test)]
            eprintln!(
                "Official redirect {} hop {}",
                if url.origin() == origin {
                    "same site"
                } else {
                    "CDN"
                },
                attempt.previous().len()
            );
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

fn transient(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 502 | 503 | 504)
}

fn retry_transport(error: &reqwest::Error) -> bool {
    if let Some(status) = error.status() {
        return transient(status);
    }
    // Resets after the TLS handshake are SendRequest failures, and a
    // premature end of an HTTP body is reported as a decoding error.
    !error.is_redirect()
        && !error.is_builder()
        && (error.is_timeout()
            || error.is_body()
            || error.is_connect()
            || error.is_request()
            || error.is_decode())
}

// Retry only a transport failure or transient HTTP response, never a mismatch,
// parse error, forbidden redirect or failed signature. Each attempt starts
// afresh at the known URL rather than reusing an expiring CDN redirect.
async fn read(
    client: &Client,
    url: Url,
    span: Span,
    mut progress: impl FnMut(u8),
) -> Result<Vec<u8>> {
    range_header(span)?;
    let mut highest = 0;
    let mut report = |percent: u8| {
        if percent > highest {
            highest = percent;
            progress(percent);
        }
    };
    let total = if span.len <= bundle::PREFIX { 65 } else { 220 };
    let until = tokio::time::Instant::now() + Duration::from_secs(total);
    let mut retry = 0;
    loop {
        let result =
            tokio::time::timeout_at(until, read_once(client, url.clone(), span, &mut report))
                .await
                .context("release download timed out")?;
        match result {
            Err(e)
                if retry < 2
                    && e.downcast_ref::<reqwest::Error>()
                        .is_some_and(retry_transport) =>
            {
                tokio::time::sleep(Duration::from_millis([300, 1200][retry])).await;
                retry += 1;
            }
            other => return other,
        }
    }
}

fn range_header(span: Span) -> Result<(usize, String)> {
    let end = span
        .start
        .checked_add(span.len)
        .context("invalid byte range")?;
    ensure!(span.len > 0 && span.len <= crate::MAX_UPDATE + 128 && end <= bundle::LIMIT);
    Ok((end, format!("{}-{}", span.start, end - 1)))
}

async fn read_once(
    client: &Client,
    url: Url,
    span: Span,
    progress: &mut impl FnMut(u8),
) -> Result<Vec<u8>> {
    let (end, range) = range_header(span)?;
    let seconds = if span.len <= bundle::PREFIX { 28 } else { 160 };
    let mut response = client
        .get(url)
        .header(reqwest::header::RANGE, format!("bytes={range}"))
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .timeout(Duration::from_secs(seconds))
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    response
        .error_for_status_ref()
        .map_err(reqwest::Error::without_url)?;
    let headers = response.headers();
    ensure!(
        headers
            .get(reqwest::header::CONTENT_ENCODING)
            .is_none_or(|v| v.as_bytes().eq_ignore_ascii_case(b"identity"))
    );
    let mut skip = match response.status() {
        reqwest::StatusCode::PARTIAL_CONTENT => {
            let r = headers
                .get(reqwest::header::CONTENT_RANGE)
                .context("missing response range")?
                .to_str()?;
            let (provided, total) = r.split_once('/').context("malformed response range")?;
            ensure!(
                provided == format!("bytes {range}")
                    && (end..=bundle::LIMIT).contains(&total.parse()?),
                "invalid response range"
            );
            ensure!(
                response
                    .content_length()
                    .is_none_or(|n| n == span.len as u64),
                "invalid partial response"
            );
            0
        }
        reqwest::StatusCode::OK => {
            // Some mirrors only support normal GETs. Stop as soon as the
            // requested slice has arrived, without loading the archive.
            ensure!(
                response
                    .content_length()
                    .is_none_or(|n| (end as u64..=bundle::LIMIT as u64).contains(&n)),
                "release too large or short"
            );
            span.start
        }
        s => anyhow::bail!("release HTTP {s}"),
    };
    let mut bytes = Vec::with_capacity(span.len);
    while bytes.len() < span.len {
        let part = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)?
            .context("truncated release")?;
        let offset = skip.min(part.len());
        skip -= offset;
        let n = (span.len - bytes.len()).min(part.len() - offset);
        bytes.extend_from_slice(&part[offset..offset + n]);
        progress((98 * bytes.len() / span.len) as u8);
    }
    #[cfg(test)]
    eprintln!(
        "Received {} bytes via HTTP {}",
        bytes.len(),
        response.status().as_u16()
    );
    Ok(bytes)
}

// Only a verified index is retained. A user can accept an update after
// a long pause, even if a new latest release has since appeared.
static LAST: std::sync::Mutex<Option<Index>> = std::sync::Mutex::new(None);

async fn fetch_index(client: &Client, root: &Url, version: Option<&str>) -> Result<Index> {
    let url = endpoint(root, version, bundle::NAME)?;
    let bytes = read(client, url, bundle::FIRST, |_| {}).await?;
    let index = Index::decode(&bytes)?;
    if let Ok(mut last) = LAST.lock() {
        *last = Some(index.clone());
    }
    Ok(index)
}

pub async fn current(asset: Asset) -> Result<SignedUpdate> {
    let mut error = None;
    for root in sources() {
        match fetch_index(&http(&root)?, &root, None).await {
            Ok(index) => return Ok(index.offer(asset)?.clone()),
            Err(e) => error = Some(e),
        }
    }
    Err(error.context("no release source")?)
}

pub async fn latest(asset: Asset) -> Result<Option<SignedUpdate>> {
    Ok(Some(current(asset).await?).filter(|s| s.update.build > BUILD))
}

async fn member(
    root: &Url,
    kind: Asset,
    offer: &SignedUpdate,
    progress: &mut impl FnMut(u8),
) -> Result<(Index, Vec<u8>)> {
    let client = http(root)?;
    let version = Some(offer.update.version.as_str());
    let cached = LAST.lock().ok().and_then(|c| {
        c.as_ref()
            .filter(|it| it.offer(kind).ok() == Some(offer))
            .cloned()
    });
    let index = if let Some(item) = cached {
        item
    } else {
        fetch_index(&client, root, version).await?
    };
    ensure!(index.offer(kind)? == offer, "release changed");
    let url = endpoint(root, version, bundle::NAME)?;
    let body = read(&client, url, index.span(kind)?, progress).await?;
    tokio::task::spawn_blocking(move || {
        let verified = index.payload(kind, body)?;
        Ok((index, verified))
    })
    .await?
}

async fn fetch_member(
    kind: Asset,
    offer: &SignedUpdate,
    mut progress: impl FnMut(u8),
) -> Result<(Index, Vec<u8>)> {
    authenticate(kind, offer)?;
    let mut error = None;
    for root in sources() {
        match member(&root, kind, offer, &mut progress).await {
            Ok(pair) => return Ok(pair),
            Err(e) => error = Some(e),
        }
    }
    Err(error.context("no release source")?)
}

pub async fn download(asset: Asset, offer: &SignedUpdate) -> Result<Vec<u8>> {
    ensure!(asset == Asset::LinuxNode);
    verify(asset, offer)?;
    Ok(fetch_member(asset, offer, |_| {}).await?.1)
}

/// A node can cache a Windows package even if it is itself up to date.
pub async fn windows_archive(
    offer: &SignedUpdate,
    progress: impl FnMut(u8),
) -> Result<(SignedUpdate, Vec<u8>)> {
    let (index, bytes) = fetch_member(Asset::Windows, offer, progress).await?;
    Ok((index.xz, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    #[ignore = "contacts the public release service, no local credentials"]
    async fn live_signed_release() -> Result<()> {
        for kind in [Asset::Windows, Asset::LinuxNode] {
            let offer = current(kind).await?;
            let expected = std::env::var("CONNECT_TEST_PUBLIC_BUILD")
                .ok()
                .map(|s| s.parse::<u64>())
                .transpose()?;
            if let Some(build) = expected {
                ensure!(offer.update.build == build);
            } else {
                ensure!(offer.update.build >= BUILD);
            }
            if kind == Asset::Windows {
                let (packed, bytes) = windows_archive(&offer, |_| {}).await?;
                ensure!(packed.update.matches(&bytes));
            } else {
                let (_, bytes) = fetch_member(kind, &offer, |_| {}).await?;
                ensure!(offer.update.matches(&bytes));
            }
            println!("{kind:?} {} signed bytes verified", offer.update.len);
        }
        Ok(())
    }

    #[test]
    fn every_signed_artifact_has_exactly_one_target() -> Result<()> {
        let k = SecretKey::generate();
        let all = [
            Asset::Windows,
            Asset::LinuxNode,
            Asset::WindowsCli,
            Asset::LinuxGzip,
        ];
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
    #[tokio::test]
    async fn interrupted_origin_restarts_cleanly_then_stops_on_permanent_error() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = Url::parse(&format!("http://{}/file", listener.local_addr()?))?;
        let server = tokio::spawn(async move {
            for reply in [
                "503 Busy\r\nContent-Length: 0\r\n\r\n",
                "200 OK\r\nContent-Length: 5\r\n\r\nHEL",
                "200 OK\r\nContent-Length: 5\r\n\r\nHELLO",
                "404 Missing\r\nContent-Length: 0\r\n\r\n",
                "200 OK\r\nContent-Length: 999999999\r\n\r\nTOO LONG!!!!",
                "206 Partial Content\r\nContent-Range: bytes 8-11/20\r\nContent-Length: 4\r\n\r\nABCD",
                "206 Partial Content\r\nContent-Range: bytes 7-10/20\r\nContent-Length: 4\r\n\r\nABCD",
                "200 OK\r\nContent-Length: 14\r\n\r\n12345678ABCD00",
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0; 2048];
                let mut filled = 0;
                while !buf[..filled].ends_with(b"\r\n\r\n") {
                    let n = socket.read(&mut buf[filled..]).await.unwrap();
                    assert!(n > 0);
                    filled += n;
                }
                socket
                    .write_all(format!("HTTP/1.1 {reply}").as_bytes())
                    .await
                    .unwrap();
                socket.shutdown().await.unwrap();
            }
        });
        let _ = iroh_relay::tls::default_provider()
            .as_ref()
            .clone()
            .install_default();
        let client = Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(0)
            .build()?;
        assert_eq!(
            read(&client, url.clone(), Span { start: 0, len: 5 }, |_| {}).await?,
            b"HELLO"
        );
        let gone = read(&client, url.clone(), Span { start: 0, len: 5 }, |_| {})
            .await
            .unwrap_err();
        assert_eq!(
            gone.downcast_ref::<reqwest::Error>()
                .unwrap()
                .status()
                .unwrap()
                .as_u16(),
            404
        );
        let oversized = read(&client, url.clone(), Span { start: 0, len: 5 }, |_| {})
            .await
            .unwrap_err();
        assert_eq!(oversized.to_string(), "release too large or short");
        let section = Span { start: 8, len: 4 };
        assert_eq!(read(&client, url.clone(), section, |_| {}).await?, b"ABCD");
        assert!(read(&client, url.clone(), section, |_| {}).await.is_err());
        assert_eq!(read(&client, url, section, |_| {}).await?, b"ABCD");
        assert!(
            range_header(Span {
                start: usize::MAX,
                len: 2
            })
            .is_err()
        );
        tokio::time::timeout(Duration::from_secs(3), server).await??;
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
            endpoint(&root, Some("0.1.1"), bundle::NAME)?.as_str(),
            "https://cdn.test/Connect/download/v0.1.1/Connect-Update.zip"
        );
        assert_eq!(
            endpoint(&root, None, bundle::NAME)?.as_str(),
            "https://cdn.test/Connect/latest/download/Connect-Update.zip"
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
