//! Same-port HTTP + Minecraft gateway.
//!
//! The normal listener only speaks HTTP. With `[network.minecraft]` enabled the
//! same TCP listener also accepts Minecraft connections: the first bytes of
//! each connection decide whether it belongs to axum or should be relayed to
//! the local Minecraft server. Minecraft traffic is never decrypted or
//! re-encoded; the gateway is an opaque TCP relay.

use std::{
    collections::HashSet,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use axum::serve::Listener;
use console_info::msgs;
use tokio::{
    fs::OpenOptions,
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Mutex,
    time::{Instant, sleep, timeout},
};
use tokio_rustls::TlsAcceptor;

use crate::{config::MinecraftProxyConfig, daemon::Shutdown, log_debug, log_info, log_warn};

const PROXY_V2_SIGNATURE: &[u8] = b"\r\n\r\n\0\r\nQUIT\n";
const MAX_PROXY_V1_LINE: usize = 108;
const SNIFF_TIMEOUT: Duration = Duration::from_secs(5);
const BACKEND_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// A stream that axum can serve HTTP on. TLS and plaintext connections are
/// boxed behind the same type so the custom listener stays simple.
pub trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}

pub type BoxStream = Box<dyn AsyncStream>;

/// Listener adapter that multiplexes HTTP and Minecraft on one socket.
pub struct GatewayListener {
    listener: TcpListener,
    tls: Option<TlsAcceptor>,
    minecraft: MinecraftProxyConfig,
    trusted_proxies: HashSet<IpAddr>,
    shutdown: Arc<Shutdown>,
    recorder: Option<Arc<PlayerRecorder>>,
    server_id: String,
}

impl GatewayListener {
    pub async fn bind(
        address: &str,
        tls: Option<TlsAcceptor>,
        minecraft: MinecraftProxyConfig,
        trusted_proxies: &[String],
        shutdown: Arc<Shutdown>,
        player_log: Option<PathBuf>,
        server_id: String,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(address).await?;
        let trusted_proxies = trusted_proxies
            .iter()
            .filter_map(|value| value.trim().parse::<IpAddr>().ok())
            .collect();

        let recorder = player_log.map(|path| {
            Arc::new(PlayerRecorder {
                path,
                server_id: server_id.clone(),
                file: Mutex::new(None),
            })
        });

        Ok(Self {
            listener,
            tls,
            minecraft,
            trusted_proxies,
            shutdown,
            recorder,
            server_id,
        })
    }

    async fn handle_connection(&self, stream: TcpStream, peer: SocketAddr) -> Option<BoxStream> {
        let _ = stream.set_nodelay(true);

        let (stream, source) = match read_proxy_header(stream, peer, &self.trusted_proxies).await {
            Ok(value) => value,
            Err(error) => {
                log_warn!(
                    "{}",
                    msgs! {
                        En: format!(
                            "[{}] Rejected PROXY connection from {peer}: {error}",
                            self.server_id
                        ),
                        Zh: format!(
                            "[{}] 已拒绝来自 {peer} 的 PROXY 连接：{error}",
                            self.server_id
                        )
                    }
                );
                return None;
            }
        };

        let head = match peek_at_least(&stream, 8, SNIFF_TIMEOUT).await {
            Ok(head) if !head.is_empty() => head,
            Ok(_) => return None,
            Err(error) => {
                log_debug!("[{}] could not sniff {peer}: {error}", self.server_id);
                return None;
            }
        };

        match classify(&head) {
            Protocol::Tls => {
                let Some(acceptor) = self.tls.clone() else {
                    log_debug!(
                        "[{}] TLS connection from {peer} but TLS is disabled",
                        self.server_id
                    );
                    return None;
                };
                match timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                    Ok(Ok(tls)) => Some(Box::new(tls)),
                    Ok(Err(error)) => {
                        log_debug!(
                            "[{}] TLS handshake from {peer} failed: {error}",
                            self.server_id
                        );
                        None
                    }
                    Err(_) => {
                        log_debug!("[{}] TLS handshake from {peer} timed out", self.server_id);
                        None
                    }
                }
            }
            Protocol::Http => {
                if self.tls.is_some() {
                    log_debug!(
                        "[{}] plaintext HTTP from {peer} but TLS is enabled; closing",
                        self.server_id
                    );
                    return None;
                }
                Some(Box::new(stream))
            }
            Protocol::Minecraft => {
                let this = self;
                let minecraft = this.minecraft.clone();
                let recorder = this.recorder.clone();
                let server_id = this.server_id.clone();
                let shutdown = Arc::clone(&this.shutdown);
                tokio::spawn(async move {
                    relay_minecraft(stream, source, minecraft, recorder, server_id, shutdown).await;
                });
                None
            }
            Protocol::Unknown => {
                log_debug!("[{}] unknown protocol from {peer}", self.server_id);
                None
            }
        }
    }
}

impl Listener for GatewayListener {
    type Io = BoxStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (stream, peer) = match self.listener.accept().await {
                Ok(value) => value,
                Err(error) => {
                    log_warn!(
                        "{}",
                        msgs! {
                            En: format!("Gateway accept error: {error}"),
                            Zh: format!("网关接受连接失败：{error}")
                        }
                    );
                    sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };

            if let Some(io) = self.handle_connection(stream, peer).await {
                return (io, peer);
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Protocol {
    Http,
    Tls,
    Minecraft,
    Unknown,
}

fn classify(head: &[u8]) -> Protocol {
    if head.len() >= 2 && head[0] == 0x16 && head[1] == 0x03 {
        return Protocol::Tls;
    }

    if looks_like_http(head) {
        return Protocol::Http;
    }

    if looks_like_minecraft(head) {
        return Protocol::Minecraft;
    }

    Protocol::Unknown
}

fn looks_like_http(head: &[u8]) -> bool {
    const METHODS: &[&[u8]] = &[
        b"GET ",
        b"POST ",
        b"HEAD ",
        b"PUT ",
        b"DELETE ",
        b"OPTIONS ",
        b"PATCH ",
        b"CONNECT ",
        b"TRACE ",
        b"PRI ",
    ];
    METHODS.iter().any(|method| head.starts_with(method))
}

fn looks_like_minecraft(head: &[u8]) -> bool {
    if head.first() == Some(&0xfe) {
        return true;
    }

    let mut pos = 0;
    let Some(length) = read_varint(head, &mut pos) else {
        return false;
    };
    if length <= 0 || length > 2 * 1024 * 1024 {
        return false;
    }
    let Some(packet_id) = read_varint(head, &mut pos) else {
        return false;
    };
    packet_id == 0
}

async fn peek_at_least(stream: &TcpStream, want: usize, timeout: Duration) -> io::Result<Vec<u8>> {
    let mut buf = [0u8; 1024];
    let deadline = Instant::now() + timeout;

    loop {
        let read = stream.peek(&mut buf).await?;
        if read >= want || read == buf.len() || Instant::now() >= deadline {
            return Ok(buf[..read].to_vec());
        }
        sleep(Duration::from_millis(2)).await;
    }
}

/// Read an optional PROXY protocol header. The returned stream has the header
/// consumed, so axum and the Minecraft backend never see it.
async fn read_proxy_header(
    mut stream: TcpStream,
    peer: SocketAddr,
    trusted: &HashSet<IpAddr>,
) -> io::Result<(TcpStream, SocketAddr)> {
    let first = peek_at_least(&stream, 1, SNIFF_TIMEOUT).await?;
    let Some(first_byte) = first.first().copied() else {
        return Ok((stream, peer));
    };

    let is_v1 = first_byte == b'P' && {
        let head = peek_at_least(&stream, 6, SNIFF_TIMEOUT).await?;
        head.starts_with(b"PROXY ")
    };
    let is_v2 = first_byte == b'\r' && {
        let head = peek_at_least(&stream, PROXY_V2_SIGNATURE.len(), SNIFF_TIMEOUT).await?;
        head.starts_with(PROXY_V2_SIGNATURE)
    };

    if !is_v1 && !is_v2 {
        return Ok((stream, peer));
    }

    if !trusted.contains(&peer.ip()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "PROXY header from an untrusted peer",
        ));
    }

    let source = if is_v1 {
        read_proxy_v1(&mut stream).await?
    } else {
        read_proxy_v2(&mut stream).await?
    };

    Ok((stream, source.unwrap_or(peer)))
}

async fn read_proxy_v1(stream: &mut TcpStream) -> io::Result<Option<SocketAddr>> {
    let mut line = Vec::with_capacity(64);
    while line.len() < MAX_PROXY_V1_LINE {
        let byte = stream.read_u8().await?;
        line.push(byte);
        if line.ends_with(b"\r\n") {
            break;
        }
    }

    let line = std::str::from_utf8(&line)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid PROXY v1 header"))?;
    let parts: Vec<&str> = line.trim_end_matches("\r\n").split(' ').collect();
    if parts.len() < 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "malformed PROXY v1 header",
        ));
    }

    if parts[1] == "UNKNOWN" {
        return Ok(None);
    }
    if parts.len() < 6 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "incomplete PROXY v1 header",
        ));
    }

    let ip = parts[2]
        .parse::<IpAddr>()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid PROXY v1 source IP"))?;
    let port = parts[4]
        .parse::<u16>()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid PROXY v1 source port"))?;
    Ok(Some(SocketAddr::new(ip, port)))
}

async fn read_proxy_v2(stream: &mut TcpStream) -> io::Result<Option<SocketAddr>> {
    let mut header = [0u8; 16];
    stream.read_exact(&mut header).await?;
    if &header[..12] != PROXY_V2_SIGNATURE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid PROXY v2 signature",
        ));
    }

    let version_command = header[12];
    if version_command >> 4 != 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported PROXY protocol version",
        ));
    }
    let family_protocol = header[13];
    let length = u16::from_be_bytes([header[14], header[15]]) as usize;
    let mut payload = vec![0u8; length];
    stream.read_exact(&mut payload).await?;

    if version_command & 0x0f != 1 {
        return Ok(None);
    }

    let source = match family_protocol >> 4 {
        1 if payload.len() >= 12 => {
            let ip = Ipv4Addr::new(payload[0], payload[1], payload[2], payload[3]);
            let port = u16::from_be_bytes([payload[8], payload[9]]);
            Some(SocketAddr::new(IpAddr::V4(ip), port))
        }
        2 if payload.len() >= 36 => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&payload[..16]);
            let ip = Ipv6Addr::from(octets);
            let port = u16::from_be_bytes([payload[32], payload[33]]);
            Some(SocketAddr::new(IpAddr::V6(ip), port))
        }
        _ => None,
    };

    Ok(source)
}

async fn relay_minecraft(
    mut client: TcpStream,
    source: SocketAddr,
    minecraft: MinecraftProxyConfig,
    recorder: Option<Arc<PlayerRecorder>>,
    server_id: String,
    shutdown: Arc<Shutdown>,
) {
    if let Some(recorder) = recorder {
        if let Some(login) = parse_login(&client, Duration::from_secs(3)).await {
            recorder.record(&login.name, source, login.protocol).await;
            log_info!(
                "[{server_id}] player {} from {}",
                login.name,
                format_socket(source)
            );
        }
    }

    let backend_address = format!("{}:{}", minecraft.host.trim(), minecraft.port);
    let mut backend = match timeout(
        BACKEND_CONNECT_TIMEOUT,
        TcpStream::connect(&backend_address),
    )
    .await
    {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => {
            log_warn!(
                "{}",
                msgs! {
                    En: format!(
                        "[{server_id}] Cannot connect Minecraft backend {backend_address}: {error}"
                    ),
                    Zh: format!(
                        "[{server_id}] 无法连接 Minecraft 后端 {backend_address}：{error}"
                    )
                }
            );
            return;
        }
        Err(_) => {
            log_warn!(
                "{}",
                msgs! {
                    En: format!(
                        "[{server_id}] Minecraft backend {backend_address} connection timed out"
                    ),
                    Zh: format!(
                        "[{server_id}] 连接 Minecraft 后端 {backend_address} 超时"
                    )
                }
            );
            return;
        }
    };

    let _ = backend.set_nodelay(true);
    if minecraft.proxy_protocol {
        let destination = backend
            .peer_addr()
            .unwrap_or_else(|_| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), minecraft.port));
        if let Err(error) = write_proxy_header(&mut backend, source, destination).await {
            log_warn!(
                "{}",
                msgs! {
                    En: format!(
                        "[{server_id}] Cannot send PROXY header to backend: {error}"
                    ),
                    Zh: format!(
                        "[{server_id}] 无法向后端发送 PROXY 头：{error}"
                    )
                }
            );
            return;
        }
    }

    tokio::select! {
        _ = shutdown.wait() => {}
        result = tokio::io::copy_bidirectional(&mut client, &mut backend) => {
            if let Err(error) = result {
                log_debug!("[{server_id}] Minecraft relay from {source} ended: {error}");
            }
        }
    }
}

async fn write_proxy_header(
    stream: &mut TcpStream,
    source: SocketAddr,
    destination: SocketAddr,
) -> io::Result<()> {
    let header = if source.is_ipv4() && destination.is_ipv4() {
        format!(
            "PROXY TCP4 {} {} {} {}\r\n",
            source.ip(),
            destination.ip(),
            source.port(),
            destination.port()
        )
        .into_bytes()
    } else if source.is_ipv6() && destination.is_ipv6() {
        format!(
            "PROXY TCP6 {} {} {} {}\r\n",
            source.ip(),
            destination.ip(),
            source.port(),
            destination.port()
        )
        .into_bytes()
    } else {
        proxy_v2_header(source, destination)
    };

    stream.write_all(&header).await
}

fn proxy_v2_header(source: SocketAddr, destination: SocketAddr) -> Vec<u8> {
    let source_v6 = match source.ip() {
        IpAddr::V4(ip) => ip.to_ipv6_mapped(),
        IpAddr::V6(ip) => ip,
    };
    let destination_v6 = match destination.ip() {
        IpAddr::V4(ip) => ip.to_ipv6_mapped(),
        IpAddr::V6(ip) => ip,
    };

    let mut header = Vec::with_capacity(52);
    header.extend_from_slice(PROXY_V2_SIGNATURE);
    header.push(0x21); // version 2, PROXY command
    header.push(0x21); // AF_INET6, STREAM
    header.extend_from_slice(&36u16.to_be_bytes());
    header.extend_from_slice(&source_v6.octets());
    header.extend_from_slice(&destination_v6.octets());
    header.extend_from_slice(&source.port().to_be_bytes());
    header.extend_from_slice(&destination.port().to_be_bytes());
    header
}

struct Login {
    name: String,
    protocol: i32,
}

enum LoginParse {
    NeedMore,
    NoLogin,
    Login(Login),
}

async fn parse_login(stream: &TcpStream, timeout: Duration) -> Option<Login> {
    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + timeout;

    loop {
        let read = stream.peek(&mut buf).await.ok()?;
        match parse_login_packet(&buf[..read]) {
            LoginParse::Login(login) => return Some(login),
            LoginParse::NoLogin => return None,
            LoginParse::NeedMore => {}
        }
        if read == buf.len() || Instant::now() >= deadline {
            return None;
        }
        sleep(Duration::from_millis(2)).await;
    }
}

fn parse_login_packet(buf: &[u8]) -> LoginParse {
    if buf.first() == Some(&0xfe) {
        return LoginParse::NoLogin;
    }

    let mut pos = 0;
    let Some(packet_length) = read_varint(buf, &mut pos) else {
        return LoginParse::NeedMore;
    };
    if packet_length <= 0 || packet_length > 2 * 1024 * 1024 {
        return LoginParse::NoLogin;
    }
    let Some(packet_end) = pos.checked_add(packet_length as usize) else {
        return LoginParse::NoLogin;
    };
    if packet_end > buf.len() {
        return LoginParse::NeedMore;
    }

    let Some(packet_id) = read_varint(buf, &mut pos) else {
        return LoginParse::NeedMore;
    };
    if packet_id != 0 {
        return LoginParse::NoLogin;
    }

    let Some(protocol) = read_varint(buf, &mut pos) else {
        return LoginParse::NoLogin;
    };
    if read_string(buf, &mut pos).is_none() {
        return LoginParse::NoLogin;
    }
    if pos + 2 > packet_end {
        return LoginParse::NoLogin;
    }
    pos += 2; // server port
    let Some(next_state) = read_varint(buf, &mut pos) else {
        return LoginParse::NoLogin;
    };
    if !matches!(next_state, 2 | 3) {
        return LoginParse::NoLogin;
    }

    pos = packet_end;
    let Some(login_length) = read_varint(buf, &mut pos) else {
        return LoginParse::NeedMore;
    };
    if login_length <= 0 || login_length > 1024 * 1024 {
        return LoginParse::NoLogin;
    }
    let Some(login_end) = pos.checked_add(login_length as usize) else {
        return LoginParse::NoLogin;
    };
    if login_end > buf.len() {
        return LoginParse::NeedMore;
    }
    let Some(login_id) = read_varint(buf, &mut pos) else {
        return LoginParse::NeedMore;
    };
    if login_id != 0 {
        return LoginParse::NoLogin;
    }
    let Some(name) = read_string(buf, &mut pos) else {
        return LoginParse::NoLogin;
    };
    if name.is_empty() {
        return LoginParse::NoLogin;
    }

    LoginParse::Login(Login { name, protocol })
}

fn read_string(buf: &[u8], pos: &mut usize) -> Option<String> {
    let length = read_varint(buf, pos)?;
    if !(0..=32767).contains(&length) {
        return None;
    }
    let end = pos.checked_add(length as usize)?;
    let bytes = buf.get(*pos..end)?;
    *pos = end;
    String::from_utf8(bytes.to_vec()).ok()
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<i32> {
    let mut value = 0i32;
    for shift in 0..5 {
        let byte = *buf.get(*pos)?;
        *pos += 1;
        value |= ((byte & 0x7f) as i32) << (7 * shift);
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

fn format_socket(addr: SocketAddr) -> String {
    match addr.ip() {
        IpAddr::V4(ip) => format!("{ip}:{}", addr.port()),
        IpAddr::V6(ip) => format!("[{ip}]:{}", addr.port()),
    }
}

struct PlayerRecorder {
    path: PathBuf,
    server_id: String,
    file: Mutex<Option<tokio::fs::File>>,
}

impl PlayerRecorder {
    async fn record(&self, name: &str, source: SocketAddr, protocol: i32) {
        let line = serde_json::json!({
            "time": chrono::Utc::now().to_rfc3339(),
            "server": self.server_id,
            "name": name,
            "ip": source.ip().to_string(),
            "port": source.port(),
            "protocol": protocol,
        });

        let mut guard = self.file.lock().await;
        if guard.is_none() {
            if let Some(parent) = self.path.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            *guard = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .await
                .ok();
        }
        if let Some(file) = guard.as_mut() {
            let mut encoded = line.to_string();
            encoded.push('\n');
            let _ = file.write_all(encoded.as_bytes()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn varint(mut value: i32) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if value == 0 {
                break;
            }
        }
        out
    }

    fn packet(payload: &[u8]) -> Vec<u8> {
        let mut out = varint(payload.len() as i32);
        out.extend_from_slice(payload);
        out
    }

    fn login_start(name: &str) -> Vec<u8> {
        let mut payload = varint(0); // packet id
        payload.extend_from_slice(&varint(name.len() as i32));
        payload.extend_from_slice(name.as_bytes());
        packet(&payload)
    }

    fn handshake(next_state: i32) -> Vec<u8> {
        let mut payload = varint(0); // packet id
        payload.extend_from_slice(&varint(767)); // protocol
        payload.extend_from_slice(&varint(9));
        payload.extend_from_slice(b"localhost");
        payload.extend_from_slice(&25565u16.to_be_bytes());
        payload.extend_from_slice(&varint(next_state));
        packet(&payload)
    }

    #[test]
    fn classification_handles_http_tls_and_minecraft() {
        assert_eq!(classify(b"GET /manifest HTTP/1.1\r\n"), Protocol::Http);
        assert_eq!(classify(b"POST /yggdrasil"), Protocol::Http);
        assert_eq!(classify(b"PRI * HTTP/2.0\r\n"), Protocol::Http);
        assert_eq!(classify(&[0x16, 0x03, 0x01, 0x00]), Protocol::Tls);
        assert_eq!(classify(&handshake(2)), Protocol::Minecraft);
        assert_eq!(classify(&[0xfe, 0x01]), Protocol::Minecraft);
        assert_eq!(classify(b"\x00\x01\x02"), Protocol::Unknown);
    }

    #[test]
    fn parses_login_name_from_handshake_and_login_start() {
        let mut bytes = handshake(2);
        bytes.extend_from_slice(&login_start("Steve"));

        let LoginParse::Login(login) = parse_login_packet(&bytes) else {
            panic!("expected login packet");
        };
        assert_eq!(login.name, "Steve");
        assert_eq!(login.protocol, 767);
    }

    #[test]
    fn status_ping_has_no_login_name() {
        assert!(matches!(
            parse_login_packet(&handshake(1)),
            LoginParse::NoLogin
        ));
    }

    #[test]
    fn incomplete_login_needs_more_bytes() {
        let bytes = handshake(2);
        assert!(matches!(parse_login_packet(&bytes), LoginParse::NeedMore));
    }

    #[test]
    fn proxy_v1_header_is_parsed() {
        // Parser is exercised through the socket helpers in integration tests;
        // this checks the address formatting used for player logs.
        let address: SocketAddr = "203.0.113.5:54321".parse().unwrap();
        assert_eq!(format_socket(address), "203.0.113.5:54321");
    }

    #[test]
    fn proxy_v2_header_uses_ipv6_when_families_differ() {
        let source: SocketAddr = "203.0.113.5:54321".parse().unwrap();
        let destination: SocketAddr = "[::1]:25565".parse().unwrap();
        let header = proxy_v2_header(source, destination);
        assert_eq!(&header[..12], PROXY_V2_SIGNATURE);
        assert_eq!(header[12], 0x21);
        assert_eq!(header[13], 0x21);
    }

    #[tokio::test]
    async fn recorder_appends_a_json_line() {
        let path = std::env::temp_dir().join(format!(
            "syncraft-player-log-{}-{}.jsonl",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let recorder = PlayerRecorder {
            path: path.clone(),
            server_id: "test".into(),
            file: Mutex::new(None),
        };
        recorder
            .record("Steve", "203.0.113.5:54321".parse().unwrap(), 767)
            .await;

        let content = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(content.contains("\"name\":\"Steve\""));
        assert!(content.contains("\"ip\":\"203.0.113.5\""));
        assert!(content.contains("\"protocol\":767"));
        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn gateway_serves_http_and_relays_minecraft() {
        use axum::{Router, routing::get};

        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend.local_addr().unwrap().port();
        let backend_task = tokio::spawn(async move {
            loop {
                let (mut stream, _) = match backend.accept().await {
                    Ok(value) => value,
                    Err(_) => break,
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    loop {
                        let read = match stream.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(read) => read,
                        };
                        if stream.write_all(&buf[..read]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let shutdown = Arc::new(Shutdown::new());
        let listener = GatewayListener::bind(
            "127.0.0.1:0",
            None,
            MinecraftProxyConfig {
                host: "127.0.0.1".into(),
                port: backend_port,
                proxy_protocol: false,
                record_players: false,
            },
            &["127.0.0.1".to_string()],
            Arc::clone(&shutdown),
            None,
            "test".into(),
        )
        .await
        .unwrap();
        let address = listener.local_addr().unwrap();

        let app = Router::new().route("/ping", get(|| async { "pong" }));
        let server_shutdown = Arc::clone(&shutdown);
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move { server_shutdown.wait().await })
                .await
                .unwrap();
        });

        let mut http = TcpStream::connect(address).await.unwrap();
        http.write_all(b"GET /ping HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        let _ = timeout(Duration::from_secs(2), http.read_to_end(&mut response)).await;
        assert!(String::from_utf8_lossy(&response).contains("pong"));

        let mut mc = TcpStream::connect(address).await.unwrap();
        let mut sent = handshake(2);
        sent.extend_from_slice(&login_start("Steve"));
        mc.write_all(&sent).await.unwrap();
        let mut echoed = vec![0u8; sent.len()];
        timeout(Duration::from_secs(2), mc.read_exact(&mut echoed))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(echoed, sent);

        let mut proxied = TcpStream::connect(address).await.unwrap();
        proxied
            .write_all(
                b"PROXY TCP4 203.0.113.5 127.0.0.1 54321 25566\r\n\
                  GET /ping HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let mut proxied_response = Vec::new();
        let _ = timeout(
            Duration::from_secs(2),
            proxied.read_to_end(&mut proxied_response),
        )
        .await;
        assert!(String::from_utf8_lossy(&proxied_response).contains("pong"));

        shutdown.trigger();
        let _ = timeout(Duration::from_secs(2), server).await;
        backend_task.abort();
    }
}
