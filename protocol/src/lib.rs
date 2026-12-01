use anyhow::{bail, Result};
use rand::Rng;
use sha2::{Digest, Sha256};
use std::net::{Ipv4Addr, Ipv6Addr};
use tokio::io::{AsyncRead, AsyncReadExt};

pub const TOKEN_HASH_LEN: usize = 32;
pub const ATYP_IPV4: u8 = 0x01;
pub const ATYP_DOMAIN: u8 = 0x03;
pub const ATYP_IPV6: u8 = 0x04;
pub const ATYP_YAMUX: u8 = 0xFE;

#[derive(Debug, Clone)]
pub enum TargetAddr {
    Ipv4(Ipv4Addr, u16),
    Ipv6(Ipv6Addr, u16),
    Domain(String, u16),
}

#[derive(Debug, Clone)]
pub enum ClientCommand {
    Connect(TargetAddr),
    Yamux,
}

impl TargetAddr {
    pub fn to_connect_string(&self) -> String {
        match self {
            TargetAddr::Ipv4(ip, port) => format!("{}:{}", ip, port),
            TargetAddr::Ipv6(ip, port) => format!("[{}]:{}", ip, port),
            TargetAddr::Domain(host, port) => format!("{}:{}", host, port),
        }
    }
}

pub fn hash_token(token: &str) -> [u8; TOKEN_HASH_LEN] {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    hasher.finalize().into()
}

pub fn encode_target_addr(target: &TargetAddr, buf: &mut Vec<u8>) {
    match target {
        TargetAddr::Ipv4(ip, port) => {
            buf.push(ATYP_IPV4);
            buf.extend_from_slice(&ip.octets());
            buf.extend_from_slice(&port.to_be_bytes());
        }
        TargetAddr::Domain(host, port) => {
            let bytes = host.as_bytes();
            buf.push(ATYP_DOMAIN);
            buf.push(bytes.len() as u8);
            buf.extend_from_slice(bytes);
            buf.extend_from_slice(&port.to_be_bytes());
        }
        TargetAddr::Ipv6(ip, port) => {
            buf.push(ATYP_IPV6);
            buf.extend_from_slice(&ip.octets());
            buf.extend_from_slice(&port.to_be_bytes());
        }
    }
}

fn encode_preamble(token_hash: &[u8; TOKEN_HASH_LEN]) -> Vec<u8> {
    let mut rng = rand::thread_rng();
    let pad_len: u16 = rng.gen_range(64..=512);
    let mut padding = vec![0u8; pad_len as usize];
    rng.fill(&mut padding[..]);

    let mut buf = Vec::with_capacity(TOKEN_HASH_LEN + 2 + pad_len as usize + 64);
    buf.extend_from_slice(token_hash);
    buf.extend_from_slice(&pad_len.to_be_bytes());
    buf.extend_from_slice(&padding);
    buf
}

/// Заголовок для одиночного соединения: [32B hash][2B pad_len][padding][target]
pub fn encode_header(token_hash: &[u8; TOKEN_HASH_LEN], target: &TargetAddr) -> Vec<u8> {
    let mut buf = encode_preamble(token_hash);
    encode_target_addr(target, &mut buf);
    buf
}

/// Заголовок для мультиплексированной сессии Yamux: [32B hash][2B pad_len][padding][0xFE]
pub fn encode_yamux_header(token_hash: &[u8; TOKEN_HASH_LEN]) -> Vec<u8> {
    let mut buf = encode_preamble(token_hash);
    buf.push(ATYP_YAMUX);
    buf
}

/// Читает целевой адрес [1B atyp][addr][2B port] (используется внутри Yamux-потоков)
pub async fn decode_target_addr<R: AsyncRead + Unpin>(reader: &mut R) -> Result<TargetAddr> {
    let atyp = reader.read_u8().await?;
    decode_target_with_atyp(atyp, reader).await
}

async fn decode_target_with_atyp<R: AsyncRead + Unpin>(
    atyp: u8,
    reader: &mut R,
) -> Result<TargetAddr> {
    match atyp {
        ATYP_IPV4 => {
            let mut ip = [0u8; 4];
            reader.read_exact(&mut ip).await?;
            let port = reader.read_u16().await?;
            Ok(TargetAddr::Ipv4(Ipv4Addr::from(ip), port))
        }
        ATYP_DOMAIN => {
            let len = reader.read_u8().await? as usize;
            let mut host = vec![0u8; len];
            reader.read_exact(&mut host).await?;
            let port = reader.read_u16().await?;
            let host_str = String::from_utf8(host)?;
            Ok(TargetAddr::Domain(host_str, port))
        }
        ATYP_IPV6 => {
            let mut ip = [0u8; 16];
            reader.read_exact(&mut ip).await?;
            let port = reader.read_u16().await?;
            Ok(TargetAddr::Ipv6(Ipv6Addr::from(ip), port))
        }
        _ => bail!("unknown atyp: {}", atyp),
    }
}

/// Читает остаток заголовка ПОСЛЕ того, как 32 байта токена уже проверены
pub async fn decode_header_rest<R: AsyncRead + Unpin>(reader: &mut R) -> Result<ClientCommand> {
    let pad_len = reader.read_u16().await?;
    if pad_len > 2048 {
        bail!("padding too large: {}", pad_len);
    }
    let mut pad_buf = vec![0u8; pad_len as usize];
    reader.read_exact(&mut pad_buf).await?;

    let atyp = reader.read_u8().await?;
    if atyp == ATYP_YAMUX {
        return Ok(ClientCommand::Yamux);
    }
    let target = decode_target_with_atyp(atyp, reader).await?;
    Ok(ClientCommand::Connect(target))
}
