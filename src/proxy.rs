use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

#[derive(Clone, Debug)]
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

/// Ephemeral local HTTP proxy passed to `Target.createBrowserContext`.
/// Splices raw TCP bytes for `CONNECT` tunnels without terminating TLS so Chromium
/// keeps its native BoringSSL + HTTP/2 fingerprints end-to-end.
pub struct LocalProxyBridge {
    pub local_addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl LocalProxyBridge {
    pub async fn start(upstream: UpstreamProxy) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let local_addr = listener.local_addr()?;
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let upstream = Arc::new(upstream);

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accept_res = listener.accept() => {
                        let Ok((client, _)) = accept_res else { break; };
                        let up = upstream.clone();
                        tokio::spawn(async move {
                            let _ = handle_proxy_client(client, &up).await;
                        });
                    }
                }
            }
        });

        Ok(Self {
            local_addr,
            shutdown_tx: Some(shutdown_tx),
        })
    }

    pub fn browser_context_proxy_arg(&self) -> String {
        format!("http://127.0.0.1:{}", self.local_addr.port())
    }
}

impl Drop for LocalProxyBridge {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

async fn handle_proxy_client(mut client: TcpStream, upstream: &UpstreamProxy) -> Result<()> {
    let mut buf = [0u8; 8192];
    let mut n = 0usize;
    while n < buf.len() {
        let read = client.read(&mut buf[n..]).await?;
        if read == 0 {
            return Ok(());
        }
        n += read;
        if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }

    let req_head = String::from_utf8_lossy(&buf[..n]);
    let first_line = req_head.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");

    let mut remote = if method.eq_ignore_ascii_case("CONNECT") {
        let (target_host, target_port) = parse_host_port(target, 443);
        let stream = match upstream {
            UpstreamProxy::Http {
                host,
                port,
                auth_basic,
            } => {
                http_connect_tunnel(host, *port, auth_basic.as_deref(), target_host, target_port)
                    .await
            }
            UpstreamProxy::Socks5 {
                host,
                port,
                credentials,
            } => socks5_connect(host, *port, credentials.as_ref(), target_host, target_port).await,
        };
        match stream {
            Ok(s) => {
                client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await?;
                s
            }
            Err(e) => {
                let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                return Err(e);
            }
        }
    } else {
        match upstream {
            UpstreamProxy::Http {
                host,
                port,
                auth_basic,
            } => {
                let mut s = TcpStream::connect((host.as_str(), *port)).await?;
                if let Some(b64) = auth_basic {
                    if let Some((head, rest)) = req_head.split_once("\r\n") {
                        let injected =
                            format!("{head}\r\nProxy-Authorization: Basic {b64}\r\n{rest}");
                        s.write_all(injected.as_bytes()).await?;
                    } else {
                        s.write_all(&buf[..n]).await?;
                    }
                } else {
                    s.write_all(&buf[..n]).await?;
                }
                s
            }
            UpstreamProxy::Socks5 {
                host,
                port,
                credentials,
            } => {
                let without_scheme = target.strip_prefix("http://").unwrap_or(target);
                let (authority, path_part) = match without_scheme.split_once('/') {
                    Some((a, p)) => (a, format!("/{p}")),
                    None => (without_scheme, "/".to_string()),
                };
                let (thost, tport) = parse_host_port(authority, 80);
                let mut s = socks5_connect(host, *port, credentials.as_ref(), thost, tport).await?;
                let (_, rest_lines) = req_head.split_once("\r\n").unwrap_or(("", ""));
                let rewritten = format!("{method} {path_part} HTTP/1.1\r\n{rest_lines}");
                s.write_all(rewritten.as_bytes()).await?;
                s
            }
        }
    };

    let _ = tokio::io::copy_bidirectional(&mut client, &mut remote).await;
    Ok(())
}

async fn http_connect_tunnel(
    proxy_host: &str,
    proxy_port: u16,
    auth_basic: Option<&str>,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream> {
    let mut remote = TcpStream::connect((proxy_host, proxy_port)).await?;
    let mut req = format!(
        "CONNECT {target_host}:{target_port} HTTP/1.1\r\nHost: {target_host}:{target_port}\r\n"
    );
    if let Some(b64) = auth_basic {
        req.push_str(&format!("Proxy-Authorization: Basic {b64}\r\n"));
    }
    req.push_str("\r\n");
    remote.write_all(req.as_bytes()).await?;

    let mut rbuf = [0u8; 4096];
    let rn = remote.read(&mut rbuf).await?;
    let rline = String::from_utf8_lossy(&rbuf[..rn]);
    if !rline.starts_with("HTTP/1.1 200") && !rline.starts_with("HTTP/1.0 200") {
        bail!("Upstream HTTP proxy rejected CONNECT: {rline}");
    }
    Ok(remote)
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
    proxy_host: &str,
    proxy_port: u16,
    creds: Option<&(String, String)>,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream> {
    let mut stream = TcpStream::connect((proxy_host, proxy_port)).await?;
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
    let host_bytes = target_host.as_bytes();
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
}
