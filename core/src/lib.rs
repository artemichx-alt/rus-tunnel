use anyhow::{anyhow, bail, Result};
use futures::future::poll_fn;
use protocol::{encode_header, encode_target_addr, encode_yamux_header, hash_token, TargetAddr};
use rustls::pki_types::ServerName;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Mutex};
use tokio_rustls::TlsConnector;
use tokio_util::compat::{FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};

const RELAY_BUF_SIZE: usize = 65536;

#[derive(Clone)]
pub struct ClientConfig {
    pub server_host: String,
    pub server_port: u16,
    pub token: String,
    pub socks_bind: String,
    pub http_bind: String,
    pub use_yamux: bool,
}

#[derive(Default)]
pub struct ClientStats {
    pub tx_bytes: AtomicU64,
    pub rx_bytes: AtomicU64,
    pub active_conns: AtomicUsize,
}

impl ClientStats {
    pub fn reset_counters(&self) {
        self.tx_bytes.store(0, Ordering::Relaxed);
        self.rx_bytes.store(0, Ordering::Relaxed);
    }
}

pub struct ClientHandle {
    stop_tx: Option<watch::Sender<bool>>,
    pub stats: Arc<ClientStats>,
}

impl ClientHandle {
    pub fn stop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(true);
        }
    }
}

fn build_tls_connector() -> TlsConnector {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut root_store = rustls::RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls_cfg = rustls::ClientConfig::builder()
        .with_root_certificates(root_store)
        .with_no_client_auth();
    TlsConnector::from(Arc::new(tls_cfg))
}

/// Проверяет доступность сервера (TCP + TLS 1.3 handshake) и возвращает пинг в мс
pub async fn ping_server(host: String, port: u16) -> Result<u128> {
    let connector = build_tls_connector();
    let start = Instant::now();
    let tcp = tokio::time::timeout(
        Duration::from_secs(5),
        TcpStream::connect((host.as_str(), port)),
    )
    .await
    .map_err(|_| anyhow!("Таймаут TCP"))??;
    let _ = tcp.set_nodelay(true);
    let sni = ServerName::try_from(host)?;
    let _tls = tokio::time::timeout(Duration::from_secs(5), connector.connect(sni, tcp))
        .await
        .map_err(|_| anyhow!("Таймаут TLS"))??;
    Ok(start.elapsed().as_millis())
}

type StreamReq = tokio::sync::oneshot::Sender<Result<yamux::Stream>>;

struct YamuxPool {
    connector: TlsConnector,
    host: String,
    port: u16,
    token_hash: [u8; 32],
    tx: Mutex<Option<tokio::sync::mpsc::Sender<StreamReq>>>,
}

impl YamuxPool {
    fn new(connector: TlsConnector, host: String, port: u16, token_hash: [u8; 32]) -> Self {
        Self {
            connector,
            host,
            port,
            token_hash,
            tx: Mutex::new(None),
        }
    }

    async fn request_stream(
        tx: &tokio::sync::mpsc::Sender<StreamReq>,
    ) -> Result<tokio_util::compat::Compat<yamux::Stream>> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        tx.send(reply_tx)
            .await
            .map_err(|_| anyhow!("yamux driver closed"))?;
        let stream = reply_rx
            .await
            .map_err(|_| anyhow!("yamux driver dropped"))??;
        Ok(stream.compat())
    }

    async fn open_stream(&self) -> Result<tokio_util::compat::Compat<yamux::Stream>> {
        // Быстрый путь: используем существующую сессию
        let existing = { self.tx.lock().await.clone() };
        if let Some(tx) = existing {
            if let Ok(stream) = Self::request_stream(&tx).await {
                return Ok(stream);
            }
        }

        // Медленный путь: переподключаемся под мьютексом
        let mut guard = self.tx.lock().await;
        if let Some(tx) = guard.as_ref() {
            if let Ok(stream) = Self::request_stream(tx).await {
                return Ok(stream);
            }
        }

        let tcp = tokio::time::timeout(
            Duration::from_secs(10),
            TcpStream::connect((self.host.as_str(), self.port)),
        )
        .await
        .map_err(|_| anyhow!("TCP connect timeout"))??;
        let _ = tcp.set_nodelay(true);

        let sni = ServerName::try_from(self.host.clone())?;
        let mut tls = tokio::time::timeout(
            Duration::from_secs(10),
            self.connector.connect(sni, tcp),
        )
        .await
        .map_err(|_| anyhow!("TLS handshake timeout"))??;

        let header = encode_yamux_header(&self.token_hash);
        tls.write_all(&header).await?;

        let mut conn =
            yamux::Connection::new(tls.compat(), yamux::Config::default(), yamux::Mode::Client);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<StreamReq>(64);

        // Фоновая задача одновременно прокачивает входящие фреймы и открывает исходящие потоки
        tokio::spawn(async move {
            let mut pending: Option<StreamReq> = None;
            let _ = poll_fn(|cx| {
                loop {
                    match conn.poll_next_inbound(cx) {
                        std::task::Poll::Ready(Some(Ok(_))) => {}
                        std::task::Poll::Ready(Some(Err(_))) | std::task::Poll::Ready(None) => {
                            if let Some(reply) = pending.take() {
                                let _ = reply.send(Err(anyhow!("yamux connection closed")));
                            }
                            return std::task::Poll::Ready(());
                        }
                        std::task::Poll::Pending => break,
                    }
                }

                loop {
                    if pending.is_none() {
                        match rx.poll_recv(cx) {
                            std::task::Poll::Ready(Some(reply)) => pending = Some(reply),
                            std::task::Poll::Ready(None) => return std::task::Poll::Ready(()),
                            std::task::Poll::Pending => break,
                        }
                    }

                    if pending.is_some() {
                        match conn.poll_new_outbound(cx) {
                            std::task::Poll::Ready(Ok(stream)) => {
                                if let Some(reply) = pending.take() {
                                    let _ = reply.send(Ok(stream));
                                }
                            }
                            std::task::Poll::Ready(Err(e)) => {
                                if let Some(reply) = pending.take() {
                                    let _ = reply.send(Err(anyhow!("yamux outbound: {}", e)));
                                }
                                return std::task::Poll::Ready(());
                            }
                            std::task::Poll::Pending => break,
                        }
                    }
                }

                std::task::Poll::Pending
            })
            .await;
        });

        let stream = Self::request_stream(&tx).await?;
        *guard = Some(tx);
        Ok(stream)
    }
}

struct TunnelContext {
    connector: TlsConnector,
    host: String,
    port: u16,
    token_hash: [u8; 32],
    yamux: Option<Arc<YamuxPool>>,
    stats: Arc<ClientStats>,
}

impl TunnelContext {
    async fn connect_and_bridge<S>(&self, local: S, target: &TargetAddr) -> Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        if let Some(pool) = &self.yamux {
            let mut stream = pool.open_stream().await?;
            let mut addr_buf = Vec::with_capacity(64);
            encode_target_addr(target, &mut addr_buf);
            stream.write_all(&addr_buf).await?;
            self.stats
                .tx_bytes
                .fetch_add(addr_buf.len() as u64, Ordering::Relaxed);
            bridge_with_stats(local, stream, self.stats.clone()).await
        } else {
            let tcp = tokio::time::timeout(
                Duration::from_secs(10),
                TcpStream::connect((self.host.as_str(), self.port)),
            )
            .await
            .map_err(|_| anyhow!("TCP connect timeout"))??;
            let _ = tcp.set_nodelay(true);
            let sni = ServerName::try_from(self.host.clone())?;
            let mut tls = tokio::time::timeout(
                Duration::from_secs(10),
                self.connector.connect(sni, tcp),
            )
            .await
            .map_err(|_| anyhow!("TLS handshake timeout"))??;

            let header = encode_header(&self.token_hash, target);
            tls.write_all(&header).await?;
            self.stats
                .tx_bytes
                .fetch_add(header.len() as u64, Ordering::Relaxed);

            bridge_with_stats(local, tls, self.stats.clone()).await
        }
    }
}

pub async fn start_client(cfg: ClientConfig) -> Result<ClientHandle> {
    let connector = build_tls_connector();
    let token_hash = hash_token(&cfg.token);
    let stats = Arc::new(ClientStats::default());
    let (stop_tx, stop_rx) = watch::channel(false);

    let socks_listener = TcpListener::bind(&cfg.socks_bind).await?;
    let http_listener = if !cfg.http_bind.trim().is_empty() {
        Some(TcpListener::bind(cfg.http_bind.trim()).await?)
    } else {
        None
    };

    let yamux = if cfg.use_yamux {
        Some(Arc::new(YamuxPool::new(
            connector.clone(),
            cfg.server_host.clone(),
            cfg.server_port,
            token_hash,
        )))
    } else {
        None
    };

    let ctx = Arc::new(TunnelContext {
        connector,
        host: cfg.server_host,
        port: cfg.server_port,
        token_hash,
        yamux,
        stats: stats.clone(),
    });

    // SOCKS5 listener
    {
        let ctx = ctx.clone();
        let mut rx = stop_rx.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = rx.changed() => break,
                    res = socks_listener.accept() => {
                        if let Ok((stream, _)) = res {
                            let _ = stream.set_nodelay(true);
                            let ctx = ctx.clone();
                            tokio::spawn(async move {
                                ctx.stats.active_conns.fetch_add(1, Ordering::Relaxed);
                                let _ = handle_socks5(stream, ctx.clone()).await;
                                ctx.stats.active_conns.fetch_sub(1, Ordering::Relaxed);
                            });
                        }
                    }
                }
            }
        });
    }

    // HTTP proxy listener (опционально)
    if let Some(http_listener) = http_listener {
        let ctx = ctx.clone();
        let mut rx = stop_rx;
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = rx.changed() => break,
                    res = http_listener.accept() => {
                        if let Ok((stream, _)) = res {
                            let _ = stream.set_nodelay(true);
                            let ctx = ctx.clone();
                            tokio::spawn(async move {
                                ctx.stats.active_conns.fetch_add(1, Ordering::Relaxed);
                                let _ = handle_http_proxy(stream, ctx.clone()).await;
                                ctx.stats.active_conns.fetch_sub(1, Ordering::Relaxed);
                            });
                        }
                    }
                }
            }
        });
    }

    Ok(ClientHandle {
        stop_tx: Some(stop_tx),
        stats,
    })
}

async fn handle_socks5(mut local: TcpStream, ctx: Arc<TunnelContext>) -> Result<()> {
    let ver = local.read_u8().await?;
    if ver != 0x05 {
        bail!("not socks5");
    }
    let nmethods = local.read_u8().await? as usize;
    let mut methods = vec![0u8; nmethods];
    local.read_exact(&mut methods).await?;
    local.write_all(&[0x05, 0x00]).await?;

    let mut req = [0u8; 4];
    local.read_exact(&mut req).await?;
    if req[1] != 0x01 {
        local
            .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await?;
        bail!("only CONNECT supported");
    }

    let target = match req[3] {
        0x01 => {
            let mut ip = [0u8; 4];
            local.read_exact(&mut ip).await?;
            let port = local.read_u16().await?;
            TargetAddr::Ipv4(Ipv4Addr::from(ip), port)
        }
        0x03 => {
            let len = local.read_u8().await? as usize;
            let mut host = vec![0u8; len];
            local.read_exact(&mut host).await?;
            let port = local.read_u16().await?;
            TargetAddr::Domain(String::from_utf8(host)?, port)
        }
        0x04 => {
            let mut ip = [0u8; 16];
            local.read_exact(&mut ip).await?;
            let port = local.read_u16().await?;
            TargetAddr::Ipv6(Ipv6Addr::from(ip), port)
        }
        _ => bail!("unsupported atyp"),
    };

    local
        .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await?;

    ctx.connect_and_bridge(local, &target).await
}

async fn handle_http_proxy(mut local: TcpStream, ctx: Arc<TunnelContext>) -> Result<()> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        let n = local.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 16384 {
            bail!("HTTP header too large");
        }
    };

    let header_str = std::str::from_utf8(&buf[..header_end])?;
    let first_line = header_str.lines().next().ok_or_else(|| anyhow!("empty HTTP"))?;
    let parts: Vec<&str> = first_line.split_whitespace().collect();
    if parts.len() < 3 {
        bail!("invalid HTTP request line");
    }

    let method = parts[0];
    let uri = parts[1];
    let version = parts[2];

    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = parse_host_port(uri, 443)?;
        let target = make_target(host, port);
        local
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        ctx.connect_and_bridge(local, &target).await
    } else {
        // Обычный HTTP-запрос (GET http://host/path HTTP/1.1)
        let without_scheme = uri
            .strip_prefix("http://")
            .unwrap_or(uri);
        let (authority, path) = match without_scheme.find('/') {
            Some(i) => (&without_scheme[..i], &without_scheme[i..]),
            None => (without_scheme, "/"),
        };

        let host_header = if !authority.is_empty() && uri.starts_with("http://") {
            authority.to_string()
        } else {
            header_str
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    if k.eq_ignore_ascii_case("host") {
                        Some(v.trim().to_string())
                    } else {
                        None
                    }
                })
                .ok_or_else(|| anyhow!("missing Host header"))?
        };

        let (host, port) = parse_host_port(&host_header, 80)?;
        let target = make_target(host, port);

        // Пересобираем заголовок с относительным путём
        let mut rebuilt = Vec::with_capacity(buf.len());
        rebuilt.extend_from_slice(format!("{} {} {}\r\n", method, path, version).as_bytes());
        for line in header_str.lines().skip(1) {
            if line.is_empty() {
                continue;
            }
            if line.to_ascii_lowercase().starts_with("proxy-connection:") {
                continue;
            }
            rebuilt.extend_from_slice(line.as_bytes());
            rebuilt.extend_from_slice(b"\r\n");
        }
        rebuilt.extend_from_slice(b"\r\n");
        rebuilt.extend_from_slice(&buf[header_end..]);

        // Пробрасываем через обёртку с предзагруженными байтами
        let prefixed = PrefixedStream {
            prefix: rebuilt,
            pos: 0,
            inner: local,
        };
        ctx.connect_and_bridge(prefixed, &target).await
    }
}

fn parse_host_port(s: &str, default_port: u16) -> Result<(String, u16)> {
    if let Some(rest) = s.strip_prefix('[') {
        if let Some((host, tail)) = rest.split_once(']') {
            let port = tail
                .strip_prefix(':')
                .and_then(|p| p.parse().ok())
                .unwrap_or(default_port);
            return Ok((host.to_string(), port));
        }
    }
    if let Some((host, port_s)) = s.rsplit_once(':') {
        if let Ok(port) = port_s.parse::<u16>() {
            return Ok((host.to_string(), port));
        }
    }
    Ok((s.to_string(), default_port))
}

fn make_target(host: String, port: u16) -> TargetAddr {
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        TargetAddr::Ipv4(ip, port)
    } else if let Ok(ip) = host.parse::<Ipv6Addr>() {
        TargetAddr::Ipv6(ip, port)
    } else {
        TargetAddr::Domain(host, port)
    }
}

struct PrefixedStream<S> {
    prefix: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.pos < self.prefix.len() {
            let rem = &self.prefix[self.pos..];
            let n = rem.len().min(buf.remaining());
            buf.put_slice(&rem[..n]);
            self.pos += n;
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

async fn bridge_with_stats<A, B>(a: A, b: B, stats: Arc<ClientStats>) -> Result<()>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let (mut ar, mut aw) = tokio::io::split(a);
    let (mut br, mut bw) = tokio::io::split(b);

    let s_tx = stats.clone();
    let client_to_server = async move {
        let mut buf = vec![0u8; RELAY_BUF_SIZE];
        loop {
            let n = ar.read(&mut buf).await?;
            if n == 0 {
                let _ = bw.shutdown().await;
                break;
            }
            bw.write_all(&buf[..n]).await?;
            s_tx.tx_bytes.fetch_add(n as u64, Ordering::Relaxed);
        }
        Ok::<(), std::io::Error>(())
    };

    let s_rx = stats;
    let server_to_client = async move {
        let mut buf = vec![0u8; RELAY_BUF_SIZE];
        loop {
            let n = br.read(&mut buf).await?;
            if n == 0 {
                let _ = aw.shutdown().await;
                break;
            }
            aw.write_all(&buf[..n]).await?;
            s_rx.rx_bytes.fetch_add(n as u64, Ordering::Relaxed);
        }
        Ok::<(), std::io::Error>(())
    };

    let _ = tokio::try_join!(client_to_server, server_to_client);
    Ok(())
}
