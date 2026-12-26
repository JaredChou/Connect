//! Test-only delay/serialization emulator for the actual encrypted TCP
//! sockets. No real interface, discovery, gateway or unencrypted media.
use super::*;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::{Instant as Time, sleep_until};

#[derive(Clone, Copy)]
pub(crate) struct Condition {
    pub rtt: u32,
    pub mbps: u32,
    pub dip: u32,
    pub stall: u32,
}
tokio::task_local! { pub(crate) static CONDITION: Condition; }
pub(super) fn current() -> Option<Condition> {
    CONDITION.try_with(|v| *v).ok()
}
impl Condition {
    pub(super) async fn dial(self, auth: auth::Auth, addr: SocketAddr) -> Result<Channels> {
        ensure!(addr.ip().is_loopback() && (1..=2000).contains(&self.mbps));
        let listener = TcpListener::bind((addr.ip(), 0)).await?;
        let proxy = listener.local_addr()?;
        let serve = async {
            let mut jobs = tokio::task::JoinSet::new();
            for _ in 0..2 {
                let (client, from) = listener.accept().await?;
                ensure!(from.ip().is_loopback());
                let server = TcpStream::connect(addr).await?;
                client.set_nodelay(true)?;
                server.set_nodelay(true)?;
                jobs.spawn(async move {
                    let (a, b) = client.into_split();
                    let (x, y) = server.into_split();
                    tokio::select! {
                        _=self.copy(a,y)=>(),
                        _=self.copy(x,b)=>(),
                    }
                });
            }
            Ok::<_, anyhow::Error>(jobs)
        };
        let (mut jobs, pair) = tokio::try_join!(serve, auth.dial(proxy))?;
        // IO closes with either endpoint. Failed races cancel their proxies.
        jobs.detach_all();
        Ok(pair)
    }
    async fn copy(
        self,
        mut reader: impl AsyncRead + Unpin,
        mut writer: impl AsyncWrite + Unpin,
    ) -> Result<()> {
        let (tx, mut rx) = mpsc::channel::<(Time, Bytes)>(4096);
        let send = async {
            while let Some((when, b)) = rx.recv().await {
                if when > Time::now() {
                    sleep_until(when).await;
                }
                writer.write_all(&b).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let read = async {
            let mut buf = vec![0; 16384];
            let start = Time::now();
            let mut finish = start;
            let mut hold = start;
            let mut next = start + Duration::from_millis(1500);
            loop {
                let n = reader.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                let now = Time::now();
                let elapsed = now.duration_since(start).as_millis();
                let rate = if self.dip != 0 && (2800..5800).contains(&elapsed) {
                    self.dip
                } else {
                    self.mbps
                };
                finish = finish.max(now) + Duration::from_nanos(n as u64 * 8000 / u64::from(rate));
                if self.stall > 0 && now >= next {
                    hold = now + Duration::from_millis(u64::from(self.stall));
                    next = now + Duration::from_millis(500);
                }
                let when = finish.max(hold) + Duration::from_micros(u64::from(self.rtt) * 500);
                tx.send((when, Bytes::copy_from_slice(&buf[..n]))).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {a=send=>a, b=read=>b}
    }
}
