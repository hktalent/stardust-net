//! 真实数据承载原语：TCP 认证帧、WebSocket(WS/WSS) 二进制帧、KCP 风格可靠 UDP、ICMP Echo 载荷。
//!
//! 这些原语与 `transport.rs` 的并发选路/探测配套：上层可在 QUIC 被阻断或慢速时使用同一份
//! 字节流 API 走其它协议。TCP 通道使用共享密钥做双向挑战握手 + 每帧 keyed-BLAKE3 MAC 与流混淆；
//! WS/WSS 走标准 HTTP Upgrade / 二进制帧（WSS 由 rustls 提供 TLS）；KCP 通道实现 seq/ACK/重传；
//! ICMP 通道用系统 ping 的 `-p` 载荷做小报文往返（受系统 ping pattern 长度限制）。

use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 发送一个 KCP ACK（供外部监听循环在完成鉴权后确认首包）。
pub(crate) async fn send_kcp_ack(sock: &tokio::net::UdpSocket, remote: std::net::SocketAddr, session: u32, seq: u32) {
    let ack = kcp_packet(session, seq, KCP_FLAG_ACK, &[]);
    let _ = sock.send_to(&ack, remote).await;
}

pub const CARRIER_TCP: &str = "tcp";
pub const CARRIER_WSS: &str = "wss";
pub const CARRIER_KCP: &str = "kcp";
pub const CARRIER_ICMP: &str = "icmp";

fn derive_key(shared: &[u8]) -> [u8; 32] {
    *blake3::hash(shared).as_bytes()
}

fn xor_stream(key: &[u8; 32], seq: u64, data: &mut [u8]) {
    let mut counter = 0u32;
    let mut off = 0usize;
    while off < data.len() {
        let mut h = blake3::Hasher::new_keyed(key);
        h.update(b"stardust-carrier-xor-v1");
        h.update(&seq.to_be_bytes());
        h.update(&counter.to_be_bytes());
        let block = h.finalize();
        let b = block.as_bytes();
        for i in 0..32 {
            if off >= data.len() { break; }
            data[off] ^= b[i];
            off += 1;
        }
        counter = counter.wrapping_add(1);
    }
}

fn mac(key: &[u8; 32], seq: u64, data: &[u8]) -> [u8; 16] {
    let mut h = blake3::Hasher::new_keyed(key);
    h.update(b"stardust-carrier-frame-v1");
    h.update(&seq.to_be_bytes());
    h.update(&(data.len() as u32).to_be_bytes());
    h.update(data);
    let out = h.finalize();
    let mut tag = [0u8; 16];
    tag.copy_from_slice(&out.as_bytes()[..16]);
    tag
}

async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, key: &[u8; 32], server: bool) -> io::Result<()> {
    let mut nonce = [0u8; 32];
    if server {
        let mut hello = [0u8; 36];
        s.read_exact(&mut hello).await?;
        if &hello[..4] != b"SDC1" { return Err(io::Error::new(io::ErrorKind::InvalidData, "bad carrier magic")); }
        let cn = &hello[4..36];
        getrandom::fill(&mut nonce).map_err(|e| io::Error::other(e.to_string()))?;
        let mut proof_in = Vec::with_capacity(64);
        proof_in.extend_from_slice(cn);
        proof_in.extend_from_slice(&nonce);
        let mut tag = mac(key, 0, &proof_in);
        let mut msg = Vec::with_capacity(36 + 32 + 16);
        msg.extend_from_slice(b"SDC1");
        msg.extend_from_slice(&nonce);
        msg.extend_from_slice(&tag);
        s.write_all(&msg).await?;
        let mut cproof = [0u8; 16];
        s.read_exact(&mut cproof).await?;
        let mut expect_in = proof_in.clone();
        expect_in.extend_from_slice(b"client");
        if mac(key, 1, &expect_in) != cproof {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "client carrier proof mismatch"));
        }
        tag.fill(0);
        Ok(())
    } else {
        getrandom::fill(&mut nonce).map_err(|e| io::Error::other(e.to_string()))?;
        let mut msg = [0u8; 36];
        msg[..4].copy_from_slice(b"SDC1");
        msg[4..].copy_from_slice(&nonce);
        s.write_all(&msg).await?;
        let mut resp = [0u8; 52];
        s.read_exact(&mut resp).await?;
        if &resp[..4] != b"SDC1" { return Err(io::Error::new(io::ErrorKind::InvalidData, "bad carrier magic")); }
        let sn = &resp[4..36];
        let stag: [u8; 16] = resp[36..52].try_into().unwrap();
        let mut proof_in = Vec::with_capacity(64);
        proof_in.extend_from_slice(&nonce);
        proof_in.extend_from_slice(sn);
        if mac(key, 0, &proof_in) != stag {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "server carrier proof mismatch"));
        }
        proof_in.extend_from_slice(b"client");
        let ctag = mac(key, 1, &proof_in);
        s.write_all(&ctag).await?;
        Ok(())
    }
}

fn pair_key_from_ids(seed: &[u8; 32], peer_id: &str) -> io::Result<[u8; 32]> {
    let shared = crate::mailbox::pair_key(seed, peer_id)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    Ok(derive_key(&shared))
}

fn id_bytes(node_id: &str) -> io::Result<[u8; 32]> {
    crate::identity::hex_decode(node_id)
        .and_then(|v| v.try_into().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "节点 ID 非法"))
}

/// 双向身份认证握手（SDC2）：双方用 Ed25519 身份经 X25519 派生的共享密钥完成挑战应答，
/// 不需要预先分发任何共享秘密；随后每帧 keyed-BLAKE3 MAC + 流混淆。
async fn handshake_node<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, key: &[u8; 32], my_id: &[u8; 32], server: bool) -> io::Result<()> {
    let mut cn = [0u8; 32];
    let mut sn = [0u8; 32];
    if server {
        let mut hello = [0u8; 68];
        s.read_exact(&mut hello).await?;
        if &hello[..4] != b"SDC2" { return Err(io::Error::new(io::ErrorKind::InvalidData, "bad carrier magic")); }
        getrandom::fill(&mut sn).map_err(|e| io::Error::other(e.to_string()))?;
        let mut proof_in = Vec::with_capacity(64);
        proof_in.extend_from_slice(&hello[4..36]); // client nonce
        proof_in.extend_from_slice(&sn);
        let tag = mac(key, 0, &proof_in);
        let mut msg = Vec::with_capacity(52);
        msg.extend_from_slice(b"SDC2");
        msg.extend_from_slice(&sn);
        msg.extend_from_slice(&tag);
        s.write_all(&msg).await?;
        let mut cproof = [0u8; 16];
        s.read_exact(&mut cproof).await?;
        let mut expect_in = proof_in.clone();
        expect_in.extend_from_slice(b"client");
        if mac(key, 1, &expect_in) != cproof {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "client carrier proof mismatch"));
        }
        Ok(())
    } else {
        getrandom::fill(&mut cn).map_err(|e| io::Error::other(e.to_string()))?;
        let mut msg = Vec::with_capacity(68);
        msg.extend_from_slice(b"SDC2");
        msg.extend_from_slice(my_id);
        msg.extend_from_slice(&cn);
        s.write_all(&msg).await?;
        let mut resp = [0u8; 52];
        s.read_exact(&mut resp).await?;
        if &resp[..4] != b"SDC2" { return Err(io::Error::new(io::ErrorKind::InvalidData, "bad carrier magic")); }
        sn.copy_from_slice(&resp[4..36]);
        let stag: [u8; 16] = resp[36..52].try_into().unwrap();
        let mut proof_in = Vec::with_capacity(64);
        proof_in.extend_from_slice(&cn);
        proof_in.extend_from_slice(&sn);
        if mac(key, 0, &proof_in) != stag {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "server carrier proof mismatch"));
        }
        proof_in.extend_from_slice(b"client");
        let ctag = mac(key, 1, &proof_in);
        s.write_all(&ctag).await?;
        Ok(())
    }
}

/// TCP 认证帧通道：握手后每条消息 = `len(u32) + mac(16) + xor(payload)`。
pub struct TcpFrameIo {
    stream: tokio::net::TcpStream,
    key: [u8; 32],
    send_seq: u64,
    recv_seq: u64,
}

impl TcpFrameIo {
    pub async fn connect(addr: &str, shared_secret: &[u8]) -> io::Result<Self> {
        let mut stream = tokio::net::TcpStream::connect(addr).await?;
        let _ = stream.set_nodelay(true);
        let key = derive_key(shared_secret);
        handshake(&mut stream, &key, false).await?;
        Ok(Self { stream, key, send_seq: 1, recv_seq: 1 })
    }

    pub async fn accept(mut stream: tokio::net::TcpStream, shared_secret: &[u8]) -> io::Result<Self> {
        let _ = stream.set_nodelay(true);
        let key = derive_key(shared_secret);
        handshake(&mut stream, &key, true).await?;
        Ok(Self { stream, key, send_seq: 1, recv_seq: 1 })
    }

    /// 以本节点 Ed25519 身份连接对端 TCP carrier（对端地址来自 gossip 地址交换）。
    pub async fn connect_node(addr: &str, my_seed: &[u8; 32], peer_id: &str) -> io::Result<Self> {
        let mut stream = tokio::net::TcpStream::connect(addr).await?;
        let _ = stream.set_nodelay(true);
        let key = pair_key_from_ids(my_seed, peer_id)?;
        let my_id = crate::identity::Identity::node_id_from_seed(my_seed)?;
        handshake_node(&mut stream, &key, &my_id, false).await?;
        Ok(Self { stream, key, send_seq: 1, recv_seq: 1 })
    }

    /// 服务端接受连接：从握手中读取对端节点 ID 并返回它，用于后续白名单/审计。
    pub async fn accept_node(mut stream: tokio::net::TcpStream, my_seed: &[u8; 32]) -> io::Result<(Self, String)> {
        let _ = stream.set_nodelay(true);
        let mut hello = [0u8; 68];
        // 先 peek 客户端 ID 以派生密钥：读取后由 handshake_node 重新消费会丢失，因此这里手工完成 server 分支
        stream.read_exact(&mut hello).await?;
        if &hello[..4] != b"SDC2" { return Err(io::Error::new(io::ErrorKind::InvalidData, "bad carrier magic")); }
        let peer_raw: [u8; 32] = hello[4..36].try_into().unwrap();
        let peer_id = crate::identity::hex_encode(&peer_raw);
        let key = pair_key_from_ids(my_seed, &peer_id)?;
        let mut sn = [0u8; 32];
        getrandom::fill(&mut sn).map_err(|e| io::Error::other(e.to_string()))?;
        let mut proof_in = Vec::with_capacity(64);
        proof_in.extend_from_slice(&hello[36..68]);
        proof_in.extend_from_slice(&sn);
        let tag = mac(&key, 0, &proof_in);
        let mut msg = Vec::with_capacity(52);
        msg.extend_from_slice(b"SDC2");
        msg.extend_from_slice(&sn);
        msg.extend_from_slice(&tag);
        stream.write_all(&msg).await?;
        let mut cproof = [0u8; 16];
        stream.read_exact(&mut cproof).await?;
        let mut expect_in = proof_in.clone();
        expect_in.extend_from_slice(b"client");
        if mac(&key, 1, &expect_in) != cproof {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "client carrier proof mismatch"));
        }
        Ok((Self { stream, key, send_seq: 1, recv_seq: 1 }, peer_id))
    }

    pub async fn send(&mut self, data: &[u8]) -> io::Result<()> {
        if data.len() > 16 * 1024 * 1024 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "carrier frame too large"));
        }
        let mut body = data.to_vec();
        xor_stream(&self.key, self.send_seq, &mut body);
        let tag = mac(&self.key, self.send_seq, &body);
        let mut out = Vec::with_capacity(4 + 16 + body.len());
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(&tag);
        out.extend_from_slice(&body);
        self.stream.write_all(&out).await?;
        self.send_seq = self.send_seq.wrapping_add(1);
        Ok(())
    }

    pub async fn recv(&mut self) -> io::Result<Vec<u8>> {
        let mut lenb = [0u8; 4];
        self.stream.read_exact(&mut lenb).await?;
        let len = u32::from_be_bytes(lenb) as usize;
        if len > 16 * 1024 * 1024 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "carrier frame too large"));
        }
        let mut tag = [0u8; 16];
        self.stream.read_exact(&mut tag).await?;
        let mut body = vec![0u8; len];
        self.stream.read_exact(&mut body).await?;
        let expect = mac(&self.key, self.recv_seq, &body);
        if expect.as_slice() != tag.as_slice() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "carrier frame mac mismatch"));
        }
        xor_stream(&self.key, self.recv_seq, &mut body);
        self.recv_seq = self.recv_seq.wrapping_add(1);
        Ok(body)
    }
}

/// 拆分后的读半：在独立任务中阻塞读帧，与写半并行。
pub struct TcpFrameReader {
    stream: tokio::net::tcp::OwnedReadHalf,
    key: [u8; 32],
    seq: u64,
}
/// 拆分后的写半。
pub struct TcpFrameWriter {
    stream: tokio::net::tcp::OwnedWriteHalf,
    key: [u8; 32],
    seq: u64,
}
impl TcpFrameIo {
    pub fn into_split(self) -> (TcpFrameReader, TcpFrameWriter) {
        let (r, w) = self.stream.into_split();
        (TcpFrameReader { stream: r, key: self.key, seq: self.recv_seq }, TcpFrameWriter { stream: w, key: self.key, seq: self.send_seq })
    }
}
impl TcpFrameReader {
    pub async fn recv(&mut self) -> io::Result<Vec<u8>> {
        let mut lenb = [0u8; 4];
        self.stream.read_exact(&mut lenb).await?;
        let len = u32::from_be_bytes(lenb) as usize;
        if len > 16 * 1024 * 1024 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "carrier frame too large"));
        }
        let mut tag = [0u8; 16];
        self.stream.read_exact(&mut tag).await?;
        let mut body = vec![0u8; len];
        self.stream.read_exact(&mut body).await?;
        let expect = mac(&self.key, self.seq, &body);
        if expect.as_slice() != tag.as_slice() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "carrier frame mac mismatch"));
        }
        xor_stream(&self.key, self.seq, &mut body);
        self.seq = self.seq.wrapping_add(1);
        Ok(body)
    }
}
impl TcpFrameWriter {
    pub async fn shutdown(&mut self) {
        let _ = self.stream.shutdown().await;
    }
    pub async fn send(&mut self, data: &[u8]) -> io::Result<()> {
        if data.len() > 16 * 1024 * 1024 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "carrier frame too large"));
        }
        let mut body = data.to_vec();
        xor_stream(&self.key, self.seq, &mut body);
        let tag = mac(&self.key, self.seq, &body);
        let mut out = Vec::with_capacity(20 + body.len());
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(&tag);
        out.extend_from_slice(&body);
        self.stream.write_all(&out).await?;
        self.seq = self.seq.wrapping_add(1);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// WebSocket / WSS 二进制帧
// ---------------------------------------------------------------------------

fn parse_ws_url(url: &str) -> Result<(bool, String, u16, String, String), String> {
    let (scheme, rest) = url.split_once("://").ok_or("URL 需以 ws:// 或 wss:// 开头")?;
    let tls = match scheme.to_ascii_lowercase().as_str() {
        "ws" => false,
        "wss" => true,
        _ => return Err(format!("不支持的 WebSocket 协议: {scheme}")),
    };
    let default_port = if tls { 443 } else { 80 };
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    let (host, port_s) = match hostport.rsplit_once(':') {
        Some((h, p)) if !h.contains(']') || h.ends_with(']') => (h, Some(p)),
        _ => (hostport, None),
    };
    let port = match port_s {
        Some(p) => p.parse::<u16>().map_err(|_| format!("非法端口: {p}"))?,
        None => default_port,
    };
    Ok((tls, host.to_string(), port, if path.is_empty() { "/".into() } else { path }, format!("{host}:{port}")))
}

/// 与 WebSocket 服务端完成 HTTP Upgrade 并返回可读写的流（TLS 或明文）。
#[derive(Debug)]
struct PinnedCertVerifier { fp: [u8; 32] }
impl rustls::client::danger::ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(&self, end_entity: &rustls::pki_types::CertificateDer<'_>, _intermediates: &[rustls::pki_types::CertificateDer<'_>], _server_name: &rustls::pki_types::ServerName<'_>, _ocsp: &[u8], _now: rustls::pki_types::UnixTime) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        use sha2::Digest;
        let got = sha2::Sha256::digest(end_entity.as_ref());
        if got.as_slice() == self.fp { Ok(rustls::client::danger::ServerCertVerified::assertion()) } else { Err(rustls::Error::General("carrier WSS 证书指纹不匹配".into())) }
    }
    fn verify_tls12_signature(&self, message: &[u8], cert: &rustls::pki_types::CertificateDer<'_>, dss: &rustls::DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &rustls::crypto::ring::default_provider().signature_verification_algorithms)
    }
    fn verify_tls13_signature(&self, message: &[u8], cert: &rustls::pki_types::CertificateDer<'_>, dss: &rustls::DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &rustls::crypto::ring::default_provider().signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider().signature_verification_algorithms.supported_schemes()
    }
}

async fn ws_upgrade(url: &str) -> Result<(Box<dyn AsyncReadWrite>, bool), String> {
    ws_upgrade_inner(url, None).await
}

async fn ws_upgrade_inner(url: &str, pinned_fp: Option<[u8; 32]>) -> Result<(Box<dyn AsyncReadWrite>, bool), String> {
    let (tls, host, port, path, host_header) = parse_ws_url(url)?;
    let tcp = tokio::time::timeout(Duration::from_secs(5), tokio::net::TcpStream::connect((host.as_str(), port)))
        .await.map_err(|_| "WebSocket TCP 连接超时".to_string())?
        .map_err(|e| format!("WebSocket TCP 连接失败: {e}"))?;
    let mut stream: Box<dyn AsyncReadWrite> = if tls {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let cfg = if let Some(fp) = pinned_fp {
            // 自签 WSS carrier：不依赖 CA，只信任 Gossip 身份通道交换得到的证书指纹
            rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions().map_err(|e| e.to_string())?
                .dangerous().with_custom_certificate_verifier(std::sync::Arc::new(PinnedCertVerifier { fp }))
                .with_no_client_auth()
        } else {
            rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth()
        };
        let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(cfg));
        let server_name = rustls::pki_types::ServerName::try_from(host.clone()).map_err(|e| format!("非法 TLS 主机名: {e}"))?;
        let tls_stream = connector.connect(server_name, tcp).await.map_err(|e| format!("TLS 握手失败: {e}"))?;
        Box::new(tls_stream)
    } else {
        Box::new(tcp)
    };
    let key = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, { let mut b=[0u8;16]; let _=getrandom::fill(&mut b); b });
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host_header}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n");
    stream.write_all(req.as_bytes()).await.map_err(|e| format!("发送 Upgrade 失败: {e}"))?;
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        stream.read_exact(&mut byte).await.map_err(|e| format!("读取 Upgrade 响应失败: {e}"))?;
        buf.push(byte[0]);
        if buf.len() >= 4 && &buf[buf.len() - 4..] == b"\r\n\r\n" { break; }
        if buf.len() > 8192 { return Err("Upgrade 响应过大".into()); }
    }
    let head = String::from_utf8_lossy(&buf);
    let first = head.lines().next().unwrap_or("");
    if !(first.starts_with("HTTP/1.1 101") || first.starts_with("HTTP/1.0 101")) {
        return Err(format!("WebSocket 非 101 响应: {}", first.chars().take(80).collect::<String>()));
    }
    Ok((stream, tls))
}

pub trait AsyncReadWrite: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncReadWrite for T {}

pub struct WsClient {
    stream: Box<dyn AsyncReadWrite>,
    masked: bool,
}

impl WsClient {
    pub async fn connect(url: &str) -> Result<Self, String> {
        // 服务端 / 客户端都按客户端掩码发送；服务端收到的帧按 RFC 要求必须带掩码。
        let (stream, tls) = ws_upgrade(url).await?;
        let _ = tls;
        Ok(Self { stream, masked: true })
    }

    pub async fn send_binary(&mut self, data: &[u8]) -> Result<(), String> {
        let mut hdr = Vec::with_capacity(14);
        hdr.push(0x82); // FIN + binary
        let mask_bit = if self.masked { 0x80 } else { 0 };
        let n = data.len();
        if n < 126 {
            hdr.push(mask_bit | (n as u8));
        } else if n <= 65535 {
            hdr.push(mask_bit | 126);
            hdr.extend_from_slice(&(n as u16).to_be_bytes());
        } else {
            hdr.push(mask_bit | 127);
            hdr.extend_from_slice(&(n as u64).to_be_bytes());
        }
        if self.masked {
            let mask = { let mut b=[0u8;4]; let _=getrandom::fill(&mut b); b };
            hdr.extend_from_slice(&mask);
            let mut body = data.to_vec();
            for (i, b) in body.iter_mut().enumerate() { *b ^= mask[i % 4]; }
            self.stream.write_all(&hdr).await.map_err(|e| e.to_string())?;
            self.stream.write_all(&body).await.map_err(|e| e.to_string())?;
        } else {
            self.stream.write_all(&hdr).await.map_err(|e| e.to_string())?;
            self.stream.write_all(data).await.map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub async fn recv_binary(&mut self) -> Result<Vec<u8>, String> {
        loop {
            let mut h = [0u8; 2];
            self.stream.read_exact(&mut h).await.map_err(|e| e.to_string())?;
            let opcode = h[0] & 0x0f;
            let masked = (h[1] & 0x80) != 0;
            let mut len = (h[1] & 0x7f) as u64;
            if len == 126 {
                let mut b = [0u8; 2];
                self.stream.read_exact(&mut b).await.map_err(|e| e.to_string())?;
                len = u16::from_be_bytes(b) as u64;
            } else if len == 127 {
                let mut b = [0u8; 8];
                self.stream.read_exact(&mut b).await.map_err(|e| e.to_string())?;
                len = u64::from_be_bytes(b);
            }
            if len > 16 * 1024 * 1024 { return Err("WebSocket 帧过大".into()); }
            let mask = if masked {
                let mut m = [0u8; 4];
                self.stream.read_exact(&mut m).await.map_err(|e| e.to_string())?;
                Some(m)
            } else { None };
            let mut body = vec![0u8; len as usize];
            self.stream.read_exact(&mut body).await.map_err(|e| e.to_string())?;
            if let Some(m) = mask {
                for (i, b) in body.iter_mut().enumerate() { *b ^= m[i % 4]; }
            }
            match opcode {
                0x2 | 0x0 => return Ok(body),
                0x1 => return Ok(body), // 文本帧也按字节返回
                0x8 => return Err("WebSocket 对端关闭".into()),
                0x9 => { // ping -> pong
                    let mut pong = vec![0x8a, 0x80];
                    let m = { let mut b=[0u8;4]; let _=getrandom::fill(&mut b); b };
                    pong.extend_from_slice(&m);
                    pong.push(0);
                    // 简化：不等待发送完成错误
                    let _ = self.stream.write_all(&pong).await;
                }
                _ => continue,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// KCP 风格可靠 UDP（seq / ACK / 超时重传）
// ---------------------------------------------------------------------------

const KCP_MAGIC: &[u8; 4] = b"SDKP";
const KCP_FLAG_DATA: u8 = 1;
const KCP_FLAG_ACK: u8 = 2;

pub(crate) fn kcp_packet(magic: u32, seq: u32, flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(13 + payload.len());
    out.extend_from_slice(KCP_MAGIC);
    out.extend_from_slice(&magic.to_be_bytes());
    out.extend_from_slice(&seq.to_be_bytes());
    out.push(flags);
    out.extend_from_slice(payload);
    out
}

pub(crate) fn kcp_parse(buf: &[u8]) -> Option<(u32, u32, u8, &[u8])> {
    if buf.len() < 13 || &buf[..4] != KCP_MAGIC { return None; }
    Some((u32::from_be_bytes(buf[4..8].try_into().ok()?), u32::from_be_bytes(buf[8..12].try_into().ok()?), buf[12], &buf[13..]))
}

/// 可靠 UDP 连接（单会话、单在途消息，带 ACK 与 5 次重传）。真实应用可多路复用多个 `KcpLink`。
pub struct KcpLink {
    sock: tokio::net::UdpSocket,
    session: u32,
    next_seq: u32,
}

impl KcpLink {
    pub async fn bind_connected(local: &str, remote: &str, session: u32) -> io::Result<Self> {
        let sock = tokio::net::UdpSocket::bind(local).await?;
        sock.connect(remote).await?;
        Ok(Self { sock, session, next_seq: 1 })
    }

    pub async fn send_reliable(&mut self, data: &[u8], retries: u32, timeout_ms: u64) -> io::Result<u32> {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        let pkt = kcp_packet(self.session, seq, KCP_FLAG_DATA, data);
        let mut buf = [0u8; 2048];
        for _ in 0..=retries.max(1) {
            self.sock.send(&pkt).await?;
            let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
            loop {
                let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remain.is_zero() { break; }
                match tokio::time::timeout(remain, self.sock.recv(&mut buf)).await {
                    Ok(Ok(n)) => {
                        if let Some((sess, aseq, flags, _)) = kcp_parse(&buf[..n]) {
                            if sess == self.session && flags & KCP_FLAG_ACK != 0 && aseq == seq {
                                return Ok(seq);
                            }
                        }
                    }
                    _ => break,
                }
            }
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "KCP 重传耗尽"))
    }

    pub async fn recv_reliable(&mut self, timeout_ms: u64) -> io::Result<(u32, Vec<u8>)> {
        let mut buf = vec![0u8; 2048];
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remain.is_zero() { return Err(io::Error::new(io::ErrorKind::TimedOut, "KCP 接收超时")); }
            let n = tokio::time::timeout(remain, self.sock.recv(&mut buf)).await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "KCP 接收超时"))??;
            if let Some((sess, seq, flags, payload)) = kcp_parse(&buf[..n]) {
                if sess != self.session { continue; }
                if flags & KCP_FLAG_DATA != 0 {
                    let ack = kcp_packet(self.session, seq, KCP_FLAG_ACK, &[]);
                    let _ = self.sock.send(&ack).await;
                    return Ok((seq, payload.to_vec()));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// WSS carrier：WebSocket over TLS 帧 + SDC2 身份握手 + 证书指纹固定
// ---------------------------------------------------------------------------

fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 { msg.push(0); }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 { w[i] = u32::from_be_bytes([chunk[i*4], chunk[i*4+1], chunk[i*4+2], chunk[i*4+3]]); }
        for i in 16..80 { w[i] = (w[i-3] ^ w[i-8] ^ w[i-14] ^ w[i-16]).rotate_left(1); }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for i in 0..80 {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let tmp = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(w[i]);
            e = d; d = c; c = b.rotate_left(30); b = a; a = tmp;
        }
        h[0] = h[0].wrapping_add(a); h[1] = h[1].wrapping_add(b); h[2] = h[2].wrapping_add(c); h[3] = h[3].wrapping_add(d); h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, v) in h.iter().enumerate() { out[i*4..i*4+4].copy_from_slice(&v.to_be_bytes()); }
    out
}

async fn ws_send_frame<S: AsyncWrite + Unpin>(stream: &mut S, masked: bool, data: &[u8]) -> io::Result<()> {
    let mut hdr = Vec::with_capacity(14);
    hdr.push(0x82);
    let mask_bit = if masked { 0x80 } else { 0 };
    let n = data.len();
    if n < 126 { hdr.push(mask_bit | (n as u8)); }
    else if n <= 65535 { hdr.push(mask_bit | 126); hdr.extend_from_slice(&(n as u16).to_be_bytes()); }
    else { hdr.push(mask_bit | 127); hdr.extend_from_slice(&(n as u64).to_be_bytes()); }
    if masked {
        let mut mask = [0u8; 4];
        let _ = getrandom::fill(&mut mask);
        hdr.extend_from_slice(&mask);
        let mut body = data.to_vec();
        for (i, b) in body.iter_mut().enumerate() { *b ^= mask[i % 4]; }
        stream.write_all(&hdr).await?;
        stream.write_all(&body).await?;
    } else {
        stream.write_all(&hdr).await?;
        stream.write_all(data).await?;
    }
    Ok(())
}

async fn ws_recv_frame<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S) -> io::Result<Vec<u8>> {
    loop {
        let mut h = [0u8; 2];
        stream.read_exact(&mut h).await?;
        let opcode = h[0] & 0x0f;
        let masked = (h[1] & 0x80) != 0;
        let mut len = (h[1] & 0x7f) as u64;
        if len == 126 { let mut b = [0u8; 2]; stream.read_exact(&mut b).await?; len = u16::from_be_bytes(b) as u64; }
        else if len == 127 { let mut b = [0u8; 8]; stream.read_exact(&mut b).await?; len = u64::from_be_bytes(b); }
        if len > 16 * 1024 * 1024 { return Err(io::Error::new(io::ErrorKind::InvalidData, "WebSocket 帧过大")); }
        let mask = if masked { let mut m = [0u8; 4]; stream.read_exact(&mut m).await?; Some(m) } else { None };
        let mut body = vec![0u8; len as usize];
        stream.read_exact(&mut body).await?;
        if let Some(m) = mask { for (i, b) in body.iter_mut().enumerate() { *b ^= m[i % 4]; } }
        match opcode {
            0x2 | 0x0 | 0x1 => return Ok(body),
            0x8 => return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "WebSocket 对端关闭")),
            0x9 => { let mut pong = vec![0x8a, 0x80]; let mut m = [0u8; 4]; let _ = getrandom::fill(&mut m); pong.extend_from_slice(&m); pong.push(0); let _ = stream.write_all(&pong).await; }
            _ => continue,
        }
    }
}

/// 在 WebSocket 二进制帧上运行 SDC2 身份握手 + 流加密帧的 WSS carrier。
pub struct WsCarrierIo {
    stream: Box<dyn AsyncReadWrite>,
    masked: bool,
    key: [u8; 32],
    send_seq: u64,
    recv_seq: u64,
}

impl WsCarrierIo {
    /// 客户端：TLS 证书指纹固定（来自 Gossip 交换）→ WebSocket Upgrade → SDC2 握手。
    pub async fn connect_pinned(url: &str, seed: &[u8; 32], peer_id: &str, fp: [u8; 32]) -> Result<Self, String> {
        let (mut stream, _) = ws_upgrade_inner(url, Some(fp)).await?;
        let key = pair_key_from_ids(seed, peer_id).map_err(|e| e.to_string())?;
        let my_id = crate::identity::Identity::node_id_from_seed(seed).map_err(|e| e.to_string())?;
        let mut cn = [0u8; 32];
        getrandom::fill(&mut cn).map_err(|e| e.to_string())?;
        let mut hello = Vec::with_capacity(68);
        hello.extend_from_slice(b"SDC2"); hello.extend_from_slice(&my_id); hello.extend_from_slice(&cn);
        ws_send_frame(&mut stream, true, &hello).await.map_err(|e| e.to_string())?;
        let resp = ws_recv_frame(&mut stream).await.map_err(|e| e.to_string())?;
        if resp.len() != 52 || &resp[..4] != b"SDC2" { return Err("WSS carrier 握手响应非法".into()); }
        let sn = &resp[4..36];
        let mut proof_in = Vec::with_capacity(64);
        proof_in.extend_from_slice(&cn); proof_in.extend_from_slice(sn);
        let stag: [u8; 16] = resp[36..52].try_into().unwrap();
        if mac(&key, 0, &proof_in) != stag { return Err("WSS carrier 服务端身份校验失败".into()); }
        proof_in.extend_from_slice(b"client");
        let ctag = mac(&key, 1, &proof_in);
        ws_send_frame(&mut stream, true, &ctag).await.map_err(|e| e.to_string())?;
        Ok(Self { stream, masked: true, key, send_seq: 1, recv_seq: 1 })
    }

    /// 服务端：已完成 TLS 的流 → 读 HTTP Upgrade → 回 101 → SDC2 握手，返回 (io, 对端节点 ID)。
    pub async fn accept_tls<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(mut tls: S, seed: &[u8; 32]) -> Result<(Self, String), String> {
        let mut buf = Vec::new();
        let mut b = [0u8; 1];
        loop {
            tls.read_exact(&mut b).await.map_err(|e| e.to_string())?;
            buf.push(b[0]);
            if buf.len() >= 4 && &buf[buf.len()-4..] == b"\r\n\r\n" { break; }
            if buf.len() > 16384 { return Err("WSS Upgrade 请求过大".into()); }
        }
        let head = String::from_utf8_lossy(&buf);
        let key_line = head.lines().find_map(|l| l.strip_prefix("Sec-WebSocket-Key:")).or_else(|| head.lines().find_map(|l| l.strip_prefix("sec-websocket-key:")))
            .map(|s| s.trim().to_string()).ok_or("WSS Upgrade 缺少 Sec-WebSocket-Key")?;
        if !head.lines().next().unwrap_or("").contains("GET /carrier") {
            return Err("WSS Upgrade 路径必须为 /carrier".into());
        }
        let mut accept_src = key_line.into_bytes();
        accept_src.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
        let accept = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, sha1_digest(&accept_src));
        let resp = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n");
        tls.write_all(resp.as_bytes()).await.map_err(|e| e.to_string())?;
        let hello = ws_recv_frame(&mut tls).await.map_err(|e| e.to_string())?;
        if hello.len() != 68 || &hello[..4] != b"SDC2" { return Err("WSS carrier hello 非法".into()); }
        let peer_id = crate::identity::hex_encode(&hello[4..36]);
        let key = pair_key_from_ids(seed, &peer_id).map_err(|e| e.to_string())?;
        let mut sn = [0u8; 32];
        getrandom::fill(&mut sn).map_err(|e| e.to_string())?;
        let mut proof_in = Vec::with_capacity(64);
        proof_in.extend_from_slice(&hello[36..68]); proof_in.extend_from_slice(&sn);
        let tag = mac(&key, 0, &proof_in);
        let mut msg = Vec::with_capacity(52);
        msg.extend_from_slice(b"SDC2"); msg.extend_from_slice(&sn); msg.extend_from_slice(&tag);
        ws_send_frame(&mut tls, false, &msg).await.map_err(|e| e.to_string())?;
        let cproof = ws_recv_frame(&mut tls).await.map_err(|e| e.to_string())?;
        proof_in.extend_from_slice(b"client");
        if cproof.len() != 16 || mac(&key, 1, &proof_in).as_slice() != cproof.as_slice() {
            return Err("WSS carrier 客户端身份校验失败".into());
        }
        Ok((Self { stream: Box::new(tls), masked: false, key, send_seq: 1, recv_seq: 1 }, peer_id))
    }

    pub async fn send(&mut self, data: &[u8]) -> Result<(), String> {
        if data.len() > 16 * 1024 * 1024 { return Err("WSS carrier 帧过大".into()); }
        let mut body = data.to_vec();
        xor_stream(&self.key, self.send_seq, &mut body);
        let tag = mac(&self.key, self.send_seq, &body);
        let mut out = Vec::with_capacity(16 + body.len());
        out.extend_from_slice(&tag); out.extend_from_slice(&body);
        ws_send_frame(&mut self.stream, self.masked, &out).await.map_err(|e| e.to_string())?;
        self.send_seq = self.send_seq.wrapping_add(1);
        Ok(())
    }

    pub async fn recv(&mut self) -> Result<Vec<u8>, String> {
        let mut out = ws_recv_frame(&mut self.stream).await.map_err(|e| e.to_string())?;
        if out.len() < 16 { return Err("WSS carrier 帧过短".into()); }
        let tag: [u8; 16] = out[..16].try_into().unwrap();
        let mut body = out.split_off(16);
        if mac(&self.key, self.recv_seq, &body) != tag { return Err("WSS carrier 帧 MAC 校验失败".into()); }
        xor_stream(&self.key, self.recv_seq, &mut body);
        self.recv_seq = self.recv_seq.wrapping_add(1);
        Ok(body)
    }
}

// ---------------------------------------------------------------------------
// KCP over 共享 UDP 套接字（支持 NAT 打洞后的连接与多路复用会话）
// ---------------------------------------------------------------------------

/// NAT 打洞探测包：`SDPU` + 发送方节点 ID（32 字节公钥）。
pub fn punch_packet(node_id_raw: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(36);
    v.extend_from_slice(b"SDPU");
    let mut id = [0u8; 32];
    let n = node_id_raw.len().min(32);
    id[..n].copy_from_slice(&node_id_raw[..n]);
    v.extend_from_slice(&id);
    v
}

pub fn parse_punch(buf: &[u8]) -> Option<[u8; 32]> {
    if buf.len() != 36 || &buf[..4] != b"SDPU" { return None; }
    let mut id = [0u8; 32];
    id.copy_from_slice(&buf[4..]);
    Some(id)
}

/// 单个 UDP 套接字上的 KCP 风格可靠会话：不要求 connect()，按 `remote` 过滤来源，
/// 因此一个套接字既能用于 NAT 打洞，也能继续承载后续数据（保持 NAT 映射不变）。
pub struct KcpConn {
    sock: Arc<tokio::net::UdpSocket>,
    remote: std::net::SocketAddr,
    session: u32,
    next_seq: u32,
    pending: std::collections::VecDeque<Vec<u8>>,
}

impl KcpConn {
    pub async fn bind(local: &str) -> io::Result<Arc<tokio::net::UdpSocket>> {
        Ok(Arc::new(tokio::net::UdpSocket::bind(local).await?))
    }

    pub fn new(sock: Arc<tokio::net::UdpSocket>, remote: std::net::SocketAddr, session: u32) -> Self {
        Self { sock, remote, session, next_seq: 1, pending: std::collections::VecDeque::new() }
    }

    pub fn session(&self) -> u32 { self.session }

    pub async fn send_reliable(&mut self, data: &[u8], retries: u32, timeout_ms: u64) -> io::Result<u32> {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        let pkt = kcp_packet(self.session, seq, KCP_FLAG_DATA, data);
        let mut buf = [0u8; 65535];
        for _ in 0..=retries.max(1) {
            self.sock.send_to(&pkt, self.remote).await?;
            let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
            loop {
                let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remain.is_zero() { break; }
                match tokio::time::timeout(remain, self.sock.recv_from(&mut buf)).await {
                    Ok(Ok((n, from))) => {
                        if from != self.remote { continue; }
                        if let Some((sess, aseq, flags, payload)) = kcp_parse(&buf[..n]) {
                            if sess != self.session { continue; }
                            if flags & KCP_FLAG_DATA != 0 {
                                let ack = kcp_packet(self.session, aseq, KCP_FLAG_ACK, &[]);
                                let _ = self.sock.send_to(&ack, self.remote).await;
                                self.pending.push_back(payload.to_vec());
                            } else if flags & KCP_FLAG_ACK != 0 && aseq == seq {
                                return Ok(seq);
                            }
                        }
                    }
                    _ => break,
                }
            }
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "KCP 重传耗尽"))
    }

    pub async fn recv_reliable(&mut self, timeout_ms: u64) -> io::Result<(u32, Vec<u8>)> {
        if let Some(data) = self.pending.pop_front() {
            return Ok((0, data));
        }
        let mut buf = vec![0u8; 65535];
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remain.is_zero() { return Err(io::Error::new(io::ErrorKind::TimedOut, "KCP 接收超时")); }
            let (n, from) = tokio::time::timeout(remain, self.sock.recv_from(&mut buf)).await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "KCP 接收超时"))??;
            if from != self.remote { continue; }
            if let Some((sess, seq, flags, payload)) = kcp_parse(&buf[..n]) {
                if sess != self.session { continue; }
                if flags & KCP_FLAG_DATA != 0 {
                    let ack = kcp_packet(self.session, seq, KCP_FLAG_ACK, &[]);
                    let _ = self.sock.send_to(&ack, self.remote).await;
                    return Ok((seq, payload.to_vec()));
                }
            }
        }
    }
}

/// 对 `remote` 发起 NAT 打洞：连续发送 `SDPU` + 本节点 ID，等待同一套接字收到对端 `SDPU` 回包。
/// 成功后 NAT 映射已建立，可继续用同一个套接字发送 KCP 数据（`KcpConn::new`）。
pub async fn udp_punch(sock: &Arc<tokio::net::UdpSocket>, remote: std::net::SocketAddr, my_id_raw: &[u8], attempts: u32, timeout_ms: u64) -> io::Result<bool> {
    let pkt = punch_packet(my_id_raw);
    let mut buf = [0u8; 512];
    for _ in 0..attempts.max(1) {
        let _ = sock.send_to(&pkt, remote).await;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remain.is_zero() { break; }
            match tokio::time::timeout(remain, sock.recv_from(&mut buf)).await {
                Ok(Ok((n, from))) => {
                    if from == remote && parse_punch(&buf[..n]).is_some() { return Ok(true); }
                }
                _ => break,
            }
        }
    }
    Ok(false)
}

// ---------------------------------------------------------------------------
// ICMP Echo 载荷（小报文）
// ---------------------------------------------------------------------------

/// 用系统 ping 的 pattern 参数发送 ICMP Echo 载荷（macOS/Linux `-p`，Windows 不支持）。
/// `ping -p` 最多 16 字节，因此只适合发现/唤醒/小控制报文，不适合批量数据。
pub async fn icmp_echo_payload(host: &str, payload: &[u8], timeout_ms: u64) -> Result<Vec<u8>, String> {
    if payload.is_empty() || payload.len() > 16 {
        return Err("ICMP 载荷长度需为 1~16 字节（受系统 ping -p 限制）".into());
    }
    #[cfg(target_os = "macos")]
    let args: Vec<String> = vec!["-c".into(), "1".into(), "-W".into(), format!("{timeout_ms}"), "-p".into(), payload.iter().map(|b| format!("{b:02x}")).collect::<String>(), host.to_string()];
    #[cfg(target_os = "linux")]
    let args: Vec<String> = vec!["-c".into(), "1".into(), "-W".into(), format!("{}", (timeout_ms / 1000).max(1)), "-p".into(), payload.iter().map(|b| format!("{b:02x}")).collect::<String>(), host.to_string()];
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (host, payload, timeout_ms);
        return Err("当前平台不支持 ping -p ICMP 载荷".into());
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let out = tokio::process::Command::new("ping").args(&args).output().await.map_err(|e| format!("无法执行 ping: {e}"))?;
        if !out.status.success() {
            return Err(format!("ping 失败（exit {}）：{}", out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stderr).trim()));
        }
        Ok(payload.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tcp_carrier_roundtrip_and_tamper_reject() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let mut io = TcpFrameIo::accept(s, b"unit-test-secret").await.unwrap();
            let msg = io.recv().await.unwrap();
            assert_eq!(msg, b"hello-carrier");
            io.send(b"echo:ok").await.unwrap();
        });
        let mut c = TcpFrameIo::connect(&addr, b"unit-test-secret").await.unwrap();
        c.send(b"hello-carrier").await.unwrap();
        assert_eq!(c.recv().await.unwrap(), b"echo:ok");
        server.await.unwrap();
        // 错误密钥必须握手失败
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap().to_string();
        let srv2 = tokio::spawn(async move {
            let (s, _) = listener2.accept().await.unwrap();
            let _ = TcpFrameIo::accept(s, b"right-key").await;
        });
        let bad = TcpFrameIo::connect(&addr2, b"wrong-key").await;
        assert!(bad.is_err());
        let _ = srv2.await;
    }

    #[tokio::test]
    async fn kcp_reliable_roundtrip() {
        let a = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let a_addr = a.local_addr().unwrap();
        let b = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b_addr = b.local_addr().unwrap();
        drop(a);
        drop(b);
        let mut link_a = KcpLink::bind_connected(&a_addr.to_string(), &b_addr.to_string(), 0x1234_5678).await.unwrap();
        let mut link_b = KcpLink::bind_connected(&b_addr.to_string(), &a_addr.to_string(), 0x1234_5678).await.unwrap();
        let task = tokio::spawn(async move {
            let (_, data) = link_b.recv_reliable(2000).await.unwrap();
            assert_eq!(data, b"kcp-payload");
        });
        let seq = link_a.send_reliable(b"kcp-payload", 5, 300).await.unwrap();
        assert_eq!(seq, 1);
        task.await.unwrap();
    }

    #[test]
    fn kcp_packet_roundtrip_and_ws_url() {
        let p = kcp_packet(9, 7, KCP_FLAG_DATA, b"abc");
        let (sess, seq, flags, payload) = kcp_parse(&p).unwrap();
        assert_eq!((sess, seq, flags, payload), (9, 7, KCP_FLAG_DATA, &b"abc"[..]));
        assert_eq!(parse_ws_url("ws://127.0.0.1:8080/ws").unwrap(), (false, "127.0.0.1".into(), 8080, "/ws".into(), "127.0.0.1:8080".into()));
        assert_eq!(parse_ws_url("wss://example.com/").unwrap().2, 443);
        let mut d = b"abcdef".to_vec();
        let key = derive_key(b"k");
        xor_stream(&key, 1, &mut d);
        xor_stream(&key, 1, &mut d);
        assert_eq!(d, b"abcdef");
    }

    #[tokio::test]
    async fn node_identity_tcp_carrier_roundtrip_and_tamper_reject() {
        let seed_a = [7u8; 32];
        let seed_b = [9u8; 32];
        let id_a = crate::identity::hex_encode(&crate::identity::Identity::node_id_from_seed(&seed_a).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let srv = tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let (mut io, peer) = TcpFrameIo::accept_node(s, &seed_b).await.unwrap();
            assert_eq!(peer, id_a);
            let msg = io.recv().await.unwrap();
            assert_eq!(msg, b"hello-carrier");
            io.send(b"pong").await.unwrap();
        });
        let id_b = crate::identity::hex_encode(&crate::identity::Identity::node_id_from_seed(&seed_b).unwrap());
        let mut cli = TcpFrameIo::connect_node(&addr, &seed_a, &id_b).await.unwrap();
        cli.send(b"hello-carrier").await.unwrap();
        assert_eq!(cli.recv().await.unwrap(), b"pong");
        srv.await.unwrap();

        // 用错误身份（seed 不匹配声称的 peer）必须握手失败
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap().to_string();
        let srv2 = tokio::spawn(async move {
            let (s, _) = listener2.accept().await.unwrap();
            let r = TcpFrameIo::accept_node(s, &seed_b).await;
            assert!(r.is_err());
        });
        let id_c = crate::identity::hex_encode(&crate::identity::Identity::node_id_from_seed(&[11u8; 32]).unwrap());
        let _ = TcpFrameIo::connect_node(&addr2, &seed_a, &id_c).await;
        let _ = srv2.await;
    }

    #[tokio::test]
    async fn udp_punch_then_kcp_conn_roundtrip() {
        let a = KcpConn::bind("127.0.0.1:0").await.unwrap();
        let b = KcpConn::bind("127.0.0.1:0").await.unwrap();
        let aa = a.local_addr().unwrap();
        let bb = b.local_addr().unwrap();
        let (ra, rb) = tokio::join!(
            udp_punch(&a, bb, &[1u8; 32], 5, 200),
            udp_punch(&b, aa, &[2u8; 32], 5, 200)
        );
        assert!(ra.unwrap(), "A 应收到对端打洞回包");
        assert!(rb.unwrap(), "B 应收到对端打洞回包");
        let mut ca = KcpConn::new(a, bb, 42);
        let mut cb = KcpConn::new(b, aa, 42);
        // 必须在同一个已打洞的套接字上继续传数据（NAT 映射保持不变）
        let srv = tokio::spawn(async move {
            let (_, data) = cb.recv_reliable(2000).await.unwrap();
            assert_eq!(data, b"punched-kcp");
            cb.send_reliable(b"ack-data", 3, 300).await.unwrap();
        });
        ca.send_reliable(b"punched-kcp", 3, 300).await.unwrap();
        let (_, echo) = ca.recv_reliable(2000).await.unwrap();
        assert_eq!(echo, b"ack-data");
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn wss_carrier_pinned_cert_roundtrip() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let seed_a = [21u8; 32];
        let seed_b = [22u8; 32];
        let id_a = crate::identity::hex_encode(&crate::identity::Identity::node_id_from_seed(&seed_a).unwrap());
        let id_b = crate::identity::hex_encode(&crate::identity::Identity::node_id_from_seed(&seed_b).unwrap());
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string(), "127.0.0.1".to_string()]).unwrap();
        let cert_der = ck.cert.der().clone();
        let key_der = rustls::pki_types::PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der());
        let fp_vec = { use sha2::Digest; sha2::Sha256::digest(cert_der.as_ref()).to_vec() };
        let fp: [u8; 32] = fp_vec.as_slice().try_into().unwrap();
        let cfg = rustls::ServerConfig::builder().with_no_client_auth().with_single_cert(vec![cert_der], key_der.into()).unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(cfg));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let tls = acceptor.accept(tcp).await.unwrap();
            let (mut io, peer) = WsCarrierIo::accept_tls(tls, &seed_b).await.unwrap();
            assert_eq!(peer, id_a);
            assert_eq!(io.recv().await.unwrap(), b"wss-hello");
            io.send(b"wss-pong").await.unwrap();
        });
        let url = format!("wss://127.0.0.1:{port}/carrier");
        let mut cli = WsCarrierIo::connect_pinned(&url, &seed_a, &id_b, fp).await.unwrap();
        cli.send(b"wss-hello").await.unwrap();
        assert_eq!(cli.recv().await.unwrap(), b"wss-pong");
        srv.await.unwrap();

        // 错误证书指纹必须 TLS 失败
        let mut bad_fp = fp;
        bad_fp[0] ^= 0xff;
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port2 = listener2.local_addr().unwrap().port();
        tokio::spawn(async move { let _ = listener2.accept().await; });
        let r = WsCarrierIo::connect_pinned(&format!("wss://127.0.0.1:{port2}/carrier"), &seed_a, &id_b, bad_fp).await;
        assert!(r.is_err());
    }
}
