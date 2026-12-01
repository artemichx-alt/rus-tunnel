use anyhow::{anyhow, Result};
use futures::future::poll_fn;
use protocol::{decode_header_rest, decode_target_addr, hash_token, ClientCommand, TOKEN_HASH_LEN};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;
use tokio_util::compat::{FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};

const RELAY_BUF_SIZE: usize = 65536;

fn default_metrics_listen() -> String {
    "127.0.0.1:9100".into()
}
fn default_max_connections() -> usize {
    2048
}
fn default_handshake_timeout() -> u64 {
    5
}
fn default_idle_timeout() -> u64 {
    300
}
fn default_reload_check() -> u64 {
    60
}

#[derive(Deserialize, Clone)]
struct Config {
    listen: String,
    fallback: String,
    cert: String,
    key: String,
    #[serde(default = "default_metrics_listen")]
    metrics_listen: String,
    #[serde(default = "default_max_connections")]
    max_connections: usize,
    #[serde(default = "default_handshake_timeout")]
    handshake_timeout_secs: u64,
    #[serde(default = "default_idle_timeout")]
    idle_timeout_secs: u64,
    #[serde(default = "default_reload_check")]
    reload_check_secs: u64,
    users: Vec<UserConfig>,
}

#[derive(Deserialize, Clone)]
struct UserConfig {
    name: String,
    token: String,
}

struct UserState {
    name: String,
    tx_bytes: AtomicU64,
    rx_bytes: AtomicU64,
    active_sessions: AtomicUsize,
    total_sessions: AtomicU64,
}

impl UserState {
    fn new(name: String) -> Self {
        Self {
            name,
            tx_bytes: AtomicU64::new(0),
            rx_bytes: AtomicU64::new(0),
            active_sessions: AtomicUsize::new(0),
            total_sessions: AtomicU64::new(0),
        }
    }
}

struct SharedState {
    acceptor: RwLock<TlsAcceptor>,
    users: RwLock<HashMap<[u8; TOKEN_HASH_LEN], Arc<UserState>>>,
    fallback: RwLock<String>,
    active_total: AtomicUsize,
    handshake_timeout: Duration,
    idle_timeout: Duration,
}

fn load_tls_acceptor(cert_path: &str, key_path: &str) -> Result<TlsAcceptor> {
    let mut cert_reader = BufReader::new(File::open(cert_path)?);
    let certs = rustls_pemfile::certs(&mut cert_reader).collect::<Result<Vec<_>, _>>()?;

    let mut key_reader = BufReader::new(File::open(key_path)?);
    let key = rustls_pemfile::private_key(&mut key_reader)?
        .ok_or_else(|| anyhow!("No private key found in {}", key_path))?;

    let mut cfg = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];

    Ok(TlsAcceptor::from(Arc::new(cfg)))
}

fn build_user_map(
    users: &[UserConfig],
    prev: Option<&HashMap<[u8; TOKEN_HASH_LEN], Arc<UserState>>>,
) -> HashMap<[u8; TOKEN_HASH_LEN], Arc<UserState>> {
    let mut map = HashMap::new();
    for u in users {
        let h = hash_token(&u.token);
        if let Some(old_map) = prev {
            if let Some(existing) = old_map.get(&h) {
                map.insert(h, existing.clone());
                continue;
            }
        }
        map.insert(h, Arc::new(UserState::new(u.name.clone())));
    }
    map
}

fn file_mtime(path: &str) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

fn reload_all(cfg_path: &str, state: &SharedState) -> Result<(Option<SystemTime>, Option<SystemTime>, Option<SystemTime>)> {
    let raw = std::fs::read_to_string(cfg_path)?;
    let cfg: Config = toml::from_str(&raw)?;
    let new_acceptor = load_tls_acceptor(&cfg.cert, &cfg.key)?;

    {
        let mut acc = state.acceptor.write().unwrap();
        *acc = new_acceptor;
    }
    {
        let mut users = state.users.write().unwrap();
        *users = build_user_map(&cfg.users, Some(&users));
    }
    {
        let mut fb = state.fallback.write().unwrap();
        *fb = cfg.fallback.clone();
    }

    Ok((file_mtime(cfg_path), file_mtime(&cfg.cert), file_mtime(&cfg.key)))
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = rustls::crypto::ring::default_provider().install_default();

    let cfg_path = std::env::args().nth(1).unwrap_or_else(|| "server.toml".into());
    let cfg: Config = toml::from_str(&std::fs::read_to_string(&cfg_path)?)?;

    let acceptor = load_tls_acceptor(&cfg.cert, &cfg.key)?;
    let users = build_user_map(&cfg.users, None);

    let state = Arc::new(SharedState {
        acceptor: RwLock::new(acceptor),
        users: RwLock::new(users),
        fallback: RwLock::new(cfg.fallback.clone()),
        active_total: AtomicUsize::new(0),
        handshake_timeout: Duration::from_secs(cfg.handshake_timeout_secs),
        idle_timeout: Duration::from_secs(cfg.idle_timeout_secs),
    });

    // Автоперезагрузка сертификатов и конфига (по таймеру mtime + по SIGHUP на Unix)
    {
        let state = state.clone();
        let cfg_path_clone = cfg_path.clone();
        let cert_path = cfg.cert.clone();
        let key_path = cfg.key.clone();
        let check_interval = Duration::from_secs(cfg.reload_check_secs.max(10));

        tokio::spawn(async move {
            let mut last_cfg = file_mtime(&cfg_path_clone);
            let mut last_cert = file_mtime(&cert_path);
            let mut last_key = file_mtime(&key_path);
            let mut ticker = tokio::time::interval(check_interval);
            ticker.tick().await;

            #[cfg(unix)]
            let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok();

            loop {
                #[cfg(unix)]
                let force_reload = tokio::select! {
                    _ = ticker.tick() => false,
                    _ = async {
                        if let Some(ref mut s) = sighup {
                            s.recv().await
                        } else {
                            std::future::pending::<Option<()>>().await
                        }
                    } => true,
                };

                #[cfg(not(unix))]
                let force_reload = {
                    ticker.tick().await;
                    false
                };

                let changed = force_reload
                    || file_mtime(&cfg_path_clone) != last_cfg
                    || file_mtime(&cert_path) != last_cert
                    || file_mtime(&key_path) != last_key;

                if changed {
                    match reload_all(&cfg_path_clone, &state) {
                        Ok((mc, mcert, mkey)) => {
                            last_cfg = mc;
                            last_cert = mcert;
                            last_key = mkey;
                            println!("[reload] Config & TLS certificates reloaded successfully");
                        }
                        Err(e) => {
                            eprintln!("[reload] Failed (keeping previous state): {}", e);
                        }
                    }
                }
            }
        });
    }

    // Локальный Prometheus endpoint (/metrics)
    if !cfg.metrics_listen.trim().is_empty() {
        let state = state.clone();
        let addr = cfg.metrics_listen.clone();
        tokio::spawn(async move {
            if let Err(e) = serve_metrics(&addr, state).await {
                eprintln!("[metrics] error: {}", e);
            }
        });
    }

    let listener = TcpListener::bind(&cfg.listen).await?;
    let sem = Arc::new(Semaphore::new(cfg.max_connections));

    println!(
        "Listening on {} (fallback -> {}, max_conn={}, metrics={})",
        cfg.listen, cfg.fallback, cfg.max_connections, cfg.metrics_listen
    );

    loop {
        let (stream, peer) = listener.accept().await?;
        let permit = match sem.clone().try_acquire_owned() {
            Ok(p) => p,
            Err(_) => {
                eprintln!("[{}] connection limit reached, dropping", peer);
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let state = state.clone();

        tokio::spawn(async move {
            let _permit = permit;
            state.active_total.fetch_add(1, Ordering::Relaxed);
            if let Err(e) = handle_conn(stream, state.clone()).await {
                eprintln!("[{}] {}", peer, e);
            }
            state.active_total.fetch_sub(1, Ordering::Relaxed);
        });
    }
}

async fn handle_conn(stream: TcpStream, state: Arc<SharedState>) -> Result<()> {
    let acceptor = state.acceptor.read().unwrap().clone();
    let mut tls = tokio::time::timeout(state.handshake_timeout, acceptor.accept(stream))
        .await
        .map_err(|_| anyhow!("TLS handshake timeout"))??;

    let mut peek = [0u8; TOKEN_HASH_LEN];
    let mut read_len = 0;

    while read_len < TOKEN_HASH_LEN {
        match tokio::time::timeout(Duration::from_secs(3), tls.read(&mut peek[read_len..])).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => read_len += n,
            Ok(Err(e)) => return Err(e.into()),
        }
    }

    let user = if read_len == TOKEN_HASH_LEN {
        state.users.read().unwrap().get(&peek).cloned()
    } else {
        None
    };

    if let Some(user) = user {
        let cmd = tokio::time::timeout(Duration::from_secs(5), decode_header_rest(&mut tls))
            .await
            .map_err(|_| anyhow!("header read timeout"))??;

        match cmd {
            ClientCommand::Connect(target) => {
                user.active_sessions.fetch_add(1, Ordering::Relaxed);
                user.total_sessions.fetch_add(1, Ordering::Relaxed);
                let res = proxy_to_target(tls, &target.to_connect_string(), &user, state.idle_timeout).await;
                user.active_sessions.fetch_sub(1, Ordering::Relaxed);
                res?;
            }
            ClientCommand::Yamux => {
                let mut conn = yamux::Connection::new(
                    tls.compat(),
                    yamux::Config::default(),
                    yamux::Mode::Server,
                );
                loop {
                    match poll_fn(|cx| conn.poll_next_inbound(cx)).await {
                        Some(Ok(stream)) => {
                            let user = user.clone();
                            let idle = state.idle_timeout;
                            tokio::spawn(async move {
                                user.active_sessions.fetch_add(1, Ordering::Relaxed);
                                user.total_sessions.fetch_add(1, Ordering::Relaxed);
                                let mut s = stream.compat();
                                if let Ok(Ok(target)) = tokio::time::timeout(
                                    Duration::from_secs(5),
                                    decode_target_addr(&mut s),
                                )
                                .await
                                {
                                    let _ = proxy_to_target(s, &target.to_connect_string(), &user, idle).await;
                                }
                                user.active_sessions.fetch_sub(1, Ordering::Relaxed);
                            });
                        }
                        _ => break,
                    }
                }
            }
        }
    } else {
        // Прозрачный fallback на реальный веб-сервер
        let fallback = state.fallback.read().unwrap().clone();
        let mut fb = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(&fallback))
            .await
            .map_err(|_| anyhow!("fallback connect timeout"))??;
        if read_len > 0 {
            fb.write_all(&peek[..read_len]).await?;
        }
        let _ = tokio::io::copy_bidirectional_with_sizes(&mut tls, &mut fb, RELAY_BUF_SIZE, RELAY_BUF_SIZE).await;
    }

    Ok(())
}

async fn proxy_to_target<S>(
    client: S,
    target_addr: &str,
    user: &UserState,
    idle_timeout: Duration,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let outbound = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(target_addr))
        .await
        .map_err(|_| anyhow!("outbound connect timeout"))??;
    let _ = outbound.set_nodelay(true);

    let (mut cr, mut cw) = tokio::io::split(client);
    let (mut or, mut ow) = tokio::io::split(outbound);

    let c2o = async {
        let mut buf = vec![0u8; RELAY_BUF_SIZE];
        loop {
            let n = match tokio::time::timeout(idle_timeout, cr.read(&mut buf)).await {
                Ok(Ok(0)) | Err(_) => {
                    let _ = ow.shutdown().await;
                    break;
                }
                Ok(Ok(n)) => n,
                Ok(Err(e)) => return Err(e),
            };
            ow.write_all(&buf[..n]).await?;
            user.tx_bytes.fetch_add(n as u64, Ordering::Relaxed);
        }
        Ok::<(), std::io::Error>(())
    };

    let o2c = async {
        let mut buf = vec![0u8; RELAY_BUF_SIZE];
        loop {
            let n = match tokio::time::timeout(idle_timeout, or.read(&mut buf)).await {
                Ok(Ok(0)) | Err(_) => {
                    let _ = cw.shutdown().await;
                    break;
                }
                Ok(Ok(n)) => n,
                Ok(Err(e)) => return Err(e),
            };
            cw.write_all(&buf[..n]).await?;
            user.rx_bytes.fetch_add(n as u64, Ordering::Relaxed);
        }
        Ok::<(), std::io::Error>(())
    };

    let _ = tokio::try_join!(c2o, o2c);
    Ok(())
}

async fn serve_metrics(addr: &str, state: Arc<SharedState>) -> Result<()> {
    let listener = TcpListener::bind(addr).await?;
    loop {
        let (mut stream, _) = listener.accept().await?;
        let state = state.clone();
        tokio::spawn(async move {
            let mut req = [0u8; 512];
            let _ = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut req)).await;

            let mut body = String::with_capacity(1024);
            body.push_str("# TYPE rustunnel_active_connections gauge\n");
            body.push_str(&format!(
                "rustunnel_active_connections {}\n",
                state.active_total.load(Ordering::Relaxed)
            ));

            let users: Vec<Arc<UserState>> = state.users.read().unwrap().values().cloned().collect();
            body.push_str("# TYPE rustunnel_user_tx_bytes counter\n");
            for u in &users {
                body.push_str(&format!(
                    "rustunnel_user_tx_bytes{{user=\"{}\"}} {}\n",
                    u.name,
                    u.tx_bytes.load(Ordering::Relaxed)
                ));
            }
            body.push_str("# TYPE rustunnel_user_rx_bytes counter\n");
            for u in &users {
                body.push_str(&format!(
                    "rustunnel_user_rx_bytes{{user=\"{}\"}} {}\n",
                    u.name,
                    u.rx_bytes.load(Ordering::Relaxed)
                ));
            }
            body.push_str("# TYPE rustunnel_user_active_sessions gauge\n");
            for u in &users {
                body.push_str(&format!(
                    "rustunnel_user_active_sessions{{user=\"{}\"}} {}\n",
                    u.name,
                    u.active_sessions.load(Ordering::Relaxed)
                ));
            }
            body.push_str("# TYPE rustunnel_user_total_sessions counter\n");
            for u in &users {
                body.push_str(&format!(
                    "rustunnel_user_total_sessions{{user=\"{}\"}} {}\n",
                    u.name,
                    u.total_sessions.load(Ordering::Relaxed)
                ));
            }

            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        });
    }
}
