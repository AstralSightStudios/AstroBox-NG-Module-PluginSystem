//! Level 4 插件的原始 TCP / UDP 套接字实现（含 TLS-over-TCP 与 STARTTLS）。
//!
//! 所有套接字与监听器均由宿主创建并持有，插件只拿到句柄 `id`：
//!
//!  * 域名只解析一次并校验全部 IP 后再直连已校验的 `SocketAddr`，杜绝 DNS Rebinding；
//!  * 规范化 IPv4-mapped IPv6、NAT64、6to4、Teredo 等过渡地址后再分类，防止绕过内网隔离；
//!  * 权限由调用方（`crate::v4::host::socket`）按 `socket.tcp` / `socket.tcp.listen` /
//!    `socket.udp` / `socket.lan` 四档把关；本模块同时兜底端口与配额上限；
//!  * 接收支持拉取（零后台任务、零额外队列、天然内核背压）与推送（经 driver 事件通道、
//!    `on-event` 返回后才读下一块/下一包，严格保序并反压到内核缓冲）；
//!  * 生命周期绑在插件实例上，插件停止或热重载时 `close_all` 立即释放全部句柄与端口。

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use base64::Engine as _;
use rustls::pki_types::{CertificateDer, ServerName};
use serde_json::json;
use socket2::{Domain, Protocol, SockAddr, SockRef, Socket, TcpKeepalive, Type};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf, ReadHalf, WriteHalf};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::v4::bindings::astrobox::psys_host_v4::socket as bindings;

/// 每个插件允许同时存活的 TCP 连接上限（出站 + 服务端接入合计）。
pub(crate) const MAX_TCP_STREAMS: usize = 32;
/// 每个插件允许同时存活的 TCP 监听器上限。
pub(crate) const MAX_TCP_LISTENERS: usize = 8;
/// 每个插件允许同时存活的 UDP 套接字上限。
pub(crate) const MAX_UDP_SOCKETS: usize = 16;

/// 单次 TCP 写入 / 读取上限（4 MiB）。
pub(crate) const MAX_TCP_WRITE_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_TCP_READ_BYTES: usize = 4 * 1024 * 1024;
const MAX_TCP_PEEK_BYTES: usize = 64 * 1024;
const SINGLE_READ_ALLOC_CAP: usize = 256 * 1024;
const DEFAULT_PUSH_CHUNK_BYTES: usize = 16 * 1024;
const MAX_PUSH_CHUNK_BYTES: usize = 64 * 1024;

/// 单条 UDP 发送数据报上限（IPv4 UDP 理论最大载荷）。
pub(crate) const MAX_UDP_DATAGRAM_BYTES: usize = 65_507;
const UDP_RECV_BUF_BYTES: usize = 65_535;

const DEFAULT_CONNECT_TIMEOUT_MS: u32 = 15_000;
const MIN_TIMEOUT_MS: u32 = 100;
const MAX_TIMEOUT_MS: u32 = 120_000;
const DEFAULT_WRITE_TIMEOUT_MS: u32 = 30_000;
const DEFAULT_RESOLVE_TIMEOUT_MS: u32 = 10_000;
const MAX_RESOLVE_TIMEOUT_MS: u32 = 60_000;

const MIN_KEEPALIVE_TIME_MS: u64 = 5_000;
const MIN_KEEPALIVE_INTERVAL_MS: u64 = 1_000;
const DEFAULT_LISTEN_BACKLOG: u32 = 64;
const MAX_LISTEN_BACKLOG: u32 = 128;

const MAX_HOST_BYTES: usize = 255;
const MAX_EVENT_NAME_BYTES: usize = 256;
const MAX_DELIMITER_BYTES: usize = 256;
const MAX_ALPN_PROTOCOLS: usize = 16;
const MAX_ALPN_BYTES: usize = 255;
const MAX_CA_CERTS: usize = 32;
const MAX_CA_PEM_TOTAL_BYTES: usize = 256 * 1024;
const SHUTDOWN_TLS_TIMEOUT: Duration = Duration::from_secs(5);

/// 推送模式下送进 driver 的信封：driver 在插件 `on-event` 返回后触发 `done`，
/// 后台读/接收任务收到 `done` 才继续下一轮，确保同一句柄严格保序且具备背压。
pub(crate) struct SocketDispatch {
    pub(crate) message: String,
    pub(crate) done: oneshot::Sender<()>,
}

// ── IP 分类与安全校验 ────────────────────────────────────────────────

/// IP 地址的安全分级。所有出站与入站校验均基于规范化（`IpAddr::to_canonical`）后的地址。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IpScope {
    /// 未指定地址（0.0.0.0/8、::）或保留/丢弃地址：始终禁止作为出站目标。
    Forbidden,
    /// 回环、RFC1918 私网、CGNAT、链路本地、ULA、文档/测试网段等：需 `socket.lan`。
    LocalOrPrivate,
    /// 组播地址（224.0.0.0/4、ff00::/8）：仅 UDP 允许，且需 `socket.lan`。
    Multicast,
    /// 受限广播（255.255.255.255）：仅 UDP 允许，且需 `socket.lan` + `SO_BROADCAST`。
    Broadcast,
    /// 公网可路由单播地址。
    Public,
}

fn classify_v4(ip: Ipv4Addr) -> IpScope {
    let [a, b, c, d] = ip.octets();
    if a == 0 {
        // 0.0.0.0/8 ("this network" / unspecified)
        return IpScope::Forbidden;
    }
    if a == 255 && b == 255 && c == 255 && d == 255 {
        return IpScope::Broadcast;
    }
    if a >= 240 {
        // 240.0.0.0/4 Class E reserved
        return IpScope::Forbidden;
    }
    if (224..=239).contains(&a) {
        // 224.0.0.0/4 multicast
        return IpScope::Multicast;
    }
    if a == 127
        || a == 10
        || (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 198 && (18..=19).contains(&b))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
    {
        return IpScope::LocalOrPrivate;
    }
    IpScope::Public
}

fn classify_v6(ip: Ipv6Addr) -> IpScope {
    if ip.is_unspecified() {
        return IpScope::Forbidden;
    }
    if ip.is_loopback() {
        return IpScope::LocalOrPrivate;
    }
    if ip.is_multicast() {
        return IpScope::Multicast;
    }
    let segs = ip.segments();
    // 100::/64 Discard-Only (RFC 6666)
    if segs[0] == 0x0100 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0 {
        return IpScope::Forbidden;
    }
    // fc00::/7 Unique Local Address (ULA)
    if (segs[0] & 0xfe00) == 0xfc00 {
        return IpScope::LocalOrPrivate;
    }
    // fe80::/10 Link-local, fec0::/10 Deprecated site-local
    if (segs[0] & 0xffc0) == 0xfe80 || (segs[0] & 0xffc0) == 0xfec0 {
        return IpScope::LocalOrPrivate;
    }
    // 2001:db8::/32 Documentation
    if segs[0] == 0x2001 && segs[1] == 0x0db8 {
        return IpScope::LocalOrPrivate;
    }
    // ::ffff:0:0:0/96 IPv4-translated (RFC 2765)
    if segs[0] == 0 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0 && segs[4] == 0xffff && segs[5] == 0 {
        let embedded = Ipv4Addr::from(((segs[6] as u32) << 16) | (segs[7] as u32));
        return match classify_v4(embedded) {
            IpScope::Forbidden => IpScope::Forbidden,
            _ => IpScope::LocalOrPrivate,
        };
    }
    // 64:ff9b::/96 & 64:ff9b:1::/48 NAT64 —— 提取末尾 32 位 IPv4 校验
    if segs[0] == 0x0064 && segs[1] == 0xff9b {
        if segs[2] == 0 && segs[3] == 0 && segs[4] == 0 && segs[5] == 0 {
            let embedded = Ipv4Addr::from(((segs[6] as u32) << 16) | (segs[7] as u32));
            return match classify_v4(embedded) {
                IpScope::Public => IpScope::Public,
                IpScope::Forbidden => IpScope::Forbidden,
                _ => IpScope::LocalOrPrivate,
            };
        }
        if segs[2] == 0x0001 {
            return IpScope::LocalOrPrivate;
        }
    }
    // 2002::/16 6to4 —— bytes 2..6 为内嵌 IPv4
    if segs[0] == 0x2002 {
        let embedded = Ipv4Addr::from(((segs[1] as u32) << 16) | (segs[2] as u32));
        return match classify_v4(embedded) {
            IpScope::Public => IpScope::Public,
            IpScope::Forbidden => IpScope::Forbidden,
            _ => IpScope::LocalOrPrivate,
        };
    }
    // 2001::/32 Teredo —— 末 32 位按位取反为客户端 IPv4
    if segs[0] == 0x2001 && segs[1] == 0 {
        let raw = (((segs[6] as u32) << 16) | (segs[7] as u32)) ^ 0xffff_ffff;
        let embedded = Ipv4Addr::from(raw);
        return match classify_v4(embedded) {
            IpScope::Public => IpScope::Public,
            IpScope::Forbidden => IpScope::Forbidden,
            _ => IpScope::LocalOrPrivate,
        };
    }
    // 全局单播段 2000::/3 以外一律按非公网处理
    if (segs[0] & 0xe000) != 0x2000 {
        return IpScope::LocalOrPrivate;
    }
    IpScope::Public
}

pub(crate) fn classify_ip(ip: IpAddr) -> IpScope {
    match ip.to_canonical() {
        IpAddr::V4(v4) => classify_v4(v4),
        IpAddr::V6(v6) => classify_v6(v6),
    }
}

fn validate_bind_port(port: u16) -> Result<(), String> {
    if port != 0 && port < 1024 {
        return Err(format!(
            "binding privileged port {port} (< 1024) is not allowed; use 0 or >= 1024"
        ));
    }
    Ok(())
}

fn validate_host(host: &str) -> Result<String, String> {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return Err("host is empty".to_string());
    }
    if trimmed.len() > MAX_HOST_BYTES {
        return Err(format!("host is too long (at most {MAX_HOST_BYTES} bytes)"));
    }
    if trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("host contains invalid whitespace or control characters".to_string());
    }
    // 去掉方括号（允许插件传入 "[::1]" 或 "::1"）
    let cleaned = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if cleaned.is_empty() {
        return Err("host is empty".to_string());
    }
    Ok(cleaned.to_string())
}

fn validate_event_name(name: Option<String>) -> Result<Option<String>, String> {
    let cleaned = name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(ref s) = cleaned {
        if s.len() > MAX_EVENT_NAME_BYTES {
            return Err(format!(
                "event-name is too long (at most {MAX_EVENT_NAME_BYTES} bytes)"
            ));
        }
    }
    Ok(cleaned)
}

fn clamp_push_chunk_size(size: Option<u32>) -> usize {
    size.map(|s| (s as usize).clamp(1, MAX_PUSH_CHUNK_BYTES))
        .unwrap_or(DEFAULT_PUSH_CHUNK_BYTES)
}

fn clamp_timeout_ms(timeout_ms: Option<u32>, default_ms: u32) -> Duration {
    let ms = timeout_ms
        .unwrap_or(default_ms)
        .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
    Duration::from_millis(u64::from(ms))
}

fn matches_ip_version(ip: IpAddr, version: bindings::IpVersion) -> bool {
    match version {
        bindings::IpVersion::Any => true,
        bindings::IpVersion::V4 => ip.is_ipv4(),
        bindings::IpVersion::V6 => ip.is_ipv6(),
    }
}

fn to_binding_addr(addr: SocketAddr) -> bindings::SocketAddr {
    bindings::SocketAddr {
        ip: addr.ip().to_string(),
        port: addr.port(),
    }
}

fn addr_json(addr: SocketAddr) -> serde_json::Value {
    json!({
        "ip": addr.ip().to_string(),
        "port": addr.port(),
    })
}

fn tcp_info_json(info: &bindings::TcpInfo) -> serde_json::Value {
    json!({
        "id": info.id,
        "localAddr": { "ip": info.local_addr.ip, "port": info.local_addr.port },
        "peerAddr": { "ip": info.peer_addr.ip, "port": info.peer_addr.port },
        "tls": info.tls,
        "alpnProtocol": info.alpn_protocol,
        "pushMode": info.push_mode,
    })
}

// ── TLS 配置与自定义 PEM 解析 ───────────────────────────────────────

/// 解析一段或多段 PEM 编码的 X.509 证书（`-----BEGIN CERTIFICATE-----`）。
pub(crate) fn parse_pem_certificates(pem_list: &[String]) -> Result<Vec<CertificateDer<'static>>, String> {
    let mut total_bytes = 0usize;
    let mut certs = Vec::new();
    for pem in pem_list {
        total_bytes += pem.len();
        if total_bytes > MAX_CA_PEM_TOTAL_BYTES {
            return Err(format!(
                "ca-certs-pem exceeds total size limit ({MAX_CA_PEM_TOTAL_BYTES} bytes)"
            ));
        }
        let mut in_block = false;
        let mut b64 = String::new();
        let mut found_in_item = 0usize;
        for raw_line in pem.lines() {
            let line = raw_line.trim();
            if line == "-----BEGIN CERTIFICATE-----" {
                if in_block {
                    return Err("malformed PEM: nested BEGIN CERTIFICATE".to_string());
                }
                in_block = true;
                b64.clear();
            } else if line == "-----END CERTIFICATE-----" {
                if !in_block {
                    return Err("malformed PEM: unexpected END CERTIFICATE".to_string());
                }
                in_block = false;
                let der = base64::engine::general_purpose::STANDARD
                    .decode(b64.as_bytes())
                    .map_err(|err| format!("invalid base64 in PEM certificate: {err}"))?;
                if der.is_empty() {
                    return Err("empty certificate block in PEM".to_string());
                }
                certs.push(CertificateDer::from(der));
                found_in_item += 1;
                if certs.len() > MAX_CA_CERTS {
                    return Err(format!("too many CA certificates (at most {MAX_CA_CERTS})"));
                }
            } else if in_block {
                b64.push_str(line);
            }
        }
        if in_block {
            return Err("malformed PEM: missing END CERTIFICATE".to_string());
        }
        if found_in_item == 0 {
            return Err("ca-certs-pem entry contains no CERTIFICATE block".to_string());
        }
    }
    Ok(certs)
}

fn default_root_store() -> &'static rustls::RootCertStore {
    static ROOTS: OnceLock<rustls::RootCertStore> = OnceLock::new();
    ROOTS.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        roots
    })
}

pub(crate) struct ValidatedTls {
    pub(crate) server_name: ServerName<'static>,
    pub(crate) config: Arc<rustls::ClientConfig>,
}

pub(crate) fn validate_tls_options(
    options: &bindings::TlsOptions,
    fallback_host: Option<&str>,
) -> Result<ValidatedTls, String> {
    let raw_name = options
        .server_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(fallback_host)
        .ok_or_else(|| "tls server-name is required".to_string())?;
    let clean_name = validate_host(raw_name)?;
    let server_name = match clean_name.parse::<IpAddr>() {
        Ok(ip) => ServerName::from(ip),
        Err(_) => ServerName::try_from(clean_name.clone())
            .map_err(|_| format!("invalid TLS server-name {clean_name:?}"))?,
    };

    if options.alpn_protocols.len() > MAX_ALPN_PROTOCOLS {
        return Err(format!(
            "too many ALPN protocols (at most {MAX_ALPN_PROTOCOLS})"
        ));
    }
    let mut alpn = Vec::with_capacity(options.alpn_protocols.len());
    for proto in &options.alpn_protocols {
        if proto.is_empty() || proto.len() > MAX_ALPN_BYTES {
            return Err(format!(
                "invalid ALPN protocol {proto:?} (must be 1..={MAX_ALPN_BYTES} bytes)"
            ));
        }
        alpn.push(proto.as_bytes().to_vec());
    }

    let roots = if options.ca_certs_pem.is_empty() {
        default_root_store().clone()
    } else {
        let certs = parse_pem_certificates(&options.ca_certs_pem)?;
        let mut store = rustls::RootCertStore::empty();
        for cert in certs {
            store
                .add(cert)
                .map_err(|err| format!("invalid CA certificate: {err}"))?;
        }
        store
    };

    // Keep the ring provider to avoid pulling aws-lc-rs into mobile cross-compilation.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
    .with_safe_default_protocol_versions()
    .map_err(|err| format!("failed to configure TLS: {err}"))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    config.alpn_protocols = alpn;

    Ok(ValidatedTls {
        server_name,
        config: Arc::new(config),
    })
}

// ── 底层流包装（支持全双工 + 无锁调参 + 无损 STARTTLS） ────────────

#[derive(Clone)]
struct ArcTcpStream(Arc<TcpStream>);

impl AsyncRead for ArcTcpStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            match self.0.poll_read_ready(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Ready(Ok(())) => {}
            }
            let slice = buf.initialize_unfilled();
            match self.0.try_read(slice) {
                Ok(n) => {
                    buf.advance(n);
                    return Poll::Ready(Ok(()));
                }
                Err(ref err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                Err(err) => return Poll::Ready(Err(err)),
            }
        }
    }
}

impl AsyncWrite for ArcTcpStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        loop {
            match self.0.poll_write_ready(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Ready(Ok(())) => {}
            }
            match self.0.try_write(buf) {
                Ok(n) => return Poll::Ready(Ok(n)),
                Err(ref err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                Err(err) => return Poll::Ready(Err(err)),
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let sock = SockRef::from(&*self.0);
        match sock.shutdown(Shutdown::Write) {
            Ok(()) => Poll::Ready(Ok(())),
            Err(err) if err.kind() == io::ErrorKind::NotConnected => Poll::Ready(Ok(())),
            Err(err) => Poll::Ready(Err(err)),
        }
    }
}

/// 带前缀缓冲的 TCP 流：STARTTLS 升级时把拉取缓冲里已经读入的残留字节无损交还给 TLS 层。
struct PrefixedStream {
    prefix: Vec<u8>,
    offset: usize,
    inner: ArcTcpStream,
}

impl PrefixedStream {
    fn new(inner: ArcTcpStream, prefix: Vec<u8>) -> Self {
        Self {
            prefix,
            offset: 0,
            inner,
        }
    }
}

impl AsyncRead for PrefixedStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.offset < this.prefix.len() {
            let remaining = &this.prefix[this.offset..];
            let n = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..n]);
            this.offset += n;
            if this.offset == this.prefix.len() {
                this.prefix = Vec::new();
                this.offset = 0;
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for PrefixedStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

enum TcpReadHalf {
    Plain(ArcTcpStream),
    Tls(ReadHalf<TlsStream<PrefixedStream>>),
}

impl TcpReadHalf {
    async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            TcpReadHalf::Plain(stream) => stream.read(buf).await,
            TcpReadHalf::Tls(stream) => stream.read(buf).await,
        }
    }
}

enum TcpWriteHalf {
    Plain(ArcTcpStream),
    Tls(WriteHalf<TlsStream<PrefixedStream>>),
}

impl TcpWriteHalf {
    async fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        match self {
            TcpWriteHalf::Plain(stream) => stream.write_all(data).await,
            TcpWriteHalf::Tls(stream) => stream.write_all(data).await,
        }
    }

    async fn flush(&mut self) -> io::Result<()> {
        match self {
            TcpWriteHalf::Plain(stream) => stream.flush().await,
            TcpWriteHalf::Tls(stream) => stream.flush().await,
        }
    }

    async fn shutdown(&mut self) -> io::Result<()> {
        match self {
            TcpWriteHalf::Plain(stream) => stream.shutdown().await,
            TcpWriteHalf::Tls(stream) => stream.shutdown().await,
        }
    }
}

fn apply_keepalive(raw: &TcpStream, keepalive: Option<bindings::TcpKeepalive>) -> Result<(), String> {
    let sock = SockRef::from(raw);
    match keepalive {
        None => sock
            .set_keepalive(false)
            .map_err(|err| format!("failed to disable TCP keepalive: {err}")),
        Some(ka) => {
            let time = Duration::from_millis(ka.time_ms.max(MIN_KEEPALIVE_TIME_MS));
            let mut cfg = TcpKeepalive::new().with_time(time);
            if let Some(interval_ms) = ka.interval_ms {
                cfg = cfg.with_interval(Duration::from_millis(
                    interval_ms.max(MIN_KEEPALIVE_INTERVAL_MS),
                ));
            }
            sock.set_tcp_keepalive(&cfg)
                .map_err(|err| format!("failed to configure TCP keepalive: {err}"))
        }
    }
}

// ── 域名解析与目标校验结果 ──────────────────────────────────────────

#[derive(Debug, Clone)]
pub(crate) struct ResolvedTargets {
    pub(crate) public: Vec<SocketAddr>,
    pub(crate) local: Vec<SocketAddr>,
    pub(crate) multicast: Vec<SocketAddr>,
    pub(crate) broadcast: Vec<SocketAddr>,
}

impl ResolvedTargets {
    pub(crate) fn is_empty(&self) -> bool {
        self.public.is_empty()
            && self.local.is_empty()
            && self.multicast.is_empty()
            && self.broadcast.is_empty()
    }

    /// 供 TCP 连接使用：仅单播（public / local），不含组播与广播。
    pub(crate) fn tcp_candidates(&self, allow_lan: bool) -> Vec<SocketAddr> {
        let mut out = self.public.clone();
        if allow_lan {
            out.extend(self.local.iter().copied());
        }
        out
    }

    /// 供 UDP 使用：公网单播 +（若允许 LAN）私网/回环/组播/广播。
    pub(crate) fn udp_candidates(&self, allow_lan: bool) -> Vec<SocketAddr> {
        let mut out = self.public.clone();
        if allow_lan {
            out.extend(self.local.iter().copied());
            out.extend(self.multicast.iter().copied());
            out.extend(self.broadcast.iter().copied());
        }
        out
    }

    pub(crate) fn has_non_public_tcp(&self) -> bool {
        !self.local.is_empty()
    }

    pub(crate) fn has_non_public_udp(&self) -> bool {
        !self.local.is_empty() || !self.multicast.is_empty() || !self.broadcast.is_empty()
    }
}

/// 仅解析一次域名，并将所有解析出的地址按安全分级归类。
/// 后续连接/发送必须直接使用返回的 `SocketAddr`，不得再次按域名解析（防 DNS Rebinding）。
pub(crate) async fn resolve_targets(
    host: &str,
    port: u16,
    ip_version: bindings::IpVersion,
    timeout: Duration,
    for_tcp: bool,
) -> Result<ResolvedTargets, String> {
    let clean_host = validate_host(host)?;

    let raw_addrs: Vec<SocketAddr> = if let Ok(ip) = clean_host.parse::<IpAddr>() {
        if !matches_ip_version(ip, ip_version) {
            return Err(format!(
                "IP address {ip} does not match requested ip-version"
            ));
        }
        vec![SocketAddr::new(ip, port)]
    } else {
        let lookup = tokio::net::lookup_host((clean_host.as_str(), port));
        let iter = match tokio::time::timeout(timeout, lookup).await {
            Ok(Ok(iter)) => iter,
            Ok(Err(err)) => return Err(format!("failed to resolve {clean_host:?}: {err}")),
            Err(_) => return Err(format!("DNS resolution for {clean_host:?} timed out")),
        };
        let mut seen = Vec::new();
        for addr in iter {
            if matches_ip_version(addr.ip(), ip_version) && !seen.contains(&addr) {
                seen.push(addr);
            }
        }
        if seen.is_empty() {
            return Err(format!(
                "no matching IP addresses resolved for {clean_host:?}"
            ));
        }
        seen
    };

    let mut targets = ResolvedTargets {
        public: Vec::new(),
        local: Vec::new(),
        multicast: Vec::new(),
        broadcast: Vec::new(),
    };
    let mut saw_forbidden = false;
    let mut saw_tcp_disallowed = false;

    for addr in raw_addrs {
        match classify_ip(addr.ip()) {
            IpScope::Forbidden => saw_forbidden = true,
            IpScope::Public => targets.public.push(addr),
            IpScope::LocalOrPrivate => targets.local.push(addr),
            IpScope::Multicast => {
                if for_tcp {
                    saw_tcp_disallowed = true;
                } else {
                    targets.multicast.push(addr);
                }
            }
            IpScope::Broadcast => {
                if for_tcp {
                    saw_tcp_disallowed = true;
                } else {
                    targets.broadcast.push(addr);
                }
            }
        }
    }

    if targets.is_empty() {
        if saw_tcp_disallowed {
            return Err("TCP cannot connect to multicast or broadcast addresses".to_string());
        }
        if saw_forbidden {
            return Err(format!(
                "connecting to unspecified or reserved address {clean_host:?} is forbidden"
            ));
        }
        return Err(format!("no usable address resolved for {clean_host:?}"));
    }

    Ok(targets)
}

// ── 校验后的连接 / 监听 / 绑定计划 ──────────────────────────────────

pub(crate) struct TcpConnectPlan {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) ip_version: bindings::IpVersion,
    pub(crate) timeout: Duration,
    pub(crate) tls: Option<ValidatedTls>,
    pub(crate) nodelay: bool,
    pub(crate) keepalive: Option<bindings::TcpKeepalive>,
    pub(crate) event_name: Option<String>,
    pub(crate) push_chunk_size: usize,
}

pub(crate) fn plan_tcp_connect(options: bindings::TcpConnectOptions) -> Result<TcpConnectPlan, String> {
    let host = validate_host(&options.host)?;
    if options.port == 0 {
        return Err("port 0 is not a valid TCP destination".to_string());
    }
    let tls = match options.tls {
        Some(ref tls_opts) => Some(validate_tls_options(tls_opts, Some(&host))?),
        None => None,
    };
    let event_name = validate_event_name(options.event_name)?;
    let push_chunk_size = clamp_push_chunk_size(options.push_chunk_size);
    let timeout = clamp_timeout_ms(options.timeout_ms, DEFAULT_CONNECT_TIMEOUT_MS);

    Ok(TcpConnectPlan {
        host,
        port: options.port,
        ip_version: options.ip_version,
        timeout,
        tls,
        nodelay: options.nodelay,
        keepalive: options.keepalive,
        event_name,
        push_chunk_size,
    })
}

pub(crate) struct TcpListenPlan {
    pub(crate) bind_addr: SocketAddr,
    pub(crate) bind_all_interfaces: bool,
    pub(crate) ipv6: bool,
    pub(crate) backlog: i32,
    pub(crate) event_name: Option<String>,
    pub(crate) connection_event_name: Option<String>,
    pub(crate) push_chunk_size: usize,
    pub(crate) nodelay: bool,
}

pub(crate) fn plan_tcp_listen(options: bindings::TcpListenOptions) -> Result<TcpListenPlan, String> {
    validate_bind_port(options.port)?;
    let event_name = validate_event_name(options.event_name)?;
    let connection_event_name = validate_event_name(options.connection_event_name)?;
    let push_chunk_size = clamp_push_chunk_size(options.push_chunk_size);
    let backlog = options
        .backlog
        .unwrap_or(DEFAULT_LISTEN_BACKLOG)
        .clamp(1, MAX_LISTEN_BACKLOG) as i32;
    let ip: IpAddr = match (options.ipv6, options.bind_all_interfaces) {
        (false, false) => IpAddr::V4(Ipv4Addr::LOCALHOST),
        (false, true) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        (true, false) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        (true, true) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    };
    Ok(TcpListenPlan {
        bind_addr: SocketAddr::new(ip, options.port),
        bind_all_interfaces: options.bind_all_interfaces,
        ipv6: options.ipv6,
        backlog,
        event_name,
        connection_event_name,
        push_chunk_size,
        nodelay: options.nodelay,
    })
}

pub(crate) struct UdpBindPlan {
    pub(crate) scope: bindings::UdpBindScope,
    pub(crate) bind_addr: SocketAddr,
    pub(crate) ipv6: bool,
    pub(crate) reuse_address: bool,
    pub(crate) event_name: Option<String>,
}

pub(crate) fn plan_udp_bind(options: bindings::UdpBindOptions) -> Result<UdpBindPlan, String> {
    match options.scope {
        bindings::UdpBindScope::PublicClient => {
            if options.port != 0 {
                return Err(
                    "udp public-client scope requires port 0 (ephemeral port); use loopback or all-interfaces for fixed ports"
                        .to_string(),
                );
            }
            if options.reuse_address {
                return Err("reuse-address is only allowed with all-interfaces scope".to_string());
            }
        }
        bindings::UdpBindScope::Loopback => {
            validate_bind_port(options.port)?;
            if options.reuse_address {
                return Err("reuse-address is only allowed with all-interfaces scope".to_string());
            }
        }
        bindings::UdpBindScope::AllInterfaces => {
            validate_bind_port(options.port)?;
        }
    }
    let event_name = validate_event_name(options.event_name)?;
    let ip: IpAddr = match (options.ipv6, options.scope) {
        (false, bindings::UdpBindScope::Loopback) => IpAddr::V4(Ipv4Addr::LOCALHOST),
        (false, bindings::UdpBindScope::PublicClient | bindings::UdpBindScope::AllInterfaces) => {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        }
        (true, bindings::UdpBindScope::Loopback) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        (true, bindings::UdpBindScope::PublicClient | bindings::UdpBindScope::AllInterfaces) => {
            IpAddr::V6(Ipv6Addr::UNSPECIFIED)
        }
    };
    Ok(UdpBindPlan {
        scope: options.scope,
        bind_addr: SocketAddr::new(ip, options.port),
        ipv6: options.ipv6,
        reuse_address: options.reuse_address,
        event_name,
    })
}

// ── 共享状态与推送投递 ──────────────────────────────────────────────

struct SocketShared {
    abandoned: watch::Sender<bool>,
    finished: AtomicBool,
}

impl SocketShared {
    fn new() -> Self {
        let (abandoned, _) = watch::channel(false);
        Self {
            abandoned,
            finished: AtomicBool::new(false),
        }
    }

    fn abandon(&self) {
        self.abandoned.send_replace(true);
    }

    fn is_abandoned(&self) -> bool {
        *self.abandoned.borrow()
    }
}

async fn deliver_push(
    tx: &mpsc::UnboundedSender<SocketDispatch>,
    event_name: &str,
    payload: serde_json::Value,
) -> bool {
    let message = crate::api::host::event::host_plugin_message(event_name, &payload.to_string());
    let (done_tx, done_rx) = oneshot::channel();
    if tx
        .send(SocketDispatch {
            message,
            done: done_tx,
        })
        .is_err()
    {
        return false;
    }
    done_rx.await.is_ok()
}

// ── TCP 连接条目 ────────────────────────────────────────────────────

struct PullReader {
    half: TcpReadHalf,
    /// 残留缓冲：供 read-exact / read-until / peek 做到超时不丢字节。
    buf: Vec<u8>,
    eof: bool,
}

enum TcpReadState {
    Pull(PullReader),
    Push,
}

struct TcpMeta {
    tls: bool,
    alpn_protocol: Option<String>,
    push_mode: bool,
}

struct TcpEntry {
    id: u32,
    raw: Arc<TcpStream>,
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
    connect_host: Option<String>,
    meta: StdMutex<TcpMeta>,
    reader: Arc<Mutex<TcpReadState>>,
    writer: Arc<Mutex<Option<TcpWriteHalf>>>,
    shared: Arc<SocketShared>,
    push_task: StdMutex<Option<JoinHandle<()>>>,
}

impl TcpEntry {
    fn info(&self) -> bindings::TcpInfo {
        let meta = self.meta.lock().unwrap_or_else(|p| p.into_inner());
        bindings::TcpInfo {
            id: self.id,
            local_addr: to_binding_addr(self.local_addr),
            peer_addr: to_binding_addr(self.peer_addr),
            tls: meta.tls,
            alpn_protocol: meta.alpn_protocol.clone(),
            push_mode: meta.push_mode,
        }
    }

    fn take_push_task(&self) -> Option<JoinHandle<()>> {
        self.push_task
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }
}

// ── TCP 监听器条目 ──────────────────────────────────────────────────

enum ListenerMode {
    Pull(Mutex<TcpListener>),
    Push,
}

struct TcpListenerEntry {
    id: u32,
    local_addr: SocketAddr,
    bind_all_interfaces: bool,
    nodelay: bool,
    mode: ListenerMode,
    shared: Arc<SocketShared>,
    push_task: StdMutex<Option<JoinHandle<()>>>,
}

impl TcpListenerEntry {
    fn info(&self) -> bindings::TcpListenerInfo {
        bindings::TcpListenerInfo {
            id: self.id,
            local_addr: to_binding_addr(self.local_addr),
            bind_all_interfaces: self.bind_all_interfaces,
            push_mode: matches!(self.mode, ListenerMode::Push),
        }
    }

    fn take_push_task(&self) -> Option<JoinHandle<()>> {
        self.push_task
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }
}

// ── UDP 套接字条目 ──────────────────────────────────────────────────

struct UdpEntry {
    id: u32,
    socket: Arc<UdpSocket>,
    local_addr: SocketAddr,
    ipv6: bool,
    scope: bindings::UdpBindScope,
    push_mode: bool,
    /// 入站过滤开关：`PublicClient` 初始为 false（过滤非公网来源包），
    /// `Loopback` / `AllInterfaces` 或后续通过 `socket.lan` 授权后置为 true。
    inbound_lan_allowed: Arc<AtomicBool>,
    /// 出站 / 广播 / 组播 LAN 授权缓存：仅在 `AllInterfaces` 绑定或明确通过 `socket.lan`
    /// 校验后置为 true（`Loopback` 初始为 false，避免无 `socket.lan` 向本机守护进程发包）。
    outbound_lan_granted: AtomicBool,
    peer_addr: StdMutex<Option<SocketAddr>>,
    recv_lock: Mutex<()>,
    shared: Arc<SocketShared>,
    push_task: StdMutex<Option<JoinHandle<()>>>,
}

impl UdpEntry {
    fn info(&self) -> bindings::UdpInfo {
        let peer_addr = self
            .peer_addr
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .map(to_binding_addr);
        bindings::UdpInfo {
            id: self.id,
            local_addr: to_binding_addr(self.local_addr),
            peer_addr,
            scope: self.scope,
            push_mode: self.push_mode,
        }
    }

    fn take_push_task(&self) -> Option<JoinHandle<()>> {
        self.push_task
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }
}

// ── SocketRegistry ──────────────────────────────────────────────────

/// 一个插件名下所有的 TCP 连接、TCP 监听与 UDP 套接字。
#[derive(Default)]
pub(crate) struct SocketRegistry {
    tcp_streams: StdMutex<HashMap<u32, Arc<TcpEntry>>>,
    tcp_listeners: StdMutex<HashMap<u32, Arc<TcpListenerEntry>>>,
    udp_sockets: StdMutex<HashMap<u32, Arc<UdpEntry>>>,
    next_id: AtomicU32,
}

impl SocketRegistry {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn alloc_id(&self) -> u32 {
        loop {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
            if id != 0 {
                return id;
            }
        }
    }

    fn tcp_streams(&self) -> std::sync::MutexGuard<'_, HashMap<u32, Arc<TcpEntry>>> {
        self.tcp_streams.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn tcp_listeners(&self) -> std::sync::MutexGuard<'_, HashMap<u32, Arc<TcpListenerEntry>>> {
        self.tcp_listeners.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn udp_sockets(&self) -> std::sync::MutexGuard<'_, HashMap<u32, Arc<UdpEntry>>> {
        self.udp_sockets.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn get_tcp(&self, id: u32) -> Result<Arc<TcpEntry>, String> {
        self.tcp_streams()
            .get(&id)
            .cloned()
            .ok_or_else(|| format!("no such tcp socket: {id}"))
    }

    fn get_listener(&self, id: u32) -> Result<Arc<TcpListenerEntry>, String> {
        self.tcp_listeners()
            .get(&id)
            .cloned()
            .ok_or_else(|| format!("no such tcp listener: {id}"))
    }

    fn get_udp(&self, id: u32) -> Result<Arc<UdpEntry>, String> {
        self.udp_sockets()
            .get(&id)
            .cloned()
            .ok_or_else(|| format!("no such udp socket: {id}"))
    }

    /// 供调用方在尝试发送/连接前检查 UDP 套接字的地址族以及是否已获批出站 `socket.lan`。
    pub(crate) fn udp_socket_policy(&self, id: u32) -> Result<(bool, bool), String> {
        let entry = self.get_udp(id)?;
        Ok((
            entry.ipv6,
            entry.outbound_lan_granted.load(Ordering::Acquire),
        ))
    }

    pub(crate) fn mark_udp_lan_granted(&self, id: u32) {
        if let Ok(entry) = self.get_udp(id) {
            entry.outbound_lan_granted.store(true, Ordering::Release);
            entry.inbound_lan_allowed.store(true, Ordering::Release);
        }
    }

    // ── TCP 出站建连 ─────────────────────────────────────────────────

    pub(crate) async fn tcp_connect_resolved(
        self: &Arc<Self>,
        plugin_name: String,
        plan: TcpConnectPlan,
        candidates: Vec<SocketAddr>,
        push_tx: mpsc::UnboundedSender<SocketDispatch>,
    ) -> Result<bindings::TcpInfo, String> {
        if self.tcp_streams().len() >= MAX_TCP_STREAMS {
            return Err(format!(
                "too many tcp connections (at most {MAX_TCP_STREAMS})"
            ));
        }
        if candidates.is_empty() {
            return Err("no permitted target address to connect to".to_string());
        }

        let deadline = Instant::now() + plan.timeout;
        let mut last_err = None;
        let mut connected: Option<TcpStream> = None;

        for addr in candidates {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(format!(
                    "connecting to {}:{} timed out",
                    plan.host, plan.port
                ));
            };
            match tokio::time::timeout(remaining, TcpStream::connect(addr)).await {
                Ok(Ok(stream)) => {
                    connected = Some(stream);
                    break;
                }
                Ok(Err(err)) => {
                    last_err = Some(format!("failed to connect to {addr}: {err}"));
                }
                Err(_) => {
                    return Err(format!(
                        "connecting to {}:{} timed out",
                        plan.host, plan.port
                    ));
                }
            }
        }

        let stream = connected.ok_or_else(|| {
            last_err.unwrap_or_else(|| format!("failed to connect to {}:{}", plan.host, plan.port))
        })?;

        if plan.nodelay {
            let _ = stream.set_nodelay(true);
        }
        if let Some(ka) = plan.keepalive {
            apply_keepalive(&stream, Some(ka))?;
        }

        let local_addr = stream
            .local_addr()
            .map_err(|err| format!("failed to query local address: {err}"))?;
        let peer_addr = stream
            .peer_addr()
            .map_err(|err| format!("failed to query peer address: {err}"))?;

        let raw = Arc::new(stream);
        let (read_half, write_half, is_tls, alpn_protocol) = match plan.tls {
            Some(validated) => {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(format!("TLS handshake with {} timed out", plan.host));
                };
                let connector = TlsConnector::from(validated.config);
                let prefixed = PrefixedStream::new(ArcTcpStream(Arc::clone(&raw)), Vec::new());
                let tls_stream = match tokio::time::timeout(
                    remaining,
                    connector.connect(validated.server_name, prefixed),
                )
                .await
                {
                    Ok(Ok(s)) => s,
                    Ok(Err(err)) => {
                        return Err(format!("TLS handshake with {} failed: {err}", plan.host));
                    }
                    Err(_) => {
                        return Err(format!("TLS handshake with {} timed out", plan.host));
                    }
                };
                let alpn = tls_stream
                    .get_ref()
                    .1
                    .alpn_protocol()
                    .map(|p| String::from_utf8_lossy(p).into_owned());
                let (rh, wh) = tokio::io::split(tls_stream);
                (TcpReadHalf::Tls(rh), TcpWriteHalf::Tls(wh), true, alpn)
            }
            None => (
                TcpReadHalf::Plain(ArcTcpStream(Arc::clone(&raw))),
                TcpWriteHalf::Plain(ArcTcpStream(Arc::clone(&raw))),
                false,
                None,
            ),
        };

        let info = self.register_tcp_stream(
            plugin_name,
            raw,
            local_addr,
            peer_addr,
            Some(plan.host),
            read_half,
            write_half,
            is_tls,
            alpn_protocol,
            plan.event_name,
            plan.push_chunk_size,
            push_tx,
        )?;

        Ok(info)
    }

    #[allow(clippy::too_many_arguments)]
    fn register_tcp_stream(
        self: &Arc<Self>,
        plugin_name: String,
        raw: Arc<TcpStream>,
        local_addr: SocketAddr,
        peer_addr: SocketAddr,
        connect_host: Option<String>,
        read_half: TcpReadHalf,
        write_half: TcpWriteHalf,
        is_tls: bool,
        alpn_protocol: Option<String>,
        event_name: Option<String>,
        push_chunk_size: usize,
        push_tx: mpsc::UnboundedSender<SocketDispatch>,
    ) -> Result<bindings::TcpInfo, String> {
        let id = self.alloc_id();
        let shared = Arc::new(SocketShared::new());
        let writer = Arc::new(Mutex::new(Some(write_half)));
        let push_mode = event_name.is_some();

        let (reader_state, start_tx, push_handle) = match event_name {
            Some(event_name) => {
                let (start_tx, start_rx) = oneshot::channel();
                let handle = tokio::spawn(run_tcp_push_reader(
                    id,
                    plugin_name.clone(),
                    Arc::downgrade(self),
                    Arc::clone(&shared),
                    Arc::clone(&writer),
                    read_half,
                    Vec::new(),
                    event_name,
                    push_chunk_size,
                    push_tx,
                    start_rx,
                ));
                (TcpReadState::Push, Some(start_tx), Some(handle))
            }
            None => (
                TcpReadState::Pull(PullReader {
                    half: read_half,
                    buf: Vec::new(),
                    eof: false,
                }),
                None,
                None,
            ),
        };

        let entry = Arc::new(TcpEntry {
            id,
            raw,
            local_addr,
            peer_addr,
            connect_host,
            meta: StdMutex::new(TcpMeta {
                tls: is_tls,
                alpn_protocol,
                push_mode,
            }),
            reader: Arc::new(Mutex::new(reader_state)),
            writer,
            shared,
            push_task: StdMutex::new(push_handle),
        });

        {
            let mut streams = self.tcp_streams();
            if streams.len() >= MAX_TCP_STREAMS {
                drop(streams);
                entry.shared.abandon();
                if let Some(handle) = entry.take_push_task() {
                    handle.abort();
                }
                return Err(format!(
                    "too many tcp connections (at most {MAX_TCP_STREAMS})"
                ));
            }
            streams.insert(id, Arc::clone(&entry));
        }

        if let Some(tx) = start_tx {
            let _ = tx.send(());
        }

        log::info!(
            "[plugin:{plugin_name}] tcp {id} ready ({local_addr} <-> {peer_addr}, tls={is_tls}, push={push_mode})"
        );
        Ok(entry.info())
    }

    // ── TCP 读写 / 升级 / 选项 / 关闭 ────────────────────────────────

    pub(crate) async fn tcp_write(
        &self,
        id: u32,
        data: Vec<u8>,
        timeout_ms: Option<u32>,
    ) -> Result<u32, String> {
        if data.len() > MAX_TCP_WRITE_BYTES {
            return Err(format!(
                "write payload too large (at most {MAX_TCP_WRITE_BYTES} bytes)"
            ));
        }
        let entry = self.get_tcp(id)?;
        if entry.shared.finished.load(Ordering::Acquire) || entry.shared.is_abandoned() {
            return Err("tcp socket closed".to_string());
        }
        if data.is_empty() {
            return Ok(0);
        }
        let timeout = clamp_timeout_ms(timeout_ms, DEFAULT_WRITE_TIMEOUT_MS);
        let mut abandoned = entry.shared.abandoned.subscribe();
        let len = data.len() as u32;

        let write_fut = async {
            let mut guard = entry.writer.lock().await;
            if *abandoned.borrow_and_update() {
                return Err("tcp socket closed".to_string());
            }
            let Some(writer) = guard.as_mut() else {
                return Err("tcp socket closed".to_string());
            };
            tokio::select! {
                res = writer.write_all(&data) => res.map(|()| len).map_err(|err| format!("tcp write failed: {err}")),
                _ = abandoned.changed() => Err("tcp socket closed".to_string()),
            }
        };

        match tokio::time::timeout(timeout, write_fut).await {
            Ok(result) => result,
            Err(_) => Err("tcp write timed out".to_string()),
        }
    }

    pub(crate) async fn tcp_flush(&self, id: u32, timeout_ms: Option<u32>) -> Result<(), String> {
        let entry = self.get_tcp(id)?;
        if entry.shared.finished.load(Ordering::Acquire) || entry.shared.is_abandoned() {
            return Err("tcp socket closed".to_string());
        }
        let timeout = clamp_timeout_ms(timeout_ms, DEFAULT_WRITE_TIMEOUT_MS);
        let mut abandoned = entry.shared.abandoned.subscribe();

        let flush_fut = async {
            let mut guard = entry.writer.lock().await;
            if *abandoned.borrow_and_update() {
                return Err("tcp socket closed".to_string());
            }
            let Some(writer) = guard.as_mut() else {
                return Err("tcp socket closed".to_string());
            };
            tokio::select! {
                res = writer.flush() => res.map_err(|err| format!("tcp flush failed: {err}")),
                _ = abandoned.changed() => Err("tcp socket closed".to_string()),
            }
        };

        match tokio::time::timeout(timeout, flush_fut).await {
            Ok(result) => result,
            Err(_) => Err("tcp flush timed out".to_string()),
        }
    }

    pub(crate) async fn tcp_read(
        &self,
        id: u32,
        max_bytes: u32,
        timeout_ms: Option<u64>,
    ) -> Result<Option<bindings::TcpReadResult>, String> {
        let max_bytes = max_bytes as usize;
        if max_bytes == 0 || max_bytes > MAX_TCP_READ_BYTES {
            return Err(format!(
                "max-bytes must be between 1 and {MAX_TCP_READ_BYTES}"
            ));
        }
        let entry = self.get_tcp(id)?;
        let mut abandoned = entry.shared.abandoned.subscribe();
        let mut guard = entry.reader.lock().await;
        if *abandoned.borrow_and_update() {
            return Err("tcp socket closed".to_string());
        }
        let TcpReadState::Pull(pull) = &mut *guard else {
            return Err(
                "this tcp socket delivers data as plugin events; tcp-read is unavailable"
                    .to_string(),
            );
        };

        if !pull.buf.is_empty() {
            let take = pull.buf.len().min(max_bytes);
            let data: Vec<u8> = pull.buf.drain(..take).collect();
            return Ok(Some(bindings::TcpReadResult { data, eof: false }));
        }
        if pull.eof {
            return Ok(Some(bindings::TcpReadResult {
                data: Vec::new(),
                eof: true,
            }));
        }

        let mut tmp = vec![0u8; max_bytes.min(SINGLE_READ_ALLOC_CAP)];
        let read_fut = async {
            tokio::select! {
                res = pull.half.read(&mut tmp) => res.map_err(|err| format!("tcp read failed: {err}")),
                _ = abandoned.changed() => Err("tcp socket closed".to_string()),
            }
        };
        let n = match timeout_ms {
            Some(ms) => match tokio::time::timeout(Duration::from_millis(ms), read_fut).await {
                Ok(res) => res?,
                Err(_) => return Ok(None),
            },
            None => read_fut.await?,
        };
        if n == 0 {
            pull.eof = true;
            Ok(Some(bindings::TcpReadResult {
                data: Vec::new(),
                eof: true,
            }))
        } else {
            tmp.truncate(n);
            Ok(Some(bindings::TcpReadResult {
                data: tmp,
                eof: false,
            }))
        }
    }

    pub(crate) async fn tcp_read_exact(
        &self,
        id: u32,
        exact_bytes: u32,
        timeout_ms: Option<u64>,
    ) -> Result<Option<bindings::TcpReadResult>, String> {
        let exact_bytes = exact_bytes as usize;
        if exact_bytes == 0 || exact_bytes > MAX_TCP_READ_BYTES {
            return Err(format!(
                "exact-bytes must be between 1 and {MAX_TCP_READ_BYTES}"
            ));
        }
        let entry = self.get_tcp(id)?;
        let mut abandoned = entry.shared.abandoned.subscribe();
        let mut guard = entry.reader.lock().await;
        if *abandoned.borrow_and_update() {
            return Err("tcp socket closed".to_string());
        }
        let TcpReadState::Pull(pull) = &mut *guard else {
            return Err(
                "this tcp socket delivers data as plugin events; tcp-read-exact is unavailable"
                    .to_string(),
            );
        };

        let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
        let mut chunk = vec![0u8; exact_bytes.min(64 * 1024)];

        loop {
            if pull.buf.len() >= exact_bytes {
                let data: Vec<u8> = pull.buf.drain(..exact_bytes).collect();
                return Ok(Some(bindings::TcpReadResult { data, eof: false }));
            }
            if pull.eof {
                let data = std::mem::take(&mut pull.buf);
                return Ok(Some(bindings::TcpReadResult { data, eof: true }));
            }

            let want = (exact_bytes - pull.buf.len()).min(chunk.len());
            let read_fut = async {
                tokio::select! {
                    res = pull.half.read(&mut chunk[..want]) => res.map_err(|err| format!("tcp read failed: {err}")),
                    _ = abandoned.changed() => Err("tcp socket closed".to_string()),
                }
            };
            let n = match deadline {
                Some(dl) => {
                    let Some(rem) = dl.checked_duration_since(Instant::now()) else {
                        return Ok(None);
                    };
                    match tokio::time::timeout(rem, read_fut).await {
                        Ok(res) => res?,
                        Err(_) => return Ok(None),
                    }
                }
                None => read_fut.await?,
            };
            if n == 0 {
                pull.eof = true;
            } else {
                pull.buf.extend_from_slice(&chunk[..n]);
            }
        }
    }

    pub(crate) async fn tcp_read_until(
        &self,
        id: u32,
        delimiter: Vec<u8>,
        max_bytes: u32,
        timeout_ms: Option<u64>,
    ) -> Result<Option<bindings::TcpReadResult>, String> {
        let max_bytes = max_bytes as usize;
        if delimiter.is_empty() || delimiter.len() > MAX_DELIMITER_BYTES {
            return Err(format!(
                "delimiter must be between 1 and {MAX_DELIMITER_BYTES} bytes"
            ));
        }
        if max_bytes == 0 || max_bytes > MAX_TCP_READ_BYTES {
            return Err(format!(
                "max-bytes must be between 1 and {MAX_TCP_READ_BYTES}"
            ));
        }
        if max_bytes < delimiter.len() {
            return Err("max-bytes must be at least delimiter length".to_string());
        }

        let entry = self.get_tcp(id)?;
        let mut abandoned = entry.shared.abandoned.subscribe();
        let mut guard = entry.reader.lock().await;
        if *abandoned.borrow_and_update() {
            return Err("tcp socket closed".to_string());
        }
        let TcpReadState::Pull(pull) = &mut *guard else {
            return Err(
                "this tcp socket delivers data as plugin events; tcp-read-until is unavailable"
                    .to_string(),
            );
        };

        let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
        let mut chunk = vec![0u8; max_bytes.min(64 * 1024)];
        let mut scan_from = 0usize;

        loop {
            let search_end = pull.buf.len().min(max_bytes);
            if search_end >= delimiter.len() && scan_from + delimiter.len() <= search_end {
                if let Some(pos) = find_subslice(&pull.buf[scan_from..search_end], &delimiter) {
                    let end = scan_from + pos + delimiter.len();
                    let data: Vec<u8> = pull.buf.drain(..end).collect();
                    return Ok(Some(bindings::TcpReadResult { data, eof: false }));
                }
                scan_from = search_end.saturating_sub(delimiter.len() - 1);
            }

            if pull.buf.len() >= max_bytes {
                return Err(format!("delimiter not found within {max_bytes} bytes"));
            }
            if pull.eof {
                let data = std::mem::take(&mut pull.buf);
                return Ok(Some(bindings::TcpReadResult { data, eof: true }));
            }

            let want = (max_bytes - pull.buf.len()).min(chunk.len());
            let read_fut = async {
                tokio::select! {
                    res = pull.half.read(&mut chunk[..want]) => res.map_err(|err| format!("tcp read failed: {err}")),
                    _ = abandoned.changed() => Err("tcp socket closed".to_string()),
                }
            };
            let n = match deadline {
                Some(dl) => {
                    let Some(rem) = dl.checked_duration_since(Instant::now()) else {
                        return Ok(None);
                    };
                    match tokio::time::timeout(rem, read_fut).await {
                        Ok(res) => res?,
                        Err(_) => return Ok(None),
                    }
                }
                None => read_fut.await?,
            };
            if n == 0 {
                pull.eof = true;
            } else {
                pull.buf.extend_from_slice(&chunk[..n]);
            }
        }
    }

    pub(crate) async fn tcp_peek(
        &self,
        id: u32,
        max_bytes: u32,
        timeout_ms: Option<u64>,
    ) -> Result<Option<bindings::TcpReadResult>, String> {
        let max_bytes = max_bytes as usize;
        if max_bytes == 0 || max_bytes > MAX_TCP_PEEK_BYTES {
            return Err(format!(
                "max-bytes for peek must be between 1 and {MAX_TCP_PEEK_BYTES}"
            ));
        }
        let entry = self.get_tcp(id)?;
        let mut abandoned = entry.shared.abandoned.subscribe();
        let mut guard = entry.reader.lock().await;
        if *abandoned.borrow_and_update() {
            return Err("tcp socket closed".to_string());
        }
        let TcpReadState::Pull(pull) = &mut *guard else {
            return Err(
                "this tcp socket delivers data as plugin events; tcp-peek is unavailable"
                    .to_string(),
            );
        };

        if !pull.buf.is_empty() {
            let take = pull.buf.len().min(max_bytes);
            return Ok(Some(bindings::TcpReadResult {
                data: pull.buf[..take].to_vec(),
                eof: false,
            }));
        }
        if pull.eof {
            return Ok(Some(bindings::TcpReadResult {
                data: Vec::new(),
                eof: true,
            }));
        }

        let mut tmp = vec![0u8; max_bytes];
        let read_fut = async {
            tokio::select! {
                res = pull.half.read(&mut tmp) => res.map_err(|err| format!("tcp peek failed: {err}")),
                _ = abandoned.changed() => Err("tcp socket closed".to_string()),
            }
        };
        let n = match timeout_ms {
            Some(ms) => match tokio::time::timeout(Duration::from_millis(ms), read_fut).await {
                Ok(res) => res?,
                Err(_) => return Ok(None),
            },
            None => read_fut.await?,
        };
        if n == 0 {
            pull.eof = true;
            Ok(Some(bindings::TcpReadResult {
                data: Vec::new(),
                eof: true,
            }))
        } else {
            pull.buf.extend_from_slice(&tmp[..n]);
            Ok(Some(bindings::TcpReadResult {
                data: tmp[..n].to_vec(),
                eof: false,
            }))
        }
    }

    pub(crate) async fn tcp_upgrade_tls(
        &self,
        id: u32,
        options: bindings::TlsOptions,
        timeout_ms: Option<u32>,
    ) -> Result<bindings::TcpInfo, String> {
        let entry = self.get_tcp(id)?;
        let validated = validate_tls_options(&options, entry.connect_host.as_deref())?;
        let timeout = clamp_timeout_ms(timeout_ms, DEFAULT_CONNECT_TIMEOUT_MS);
        let mut abandoned = entry.shared.abandoned.subscribe();

        // 固定加锁顺序：先 reader 后 writer，杜绝死锁。
        let mut reader_guard = entry.reader.lock().await;
        let mut writer_guard = entry.writer.lock().await;
        if *abandoned.borrow_and_update() || writer_guard.is_none() {
            return Err("tcp socket closed".to_string());
        }
        let TcpReadState::Pull(pull) = &mut *reader_guard else {
            return Err("cannot upgrade a push-mode tcp socket to TLS".to_string());
        };
        if matches!(pull.half, TcpReadHalf::Tls(_)) {
            return Err("tcp socket is already using TLS".to_string());
        }
        if pull.eof {
            return Err("cannot upgrade a closed tcp stream to TLS".to_string());
        }

        let prefix = std::mem::take(&mut pull.buf);
        let connector = TlsConnector::from(validated.config);
        let prefixed = PrefixedStream::new(ArcTcpStream(Arc::clone(&entry.raw)), prefix);
        let handshake = async {
            tokio::select! {
                res = connector.connect(validated.server_name, prefixed) => {
                    res.map_err(|err| format!("TLS upgrade handshake failed: {err}"))
                }
                _ = abandoned.changed() => Err("tcp socket closed".to_string()),
            }
        };
        let tls_stream = match tokio::time::timeout(timeout, handshake).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(err)) => {
                // 握手失败连接状态已不确定，置空写半边防止继续明文误写。
                writer_guard.take();
                entry.shared.finished.store(true, Ordering::Release);
                return Err(err);
            }
            Err(_) => {
                writer_guard.take();
                entry.shared.finished.store(true, Ordering::Release);
                return Err("TLS upgrade handshake timed out".to_string());
            }
        };

        let alpn = tls_stream
            .get_ref()
            .1
            .alpn_protocol()
            .map(|p| String::from_utf8_lossy(p).into_owned());
        let (rh, wh) = tokio::io::split(tls_stream);
        pull.half = TcpReadHalf::Tls(rh);
        *writer_guard = Some(TcpWriteHalf::Tls(wh));

        {
            let mut meta = entry.meta.lock().unwrap_or_else(|p| p.into_inner());
            meta.tls = true;
            meta.alpn_protocol = alpn;
        }
        Ok(entry.info())
    }

    pub(crate) async fn tcp_start_push(
        self: &Arc<Self>,
        plugin_name: String,
        id: u32,
        event_name: String,
        push_chunk_size: Option<u32>,
        push_tx: mpsc::UnboundedSender<SocketDispatch>,
    ) -> Result<bindings::TcpInfo, String> {
        let Some(event_name) = validate_event_name(Some(event_name))? else {
            return Err("event-name is empty".to_string());
        };
        let chunk_size = clamp_push_chunk_size(push_chunk_size);
        let entry = self.get_tcp(id)?;
        if entry.shared.is_abandoned() {
            return Err("tcp socket closed".to_string());
        }

        let mut reader_guard = entry.reader.lock().await;
        if entry.shared.is_abandoned() {
            return Err("tcp socket closed".to_string());
        }
        let prev = std::mem::replace(&mut *reader_guard, TcpReadState::Push);
        let TcpReadState::Pull(pull) = prev else {
            return Err("tcp socket is already in push mode".to_string());
        };

        let (start_tx, start_rx) = oneshot::channel();
        let handle = tokio::spawn(run_tcp_push_reader(
            id,
            plugin_name,
            Arc::downgrade(self),
            Arc::clone(&entry.shared),
            Arc::clone(&entry.writer),
            pull.half,
            pull.buf,
            event_name,
            chunk_size,
            push_tx,
            start_rx,
        ));
        {
            let mut task_slot = entry.push_task.lock().unwrap_or_else(|p| p.into_inner());
            *task_slot = Some(handle);
        }
        {
            let mut meta = entry.meta.lock().unwrap_or_else(|p| p.into_inner());
            meta.push_mode = true;
        }
        drop(reader_guard);
        let _ = start_tx.send(());

        Ok(entry.info())
    }

    pub(crate) async fn tcp_shutdown(
        &self,
        id: u32,
        mode: bindings::ShutdownMode,
    ) -> Result<(), String> {
        let entry = self.get_tcp(id)?;
        if matches!(
            mode,
            bindings::ShutdownMode::Write | bindings::ShutdownMode::Both
        ) {
            let mut guard = entry.writer.lock().await;
            if let Some(writer) = guard.as_mut() {
                if matches!(writer, TcpWriteHalf::Tls(_)) {
                    let _ = tokio::time::timeout(SHUTDOWN_TLS_TIMEOUT, writer.shutdown()).await;
                }
            }
        }
        let how = match mode {
            bindings::ShutdownMode::Read => Shutdown::Read,
            bindings::ShutdownMode::Write => Shutdown::Write,
            bindings::ShutdownMode::Both => Shutdown::Both,
        };
        let sock = SockRef::from(&*entry.raw);
        match sock.shutdown(how) {
            Ok(()) => Ok(()),
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotConnected | io::ErrorKind::BrokenPipe
                ) =>
            {
                Ok(())
            }
            Err(err) => Err(format!("tcp shutdown failed: {err}")),
        }
    }

    pub(crate) fn tcp_set_nodelay(&self, id: u32, nodelay: bool) -> Result<(), String> {
        let entry = self.get_tcp(id)?;
        entry
            .raw
            .set_nodelay(nodelay)
            .map_err(|err| format!("failed to set TCP_NODELAY: {err}"))
    }

    pub(crate) fn tcp_set_ttl(&self, id: u32, ttl: u32) -> Result<(), String> {
        if !(1..=255).contains(&ttl) {
            return Err("ttl must be between 1 and 255".to_string());
        }
        let entry = self.get_tcp(id)?;
        entry
            .raw
            .set_ttl(ttl)
            .map_err(|err| format!("failed to set IP_TTL: {err}"))
    }

    pub(crate) fn tcp_set_keepalive(
        &self,
        id: u32,
        keepalive: Option<bindings::TcpKeepalive>,
    ) -> Result<(), String> {
        let entry = self.get_tcp(id)?;
        apply_keepalive(&entry.raw, keepalive)
    }

    pub(crate) fn tcp_info(&self, id: u32) -> Result<bindings::TcpInfo, String> {
        Ok(self.get_tcp(id)?.info())
    }

    pub(crate) async fn tcp_close(&self, id: u32) -> Result<(), String> {
        let entry = self
            .tcp_streams()
            .remove(&id)
            .ok_or_else(|| format!("no such tcp socket: {id}"))?;
        entry.shared.abandon();
        entry.shared.finished.store(true, Ordering::Release);
        if let Some(handle) = entry.take_push_task() {
            handle.abort();
        }
        let _ = SockRef::from(&*entry.raw).shutdown(Shutdown::Both);
        if let Ok(mut guard) = entry.writer.try_lock() {
            guard.take();
        }
        Ok(())
    }

    // ── TCP 服务端监听 ───────────────────────────────────────────────

    pub(crate) async fn tcp_listen(
        self: &Arc<Self>,
        plugin_name: String,
        plan: TcpListenPlan,
        push_tx: mpsc::UnboundedSender<SocketDispatch>,
    ) -> Result<bindings::TcpListenerInfo, String> {
        if self.tcp_listeners().len() >= MAX_TCP_LISTENERS {
            return Err(format!(
                "too many tcp listeners (at most {MAX_TCP_LISTENERS})"
            ));
        }

        let domain = if plan.ipv6 { Domain::IPV6 } else { Domain::IPV4 };
        let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))
            .map_err(|err| format!("failed to create tcp listener socket: {err}"))?;
        #[cfg(unix)]
        {
            let _ = socket.set_reuse_address(true);
        }
        if plan.ipv6 {
            socket
                .set_only_v6(true)
                .map_err(|err| format!("failed to configure IPV6_V6ONLY: {err}"))?;
        }
        socket
            .set_nonblocking(true)
            .map_err(|err| format!("failed to set nonblocking: {err}"))?;
        socket
            .bind(&SockAddr::from(plan.bind_addr))
            .map_err(|err| format!("failed to bind {}: {err}", plan.bind_addr))?;
        socket
            .listen(plan.backlog)
            .map_err(|err| format!("failed to listen on {}: {err}", plan.bind_addr))?;

        let std_listener: std::net::TcpListener = socket.into();
        let listener = TcpListener::from_std(std_listener)
            .map_err(|err| format!("failed to register tcp listener: {err}"))?;
        let local_addr = listener
            .local_addr()
            .map_err(|err| format!("failed to resolve listener address: {err}"))?;

        let id = self.alloc_id();
        let shared = Arc::new(SocketShared::new());
        let (mode, start_tx, push_handle) = match plan.event_name {
            Some(event_name) => {
                let (start_tx, start_rx) = oneshot::channel();
                let handle = tokio::spawn(run_tcp_accept_loop(
                    id,
                    plugin_name.clone(),
                    Arc::downgrade(self),
                    Arc::clone(&shared),
                    listener,
                    event_name,
                    plan.connection_event_name,
                    plan.push_chunk_size,
                    plan.nodelay,
                    push_tx,
                    start_rx,
                ));
                (ListenerMode::Push, Some(start_tx), Some(handle))
            }
            None => (ListenerMode::Pull(Mutex::new(listener)), None, None),
        };

        let entry = Arc::new(TcpListenerEntry {
            id,
            local_addr,
            bind_all_interfaces: plan.bind_all_interfaces,
            nodelay: plan.nodelay,
            mode,
            shared,
            push_task: StdMutex::new(push_handle),
        });

        {
            let mut listeners = self.tcp_listeners();
            if listeners.len() >= MAX_TCP_LISTENERS {
                drop(listeners);
                entry.shared.abandon();
                if let Some(handle) = entry.take_push_task() {
                    handle.abort();
                }
                return Err(format!(
                    "too many tcp listeners (at most {MAX_TCP_LISTENERS})"
                ));
            }
            listeners.insert(id, Arc::clone(&entry));
        }

        if let Some(tx) = start_tx {
            let _ = tx.send(());
        }

        log::info!(
            "[plugin:{plugin_name}] tcp listener {id} listening on {local_addr} (lan={}, push={})",
            plan.bind_all_interfaces,
            matches!(entry.mode, ListenerMode::Push)
        );
        Ok(entry.info())
    }

    pub(crate) async fn tcp_accept(
        self: &Arc<Self>,
        plugin_name: String,
        listener_id: u32,
        timeout_ms: Option<u64>,
        connection_event_name: Option<String>,
        push_chunk_size: Option<u32>,
        push_tx: mpsc::UnboundedSender<SocketDispatch>,
    ) -> Result<Option<bindings::TcpInfo>, String> {
        let conn_event = validate_event_name(connection_event_name)?;
        let chunk_size = clamp_push_chunk_size(push_chunk_size);
        let entry = self.get_listener(listener_id)?;
        let ListenerMode::Pull(listener_lock) = &entry.mode else {
            return Err(
                "this tcp listener delivers accepted connections as plugin events; tcp-accept is unavailable"
                    .to_string(),
            );
        };
        if self.tcp_streams().len() >= MAX_TCP_STREAMS {
            return Err(format!(
                "too many tcp connections (at most {MAX_TCP_STREAMS})"
            ));
        }

        let mut abandoned = entry.shared.abandoned.subscribe();
        let listener = listener_lock.lock().await;
        if *abandoned.borrow_and_update() {
            return Err("tcp listener closed".to_string());
        }

        let accept_fut = async {
            tokio::select! {
                res = listener.accept() => res.map_err(|err| format!("tcp accept failed: {err}")),
                _ = abandoned.changed() => Err("tcp listener closed".to_string()),
            }
        };
        let (stream, peer_addr) = match timeout_ms {
            Some(ms) => match tokio::time::timeout(Duration::from_millis(ms), accept_fut).await {
                Ok(res) => res?,
                Err(_) => return Ok(None),
            },
            None => accept_fut.await?,
        };
        drop(listener);

        if entry.nodelay {
            let _ = stream.set_nodelay(true);
        }
        let local_addr = stream
            .local_addr()
            .unwrap_or(entry.local_addr);
        let raw = Arc::new(stream);
        let info = self.register_tcp_stream(
            plugin_name,
            Arc::clone(&raw),
            local_addr,
            peer_addr,
            None,
            TcpReadHalf::Plain(ArcTcpStream(Arc::clone(&raw))),
            TcpWriteHalf::Plain(ArcTcpStream(raw)),
            false,
            None,
            conn_event,
            chunk_size,
            push_tx,
        )?;
        Ok(Some(info))
    }

    pub(crate) fn tcp_listener_info(
        &self,
        listener_id: u32,
    ) -> Result<bindings::TcpListenerInfo, String> {
        Ok(self.get_listener(listener_id)?.info())
    }

    pub(crate) async fn tcp_listener_close(&self, listener_id: u32) -> Result<(), String> {
        let entry = self
            .tcp_listeners()
            .remove(&listener_id)
            .ok_or_else(|| format!("no such tcp listener: {listener_id}"))?;
        entry.shared.abandon();
        if let Some(handle) = entry.take_push_task() {
            handle.abort();
        }
        Ok(())
    }

    // ── UDP 套接字 ───────────────────────────────────────────────────

    pub(crate) async fn udp_bind(
        self: &Arc<Self>,
        plugin_name: String,
        plan: UdpBindPlan,
        push_tx: mpsc::UnboundedSender<SocketDispatch>,
    ) -> Result<bindings::UdpInfo, String> {
        if self.udp_sockets().len() >= MAX_UDP_SOCKETS {
            return Err(format!("too many udp sockets (at most {MAX_UDP_SOCKETS})"));
        }

        let domain = if plan.ipv6 { Domain::IPV6 } else { Domain::IPV4 };
        let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))
            .map_err(|err| format!("failed to create udp socket: {err}"))?;
        if plan.reuse_address {
            socket
                .set_reuse_address(true)
                .map_err(|err| format!("failed to set SO_REUSEADDR: {err}"))?;
            #[cfg(all(unix, not(any(target_os = "solaris", target_os = "illumos"))))]
            {
                let _ = socket.set_reuse_port(true);
            }
        }
        if plan.ipv6 {
            socket
                .set_only_v6(true)
                .map_err(|err| format!("failed to configure IPV6_V6ONLY: {err}"))?;
        }
        socket
            .set_nonblocking(true)
            .map_err(|err| format!("failed to set nonblocking: {err}"))?;
        socket
            .bind(&SockAddr::from(plan.bind_addr))
            .map_err(|err| format!("failed to bind UDP {}: {err}", plan.bind_addr))?;

        let std_udp: std::net::UdpSocket = socket.into();
        let udp = Arc::new(
            UdpSocket::from_std(std_udp)
                .map_err(|err| format!("failed to register udp socket: {err}"))?,
        );
        let local_addr = udp
            .local_addr()
            .map_err(|err| format!("failed to resolve udp local address: {err}"))?;

        let id = self.alloc_id();
        let shared = Arc::new(SocketShared::new());
        let inbound_lan_allowed = Arc::new(AtomicBool::new(matches!(
            plan.scope,
            bindings::UdpBindScope::AllInterfaces | bindings::UdpBindScope::Loopback
        )));
        let outbound_lan_granted = AtomicBool::new(matches!(
            plan.scope,
            bindings::UdpBindScope::AllInterfaces
        ));
        let push_mode = plan.event_name.is_some();

        let (start_tx, push_handle) = match plan.event_name {
            Some(event_name) => {
                let (start_tx, start_rx) = oneshot::channel();
                let handle = tokio::spawn(run_udp_push_reader(
                    id,
                    plugin_name.clone(),
                    Arc::downgrade(self),
                    Arc::clone(&shared),
                    Arc::clone(&udp),
                    Arc::clone(&inbound_lan_allowed),
                    event_name,
                    push_tx,
                    start_rx,
                ));
                (Some(start_tx), Some(handle))
            }
            None => (None, None),
        };

        let entry = Arc::new(UdpEntry {
            id,
            socket: udp,
            local_addr,
            ipv6: plan.ipv6,
            scope: plan.scope,
            push_mode,
            inbound_lan_allowed,
            outbound_lan_granted,
            peer_addr: StdMutex::new(None),
            recv_lock: Mutex::new(()),
            shared,
            push_task: StdMutex::new(push_handle),
        });

        {
            let mut sockets = self.udp_sockets();
            if sockets.len() >= MAX_UDP_SOCKETS {
                drop(sockets);
                entry.shared.abandon();
                if let Some(handle) = entry.take_push_task() {
                    handle.abort();
                }
                return Err(format!("too many udp sockets (at most {MAX_UDP_SOCKETS})"));
            }
            sockets.insert(id, Arc::clone(&entry));
        }

        if let Some(tx) = start_tx {
            let _ = tx.send(());
        }

        log::info!(
            "[plugin:{plugin_name}] udp {id} bound on {local_addr} (scope={:?}, push={push_mode})",
            plan.scope
        );
        Ok(entry.info())
    }

    pub(crate) async fn udp_connect_resolved(
        &self,
        id: u32,
        target: SocketAddr,
    ) -> Result<bindings::SocketAddr, String> {
        let entry = self.get_udp(id)?;
        if entry.shared.is_abandoned() {
            return Err("udp socket closed".to_string());
        }
        entry
            .socket
            .connect(target)
            .await
            .map_err(|err| format!("udp connect to {target} failed: {err}"))?;
        *entry.peer_addr.lock().unwrap_or_else(|p| p.into_inner()) = Some(target);
        Ok(to_binding_addr(target))
    }

    pub(crate) async fn udp_send_to_resolved(
        &self,
        id: u32,
        target: SocketAddr,
        data: Vec<u8>,
    ) -> Result<u32, String> {
        if data.len() > MAX_UDP_DATAGRAM_BYTES {
            return Err(format!(
                "udp datagram too large (at most {MAX_UDP_DATAGRAM_BYTES} bytes)"
            ));
        }
        let entry = self.get_udp(id)?;
        if entry.shared.is_abandoned() {
            return Err("udp socket closed".to_string());
        }
        let sent = entry
            .socket
            .send_to(&data, target)
            .await
            .map_err(|err| format!("udp send-to {target} failed: {err}"))?;
        Ok(sent as u32)
    }

    pub(crate) async fn udp_send(&self, id: u32, data: Vec<u8>) -> Result<u32, String> {
        if data.len() > MAX_UDP_DATAGRAM_BYTES {
            return Err(format!(
                "udp datagram too large (at most {MAX_UDP_DATAGRAM_BYTES} bytes)"
            ));
        }
        let entry = self.get_udp(id)?;
        if entry.shared.is_abandoned() {
            return Err("udp socket closed".to_string());
        }
        if entry
            .peer_addr
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_none()
        {
            return Err("udp socket is not connected; call udp-connect first".to_string());
        }
        let sent = entry
            .socket
            .send(&data)
            .await
            .map_err(|err| format!("udp send failed: {err}"))?;
        Ok(sent as u32)
    }

    pub(crate) async fn udp_recv_from(
        &self,
        id: u32,
        timeout_ms: Option<u64>,
    ) -> Result<Option<bindings::UdpDatagram>, String> {
        let entry = self.get_udp(id)?;
        if entry.push_mode {
            return Err(
                "this udp socket delivers datagrams as plugin events; udp-recv-from is unavailable"
                    .to_string(),
            );
        }
        let mut abandoned = entry.shared.abandoned.subscribe();
        let _guard = entry.recv_lock.lock().await;
        if *abandoned.borrow_and_update() {
            return Err("udp socket closed".to_string());
        }
        let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
        let mut buf = vec![0u8; UDP_RECV_BUF_BYTES];

        loop {
            let recv_fut = async {
                tokio::select! {
                    res = entry.socket.recv_from(&mut buf) => res.map_err(|err| format!("udp recv-from failed: {err}")),
                    _ = abandoned.changed() => Err("udp socket closed".to_string()),
                }
            };
            let (n, from) = match deadline {
                Some(dl) => {
                    let Some(rem) = dl.checked_duration_since(Instant::now()) else {
                        return Ok(None);
                    };
                    match tokio::time::timeout(rem, recv_fut).await {
                        Ok(res) => res?,
                        Err(_) => return Ok(None),
                    }
                }
                None => recv_fut.await?,
            };
            if !entry.inbound_lan_allowed.load(Ordering::Acquire)
                && classify_ip(from.ip()) != IpScope::Public
            {
                // public-client 模式下静默丢弃来自私网/回环的数据报，防止绕过 socket.lan。
                continue;
            }
            buf.truncate(n);
            return Ok(Some(bindings::UdpDatagram {
                data: buf,
                sender: to_binding_addr(from),
            }));
        }
    }

    pub(crate) async fn udp_recv(
        &self,
        id: u32,
        timeout_ms: Option<u64>,
    ) -> Result<Option<Vec<u8>>, String> {
        let entry = self.get_udp(id)?;
        if entry.push_mode {
            return Err(
                "this udp socket delivers datagrams as plugin events; udp-recv is unavailable"
                    .to_string(),
            );
        }
        if entry
            .peer_addr
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_none()
        {
            return Err("udp socket is not connected; call udp-connect first".to_string());
        }
        let mut abandoned = entry.shared.abandoned.subscribe();
        let _guard = entry.recv_lock.lock().await;
        if *abandoned.borrow_and_update() {
            return Err("udp socket closed".to_string());
        }
        let mut buf = vec![0u8; UDP_RECV_BUF_BYTES];
        let recv_fut = async {
            tokio::select! {
                res = entry.socket.recv(&mut buf) => res.map_err(|err| format!("udp recv failed: {err}")),
                _ = abandoned.changed() => Err("udp socket closed".to_string()),
            }
        };
        let n = match timeout_ms {
            Some(ms) => match tokio::time::timeout(Duration::from_millis(ms), recv_fut).await {
                Ok(res) => res?,
                Err(_) => return Ok(None),
            },
            None => recv_fut.await?,
        };
        buf.truncate(n);
        Ok(Some(buf))
    }

    pub(crate) async fn udp_peek_from(
        &self,
        id: u32,
        timeout_ms: Option<u64>,
    ) -> Result<Option<bindings::UdpDatagram>, String> {
        let entry = self.get_udp(id)?;
        if entry.push_mode {
            return Err(
                "this udp socket delivers datagrams as plugin events; udp-peek-from is unavailable"
                    .to_string(),
            );
        }
        let mut abandoned = entry.shared.abandoned.subscribe();
        let _guard = entry.recv_lock.lock().await;
        if *abandoned.borrow_and_update() {
            return Err("udp socket closed".to_string());
        }
        let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
        let mut buf = vec![0u8; UDP_RECV_BUF_BYTES];

        loop {
            let peek_fut = async {
                tokio::select! {
                    res = entry.socket.peek_from(&mut buf) => res.map_err(|err| format!("udp peek-from failed: {err}")),
                    _ = abandoned.changed() => Err("udp socket closed".to_string()),
                }
            };
            let (n, from) = match deadline {
                Some(dl) => {
                    let Some(rem) = dl.checked_duration_since(Instant::now()) else {
                        return Ok(None);
                    };
                    match tokio::time::timeout(rem, peek_fut).await {
                        Ok(res) => res?,
                        Err(_) => return Ok(None),
                    }
                }
                None => peek_fut.await?,
            };
            if !entry.inbound_lan_allowed.load(Ordering::Acquire)
                && classify_ip(from.ip()) != IpScope::Public
            {
                // 把队头不允许的私网包消耗掉，避免后续 peek 死循环。
                let _ = entry.socket.try_recv_from(&mut buf);
                continue;
            }
            buf.truncate(n);
            return Ok(Some(bindings::UdpDatagram {
                data: buf,
                sender: to_binding_addr(from),
            }));
        }
    }

    pub(crate) fn udp_set_broadcast(&self, id: u32, enabled: bool) -> Result<(), String> {
        let entry = self.get_udp(id)?;
        if enabled {
            entry.outbound_lan_granted.store(true, Ordering::Release);
            entry.inbound_lan_allowed.store(true, Ordering::Release);
        }
        entry
            .socket
            .set_broadcast(enabled)
            .map_err(|err| format!("failed to set SO_BROADCAST: {err}"))
    }

    pub(crate) fn udp_set_ttl(&self, id: u32, ttl: u32) -> Result<(), String> {
        if !(1..=255).contains(&ttl) {
            return Err("ttl must be between 1 and 255".to_string());
        }
        let entry = self.get_udp(id)?;
        entry
            .socket
            .set_ttl(ttl)
            .map_err(|err| format!("failed to set IP_TTL: {err}"))
    }

    pub(crate) fn udp_set_multicast_ttl_v4(&self, id: u32, ttl: u32) -> Result<(), String> {
        if ttl > 255 {
            return Err("multicast ttl must be between 0 and 255".to_string());
        }
        let entry = self.get_udp(id)?;
        if entry.ipv6 {
            return Err("udp-set-multicast-ttl-v4 requires an IPv4 socket".to_string());
        }
        entry
            .socket
            .set_multicast_ttl_v4(ttl)
            .map_err(|err| format!("failed to set IP_MULTICAST_TTL: {err}"))
    }

    pub(crate) fn udp_set_multicast_loop_v4(&self, id: u32, enabled: bool) -> Result<(), String> {
        let entry = self.get_udp(id)?;
        if entry.ipv6 {
            return Err("udp-set-multicast-loop-v4 requires an IPv4 socket".to_string());
        }
        entry
            .socket
            .set_multicast_loop_v4(enabled)
            .map_err(|err| format!("failed to set IP_MULTICAST_LOOP: {err}"))
    }

    pub(crate) fn udp_set_multicast_loop_v6(&self, id: u32, enabled: bool) -> Result<(), String> {
        let entry = self.get_udp(id)?;
        if !entry.ipv6 {
            return Err("udp-set-multicast-loop-v6 requires an IPv6 socket".to_string());
        }
        entry
            .socket
            .set_multicast_loop_v6(enabled)
            .map_err(|err| format!("failed to set IPV6_MULTICAST_LOOP: {err}"))
    }

    pub(crate) fn udp_join_multicast_v4(
        &self,
        id: u32,
        multicast_addr: &str,
        interface_ip: Option<&str>,
    ) -> Result<(), String> {
        let entry = self.get_udp(id)?;
        if entry.ipv6 {
            return Err("udp-join-multicast-v4 requires an IPv4 socket".to_string());
        }
        let multi: Ipv4Addr = multicast_addr
            .trim()
            .parse()
            .map_err(|_| format!("invalid IPv4 multicast address {multicast_addr:?}"))?;
        if !multi.is_multicast() {
            return Err(format!("{multi} is not an IPv4 multicast address"));
        }
        let iface: Ipv4Addr = match interface_ip.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => s
                .parse()
                .map_err(|_| format!("invalid IPv4 interface address {s:?}"))?,
            None => Ipv4Addr::UNSPECIFIED,
        };
        entry.outbound_lan_granted.store(true, Ordering::Release);
        entry.inbound_lan_allowed.store(true, Ordering::Release);
        entry
            .socket
            .join_multicast_v4(multi, iface)
            .map_err(|err| format!("failed to join multicast group {multi}: {err}"))
    }

    pub(crate) fn udp_leave_multicast_v4(
        &self,
        id: u32,
        multicast_addr: &str,
        interface_ip: Option<&str>,
    ) -> Result<(), String> {
        let entry = self.get_udp(id)?;
        if entry.ipv6 {
            return Err("udp-leave-multicast-v4 requires an IPv4 socket".to_string());
        }
        let multi: Ipv4Addr = multicast_addr
            .trim()
            .parse()
            .map_err(|_| format!("invalid IPv4 multicast address {multicast_addr:?}"))?;
        if !multi.is_multicast() {
            return Err(format!("{multi} is not an IPv4 multicast address"));
        }
        let iface: Ipv4Addr = match interface_ip.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => s
                .parse()
                .map_err(|_| format!("invalid IPv4 interface address {s:?}"))?,
            None => Ipv4Addr::UNSPECIFIED,
        };
        entry
            .socket
            .leave_multicast_v4(multi, iface)
            .map_err(|err| format!("failed to leave multicast group {multi}: {err}"))
    }

    pub(crate) fn udp_join_multicast_v6(
        &self,
        id: u32,
        multicast_addr: &str,
        interface_index: u32,
    ) -> Result<(), String> {
        let entry = self.get_udp(id)?;
        if !entry.ipv6 {
            return Err("udp-join-multicast-v6 requires an IPv6 socket".to_string());
        }
        let multi: Ipv6Addr = multicast_addr
            .trim()
            .parse()
            .map_err(|_| format!("invalid IPv6 multicast address {multicast_addr:?}"))?;
        if !multi.is_multicast() {
            return Err(format!("{multi} is not an IPv6 multicast address"));
        }
        entry.outbound_lan_granted.store(true, Ordering::Release);
        entry.inbound_lan_allowed.store(true, Ordering::Release);
        entry
            .socket
            .join_multicast_v6(&multi, interface_index)
            .map_err(|err| format!("failed to join IPv6 multicast group {multi}: {err}"))
    }

    pub(crate) fn udp_leave_multicast_v6(
        &self,
        id: u32,
        multicast_addr: &str,
        interface_index: u32,
    ) -> Result<(), String> {
        let entry = self.get_udp(id)?;
        if !entry.ipv6 {
            return Err("udp-leave-multicast-v6 requires an IPv6 socket".to_string());
        }
        let multi: Ipv6Addr = multicast_addr
            .trim()
            .parse()
            .map_err(|_| format!("invalid IPv6 multicast address {multicast_addr:?}"))?;
        if !multi.is_multicast() {
            return Err(format!("{multi} is not an IPv6 multicast address"));
        }
        entry
            .socket
            .leave_multicast_v6(&multi, interface_index)
            .map_err(|err| format!("failed to leave IPv6 multicast group {multi}: {err}"))
    }

    pub(crate) fn udp_info(&self, id: u32) -> Result<bindings::UdpInfo, String> {
        Ok(self.get_udp(id)?.info())
    }

    pub(crate) async fn udp_close(&self, id: u32) -> Result<(), String> {
        let entry = self
            .udp_sockets()
            .remove(&id)
            .ok_or_else(|| format!("no such udp socket: {id}"))?;
        entry.shared.abandon();
        if let Some(handle) = entry.take_push_task() {
            handle.abort();
        }
        Ok(())
    }

    // ── 状态查询与统一释放 ───────────────────────────────────────────

    pub(crate) fn list(&self) -> bindings::SocketSummary {
        let mut tcp_streams: Vec<_> = self
            .tcp_streams()
            .values()
            .map(|entry| entry.info())
            .collect();
        tcp_streams.sort_by_key(|info| info.id);

        let mut tcp_listeners: Vec<_> = self
            .tcp_listeners()
            .values()
            .map(|entry| entry.info())
            .collect();
        tcp_listeners.sort_by_key(|info| info.id);

        let mut udp_sockets: Vec<_> = self
            .udp_sockets()
            .values()
            .map(|entry| entry.info())
            .collect();
        udp_sockets.sort_by_key(|info| info.id);

        bindings::SocketSummary {
            tcp_streams,
            tcp_listeners,
            udp_sockets,
        }
    }

    /// 关闭插件名下的全部 TCP 连接、TCP 监听与 UDP 套接字。插件停止或热重载时必须调用。
    pub(crate) fn close_all(&self) {
        let streams = std::mem::take(&mut *self.tcp_streams());
        for (_, entry) in streams {
            entry.shared.abandon();
            entry.shared.finished.store(true, Ordering::Release);
            if let Some(handle) = entry.take_push_task() {
                handle.abort();
            }
            let _ = SockRef::from(&*entry.raw).shutdown(Shutdown::Both);
        }

        let listeners = std::mem::take(&mut *self.tcp_listeners());
        for (_, entry) in listeners {
            entry.shared.abandon();
            if let Some(handle) = entry.take_push_task() {
                handle.abort();
            }
        }

        let udps = std::mem::take(&mut *self.udp_sockets());
        for (_, entry) in udps {
            entry.shared.abandon();
            if let Some(handle) = entry.take_push_task() {
                handle.abort();
            }
        }
    }
}

pub(crate) fn resolve_timeout(timeout_ms: Option<u32>) -> Duration {
    let ms = timeout_ms
        .unwrap_or(DEFAULT_RESOLVE_TIMEOUT_MS)
        .clamp(MIN_TIMEOUT_MS, MAX_RESOLVE_TIMEOUT_MS);
    Duration::from_millis(u64::from(ms))
}

// ── 后台推送任务 ────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn run_tcp_push_reader(
    id: u32,
    plugin_name: String,
    registry: Weak<SocketRegistry>,
    shared: Arc<SocketShared>,
    writer: Arc<Mutex<Option<TcpWriteHalf>>>,
    mut read_half: TcpReadHalf,
    initial_buf: Vec<u8>,
    event_name: String,
    chunk_size: usize,
    push_tx: mpsc::UnboundedSender<SocketDispatch>,
    start: oneshot::Receiver<()>,
) {
    if start.await.is_err() {
        return;
    }

    // 如果是从拉取模式切换过来的，先把缓冲里还没消费的字节按序推完。
    if !initial_buf.is_empty() {
        for slice in initial_buf.chunks(chunk_size) {
            if shared.is_abandoned() {
                return;
            }
            let payload = json!({
                "id": id,
                "type": "tcp-data",
                "data": base64::engine::general_purpose::STANDARD.encode(slice),
            });
            if !deliver_push(&push_tx, &event_name, payload).await {
                return;
            }
        }
    }

    let mut abandoned = shared.abandoned.subscribe();
    let mut buf = vec![0u8; chunk_size];
    let mut eof = false;
    let mut error: Option<String> = None;

    loop {
        if *abandoned.borrow_and_update() {
            return;
        }
        let read_res = tokio::select! {
            res = read_half.read(&mut buf) => res,
            _ = abandoned.changed() => return,
        };
        match read_res {
            Ok(0) => {
                eof = true;
                break;
            }
            Ok(n) => {
                let payload = json!({
                    "id": id,
                    "type": "tcp-data",
                    "data": base64::engine::general_purpose::STANDARD.encode(&buf[..n]),
                });
                if !deliver_push(&push_tx, &event_name, payload).await {
                    return;
                }
            }
            Err(err) => {
                error = Some(format!("tcp read failed: {err}"));
                break;
            }
        }
    }

    shared.finished.store(true, Ordering::Release);
    if !shared.is_abandoned() {
        log::info!(
            "[plugin:{plugin_name}] tcp {id} closed: eof={eof} error={error:?}"
        );
        let payload = json!({
            "id": id,
            "type": "tcp-closed",
            "eof": eof,
            "error": error,
        });
        let _ = deliver_push(&push_tx, &event_name, payload).await;
        if let Some(reg) = registry.upgrade() {
            reg.tcp_streams().remove(&id);
        }
    }
    writer.lock().await.take();
}

#[allow(clippy::too_many_arguments)]
async fn run_tcp_accept_loop(
    listener_id: u32,
    plugin_name: String,
    registry: Weak<SocketRegistry>,
    shared: Arc<SocketShared>,
    listener: TcpListener,
    event_name: String,
    connection_event_name: Option<String>,
    push_chunk_size: usize,
    nodelay: bool,
    push_tx: mpsc::UnboundedSender<SocketDispatch>,
    start: oneshot::Receiver<()>,
) {
    if start.await.is_err() {
        return;
    }

    let mut abandoned = shared.abandoned.subscribe();
    let local_fallback = listener.local_addr().ok();
    let error: Option<String>;

    loop {
        if *abandoned.borrow_and_update() {
            return;
        }
        let accepted = tokio::select! {
            res = listener.accept() => res,
            _ = abandoned.changed() => return,
        };
        let (stream, peer_addr) = match accepted {
            Ok(pair) => pair,
            Err(err) => {
                log::warn!(
                    "[plugin:{plugin_name}] tcp listener {listener_id} accept error: {err}"
                );
                // 短暂退避，避免 EMFILE 等错误导致空转。
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };

        let Some(reg) = registry.upgrade() else {
            return;
        };

        if nodelay {
            let _ = stream.set_nodelay(true);
        }
        let local_addr = stream
            .local_addr()
            .ok()
            .or(local_fallback)
            .unwrap_or(peer_addr);
        let raw = Arc::new(stream);
        let info = match reg.register_tcp_stream(
            plugin_name.clone(),
            Arc::clone(&raw),
            local_addr,
            peer_addr,
            None,
            TcpReadHalf::Plain(ArcTcpStream(Arc::clone(&raw))),
            TcpWriteHalf::Plain(ArcTcpStream(raw)),
            false,
            None,
            connection_event_name.clone(),
            push_chunk_size,
            push_tx.clone(),
        ) {
            Ok(info) => info,
            Err(err) => {
                log::warn!(
                    "[plugin:{plugin_name}] tcp listener {listener_id} dropped incoming connection from {peer_addr}: {err}"
                );
                continue;
            }
        };

        let payload = json!({
            "id": listener_id,
            "type": "tcp-accepted",
            "connection": tcp_info_json(&info),
        });
        if !deliver_push(&push_tx, &event_name, payload).await {
            error = Some("plugin event receiver closed".to_string());
            break;
        }
    }

    if !shared.is_abandoned() {
        let payload = json!({
            "id": listener_id,
            "type": "tcp-listener-closed",
            "error": error,
        });
        let _ = deliver_push(&push_tx, &event_name, payload).await;
        if let Some(reg) = registry.upgrade() {
            reg.tcp_listeners().remove(&listener_id);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_udp_push_reader(
    id: u32,
    plugin_name: String,
    registry: Weak<SocketRegistry>,
    shared: Arc<SocketShared>,
    socket: Arc<UdpSocket>,
    lan_granted: Arc<AtomicBool>,
    event_name: String,
    push_tx: mpsc::UnboundedSender<SocketDispatch>,
    start: oneshot::Receiver<()>,
) {
    if start.await.is_err() {
        return;
    }

    let mut abandoned = shared.abandoned.subscribe();
    let mut buf = vec![0u8; UDP_RECV_BUF_BYTES];
    let error: Option<String>;

    loop {
        if *abandoned.borrow_and_update() {
            return;
        }
        let recv_res = tokio::select! {
            res = socket.recv_from(&mut buf) => res,
            _ = abandoned.changed() => return,
        };
        match recv_res {
            Ok((n, from)) => {
                if !lan_granted.load(Ordering::Acquire) && classify_ip(from.ip()) != IpScope::Public {
                    continue;
                }
                let payload = json!({
                    "id": id,
                    "type": "udp-datagram",
                    "data": base64::engine::general_purpose::STANDARD.encode(&buf[..n]),
                    "from": addr_json(from),
                });
                if !deliver_push(&push_tx, &event_name, payload).await {
                    return;
                }
            }
            Err(err) => {
                error = Some(format!("udp recv failed: {err}"));
                break;
            }
        }
    }

    if !shared.is_abandoned() {
        log::info!("[plugin:{plugin_name}] udp {id} closed: error={error:?}");
        let payload = json!({
            "id": id,
            "type": "udp-closed",
            "error": error,
        });
        let _ = deliver_push(&push_tx, &event_name, payload).await;
        if let Some(reg) = registry.upgrade() {
            reg.udp_sockets().remove(&id);
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn unused_push() -> mpsc::UnboundedSender<SocketDispatch> {
        mpsc::unbounded_channel().0
    }

    fn tcp_opts(host: &str, port: u16) -> bindings::TcpConnectOptions {
        bindings::TcpConnectOptions {
            host: host.to_string(),
            port,
            ip_version: bindings::IpVersion::Any,
            timeout_ms: Some(5_000),
            tls: None,
            nodelay: true,
            keepalive: None,
            event_name: None,
            push_chunk_size: None,
        }
    }

    #[test]
    fn ip_classification_handles_special_ranges_and_mapped_ipv6() {
        // Public
        for ip in ["1.1.1.1", "8.8.8.8", "93.184.216.34", "2606:4700:4700::1111"] {
            assert_eq!(classify_ip(ip.parse().unwrap()), IpScope::Public, "{ip}");
        }
        // Forbidden
        for ip in [
            "0.0.0.0",
            "0.1.2.3",
            "240.0.0.1",
            "250.1.2.3",
            "::",
            "::ffff:0.0.0.0",
            "100::1",
        ] {
            assert_eq!(classify_ip(ip.parse().unwrap()), IpScope::Forbidden, "{ip}");
        }
        // LocalOrPrivate (including IPv4-mapped IPv6, NAT64, 6to4, metadata, CGNAT, ULA, link-local)
        for ip in [
            "127.0.0.1",
            "127.255.255.254",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.1",
            "100.64.0.1",
            "169.254.169.254",
            "::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:192.168.1.10",
            "::ffff:169.254.169.254",
            "64:ff9b::127.0.0.1",
            "64:ff9b::192.168.0.1",
            "2002:7f00:0001::1",
            "2002:c0a8:0101::1",
        ] {
            assert_eq!(
                classify_ip(ip.parse().unwrap()),
                IpScope::LocalOrPrivate,
                "{ip}"
            );
        }
        // Multicast
        for ip in ["224.0.0.251", "239.255.255.250", "ff02::fb"] {
            assert_eq!(classify_ip(ip.parse().unwrap()), IpScope::Multicast, "{ip}");
        }
        // Broadcast
        assert_eq!(
            classify_ip("255.255.255.255".parse().unwrap()),
            IpScope::Broadcast
        );
    }

    #[test]
    fn rejects_invalid_ports_hosts_and_plans() {
        assert!(validate_bind_port(0).is_ok());
        assert!(validate_bind_port(1024).is_ok());
        assert!(validate_bind_port(5353).is_ok());
        assert!(validate_bind_port(1).is_err());
        assert!(validate_bind_port(80).is_err());
        assert!(validate_bind_port(443).is_err());
        assert!(validate_bind_port(1023).is_err());

        assert!(plan_tcp_connect(tcp_opts("example.com", 0)).is_err());
        assert!(plan_tcp_connect(tcp_opts("", 80)).is_err());
        assert!(plan_tcp_connect(tcp_opts("bad host", 80)).is_err());
        assert!(plan_tcp_connect(tcp_opts("bad\r\nhost", 80)).is_err());

        // UDP public-client must use port 0 and cannot set reuse_address
        assert!(plan_udp_bind(bindings::UdpBindOptions {
            scope: bindings::UdpBindScope::PublicClient,
            port: 9000,
            ipv6: false,
            reuse_address: false,
            event_name: None,
        })
        .is_err());
        assert!(plan_udp_bind(bindings::UdpBindOptions {
            scope: bindings::UdpBindScope::PublicClient,
            port: 0,
            ipv6: false,
            reuse_address: true,
            event_name: None,
        })
        .is_err());
        assert!(plan_udp_bind(bindings::UdpBindOptions {
            scope: bindings::UdpBindScope::Loopback,
            port: 80,
            ipv6: false,
            reuse_address: false,
            event_name: None,
        })
        .is_err());
        assert!(plan_udp_bind(bindings::UdpBindOptions {
            scope: bindings::UdpBindScope::AllInterfaces,
            port: 5353,
            ipv6: false,
            reuse_address: true,
            event_name: None,
        })
        .is_ok());
    }

    #[test]
    fn pem_parser_validates_certificates() {
        let valid = "-----BEGIN CERTIFICATE-----\nAQIDBA==\n-----END CERTIFICATE-----\n";
        let parsed = parse_pem_certificates(&[valid.to_string()]).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].as_ref(), &[1, 2, 3, 4]);

        let multi = format!("{valid}\n{valid}");
        assert_eq!(parse_pem_certificates(&[multi]).unwrap().len(), 2);

        assert!(parse_pem_certificates(&["not a pem".to_string()]).is_err());
        assert!(parse_pem_certificates(&["-----BEGIN CERTIFICATE-----\nAQID".to_string()]).is_err());
        assert!(parse_pem_certificates(&[
            "-----BEGIN CERTIFICATE-----\n!!!invalid!!!\n-----END CERTIFICATE-----".to_string()
        ])
        .is_err());
    }

    #[tokio::test]
    async fn resolve_rejects_forbidden_and_multicast_for_tcp() {
        assert!(resolve_targets(
            "0.0.0.0",
            80,
            bindings::IpVersion::Any,
            Duration::from_secs(2),
            true,
        )
        .await
        .is_err());
        assert!(resolve_targets(
            "224.0.0.251",
            5353,
            bindings::IpVersion::Any,
            Duration::from_secs(2),
            true,
        )
        .await
        .is_err());
        // UDP accepts multicast into the multicast bucket (requiring socket.lan)
        let udp_mc = resolve_targets(
            "224.0.0.251",
            5353,
            bindings::IpVersion::V4,
            Duration::from_secs(2),
            false,
        )
        .await
        .unwrap();
        assert!(udp_mc.public.is_empty());
        assert_eq!(udp_mc.multicast.len(), 1);
        assert!(udp_mc.udp_candidates(false).is_empty());
        assert_eq!(udp_mc.udp_candidates(true).len(), 1);
    }

    #[tokio::test]
    async fn tcp_pull_read_exact_until_peek_and_half_close() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 4];
            sock.read_exact(&mut req).await.unwrap();
            assert_eq!(&req, b"PING");
            // 分两次发，测试 read-until 跨包拼接与 read-exact 超时不丢数据
            sock.write_all(b"HEL").await.unwrap();
            tokio::time::sleep(Duration::from_millis(60)).await;
            sock.write_all(b"LO\r\n123456tail").await.unwrap();
            sock.shutdown().await.unwrap();
        });

        let reg = Arc::new(SocketRegistry::new());
        let plan = plan_tcp_connect(tcp_opts("127.0.0.1", addr.port())).unwrap();
        let info = reg
            .tcp_connect_resolved("test".into(), plan, vec![addr], unused_push())
            .await
            .unwrap();
        assert!(!info.tls);
        assert!(!info.push_mode);

        // 动态调参
        reg.tcp_set_nodelay(info.id, true).unwrap();
        reg.tcp_set_ttl(info.id, 64).unwrap();
        assert!(reg.tcp_set_ttl(info.id, 0).is_err());
        reg.tcp_set_keepalive(
            info.id,
            Some(bindings::TcpKeepalive {
                time_ms: 10_000,
                interval_ms: Some(2_000),
            }),
        )
        .unwrap();
        reg.tcp_set_keepalive(info.id, None).unwrap();

        assert_eq!(reg.tcp_write(info.id, b"PING".to_vec(), None).await.unwrap(), 4);
        reg.tcp_flush(info.id, None).await.unwrap();

        // 短超时：只收到 "HEL" 还没到 "\r\n"，返回 Ok(None) 且不丢 "HEL"
        let early = reg
            .tcp_read_until(info.id, b"\r\n".to_vec(), 64, Some(20))
            .await
            .unwrap();
        assert!(early.is_none());

        // 再读完整一行，应完整包含 "HELLO\r\n"
        let line = reg
            .tcp_read_until(info.id, b"\r\n".to_vec(), 64, Some(2_000))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(line.data, b"HELLO\r\n");
        assert!(!line.eof);

        // peek 不消费
        let peeked = reg.tcp_peek(info.id, 3, Some(2_000)).await.unwrap().unwrap();
        assert_eq!(peeked.data, b"123");
        assert!(!peeked.eof);

        // read_exact 精确读 6 字节（含刚刚 peek 的 "123"）
        let exact = reg
            .tcp_read_exact(info.id, 6, Some(2_000))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(exact.data, b"123456");
        assert!(!exact.eof);

        // 剩余 "tail" 遇到 EOF
        let tail = reg
            .tcp_read_exact(info.id, 10, Some(2_000))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(tail.data, b"tail");
        assert!(tail.eof);

        // 半关闭 + 关闭
        reg.tcp_shutdown(info.id, bindings::ShutdownMode::Write)
            .await
            .unwrap();
        reg.tcp_close(info.id).await.unwrap();
        assert!(reg.tcp_info(info.id).is_err());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn tcp_push_mode_and_pull_to_push_transition() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            sock.write_all(b"FIRST-SECOND").await.unwrap();
            sock.shutdown().await.unwrap();
        });

        let reg = Arc::new(SocketRegistry::new());
        let (push_tx, mut push_rx) = mpsc::unbounded_channel();
        let plan = plan_tcp_connect(tcp_opts("127.0.0.1", addr.port())).unwrap();
        let info = reg
            .tcp_connect_resolved("test".into(), plan, vec![addr], push_tx.clone())
            .await
            .unwrap();

        // 先 peek 6 字节进入 pull_buf，然后切到 push 模式，确认缓冲字节不丢失且按序推送
        let peeked = reg.tcp_peek(info.id, 6, Some(2_000)).await.unwrap().unwrap();
        assert_eq!(peeked.data, b"FIRST-");

        let pushed_info = reg
            .tcp_start_push("test".into(), info.id, "sock.ev".into(), Some(6), push_tx)
            .await
            .unwrap();
        assert!(pushed_info.push_mode);
        // 切推送后拉取调用应报错
        assert!(reg.tcp_read(info.id, 16, Some(100)).await.is_err());

        let mut collected = Vec::new();
        let mut saw_closed = false;
        while let Some(dispatch) = tokio::time::timeout(Duration::from_secs(2), push_rx.recv())
            .await
            .unwrap()
        {
            let outer: serde_json::Value = serde_json::from_str(&dispatch.message).unwrap();
            assert_eq!(outer["host"], true);
            assert_eq!(outer["eventName"], "sock.ev");
            let inner: serde_json::Value =
                serde_json::from_str(outer["payload"].as_str().unwrap()).unwrap();
            let _ = dispatch.done.send(());
            match inner["type"].as_str().unwrap() {
                "tcp-data" => {
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(inner["data"].as_str().unwrap())
                        .unwrap();
                    collected.extend_from_slice(&bytes);
                }
                "tcp-closed" => {
                    assert_eq!(inner["eof"], true);
                    saw_closed = true;
                    break;
                }
                other => panic!("unexpected event {other}"),
            }
        }
        assert_eq!(collected, b"FIRST-SECOND");
        assert!(saw_closed);
        // 对端关闭后推送模式自动清理句柄
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(reg.tcp_info(info.id).is_err());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn tcp_listener_pull_and_push_accept() {
        let reg = Arc::new(SocketRegistry::new());
        let (push_tx, mut push_rx) = mpsc::unbounded_channel();

        // 1. Pull mode listener
        let listen_plan = plan_tcp_listen(bindings::TcpListenOptions {
            port: 0,
            bind_all_interfaces: false,
            ipv6: false,
            backlog: Some(16),
            event_name: None,
            connection_event_name: None,
            push_chunk_size: None,
            nodelay: true,
        })
        .unwrap();
        let linfo = reg
            .tcp_listen("test".into(), listen_plan, push_tx.clone())
            .await
            .unwrap();
        assert_eq!(linfo.local_addr.ip, "127.0.0.1");
        assert!(!linfo.push_mode);

        let client_addr: SocketAddr =
            format!("{}:{}", linfo.local_addr.ip, linfo.local_addr.port)
                .parse()
                .unwrap();
        let client = tokio::spawn(async move {
            let mut s = TcpStream::connect(client_addr).await.unwrap();
            s.write_all(b"hi").await.unwrap();
            let mut resp = [0u8; 2];
            s.read_exact(&mut resp).await.unwrap();
            assert_eq!(&resp, b"ok");
        });

        let accepted = reg
            .tcp_accept("test".into(), linfo.id, Some(2_000), None, None, push_tx.clone())
            .await
            .unwrap()
            .unwrap();
        let data = reg
            .tcp_read_exact(accepted.id, 2, Some(2_000))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(data.data, b"hi");
        reg.tcp_write(accepted.id, b"ok".to_vec(), None)
            .await
            .unwrap();
        client.await.unwrap();
        // 关闭监听器不应影响已接入连接
        reg.tcp_listener_close(linfo.id).await.unwrap();
        assert!(reg.tcp_info(accepted.id).is_ok());
        reg.tcp_close(accepted.id).await.unwrap();

        // 2. Push mode listener + push mode accepted connection
        let push_listen_plan = plan_tcp_listen(bindings::TcpListenOptions {
            port: 0,
            bind_all_interfaces: false,
            ipv6: false,
            backlog: None,
            event_name: Some("srv.ev".into()),
            connection_event_name: Some("conn.ev".into()),
            push_chunk_size: None,
            nodelay: true,
        })
        .unwrap();
        let plinfo = reg
            .tcp_listen("test".into(), push_listen_plan, push_tx)
            .await
            .unwrap();
        assert!(plinfo.push_mode);

        let paddr: SocketAddr = format!("{}:{}", plinfo.local_addr.ip, plinfo.local_addr.port)
            .parse()
            .unwrap();
        let client2 = tokio::spawn(async move {
            let mut s = TcpStream::connect(paddr).await.unwrap();
            s.write_all(b"push-msg").await.unwrap();
            s.shutdown().await.unwrap();
        });

        let mut accepted_id = None;
        let mut received = Vec::new();
        for _ in 0..5 {
            let dispatch = tokio::time::timeout(Duration::from_secs(2), push_rx.recv())
                .await
                .unwrap()
                .unwrap();
            let outer: serde_json::Value = serde_json::from_str(&dispatch.message).unwrap();
            let inner: serde_json::Value =
                serde_json::from_str(outer["payload"].as_str().unwrap()).unwrap();
            let _ = dispatch.done.send(());
            match inner["type"].as_str().unwrap() {
                "tcp-accepted" => {
                    accepted_id = Some(inner["connection"]["id"].as_u64().unwrap() as u32);
                }
                "tcp-data" => {
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(inner["data"].as_str().unwrap())
                        .unwrap();
                    received.extend_from_slice(&bytes);
                }
                "tcp-closed" => break,
                _ => {}
            }
        }
        assert!(accepted_id.is_some());
        assert_eq!(received, b"push-msg");
        client2.await.unwrap();
        reg.close_all();
        assert!(reg.list().tcp_listeners.is_empty());
        assert!(reg.list().tcp_streams.is_empty());
    }

    #[tokio::test]
    async fn udp_pull_push_connected_and_peek() {
        let reg = Arc::new(SocketRegistry::new());
        let (push_tx, mut push_rx) = mpsc::unbounded_channel();

        let plan_a = plan_udp_bind(bindings::UdpBindOptions {
            scope: bindings::UdpBindScope::Loopback,
            port: 0,
            ipv6: false,
            reuse_address: false,
            event_name: None,
        })
        .unwrap();
        let a = reg
            .udp_bind("test".into(), plan_a, push_tx.clone())
            .await
            .unwrap();

        let plan_b = plan_udp_bind(bindings::UdpBindOptions {
            scope: bindings::UdpBindScope::Loopback,
            port: 0,
            ipv6: false,
            reuse_address: false,
            event_name: Some("udp.b".into()),
        })
        .unwrap();
        let b = reg.udp_bind("test".into(), plan_b, push_tx).await.unwrap();

        let addr_a: SocketAddr = format!("{}:{}", a.local_addr.ip, a.local_addr.port)
            .parse()
            .unwrap();
        let addr_b: SocketAddr = format!("{}:{}", b.local_addr.ip, b.local_addr.port)
            .parse()
            .unwrap();

        // A -> B (push)
        let n = reg
            .udp_send_to_resolved(a.id, addr_b, b"hello-udp".to_vec())
            .await
            .unwrap();
        assert_eq!(n, 9);

        let dispatch = tokio::time::timeout(Duration::from_secs(2), push_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let outer: serde_json::Value = serde_json::from_str(&dispatch.message).unwrap();
        assert_eq!(outer["host"], true);
        assert_eq!(outer["eventName"], "udp.b");
        let inner: serde_json::Value =
            serde_json::from_str(outer["payload"].as_str().unwrap()).unwrap();
        let _ = dispatch.done.send(());
        assert_eq!(inner["type"], "udp-datagram");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(inner["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(bytes, b"hello-udp");
        assert_eq!(inner["from"]["port"], a.local_addr.port);

        // B -> A (peek + recv_from)
        reg.udp_send_to_resolved(b.id, addr_a, b"reply".to_vec())
            .await
            .unwrap();
        let peeked = reg.udp_peek_from(a.id, Some(2_000)).await.unwrap().unwrap();
        assert_eq!(peeked.data, b"reply");
        let recvd = reg.udp_recv_from(a.id, Some(2_000)).await.unwrap().unwrap();
        assert_eq!(recvd.data, b"reply");
        assert_eq!(recvd.sender.port, b.local_addr.port);

        // Connected UDP: connect A -> B, B -> A
        reg.udp_connect_resolved(a.id, addr_b).await.unwrap();
        assert!(reg.udp_info(a.id).unwrap().peer_addr.is_some());
        reg.udp_send(a.id, b"conn-msg".to_vec()).await.unwrap();
        let d2 = tokio::time::timeout(Duration::from_secs(2), push_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let _ = d2.done.send(());

        // Options & summary & cleanup
        reg.udp_set_ttl(a.id, 32).unwrap();
        reg.udp_set_multicast_ttl_v4(a.id, 2).unwrap();
        reg.udp_set_multicast_loop_v4(a.id, true).unwrap();
        assert_eq!(reg.list().udp_sockets.len(), 2);

        reg.close_all();
        assert!(reg.list().udp_sockets.is_empty());
    }

    #[tokio::test]
    async fn udp_public_client_drops_loopback_packets_without_lan() {
        let reg = Arc::new(SocketRegistry::new());
        let plan = plan_udp_bind(bindings::UdpBindOptions {
            scope: bindings::UdpBindScope::PublicClient,
            port: 0,
            ipv6: false,
            reuse_address: false,
            event_name: None,
        })
        .unwrap();
        let pub_sock = reg
            .udp_bind("test".into(), plan, unused_push())
            .await
            .unwrap();

        // 外部套接字往该临时端口发一个来自 127.0.0.1 的包
        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        sender
            .send_to(b"spoof-lan", ("127.0.0.1", pub_sock.local_addr.port))
            .await
            .unwrap();

        // 未获批 socket.lan 时，public-client 必须丢弃该私网/回环来源包，超时返回 None
        let recvd = reg.udp_recv_from(pub_sock.id, Some(120)).await.unwrap();
        assert!(recvd.is_none());

        reg.close_all();
    }

    #[tokio::test]
    async fn tcp_close_wakes_blocked_reader() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            let (_s, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
        });

        let reg = Arc::new(SocketRegistry::new());
        let plan = plan_tcp_connect(tcp_opts("127.0.0.1", addr.port())).unwrap();
        let info = reg
            .tcp_connect_resolved("test".into(), plan, vec![addr], unused_push())
            .await
            .unwrap();

        let reg_clone = Arc::clone(&reg);
        let reader = tokio::spawn(async move { reg_clone.tcp_read(info.id, 64, None).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        reg.tcp_close(info.id).await.unwrap();

        let res = tokio::time::timeout(Duration::from_secs(2), reader)
            .await
            .unwrap()
            .unwrap();
        assert!(res.is_err());
    }

    const TEST_CA_PEM: &str = "\
-----BEGIN CERTIFICATE-----
MIIBUDCB+KADAgECAgkAy/gWD2E68c8wCgYIKoZIzj0EAwIwGzEZMBcGA1UEAwwQ
QXN0cm9Cb3ggVGVzdCBDQTAgFw0yNjEyMDQwODIyNDZaGA8yMTI2MTExMDA4MjI0
NlowGzEZMBcGA1UEAwwQQXN0cm9Cb3ggVGVzdCBDQTBZMBMGByqGSM49AgEGCCqG
SM49AwEHA0IABJPWKYLhNOKqGYq0vIGTUCMkYNL8fI82JXF1xdkuJpngZTjI4vHz
XZicA5eDnYyViINItvYriCIzcUL1XcfQFGyjIzAhMA8GA1UdEwEB/wQFMAMBAf8w
DgYDVR0PAQH/BAQDAgEGMAoGCCqGSM49BAMCA0cAMEQCIBgugz+tp2BwuQEDPqEn
3ep2LM9xhAcQuWFkrks6t8L0AiArFSNYZm/S07UIWkLZyjhqVNdTRREwBf4lLmNA
pR3mFA==
-----END CERTIFICATE-----";

    const TEST_SERVER_CERT_PEM: &str = "\
-----BEGIN CERTIFICATE-----
MIIBczCCARmgAwIBAgIJAOJK+CC7Dtb5MAoGCCqGSM49BAMCMBsxGTAXBgNVBAMM
EEFzdHJvQm94IFRlc3QgQ0EwIBcNMjYxMjA0MDgyMjQ2WhgPMjEyNjExMTAwODIy
NDZaMBQxEjAQBgNVBAMMCWxvY2FsaG9zdDBZMBMGByqGSM49AgEGCCqGSM49AwEH
A0IABBrmNAYF5AsjzbJ0m00fgq/2+hiY8QfJaZe6c7WXlnnbWd9nMrWV22FqtQYi
Vup6lchc5Og068hicd1di1Ow0IGjSzBJMAkGA1UdEwQCMAAwCwYDVR0PBAQDAgeA
MBMGA1UdJQQMMAoGCCsGAQUFBwMBMBoGA1UdEQQTMBGCCWxvY2FsaG9zdIcEfwAA
ATAKBggqhkjOPQQDAgNIADBFAiAhhnn/I1RsieOo3zyEn4oUSUEU00bL6APiGfZM
+p/WKAIhALGOQvFGiKteY+iZ1rKoxBqATohPlgQrMQv28rE6F71F
-----END CERTIFICATE-----";

    const TEST_SERVER_KEY_DER_B64: &str = "\
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgVidJNVy6S8MQ9o+d\
EWwMAjTFj5NO2ESF5XbOR7ILmEChRANCAAQa5jQGBeQLI82ydJtNH4Kv9voYmPEH\
yWmXunO1l5Z521nfZzK1ldtharUGIlbqepXIXOToNOvIYnHdXYtTsNCB";

    fn test_tls_acceptor(alpn: Vec<Vec<u8>>) -> tokio_rustls::TlsAcceptor {
        let certs = parse_pem_certificates(&[TEST_SERVER_CERT_PEM.to_string()]).unwrap();
        let key_der = base64::engine::general_purpose::STANDARD
            .decode(TEST_SERVER_KEY_DER_B64.as_bytes())
            .unwrap();
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(key_der.into());
        let mut cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
        cfg.alpn_protocols = alpn;
        tokio_rustls::TlsAcceptor::from(Arc::new(cfg))
    }

    #[tokio::test]
    async fn tcp_tls_direct_and_rejects_untrusted_cert() {
        let acceptor = test_tls_acceptor(vec![b"astro-proto".to_vec()]);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // Connection 1: client rejects untrusted self-signed cert
            if let Ok((s, _)) = listener.accept().await {
                let _ = acceptor.accept(s).await;
            }
            // Connection 2: client pins TEST_CERT_PEM and negotiates ALPN
            let (s, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(s).await.unwrap();
            let mut buf = [0u8; 5];
            tls.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"HELLO");
            tls.write_all(b"WORLD").await.unwrap();
            tls.shutdown().await.unwrap();
        });

        let reg = Arc::new(SocketRegistry::new());

        // 1. Default roots must reject self-signed cert
        let bad_plan = plan_tcp_connect(bindings::TcpConnectOptions {
            tls: Some(bindings::TlsOptions {
                server_name: Some("localhost".into()),
                alpn_protocols: vec!["astro-proto".into()],
                ca_certs_pem: vec![],
            }),
            ..tcp_opts("127.0.0.1", addr.port())
        })
        .unwrap();
        assert!(
            reg.tcp_connect_resolved("test".into(), bad_plan, vec![addr], unused_push())
                .await
                .is_err()
        );

        // 2. Pinned custom CA succeeds and negotiates ALPN
        let good_plan = plan_tcp_connect(bindings::TcpConnectOptions {
            tls: Some(bindings::TlsOptions {
                server_name: Some("localhost".into()),
                alpn_protocols: vec!["astro-proto".into()],
                ca_certs_pem: vec![TEST_CA_PEM.to_string()],
            }),
            ..tcp_opts("127.0.0.1", addr.port())
        })
        .unwrap();
        let info = reg
            .tcp_connect_resolved("test".into(), good_plan, vec![addr], unused_push())
            .await
            .unwrap();
        assert!(info.tls);
        assert_eq!(info.alpn_protocol.as_deref(), Some("astro-proto"));

        reg.tcp_write(info.id, b"HELLO".to_vec(), None)
            .await
            .unwrap();
        reg.tcp_flush(info.id, None).await.unwrap();
        let resp = reg
            .tcp_read_exact(info.id, 5, Some(2_000))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resp.data, b"WORLD");
        reg.tcp_close(info.id).await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn tcp_starttls_upgrade_works_in_place() {
        let acceptor = test_tls_acceptor(vec![b"starttls-v1".to_vec()]);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            sock.write_all(b"220 READY\r\n").await.unwrap();
            let mut cmd = [0u8; 10];
            sock.read_exact(&mut cmd).await.unwrap();
            assert_eq!(&cmd, b"STARTTLS\r\n");
            sock.write_all(b"220 GO\r\n").await.unwrap();

            let mut tls = acceptor.accept(sock).await.unwrap();
            let mut msg = [0u8; 6];
            tls.read_exact(&mut msg).await.unwrap();
            assert_eq!(&msg, b"SECRET");
            tls.write_all(b"ACK-OK").await.unwrap();
            tls.shutdown().await.unwrap();
        });

        let reg = Arc::new(SocketRegistry::new());
        let plan = plan_tcp_connect(tcp_opts("127.0.0.1", addr.port())).unwrap();
        let info = reg
            .tcp_connect_resolved("test".into(), plan, vec![addr], unused_push())
            .await
            .unwrap();
        assert!(!info.tls);

        let banner = reg
            .tcp_read_until(info.id, b"\r\n".to_vec(), 128, Some(2_000))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(banner.data, b"220 READY\r\n");

        reg.tcp_write(info.id, b"STARTTLS\r\n".to_vec(), None)
            .await
            .unwrap();
        let go = reg
            .tcp_read_until(info.id, b"\r\n".to_vec(), 128, Some(2_000))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(go.data, b"220 GO\r\n");

        let upgraded = reg
            .tcp_upgrade_tls(
                info.id,
                bindings::TlsOptions {
                    server_name: Some("localhost".into()),
                    alpn_protocols: vec!["starttls-v1".into()],
                    ca_certs_pem: vec![TEST_CA_PEM.to_string()],
                },
                Some(5_000),
            )
            .await
            .unwrap();
        assert!(upgraded.tls);
        assert_eq!(upgraded.alpn_protocol.as_deref(), Some("starttls-v1"));
        // 再次升级应报错
        assert!(
            reg.tcp_upgrade_tls(
                info.id,
                bindings::TlsOptions {
                    server_name: Some("localhost".into()),
                    alpn_protocols: vec![],
                    ca_certs_pem: vec![TEST_CA_PEM.to_string()],
                },
                Some(5_000),
            )
            .await
            .is_err()
        );

        reg.tcp_write(info.id, b"SECRET".to_vec(), None)
            .await
            .unwrap();
        let resp = reg
            .tcp_read_exact(info.id, 6, Some(2_000))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resp.data, b"ACK-OK");

        reg.tcp_close(info.id).await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn enforces_listener_and_udp_quotas() {
        let reg = Arc::new(SocketRegistry::new());
        for _ in 0..MAX_TCP_LISTENERS {
            let plan = plan_tcp_listen(bindings::TcpListenOptions {
                port: 0,
                bind_all_interfaces: false,
                ipv6: false,
                backlog: None,
                event_name: None,
                connection_event_name: None,
                push_chunk_size: None,
                nodelay: false,
            })
            .unwrap();
            reg.tcp_listen("test".into(), plan, unused_push())
                .await
                .unwrap();
        }
        let extra_listener = plan_tcp_listen(bindings::TcpListenOptions {
            port: 0,
            bind_all_interfaces: false,
            ipv6: false,
            backlog: None,
            event_name: None,
            connection_event_name: None,
            push_chunk_size: None,
            nodelay: false,
        })
        .unwrap();
        assert!(
            reg.tcp_listen("test".into(), extra_listener, unused_push())
                .await
                .is_err()
        );

        for _ in 0..MAX_UDP_SOCKETS {
            let plan = plan_udp_bind(bindings::UdpBindOptions {
                scope: bindings::UdpBindScope::Loopback,
                port: 0,
                ipv6: false,
                reuse_address: false,
                event_name: None,
            })
            .unwrap();
            reg.udp_bind("test".into(), plan, unused_push())
                .await
                .unwrap();
        }
        let extra_udp = plan_udp_bind(bindings::UdpBindOptions {
            scope: bindings::UdpBindScope::Loopback,
            port: 0,
            ipv6: false,
            reuse_address: false,
            event_name: None,
        })
        .unwrap();
        assert!(reg.udp_bind("test".into(), extra_udp, unused_push()).await.is_err());

        reg.close_all();
        assert!(reg.list().tcp_listeners.is_empty());
        assert!(reg.list().udp_sockets.is_empty());
    }

    #[tokio::test]
    async fn enforces_tcp_stream_quota() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept_task = tokio::spawn(async move {
            let mut held = Vec::new();
            for _ in 0..=MAX_TCP_STREAMS {
                if let Ok((s, _)) = listener.accept().await {
                    held.push(s);
                }
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(held);
        });

        let reg = Arc::new(SocketRegistry::new());
        for _ in 0..MAX_TCP_STREAMS {
            let plan = plan_tcp_connect(tcp_opts("127.0.0.1", addr.port())).unwrap();
            reg.tcp_connect_resolved("test".into(), plan, vec![addr], unused_push())
                .await
                .unwrap();
        }
        assert_eq!(reg.list().tcp_streams.len(), MAX_TCP_STREAMS);
        let extra = plan_tcp_connect(tcp_opts("127.0.0.1", addr.port())).unwrap();
        assert!(
            reg.tcp_connect_resolved("test".into(), extra, vec![addr], unused_push())
                .await
                .is_err()
        );

        reg.close_all();
        assert!(reg.list().tcp_streams.is_empty());
        accept_task.abort();
    }

    #[tokio::test]
    async fn tcp_read_until_handles_overlap_and_preserves_buffer_on_max_bytes_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            // "AAAB" with delimiter "AAB": overlapping prefix split across two writes
            s.write_all(b"AA").await.unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
            s.write_all(b"AB0123456789").await.unwrap();
            s.shutdown().await.unwrap();
        });

        let reg = Arc::new(SocketRegistry::new());
        let plan = plan_tcp_connect(tcp_opts("127.0.0.1", addr.port())).unwrap();
        let info = reg
            .tcp_connect_resolved("test".into(), plan, vec![addr], unused_push())
            .await
            .unwrap();

        let matched = reg
            .tcp_read_until(info.id, b"AAB".to_vec(), 16, Some(2_000))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(matched.data, b"AAAB");
        assert!(!matched.eof);

        // max_bytes=5 找不到 "\n"，返回错误但不得丢失已经读入的 5 字节
        assert!(
            reg.tcp_read_until(info.id, b"\n".to_vec(), 5, Some(2_000))
                .await
                .is_err()
        );
        let rest = reg
            .tcp_read_exact(info.id, 10, Some(2_000))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rest.data, b"0123456789");

        // 校验越界参数
        assert!(reg.tcp_read(info.id, 0, Some(100)).await.is_err());
        assert!(
            reg.tcp_write(info.id, vec![0u8; MAX_TCP_WRITE_BYTES + 1], Some(100))
                .await
                .is_err()
        );

        reg.tcp_close(info.id).await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn tcp_push_enforces_backpressure_and_suppresses_closed_on_plugin_close() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            s.write_all(b"AAAA").await.unwrap();
            s.write_all(b"BBBB").await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let reg = Arc::new(SocketRegistry::new());
        let (push_tx, mut push_rx) = mpsc::unbounded_channel();
        // 保持一个发送端克隆，避免任务中止后通道直接返回 None 掩盖真正的消息检查
        let _keep_tx = push_tx.clone();
        let plan = plan_tcp_connect(bindings::TcpConnectOptions {
            event_name: Some("bp".into()),
            push_chunk_size: Some(4),
            ..tcp_opts("127.0.0.1", addr.port())
        })
        .unwrap();
        let info = reg
            .tcp_connect_resolved("test".into(), plan, vec![addr], push_tx)
            .await
            .unwrap();

        // 收到第一块后先不回 done，第二块绝不能提前送来（严格保序 + 背压）
        let first = tokio::time::timeout(Duration::from_secs(2), push_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(80), push_rx.recv())
                .await
                .is_err(),
            "second chunk must wait until first chunk's handler finishes"
        );
        let _ = first.done.send(());

        let second = tokio::time::timeout(Duration::from_secs(2), push_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let _ = second.done.send(());

        // 插件自己 close 后不应再推送 tcp-closed
        reg.tcp_close(info.id).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(80), push_rx.recv())
                .await
                .is_err()
        );
        server.abort();
    }

    #[tokio::test]
    async fn udp_connected_recv_broadcast_multicast_and_close_wakeup() {
        let reg = Arc::new(SocketRegistry::new());
        let plan_a = plan_udp_bind(bindings::UdpBindOptions {
            scope: bindings::UdpBindScope::Loopback,
            port: 0,
            ipv6: false,
            reuse_address: false,
            event_name: None,
        })
        .unwrap();
        let a = reg
            .udp_bind("test".into(), plan_a, unused_push())
            .await
            .unwrap();

        // 未 connect 时 udp_send / udp_recv 均应报错
        assert!(reg.udp_send(a.id, b"x".to_vec()).await.is_err());
        assert!(reg.udp_recv(a.id, Some(50)).await.is_err());
        // 超大数据报报错
        assert!(
            reg.udp_send_to_resolved(
                a.id,
                "127.0.0.1:9999".parse().unwrap(),
                vec![0u8; MAX_UDP_DATAGRAM_BYTES + 1],
            )
            .await
            .is_err()
        );

        let plan_b = plan_udp_bind(bindings::UdpBindOptions {
            scope: bindings::UdpBindScope::Loopback,
            port: 0,
            ipv6: false,
            reuse_address: false,
            event_name: None,
        })
        .unwrap();
        let b = reg
            .udp_bind("test".into(), plan_b, unused_push())
            .await
            .unwrap();

        let addr_a: SocketAddr = format!("{}:{}", a.local_addr.ip, a.local_addr.port)
            .parse()
            .unwrap();
        let addr_b: SocketAddr = format!("{}:{}", b.local_addr.ip, b.local_addr.port)
            .parse()
            .unwrap();

        reg.udp_connect_resolved(a.id, addr_b).await.unwrap();
        reg.udp_connect_resolved(b.id, addr_a).await.unwrap();
        reg.udp_send(a.id, b"ping-conn".to_vec()).await.unwrap();
        let got = reg.udp_recv(b.id, Some(2_000)).await.unwrap().unwrap();
        assert_eq!(got, b"ping-conn");

        // Broadcast 开关与组播校验
        reg.udp_set_broadcast(a.id, true).unwrap();
        reg.udp_set_broadcast(a.id, false).unwrap();
        assert!(reg.udp_join_multicast_v4(a.id, "127.0.0.1", None).is_err());
        assert!(reg.udp_join_multicast_v6(a.id, "ff02::1", 0).is_err());

        // udp_close 应立即唤醒阻塞中的 udp_recv_from
        let reg_clone = Arc::clone(&reg);
        let waiter = tokio::spawn(async move { reg_clone.udp_recv_from(b.id, None).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        reg.udp_close(b.id).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), waiter)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );

        // tcp_listener_close 应立即唤醒阻塞中的 tcp_accept
        let lplan = plan_tcp_listen(bindings::TcpListenOptions {
            port: 0,
            bind_all_interfaces: false,
            ipv6: false,
            backlog: None,
            event_name: None,
            connection_event_name: None,
            push_chunk_size: None,
            nodelay: false,
        })
        .unwrap();
        let linfo = reg
            .tcp_listen("test".into(), lplan, unused_push())
            .await
            .unwrap();
        let reg_clone2 = Arc::clone(&reg);
        let accepter = tokio::spawn(async move {
            reg_clone2
                .tcp_accept("test".into(), linfo.id, None, None, None, unused_push())
                .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        reg.tcp_listener_close(linfo.id).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), accepter)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );

        reg.close_all();
    }

    #[tokio::test]
    async fn ipv6_loopback_tcp_and_udp_work() {
        // 如果测试宿主机禁用了 IPv6 回环，跳过本条
        if TcpListener::bind("[::1]:0").await.is_err() {
            return;
        }
        let reg = Arc::new(SocketRegistry::new());
        let lplan = plan_tcp_listen(bindings::TcpListenOptions {
            port: 0,
            bind_all_interfaces: false,
            ipv6: true,
            backlog: None,
            event_name: None,
            connection_event_name: None,
            push_chunk_size: None,
            nodelay: true,
        })
        .unwrap();
        let linfo = reg
            .tcp_listen("test".into(), lplan, unused_push())
            .await
            .unwrap();
        assert_eq!(linfo.local_addr.ip, "::1");

        let target: SocketAddr = format!("[::1]:{}", linfo.local_addr.port).parse().unwrap();
        let cplan = plan_tcp_connect(bindings::TcpConnectOptions {
            host: "[::1]".into(),
            port: linfo.local_addr.port,
            ip_version: bindings::IpVersion::V6,
            ..tcp_opts("::1", linfo.local_addr.port)
        })
        .unwrap();

        let (client_res, accept_res) = tokio::join!(
            reg.tcp_connect_resolved("test".into(), cplan, vec![target], unused_push()),
            reg.tcp_accept("test".into(), linfo.id, Some(2_000), None, None, unused_push())
        );
        let client = client_res.unwrap();
        let server_conn = accept_res.unwrap().unwrap();
        reg.tcp_write(client.id, b"v6-ok".to_vec(), None)
            .await
            .unwrap();
        let got = reg
            .tcp_read_exact(server_conn.id, 5, Some(2_000))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.data, b"v6-ok");

        // IPv6 UDP
        let uplan = plan_udp_bind(bindings::UdpBindOptions {
            scope: bindings::UdpBindScope::Loopback,
            port: 0,
            ipv6: true,
            reuse_address: false,
            event_name: None,
        })
        .unwrap();
        let u = reg
            .udp_bind("test".into(), uplan, unused_push())
            .await
            .unwrap();
        assert_eq!(u.local_addr.ip, "::1");
        reg.udp_set_multicast_loop_v6(u.id, true).unwrap();
        assert!(reg.udp_set_multicast_loop_v4(u.id, true).is_err());

        let uaddr: SocketAddr = format!("[::1]:{}", u.local_addr.port).parse().unwrap();
        reg.udp_send_to_resolved(u.id, uaddr, b"udp6".to_vec())
            .await
            .unwrap();
        let pkt = reg.udp_recv_from(u.id, Some(2_000)).await.unwrap().unwrap();
        assert_eq!(pkt.data, b"udp6");
        assert_eq!(pkt.sender.ip, "::1");

        reg.close_all();
    }
}
