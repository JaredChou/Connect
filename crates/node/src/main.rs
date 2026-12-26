mod config;
mod client_cache;
mod diagnostic_cli;
#[cfg(test)]
mod node_tests;
mod presence;
mod registry;
mod reports;
mod rendezvous;
mod upgrade;
use anyhow::{Context, Result};
use bytes::Bytes;
use connect_link::{DIRECTORY, Id};
use http_body_util::Full;
use hyper::{Method, server::conn::http1};
use hyper_util::rt::TokioIo;
use iroh_relay::{
    http::ProtocolVersion,
    server::{
        ClientRateLimit, Handlers, QuicConfig, RelayService, RelayUrls, Server, ServerConfig,
        http_server::{BytesBody, RelayServiceWithNotify},
        streams::MaybeTlsStream,
    },
};
use registry::Registry;
use rustls::{
    ServerConfig as TlsConfig,
    pki_types::{CertificateDer, PrivateKeyDer},
};
use std::{
    collections::HashMap,
    fs,
    net::IpAddr,
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::{Notify, Semaphore},
    time::{Instant, timeout},
};
use tokio_rustls::TlsAcceptor;

fn configure(dir: &Path) -> Result<TlsConfig> {
    let cert = CertificateDer::from(fs::read(dir.join("node.der"))?);
    let key =
        PrivateKeyDer::try_from(fs::read(dir.join("tls.key"))?).map_err(anyhow::Error::msg)?;
    let mut tls = TlsConfig::builder_with_provider(iroh_relay::tls::default_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)?;
    tls.alpn_protocols = vec![DIRECTORY.to_vec(),connect_link::RENDEZVOUS.to_vec(), b"http/1.1".to_vec()];
    Ok(tls)
}

#[derive(Default)]
struct Rates {
    table: HashMap<IpAddr, (Instant, u32, std::collections::BTreeSet<Id>)>,
}
impl Rates {
    fn credit(&mut self, ip: IpAddr, id: Id) {
        if let Some((_, _, peers)) = self.table.get_mut(&ip)
            && peers.len() < connect_link::MAX_PEERS
        {
            peers.insert(id);
        }
    }
    fn admit(&mut self, ip: IpAddr) -> bool {
        if self.table.len() >= 1024 {
            self.table
                .retain(|_, (t, ..)| t.elapsed() < Duration::from_secs(30));
            if self.table.len() >= 1024 && !self.table.contains_key(&ip) {
                return false;
            }
        }
        let row = self
            .table
            .entry(ip)
            .or_insert_with(|| (Instant::now(), 0, Default::default()));
        if row.0.elapsed() >= Duration::from_secs(15) {
            *row = (Instant::now(), 0, Default::default())
        }
        row.1 = row.1.saturating_add(1);
        row.1 <= 48 + 4 * row.2.len() as u32
    }
}
#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<std::process::ExitCode> {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    std::hint::black_box(connect_link::official::LINUX_MARKER);
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    std::hint::black_box(concat!("Connect/node-linux-x64/version/", env!("CARGO_PKG_VERSION"), "/end"));
    let paths = config::Paths::from_env();
    let mut raw = std::env::args_os().skip(1);
    if let Some(cmd) = raw.next()
        && (cmd == "devices" || cmd == "diagnose")
    {
        return Ok(diagnostic_cli::run(&paths, cmd == "diagnose", raw).await);
    }
    manage(paths).await?;
    Ok(std::process::ExitCode::SUCCESS)
}

async fn manage(paths: config::Paths) -> Result<()> {
    let mut args = std::env::args().skip(1);
    let cmd = args.next().unwrap_or_else(|| "serve".into());
    #[cfg(target_os = "linux")]
    if matches!(cmd.as_str(), "version" | "update-stage" | "update-image") {
        return upgrade::manage(&cmd, args).await;
    }
    if cmd=="cache-client" {
        let source = std::path::PathBuf::from(args.next().context("expected a release folder")?);
        anyhow::ensure!(args.next().is_none() && !paths.settings()?.updates, "use official update mode");
        client_cache::import(&source,&paths.data.join(client_cache::DIR))?;
        println!("Verified Windows release cached.");
        return Ok(());
    }
    if cmd=="policy" {
        let cfg=paths.settings()?;
        let mut flags=cfg.policy();
        if let Some(name)=args.next() {
            let value=match args.next().as_deref(){
                Some("on")=>true,Some("off")=>false,
                _=>anyhow::bail!("expected on or off"),
            };
            anyhow::ensure!(args.next().is_none(),"unexpected arguments");
            match name.as_str(){
                "allow_join"=>flags.allow_join=value,
                "relay"=>flags.relay=value,
                "reports"=>flags.reports=value,
                "rendezvous"=>flags.rendezvous=value,
                _=>anyhow::bail!("policy [allow_join|relay|reports|rendezvous on|off]"),
            }
            paths.save_policy(&cfg,flags)?;
        }
        println!("{}",serde_json::to_string(&flags)?);
        return Ok(());
    }
    if cmd == "init" {
        let ip = args.next().map(|s| s.parse()).transpose()?;
        anyhow::ensure!(args.next().is_none(), "usage: connect-node init [IPv4]");
        paths.init(ip)?;
        println!("TLS identity ready in {}", paths.config.display());
        return Ok(());
    }
    anyhow::ensure!(args.next().is_none(), "unexpected arguments");
    match cmd.as_str() {
        "serve" | "health" | "check" | "export" => (),
        "--help" | "-h" => {
            println!("connect-node [init [IPv4] | serve | check | health | export | policy [allow_join|relay|reports|rendezvous on|off]]");
            println!("connect-node devices | diagnose <device1> <device2>  (Linux, diagnostics=true, device numbers 2..254)");
            return Ok(());
        }
        _ => anyhow::bail!("unknown command: {cmd}"),
    }
    let cfg = paths.settings()?;
    if cmd == "health" { return paths.health(&cfg).await; }
    let _data_lock = (cmd == "serve").then(|| paths.lock_data(&cfg)).transpose()?;
    let (owner, signer) = paths.keys(&cfg)?;
    paths.check_certificate(&cfg)?;
    let tls = configure(&paths.config)?;
    let addr = cfg.bind();
    let data = &paths.data;
    let reg = Registry::open(owner, data.join("members.json"), cfg.allow_join, cfg.relay)?;
    reg.initialize(paths.clone(),cfg.clone())?;
    if cmd == "export" { return paths.export(&cfg, owner, signer); }
    if owner.is_none() {
        eprintln!("LOCKED: no owner.pub. All device logins are disabled until an owner is configured.");
    }
    if cmd == "check" {
        println!("configuration valid; bind {addr}, advertise {}", cfg.address());
        return Ok(());
    }
    let (published, latest) = tokio::sync::watch::channel(());
    let manager=upgrade::Manager::start(owner.is_some() && !cfg.public_ip.is_loopback());
    let (release,release_key) = if cfg.updates {
        (data.join("release"),signer)
    } else {
        let dir=data.join(client_cache::DIR);
        if manager.enabled() && std::env::var_os("CONNECT_CLIENT_CACHE").as_deref()!=Some("0".as_ref()) {
            client_cache::run(dir.clone(),published.clone());
        }
        (dir,Some(connect_link::official::key()?))
    };
    #[cfg(unix)]
    {
        let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
        let service=reg.clone();
        tokio::spawn(async move {
            while hup.recv().await.is_some() {
                let r=service.clone();
                match tokio::task::spawn_blocking(move||r.reload()).await {
                    Ok(Ok(()))=>eprintln!("node policy reloaded"),
                    _=>eprintln!("node policy unchanged; check configuration or restart"),
                }
                published.send_replace(());
            }
        });
    }
    #[cfg(not(unix))]
    let _keep_publisher = published;
    let updates = presence::Updates {
        published: latest,
        directory: release,
        signer: release_key,
        node: manager,
    };
    let reports = Some(Arc::new(reports::Reports::new(data.join("reports"))));
    let listener = TcpListener::bind(addr).await.context("bind node TCP")?;
    let mut discovery = if cfg.quic_discovery {
        let mut quic = QuicConfig::new(addr);
        quic.server_config = Some(tls.clone());
        let mut server_config = ServerConfig::default();
        server_config.quic = Some(quic);
        Some(Server::spawn(server_config).await.context("start QUIC discovery")?)
    } else { None };
    let mut handlers = Handlers::default();
    handlers.insert(
        (Method::GET, "/ping"),
        Box::new(|_, res| {
            let body: BytesBody = Box::new(Full::new(Bytes::new()));
            Ok(res
                .status(200)
                .header("cache-control", "no-store")
                .body(body)?)
        }),
    );
    let advertised=cfg.address();
    #[cfg(all(windows, debug_assertions))]
    let advertised=if let Some(root)=std::env::var_os("CONNECT_ISOLATED_QA") {
        // The optional diagnostics listener is confined to a disposable local test.
        let root=Path::new(&root).canonicalize()?;
        let tmp=Path::new(env!("CARGO_MANIFEST_DIR")).join("../../build/tmp").canonicalize()?;
        anyhow::ensure!(root.parent()==Some(tmp.as_path())
            && root.file_name().and_then(|v|v.to_str()).is_some_and(|v|v.starts_with("connect-loopback-"))
            && paths.config.canonicalize()?==root.join("config")
            && data.canonicalize()?==root.join("data")
            && cfg.listen_ip.is_loopback() && cfg.public_ip.is_loopback()
            && cfg.diagnostics && cfg.port>=1024 && cfg.port!=connect_link::PORT);
        registry::checks::serve_fixture(reg.clone(),data).await?;
        let mut addr=advertised;
        if let Ok(port)=std::env::var("CONNECT_QA_DELAY_PORT"){
            let port = port.parse()?;
            anyhow::ensure!(port>=1024 && port!=connect_link::PORT);
            addr.set_port(port);
        }
        addr
    }else{advertised};
    let urls = RelayUrls::new([format!("https://{advertised}").parse()?])?;
    let mut limit = ClientRateLimit::new(cfg.relay_bytes_per_second.try_into()?);
    limit.max_burst_bytes = Some(cfg.relay_burst_bytes.try_into()?);
    let relay = RelayService::builder()
        .access(reg.clone())
        .handlers(handlers)
        .relay_urls(urls)
        .min_protocol_version(ProtocolVersion::V3)
        .client_rx_ratelimit(limit)
        .build()?;
    #[cfg(unix)]
    if cfg.diagnostics {
        registry::checks::serve(reg.clone(), paths.runtime.clone()).await?;
    }
    let tls = TlsAcceptor::from(Arc::new(tls));
    let slots = Arc::new(Semaphore::new(cfg.max_connections));
    let pairings = Arc::new(rendezvous::Board::default());
    let rates = Arc::new(std::sync::Mutex::new(Rates::default()));
    #[cfg(unix)]
    let mut quit = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    paths.pin_owner(owner)?;
    let stop = async {
        #[cfg(unix)]
        {
            tokio::select! { _ = quit.recv() => (), _ = tokio::signal::ctrl_c() => () }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    };
    tokio::pin!(stop);
    eprintln!("Connect ready at {addr}; TLS 1.3, QUIC={}, relay={}, rendezvous={}, reports={}, updates={}",
        cfg.quic_discovery, cfg.relay, cfg.rendezvous, cfg.reports, cfg.updates);
    loop {
        let (stream, remote) = tokio::select! {
            _=&mut stop=>break,
            result = async {
                match discovery.as_mut() {
                    Some(server) => server.join().await,
                    None => std::future::pending().await,
                }
            } => anyhow::bail!("QUIC discovery stopped: {result:?}"),
            result=listener.accept()=>match result{Ok(pair)=>pair,Err(_)=>{tokio::time::sleep(Duration::from_millis(100)).await;continue}},
        };
        if !rates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .admit(remote.ip())
        {
            continue;
        }
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let (accept, service, registry, updates) =
            (tls.clone(), relay.clone(), reg.clone(), updates.clone());
        let reports = reports.clone();
        let rates = rates.clone();
        let pairs = pairings.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let _ = stream.set_nodelay(true);
            let max = Duration::from_secs(8);
            let Ok(Ok(stream)) = timeout(max, accept.accept(stream)).await else {
                return;
            };
            if stream.get_ref().1.alpn_protocol() == Some(connect_link::RENDEZVOUS) {
                if registry.policy().rendezvous {
                    let _ = timeout(Duration::from_secs(4),pairs.meet(stream,&registry)).await;
                }
            } else if stream.get_ref().1.alpn_protocol() == Some(DIRECTORY) {
                let _ = presence::handle(stream, registry, service, updates, reports, rates).await;
            } else {
                let service =
                    RelayServiceWithNotify::with_timeout(service, Arc::new(Notify::new()), max);
                let io = TokioIo::new(MaybeTlsStream::Tls(stream));
                let conn = http1::Builder::new()
                    .max_buf_size(16 * 1024)
                    .keep_alive(false)
                    .serve_connection(io, service)
                    .with_upgrades();
                let _ = timeout(max, conn).await;
            }
        });
    }
    relay.shutdown().await;
    if let Some(server) = discovery { server.shutdown().await?; }
    Ok(())
}
