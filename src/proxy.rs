use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{lookup_host, TcpListener, TcpStream};
use tokio::sync::{oneshot, RwLock};

pub const DEFAULT_PROXY_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const PROXY_DNS_CACHE_TTL: Duration = Duration::from_secs(60);

struct ProxyDnsCache {
    host: String,
    port: u16,
    literal: Option<SocketAddr>,
    cached: RwLock<Option<(Vec<SocketAddr>, Instant)>>,
}

impl ProxyDnsCache {
    fn new(host: &str, port: u16) -> Self {
        let literal = host
            .trim_matches(|c| c == '[' || c == ']')
            .parse::<IpAddr>()
            .ok()
            .map(|ip| SocketAddr::new(ip, port));
        Self {
            host: host.to_string(),
            port,
            literal,
            cached: RwLock::new(None),
        }
    }

    async fn connect(&self) -> Result<TcpStream> {
        if let Some(addr) = self.literal {
            return Ok(TcpStream::connect(addr).await?);
        }

        let cached_addrs = {
            let guard = self.cached.read().await;
            guard
                .as_ref()
                .filter(|(_, ts)| ts.elapsed() < PROXY_DNS_CACHE_TTL)
                .map(|(addrs, _)| addrs.clone())
        };
        if let Some(addrs) = cached_addrs {
            if let Ok(stream) = TcpStream::connect(addrs.as_slice()).await {
                return Ok(stream);
            }
            // Invalidate stale entries on connect error before re-resolving
            *self.cached.write().await = None;
        }

        let mut resolved: Vec<SocketAddr> = lookup_host((self.host.as_str(), self.port))
            .await?
            .collect();
        if resolved.is_empty() {
            bail!("Failed to resolve upstream proxy host {}", self.host);
        }
        // Prefer IPv4 records before IPv6 so dual-stack gateways don't stall on dead AAAA routes
        resolved.sort_by_key(|addr| addr.is_ipv6());
        let stream = TcpStream::connect(resolved.as_slice()).await?;
        *self.cached.write().await = Some((resolved, Instant::now()));
        Ok(stream)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpstreamProxy {
    Http {
        host: String,
        port: u16,
        auth_basic: Option<String>,
    },
    Socks5 {
        host: String,
        port: u16,
        credentials: Option<(String, String)>,
    },
}

impl UpstreamProxy {
    pub fn parse(raw: &str) -> Result<Self> {
        let (scheme, rest) = raw.split_once("://").ok_or_else(|| {
            anyhow!("Proxy URL must include scheme (http:// or socks5://): {raw}")
        })?;

        let (creds, host_port) = match rest.rsplit_once('@') {
            Some((c, hp)) => (Some(c), hp),
            None => (None, rest),
        };
        let (host, port_str) = host_port
            .trim_end_matches('/')
            .rsplit_once(':')
            .ok_or_else(|| anyhow!("Proxy URL missing :port in {raw}"))?;
        let port: u16 = port_str.parse().context("Invalid proxy port")?;

        match scheme.to_ascii_lowercase().as_str() {
            "http" => Ok(Self::Http {
                host: host.to_string(),
                port,
                auth_basic: creds.map(|c| B64.encode(c.as_bytes())),
            }),
            "socks5" | "socks5h" => {
                let credentials = match creds {
                    Some(c) => {
                        let (u, p) = c
                            .split_once(':')
                            .ok_or_else(|| anyhow!("SOCKS5 credentials must be user:pass"))?;
                        Some((u.to_string(), p.to_string()))
                    }
                    None => None,
                };
                Ok(Self::Socks5 {
                    host: host.to_string(),
                    port,
                    credentials,
                })
            }
            other => bail!("Unsupported proxy scheme '{other}' (expected http:// or socks5://)"),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ProxyStatsSnapshot {
    pub tunnel_attempts: u64,
    pub tunnel_failures: u64,
    pub last_connect_ms: Option<u64>,
    pub bytes_tunneled: u64,
    pub last_error: Option<String>,
}

#[derive(Default)]
pub struct ProxyBridgeStats {
    tunnel_attempts: AtomicU64,
    tunnel_failures: AtomicU64,
    last_connect_ms: AtomicU64,
    bytes_tunneled: AtomicU64,
    last_error: Mutex<Option<String>>,
}

impl ProxyBridgeStats {
    fn new() -> Self {
        Self {
            tunnel_attempts: AtomicU64::new(0),
            tunnel_failures: AtomicU64::new(0),
            last_connect_ms: AtomicU64::new(u64::MAX),
            bytes_tunneled: AtomicU64::new(0),
            last_error: Mutex::new(None),
        }
    }

    fn record_attempt(&self) {
        self.tunnel_attempts.fetch_add(1, Ordering::Relaxed);
    }

    fn record_connect_ok(&self, elapsed_ms: u64) {
        self.last_connect_ms.store(elapsed_ms, Ordering::Relaxed);
    }

    fn record_error(&self, err: String) {
        self.tunnel_failures.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut g) = self.last_error.lock() {
            *g = Some(err);
        }
    }

    fn add_bytes(&self, bytes: u64) {
        self.bytes_tunneled.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> ProxyStatsSnapshot {
        let ms = self.last_connect_ms.load(Ordering::Relaxed);
        ProxyStatsSnapshot {
            tunnel_attempts: self.tunnel_attempts.load(Ordering::Relaxed),
            tunnel_failures: self.tunnel_failures.load(Ordering::Relaxed),
            last_connect_ms: if ms == u64::MAX { None } else { Some(ms) },
            bytes_tunneled: self.bytes_tunneled.load(Ordering::Relaxed),
            last_error: self.last_error.lock().ok().and_then(|g| g.clone()),
        }
    }
}

/// Ephemeral local HTTP proxy passed to `Target.createBrowserContext`.
/// Splices raw TCP bytes for `CONNECT` tunnels without terminating TLS so Chromium
/// keeps its native BoringSSL + HTTP/2 fingerprints end-to-end.
pub struct LocalProxyBridge {
    pub local_addr: SocketAddr,
    stats: Arc<ProxyBridgeStats>,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl LocalProxyBridge {
    pub async fn start(upstream: UpstreamProxy) -> Result<Self> {
        Self::start_with_timeout(upstream, DEFAULT_PROXY_CONNECT_TIMEOUT).await
    }

    pub async fn start_with_timeout(
        upstream: UpstreamProxy,
        connect_timeout: Duration,
    ) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let local_addr = listener.local_addr()?;
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let dns_cache = Arc::new(match &upstream {
            UpstreamProxy::Http { host, port, .. } | UpstreamProxy::Socks5 { host, port, .. } => {
                ProxyDnsCache::new(host, *port)
            }
        });
        let upstream = Arc::new(upstream);
        let stats = Arc::new(ProxyBridgeStats::new());
        let stats_bg = stats.clone();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accept_res = listener.accept() => {
                        let Ok((client, _)) = accept_res else { break; };
                        let up = upstream.clone();
                        let dns = dns_cache.clone();
                        let st = stats_bg.clone();
                        tokio::spawn(async move {
                            let _ = handle_proxy_client(client, &up, &dns, &st, connect_timeout).await;
                        });
                    }
                }
            }
        });

        Ok(Self {
            local_addr,
            stats,
            shutdown_tx: Some(shutdown_tx),
        })
    }

    pub fn browser_context_proxy_arg(&self) -> String {
        format!("http://127.0.0.1:{}", self.local_addr.port())
    }

    pub fn stats(&self) -> ProxyStatsSnapshot {
        self.stats.snapshot()
    }
}

impl Drop for LocalProxyBridge {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

async fn handle_proxy_client(
    mut client: TcpStream,
    upstream: &UpstreamProxy,
    dns: &ProxyDnsCache,
    stats: &ProxyBridgeStats,
    connect_timeout: Duration,
) -> Result<()> {
    let _ = client.set_nodelay(true);
    let mut buf = [0u8; 8192];
    let mut n = 0usize;
    let mut hdr_end = None;
    while n < buf.len() {
        let read = client.read(&mut buf[n..]).await?;
        if read == 0 {
            return Ok(());
        }
        n += read;
        if let Some(pos) = find_header_end(&buf[..n]) {
            hdr_end = Some(pos);
            break;
        }
    }
    let Some(hdr_end) = hdr_end else {
        let _ = client
            .write_all(b"HTTP/1.1 431 Request Header Fields Too Large\r\n\r\n")
            .await;
        bail!("Proxy request headers exceeded 8 KiB");
    };

    let req_head = String::from_utf8_lossy(&buf[..hdr_end]);
    let client_trailing = &buf[hdr_end..n];
    let first_line = req_head.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");

    stats.record_attempt();
    let t0 = Instant::now();

    let mut remote = if method.eq_ignore_ascii_case("CONNECT") {
        let (target_host, target_port) = parse_host_port(target, 443);
        let fut = async {
            match upstream {
                UpstreamProxy::Http { auth_basic, .. } => {
                    http_connect_tunnel(dns, auth_basic.as_deref(), target_host, target_port).await
                }
                UpstreamProxy::Socks5 { credentials, .. } => {
                    let s =
                        socks5_connect(dns, credentials.as_ref(), target_host, target_port).await?;
                    Ok((s, Vec::new()))
                }
            }
        };
        let (mut stream, upstream_trailing) = match tokio::time::timeout(connect_timeout, fut).await
        {
            Ok(Ok(pair)) => {
                stats.record_connect_ok(t0.elapsed().as_millis() as u64);
                pair
            }
            Ok(Err(e)) => {
                stats.record_error(e.to_string());
                let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                return Err(e);
            }
            Err(_) => {
                let err = anyhow!("Upstream proxy handshake timed out after {connect_timeout:?}");
                stats.record_error(err.to_string());
                let _ = client
                    .write_all(b"HTTP/1.1 504 Gateway Timeout\r\n\r\n")
                    .await;
                return Err(err);
            }
        };
        let _ = stream.set_nodelay(true);
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        if !upstream_trailing.is_empty() {
            client.write_all(&upstream_trailing).await?;
            stats.add_bytes(upstream_trailing.len() as u64);
        }
        if !client_trailing.is_empty() {
            stream.write_all(client_trailing).await?;
            stats.add_bytes(client_trailing.len() as u64);
        }
        stream
    } else {
        let fut = async {
            match upstream {
                UpstreamProxy::Http { auth_basic, .. } => {
                    let mut s = dns.connect().await?;
                    let _ = s.set_nodelay(true);
                    let packet = build_forwarded_http_request(
                        &req_head,
                        client_trailing,
                        None,
                        auth_basic.as_deref(),
                    );
                    s.write_all(&packet).await?;
                    Ok::<TcpStream, anyhow::Error>(s)
                }
                UpstreamProxy::Socks5 { credentials, .. } => {
                    let without_scheme = target.strip_prefix("http://").unwrap_or(target);
                    let (authority, path_part) = match without_scheme.split_once('/') {
                        Some((a, p)) => (a, format!("/{p}")),
                        None => (without_scheme, "/".to_string()),
                    };
                    let (thost, tport) = parse_host_port(authority, 80);
                    let mut s = socks5_connect(dns, credentials.as_ref(), thost, tport).await?;
                    let _ = s.set_nodelay(true);
                    let req_line = format!("{method} {path_part} HTTP/1.1");
                    let packet = build_forwarded_http_request(
                        &req_head,
                        client_trailing,
                        Some(&req_line),
                        None,
                    );
                    s.write_all(&packet).await?;
                    Ok::<TcpStream, anyhow::Error>(s)
                }
            }
        };
        match tokio::time::timeout(connect_timeout, fut).await {
            Ok(Ok(s)) => {
                stats.record_connect_ok(t0.elapsed().as_millis() as u64);
                s
            }
            Ok(Err(e)) => {
                stats.record_error(e.to_string());
                let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                return Err(e);
            }
            Err(_) => {
                let err = anyhow!("Upstream proxy connect timed out after {connect_timeout:?}");
                stats.record_error(err.to_string());
                let _ = client
                    .write_all(b"HTTP/1.1 504 Gateway Timeout\r\n\r\n")
                    .await;
                return Err(err);
            }
        }
    };

    let _ = remote.set_nodelay(true);
    if let Ok((up_bytes, down_bytes)) =
        tokio::io::copy_bidirectional(&mut client, &mut remote).await
    {
        stats.add_bytes(up_bytes + down_bytes);
    }
    Ok(())
}

#[inline]
fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

/// Rewrites plain-HTTP headers cleanly so `Connection: close` prevents un-rewritten keep-alive
/// requests from bypassing `Proxy-Authorization` or URI rewriting while keeping binary body intact.
fn build_forwarded_http_request(
    req_head: &str,
    body_prefix: &[u8],
    override_request_line: Option<&str>,
    auth_basic: Option<&str>,
) -> Vec<u8> {
    let header_block = req_head.strip_suffix("\r\n\r\n").unwrap_or(req_head);
    let mut lines = header_block.split("\r\n");
    let first_line = lines.next().unwrap_or("");
    let mut out = String::with_capacity(req_head.len() + 96);
    out.push_str(override_request_line.unwrap_or(first_line));
    out.push_str("\r\n");

    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, _)) = line.split_once(':') {
            let trimmed = name.trim();
            if trimmed.eq_ignore_ascii_case("Connection")
                || trimmed.eq_ignore_ascii_case("Proxy-Connection")
                || trimmed.eq_ignore_ascii_case("Proxy-Authorization")
            {
                continue;
            }
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    out.push_str("Connection: close\r\n");
    out.push_str("Proxy-Connection: close\r\n");
    if let Some(b64) = auth_basic {
        out.push_str("Proxy-Authorization: Basic ");
        out.push_str(b64);
        out.push_str("\r\n");
    }
    out.push_str("\r\n");

    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(body_prefix);
    bytes
}

async fn http_connect_tunnel(
    dns: &ProxyDnsCache,
    auth_basic: Option<&str>,
    target_host: &str,
    target_port: u16,
) -> Result<(TcpStream, Vec<u8>)> {
    let mut remote = dns.connect().await?;
    let _ = remote.set_nodelay(true);
    let mut req = format!(
        "CONNECT {target_host}:{target_port} HTTP/1.1\r\nHost: {target_host}:{target_port}\r\n"
    );
    if let Some(b64) = auth_basic {
        req.push_str(&format!("Proxy-Authorization: Basic {b64}\r\n"));
    }
    req.push_str("\r\n");
    remote.write_all(req.as_bytes()).await?;

    let mut rbuf = [0u8; 8192];
    let mut rn = 0usize;
    let mut hdr_end = None;
    while rn < rbuf.len() {
        let read = remote.read(&mut rbuf[rn..]).await?;
        if read == 0 {
            break;
        }
        rn += read;
        if let Some(pos) = find_header_end(&rbuf[..rn]) {
            hdr_end = Some(pos);
            break;
        }
    }
    let Some(hdr_end) = hdr_end else {
        let preview = String::from_utf8_lossy(&rbuf[..rn]);
        bail!("Incomplete upstream HTTP CONNECT response: {preview}");
    };
    let hdr_text = String::from_utf8_lossy(&rbuf[..hdr_end]);
    let status_line = hdr_text.lines().next().unwrap_or("").trim();
    let lower = status_line.to_ascii_lowercase();
    if !lower.starts_with("http/1.1 200") && !lower.starts_with("http/1.0 200") {
        bail!("Upstream HTTP proxy rejected CONNECT: {status_line}");
    }
    let trailing = rbuf[hdr_end..rn].to_vec();
    Ok((remote, trailing))
}

fn parse_host_port(s: &str, default_port: u16) -> (&str, u16) {
    if let Some((h, p)) = s.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            return (h, port);
        }
    }
    (s, default_port)
}

async fn socks5_connect(
    dns: &ProxyDnsCache,
    creds: Option<&(String, String)>,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream> {
    let host_bytes = target_host.as_bytes();
    if host_bytes.len() > 255 {
        bail!("Target hostname exceeds 255-byte SOCKS5 limit");
    }
    let mut stream = dns.connect().await?;
    let _ = stream.set_nodelay(true);
    let greeting: &[u8] = if creds.is_some() {
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };
    stream.write_all(greeting).await?;

    let mut method_resp = [0u8; 2];
    stream.read_exact(&mut method_resp).await?;
    if method_resp[0] != 0x05 {
        bail!("Invalid SOCKS5 version byte");
    }
    match method_resp[1] {
        0x00 => {}
        0x02 => {
            let (user, pass) =
                creds.ok_or_else(|| anyhow!("SOCKS5 proxy requested credentials"))?;
            let mut auth_pkt = Vec::with_capacity(3 + user.len() + pass.len());
            auth_pkt.push(0x01);
            auth_pkt.push(user.len() as u8);
            auth_pkt.extend_from_slice(user.as_bytes());
            auth_pkt.push(pass.len() as u8);
            auth_pkt.extend_from_slice(pass.as_bytes());
            stream.write_all(&auth_pkt).await?;
            let mut auth_resp = [0u8; 2];
            stream.read_exact(&mut auth_resp).await?;
            if auth_resp[1] != 0x00 {
                bail!("SOCKS5 authentication failed");
            }
        }
        other => bail!("SOCKS5 proxy rejected auth methods: {other}"),
    }

    // Domain-name CONNECT (ATYP = 0x03) delegates DNS resolution to the proxy
    let mut req = Vec::with_capacity(7 + host_bytes.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, host_bytes.len() as u8]);
    req.extend_from_slice(host_bytes);
    req.extend_from_slice(&target_port.to_be_bytes());
    stream.write_all(&req).await?;

    let mut hdr = [0u8; 4];
    stream.read_exact(&mut hdr).await?;
    if hdr[1] != 0x00 {
        bail!("SOCKS5 connect failed with code {}", hdr[1]);
    }
    let skip_len = match hdr[3] {
        0x01 => 6,
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await?;
            len[0] as usize + 2
        }
        0x04 => 18,
        other => bail!("Unknown SOCKS5 address type {other}"),
    };
    let mut skip = vec![0u8; skip_len];
    stream.read_exact(&mut skip).await?;

    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proxy_schemes_and_rejects_invalid() {
        let cases = [
            ("http://user1:pass1@127.0.0.1:8080", true),
            ("socks5h://u:p@proxy.example.com:1080/", true),
            ("socks5://127.0.0.1:1080", true),
            ("ftp://127.0.0.1:21", false),
            ("http://missingport", false),
        ];
        for (input, expect_ok) in cases {
            assert_eq!(UpstreamProxy::parse(input).is_ok(), expect_ok, "{input}");
        }
    }

    #[tokio::test]
    async fn bridge_handles_fragmented_connect_and_timeout() {
        // 1. Mock proxy returning HTTP 200 CONNECT header split across two chunks
        let proxy_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = proxy_listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf).await;
                let _ = s.write_all(b"HTTP/1.1 200 ").await;
                tokio::time::sleep(Duration::from_millis(15)).await;
                let _ = s.write_all(b"Connection Established\r\n\r\n").await;
                let mut echo = [0u8; 64];
                if let Ok(n) = s.read(&mut echo).await {
                    let _ = s.write_all(&echo[..n]).await;
                }
            }
        });

        let up = UpstreamProxy::parse(&format!("http://{proxy_addr}")).unwrap();
        let bridge = LocalProxyBridge::start_with_timeout(up, Duration::from_secs(2))
            .await
            .unwrap();
        let mut client = TcpStream::connect(bridge.local_addr).await.unwrap();
        client
            .write_all(b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n")
            .await
            .unwrap();
        let mut resp = [0u8; 128];
        let n = client.read(&mut resp).await.unwrap();
        assert!(String::from_utf8_lossy(&resp[..n]).starts_with("HTTP/1.1 200"));
        client.write_all(b"PING").await.unwrap();
        let n2 = client.read(&mut resp).await.unwrap();
        assert_eq!(&resp[..n2], b"PING");
        drop(client);
        tokio::time::sleep(Duration::from_millis(30)).await;
        let st = bridge.stats();
        assert_eq!(st.tunnel_attempts, 1);
        assert_eq!(st.tunnel_failures, 0);
        assert!(st.last_connect_ms.is_some());
        assert!(st.bytes_tunneled >= 8);

        // 2. Stalling proxy triggers fast timeout instead of hanging
        let stall_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let stall_addr = stall_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((_s, _)) = stall_listener.accept().await else {
                return;
            };
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let stall_up = UpstreamProxy::parse(&format!("http://{stall_addr}")).unwrap();
        let stall_bridge =
            LocalProxyBridge::start_with_timeout(stall_up, Duration::from_millis(120))
                .await
                .unwrap();
        let mut sc = TcpStream::connect(stall_bridge.local_addr).await.unwrap();
        sc.write_all(b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n")
            .await
            .unwrap();
        let mut sresp = [0u8; 128];
        let sn = sc.read(&mut sresp).await.unwrap();
        assert!(String::from_utf8_lossy(&sresp[..sn]).starts_with("HTTP/1.1 504"));
        let sst = stall_bridge.stats();
        assert_eq!(sst.tunnel_failures, 1);
        assert!(sst.last_error.is_some());
    }

    #[tokio::test]
    async fn connect_preserves_coalesced_trailing_bytes_and_plain_http_auth_forces_close() {
        // 1. Upstream sends early payload bytes in the same chunk as `200 Connection Established`
        let early_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let early_addr = early_listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = early_listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(b"HTTP/1.1 200 Connection Established\r\nProxy-Agent: test\r\n\r\nEARLY_HELLO")
                    .await;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });

        let up = UpstreamProxy::parse(&format!("http://{early_addr}")).unwrap();
        let bridge = LocalProxyBridge::start_with_timeout(up, Duration::from_secs(2))
            .await
            .unwrap();
        let mut client = TcpStream::connect(bridge.local_addr).await.unwrap();
        client
            .write_all(b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n")
            .await
            .unwrap();
        let mut resp = Vec::new();
        let mut tmp = [0u8; 128];
        while !resp.windows(11).any(|w| w == b"EARLY_HELLO") {
            let n = client.read(&mut tmp).await.unwrap();
            assert!(
                n > 0,
                "Unexpected EOF before EARLY_HELLO, got: {:?}",
                String::from_utf8_lossy(&resp)
            );
            resp.extend_from_slice(&tmp[..n]);
        }
        assert!(String::from_utf8_lossy(&resp).starts_with("HTTP/1.1 200 Connection Established"));

        // 2. Plain HTTP forwarding injects Proxy-Authorization, sets Connection: close, preserves POST body
        let raw_req = "GET http://example.com/item HTTP/1.1\r\nHost: example.com\r\nProxy-Connection: keep-alive\r\nConnection: keep-alive\r\n\r\n";
        let forwarded = build_forwarded_http_request(raw_req, b"BODY", None, Some("dXNlcjpwYXNz"));
        let forwarded_str = String::from_utf8_lossy(&forwarded);
        assert!(forwarded_str.contains("Proxy-Authorization: Basic dXNlcjpwYXNz\r\n"));
        assert!(forwarded_str.contains("Connection: close\r\n"));
        assert!(forwarded_str.contains("Proxy-Connection: close\r\n"));
        assert!(!forwarded_str.contains("keep-alive"));
        assert!(forwarded_str.ends_with("\r\n\r\nBODY"));
    }

    #[tokio::test]
    async fn dns_cache_resolves_and_caches_hostname_and_literal() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((s, _)) = listener.accept().await else {
                    break;
                };
                drop(s);
            }
        });

        let lit_cache = ProxyDnsCache::new("127.0.0.1", port);
        assert!(lit_cache.literal.is_some());
        drop(lit_cache.connect().await.unwrap());

        let host_cache = ProxyDnsCache::new("localhost", port);
        assert!(host_cache.literal.is_none());
        drop(host_cache.connect().await.unwrap());
        {
            let guard = host_cache.cached.read().await;
            let (addrs, _) = guard.as_ref().expect("expected populated DNS cache");
            assert!(!addrs.is_empty());
        }
        drop(host_cache.connect().await.unwrap());
    }
}
