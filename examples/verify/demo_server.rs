use anyhow::{bail, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde_json::json;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const TINY_BLUE_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAFklEQVR42mNkYPj/n4EIwDiqYdQABQAA//8N7AQRN0F6AAAAAElFTkSuQmCC";

pub struct VerifyServer {
    pub addr: SocketAddr,
    pub top_image_hits: Arc<AtomicU64>,
    pub deep_image_hits: Arc<AtomicU64>,
    pub prefetched_page_hits: Arc<AtomicU64>,
    pub shared_bundle_hits: Arc<AtomicU64>,
    pub cdn_img_hits: Arc<AtomicU64>,
    pub analytics_stub_hits: Arc<AtomicU64>,
    pub blocked_iframe_hits: Arc<AtomicU64>,
    pub spa_shell_hits: Arc<AtomicU64>,
}

impl VerifyServer {
    pub async fn start() -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let port = addr.port();
        let top_image_hits = Arc::new(AtomicU64::new(0));
        let deep_image_hits = Arc::new(AtomicU64::new(0));
        let prefetched_page_hits = Arc::new(AtomicU64::new(0));
        let shared_bundle_hits = Arc::new(AtomicU64::new(0));
        let cdn_img_hits = Arc::new(AtomicU64::new(0));
        let analytics_stub_hits = Arc::new(AtomicU64::new(0));
        let blocked_iframe_hits = Arc::new(AtomicU64::new(0));
        let spa_shell_hits = Arc::new(AtomicU64::new(0));
        let top_c = top_image_hits.clone();
        let deep_c = deep_image_hits.clone();
        let pref_c = prefetched_page_hits.clone();
        let bundle_c = shared_bundle_hits.clone();
        let img_c = cdn_img_hits.clone();
        let ana_c = analytics_stub_hits.clone();
        let ifr_c = blocked_iframe_hits.clone();
        let spa_c = spa_shell_hits.clone();

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let tc = top_c.clone();
                let dc = deep_c.clone();
                let pc = pref_c.clone();
                let bc = bundle_c.clone();
                let ic = img_c.clone();
                let ac = ana_c.clone();
                let fc = ifr_c.clone();
                let sc = spa_c.clone();
                tokio::spawn(async move {
                    let _ = serve_conn(stream, port, tc, dc, pc, bc, ic, ac, fc, sc).await;
                });
            }
        });

        Ok(Self {
            addr,
            top_image_hits,
            deep_image_hits,
            prefetched_page_hits,
            shared_bundle_hits,
            cdn_img_hits,
            analytics_stub_hits,
            blocked_iframe_hits,
            spa_shell_hits,
        })
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.addr.port())
    }
}

pub async fn start_mock_authenticated_proxy(
    expected_user_pass: &str,
) -> Result<(SocketAddr, Arc<AtomicU64>)> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    let expected_hdr = format!("Basic {}", B64.encode(expected_user_pass.as_bytes()));
    let authed_hits = Arc::new(AtomicU64::new(0));
    let counter = authed_hits.clone();

    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let exp = expected_hdr.clone();
            let c = counter.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                let Ok(n) = client.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let authed = req.lines().any(|l| {
                    if let Some((k, v)) = l.split_once(':') {
                        k.trim().eq_ignore_ascii_case("Proxy-Authorization") && v.trim() == exp
                    } else {
                        false
                    }
                });
                if !authed {
                    let _ = client
                        .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"test\"\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    return;
                }
                c.fetch_add(1, Ordering::Relaxed);

                let first = req.lines().next().unwrap_or("");
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let target = parts.next().unwrap_or("/");

                if method.eq_ignore_ascii_case("CONNECT") {
                    if let Ok(mut upstream) = TcpStream::connect(target).await {
                        let _ = client
                            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                            .await;
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                    }
                } else {
                    let stripped = target.strip_prefix("http://").unwrap_or(target);
                    let (host_port, path) = match stripped.split_once('/') {
                        Some((hp, p)) => (hp, format!("/{p}")),
                        None => (stripped, "/".to_string()),
                    };
                    if let Ok(mut upstream) = TcpStream::connect(host_port).await {
                        let (_, rest) = req.split_once("\r\n").unwrap_or(("", ""));
                        let forwarded = format!("{method} {path} HTTP/1.1\r\n{rest}");
                        let _ = upstream.write_all(forwarded.as_bytes()).await;
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                    }
                }
            });
        }
    });

    Ok((addr, authed_hits))
}

/// Minimal RFC 1928 + RFC 1929 authenticated SOCKS5 proxy for testing `socks5://user:pass@host:port`.
pub async fn start_mock_socks5_proxy(
    expected_user: &str,
    expected_pass: &str,
) -> Result<(SocketAddr, Arc<AtomicU64>)> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    let hits = Arc::new(AtomicU64::new(0));
    let counter = hits.clone();
    let exp_u = expected_user.to_string();
    let exp_p = expected_pass.to_string();

    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let c = counter.clone();
            let u = exp_u.clone();
            let p = exp_p.clone();
            tokio::spawn(async move {
                let mut hdr = [0u8; 2];
                if client.read_exact(&mut hdr).await.is_err() || hdr[0] != 0x05 {
                    return;
                }
                let mut methods = vec![0u8; hdr[1] as usize];
                if client.read_exact(&mut methods).await.is_err() {
                    return;
                }
                if !methods.contains(&0x02) || client.write_all(&[0x05, 0x02]).await.is_err() {
                    return;
                }

                // RFC 1929 username/password subnegotiation
                let mut auth_hdr = [0u8; 2];
                if client.read_exact(&mut auth_hdr).await.is_err() {
                    return;
                }
                let mut ubuf = vec![0u8; auth_hdr[1] as usize];
                if client.read_exact(&mut ubuf).await.is_err() {
                    return;
                }
                let mut plen = [0u8; 1];
                if client.read_exact(&mut plen).await.is_err() {
                    return;
                }
                let mut pbuf = vec![0u8; plen[0] as usize];
                if client.read_exact(&mut pbuf).await.is_err() {
                    return;
                }
                if ubuf != u.as_bytes() || pbuf != p.as_bytes() {
                    let _ = client.write_all(&[0x01, 0x01]).await;
                    return;
                }
                if client.write_all(&[0x01, 0x00]).await.is_err() {
                    return;
                }

                // CONNECT request
                let mut req = [0u8; 4];
                if client.read_exact(&mut req).await.is_err() || req[1] != 0x01 {
                    return;
                }
                let target_host = match req[3] {
                    0x01 => {
                        let mut ip = [0u8; 4];
                        if client.read_exact(&mut ip).await.is_err() {
                            return;
                        }
                        std::net::Ipv4Addr::from(ip).to_string()
                    }
                    0x03 => {
                        let mut dlen = [0u8; 1];
                        if client.read_exact(&mut dlen).await.is_err() {
                            return;
                        }
                        let mut dom = vec![0u8; dlen[0] as usize];
                        if client.read_exact(&mut dom).await.is_err() {
                            return;
                        }
                        String::from_utf8_lossy(&dom).to_string()
                    }
                    _ => return,
                };
                let mut port_b = [0u8; 2];
                if client.read_exact(&mut port_b).await.is_err() {
                    return;
                }
                let target_port = u16::from_be_bytes(port_b);

                let Ok(mut upstream) =
                    TcpStream::connect((target_host.as_str(), target_port)).await
                else {
                    let _ = client
                        .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                        .await;
                    return;
                };
                c.fetch_add(1, Ordering::Relaxed);
                if client
                    .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                    .await
                    .is_err()
                {
                    return;
                }
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            });
        }
    });

    Ok((addr, hits))
}

#[allow(clippy::too_many_arguments)]
async fn serve_conn(
    mut stream: TcpStream,
    port: u16,
    top_img_counter: Arc<AtomicU64>,
    deep_img_counter: Arc<AtomicU64>,
    prefetched_page_counter: Arc<AtomicU64>,
    shared_bundle_counter: Arc<AtomicU64>,
    cdn_img_counter: Arc<AtomicU64>,
    analytics_stub_counter: Arc<AtomicU64>,
    blocked_iframe_counter: Arc<AtomicU64>,
    spa_shell_counter: Arc<AtomicU64>,
) -> Result<()> {
    let mut buf = [0u8; 8192];
    let n = stream.read(&mut buf).await?;
    if n == 0 {
        return Ok(());
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let mut lines = req.lines();
    let req_line = lines.next().unwrap_or("GET / HTTP/1.1");
    let raw_path = req_line.split_whitespace().nth(1).unwrap_or("/");
    let path = raw_path.split('?').next().unwrap_or("/");

    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push(json!([k.trim(), v.trim()]));
        }
    }

    match path {
        "/xorigin-host" => {
            let doc = format!(
                r#"<!DOCTYPE html><html><body>
                    <h1>Property Floorplans Page</h1>
                    <iframe id="xframe" src="http://localhost:{port}/xorigin-child" width="800" height="400"></iframe>
                </body></html>"#
            );
            write_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                None,
                doc.as_bytes(),
            )
            .await?;
        }
        "/xorigin-child" => {
            let doc = br#"<!DOCTYPE html><html><body>
                <h2>Embedded SightMap Floorplans</h2>
                <p>Unit 412 - 1 Bed / 1 Bath - $2,150/mo - Available Now</p>
            </body></html>"#;
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", None, doc).await?;
        }
        "/static-rich" => {
            let etag = "\"static-rich-v1\"";
            let if_none_match = req.lines().any(|l| {
                l.split_once(':').is_some_and(|(k, v)| {
                    k.trim().eq_ignore_ascii_case("if-none-match") && v.trim() == etag
                })
            });
            if if_none_match {
                let hdr = format!(
                    "HTTP/1.1 304 Not Modified\r\nETag: {etag}\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(hdr.as_bytes()).await?;
                return Ok(());
            }
            let body_copy = "Transparent monthly leasing terms with zero hidden fees and instant availability. ".repeat(8);
            let doc = format!(
                r#"<!DOCTYPE html><html><head>
                <title>Static Property Overview</title>
                <meta property="og:title" content="Static Property OG">
                <link rel="canonical" href="https://example.com/static-rich">
                <script type="application/ld+json">{{"@type":"ApartmentComplex","name":"Static Property","offers":{{"price":1650}}}}</script>
                <script id="__NEXT_DATA__" type="application/json">{{"props":{{"pageProps":{{"promo":"Free Parking"}}}}}}</script>
                </head><body><h1>Static Property Overview</h1><p>{body_copy}</p><p>Studio starting at $1,650/mo.</p><p>1 Bedroom starting at $2,050/mo.</p></body></html>"#
            );
            write_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                Some(&format!("ETag: {etag}\r\n")),
                doc.as_bytes(),
            )
            .await?;
        }
        "/sample.pdf" => {
            let pdf = b"%PDF-1.4\n1 0 obj\n<< /Type /Page >>\nendobj\n2 0 obj\n<< /Length 74 >>\nstream\nBT\n/F1 12 Tf\n(Move-In Special: $500 Off First Month) Tj\nET\nendstream\nendobj\n%%EOF\n";
            write_resp(&mut stream, "200 OK", "application/pdf", None, pdf).await?;
        }
        "/auth-login" => {
            let doc = br#"<!DOCTYPE html><html><head><title>Login Complete</title></head><body><h1>Signed In</h1><p>Session cookie issued.</p></body></html>"#;
            write_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                Some("Set-Cookie: ab_auth=secret_token_99; Path=/; HttpOnly\r\n"),
                doc,
            )
            .await?;
        }
        "/auth-api" => {
            let has_cookie = req.lines().any(|l| {
                l.split_once(':').is_some_and(|(k, v)| {
                    k.trim().eq_ignore_ascii_case("cookie") && v.contains("ab_auth=secret_token_99")
                })
            });
            let has_key = req.lines().any(|l| {
                l.split_once(':').is_some_and(|(k, v)| {
                    k.trim().eq_ignore_ascii_case("x-api-key") && v.trim() == "handoff-ok"
                })
            });
            if has_cookie && has_key {
                let filler = "Authenticated resident portal data and leasing summary. ".repeat(10);
                let doc = format!(
                    "<!DOCTYPE html><html><head><title>Member Dashboard</title></head><body><h1>Authenticated Dashboard: Balance $4,200</h1><p>{filler}</p><p>Next payment due on the 1st of the month with autopay enabled.</p><p>Lease term: 12 months with zero outstanding fees.</p></body></html>"
                );
                write_resp(
                    &mut stream,
                    "200 OK",
                    "text/html; charset=utf-8",
                    None,
                    doc.as_bytes(),
                )
                .await?;
            } else {
                write_resp(
                    &mut stream,
                    "401 Unauthorized",
                    "text/plain; charset=utf-8",
                    None,
                    b"Unauthorized",
                )
                .await?;
            }
        }
        "/noisy-carousel" => {
            let doc = br#"<!DOCTYPE html><html><head><title>Noisy Carousel</title></head><body>
                <main><h1>Stable Main Heading</h1><p>Stable pricing: $1,950/mo.</p></main>
                <div class="swiper"><div class="swiper-wrapper"><div class="swiper-slide">Slide 0</div></div></div>
                <script>
                  let n = 0;
                  setInterval(() => {
                    const wrap = document.querySelector('.swiper-wrapper');
                    if (wrap) {
                      const d = document.createElement('div');
                      d.className = 'swiper-slide';
                      d.textContent = 'Slide ' + (++n);
                      wrap.appendChild(d);
                      if (wrap.children.length > 3) wrap.removeChild(wrap.firstChild);
                    }
                  }, 100);
                </script>
            </body></html>"#;
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", None, doc).await?;
        }
        "/spa-shell" => {
            spa_shell_counter.fetch_add(1, Ordering::Relaxed);
            let doc = br#"<!DOCTYPE html><html><head><title>SPA Floorplans</title></head><body>
                <div id="root"></div>
                <script>
                    document.getElementById('root').innerHTML = '<h2>Hydrated SPA Unit #508: $2,499/mo</h2>';
                </script>
            </body></html>"#;
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", None, doc).await?;
        }
        "/proxy-gated" => {
            let via_proxy = headers.iter().any(|h| {
                h.get(0)
                    .and_then(|v| v.as_str())
                    .is_some_and(|k| k.eq_ignore_ascii_case("proxy-authorization"))
            });
            if !via_proxy {
                write_resp(
                    &mut stream,
                    "403 Forbidden",
                    "text/html; charset=utf-8",
                    None,
                    b"<!DOCTYPE html><html><body><h1>Access Denied</h1><p>Direct datacenter IP blocked</p></body></html>",
                )
                .await?;
            } else {
                write_resp(
                    &mut stream,
                    "200 OK",
                    "text/html; charset=utf-8",
                    None,
                    b"<!DOCTYPE html><html><body><h1>Proxy Escalation Succeeded</h1><p>Residential Content Unlocked</p></body></html>",
                )
                .await?;
            }
        }
        "/bandwidth-demo" => {
            let doc = br#"<!DOCTYPE html><html><head>
                <script src="/shared-bundle.js"></script>
                <script src="/analytics-stub.js"></script>
            </head><body>
                <h1>Bandwidth Saver Demo</h1>
                <div id="bundle-out">pending</div>
                <img id="cdn-hero" src="/img-cdn?id=hero" width="200" height="120" alt="hero"/>
                <iframe id="widget-frame" src="/blocked-widget-iframe" width="300" height="150"></iframe>
                <script>
                    if (window.__SHARED_BUNDLE_READY__) {
                        document.getElementById('bundle-out').textContent = 'BUNDLE_OK:' + window.__SHARED_BUNDLE_VERSION__;
                    }
                </script>
            </body></html>"#;
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", None, doc).await?;
        }
        "/blocked-widget-iframe" => {
            blocked_iframe_counter.fetch_add(1, Ordering::Relaxed);
            write_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                None,
                b"<!DOCTYPE html><html><body>HEAVY_WIDGET_IFRAME_LOADED</body></html>",
            )
            .await?;
        }
        "/shared-bundle.js" => {
            shared_bundle_counter.fetch_add(1, Ordering::Relaxed);
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
            let mut body = String::from(
                "window.__SHARED_BUNDLE_READY__ = true; window.__SHARED_BUNDLE_VERSION__ = 'v1';\n",
            );
            for idx in 0..400 {
                body.push_str(&format!(
                    "// shared vendor chunk padding line {idx} — highly compressible JS payload\n"
                ));
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/javascript; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: public, max-age=3600\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).await?;
            stream.write_all(body.as_bytes()).await?;
        }
        "/img-cdn" => {
            cdn_img_counter.fetch_add(1, Ordering::Relaxed);
            let png = B64.decode(TINY_BLUE_PNG_B64)?;
            write_resp(&mut stream, "200 OK", "image/png", None, &png).await?;
        }
        "/analytics-stub.js" => {
            analytics_stub_counter.fetch_add(1, Ordering::Relaxed);
            write_resp(
                &mut stream,
                "200 OK",
                "application/javascript; charset=utf-8",
                None,
                b"window.__ANALYTICS_RAN__ = true;",
            )
            .await?;
        }
        "/prefetched-page" => {
            prefetched_page_counter.fetch_add(1, Ordering::Relaxed);
            write_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                None,
                b"<!DOCTYPE html><html><body>SERVER_FETCHED_NOT_PREFETCHED</body></html>",
            )
            .await?;
        }
        "/prefetched-asset.js" => {
            write_resp(
                &mut stream,
                "200 OK",
                "application/javascript; charset=utf-8",
                None,
                b"window.__PREFETCH_ASSET_LOADED__ = true;",
            )
            .await?;
        }
        "/api/hung-stream" => {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }
        "/hung-request-page" => {
            let mut items = String::new();
            for idx in 0..120 {
                items.push_str(&format!("<div class=\"row\">Row {idx}</div>"));
            }
            let doc = format!(
                "<!DOCTYPE html><html><body><h1>Hung Request Page</h1><section>{items}</section><script>fetch('/api/hung-stream').catch(()=>{{}});</script></body></html>"
            );
            write_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                None,
                doc.as_bytes(),
            )
            .await?;
        }
        "/api/redirect-delay" => {
            tokio::time::sleep(std::time::Duration::from_millis(3200)).await;
            write_resp(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                None,
                br#"{"next":"/js-redirect-dest"}"#,
            )
            .await?;
        }
        "/js-redirect-start" => {
            // Sits at readyState === 'complete' for >3s (exceeding fallback_after=3000ms) with
            // <100 DOM nodes and an in-flight fetch, then redirects to /js-redirect-dest.
            let doc = b"<!DOCTYPE html><html><body><p>Checking session...</p><script>fetch('/api/redirect-delay').then(r=>r.json()).then(d=>{ window.location.replace(d.next); });</script></body></html>";
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", None, doc).await?;
        }
        "/js-redirect-dest" => {
            // Sleeps 200ms on the HTML response so readyState leaves 'complete' during navigation,
            // then loads its data after a 550ms setTimeout (within max_timer_wait only when
            // ready_complete_since was reset).
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let doc = b"<!DOCTYPE html><html><body><main id=\"dest-root\"><p>Loading...</p></main><div id=\"hydrated-root\"></div><script>setTimeout(() => { fetch('/api/slow-hydrate').then(r=>r.json()).then(d=>{ document.getElementById('hydrated-root').innerHTML = '<h2>' + d.headline + '</h2>'; }); }, 550);</script></body></html>";
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", None, doc).await?;
        }
        "/api/deferred-offer" => {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            write_resp(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                None,
                br#"{"title":"Move-In Special","detail":"$500 Off First Month + 6 Weeks Free"}"#,
            )
            .await?;
        }
        "/deferred-popovers" => {
            let doc = br#"<!DOCTYPE html><html><head><style>
.hidden-pop { position:fixed; right:20px; bottom:20px; width:340px; padding:16px; background:#142; color:#fff; z-index:9000; visibility:hidden; opacity:0; }
.hidden-pop.open { visibility:visible; opacity:1; }
</style></head><body>
<main><h1>Community Home</h1><p>Base rent from $1,800/mo.</p><button id="open-click-modal">View Click Deal</button></main>
<div id="dom-delayed-pop" class="hidden-pop" role="dialog">
  <h2>30s Hidden Offer</h2><p>Receive December rent free on 12-month leases!</p>
</div>
<div id="xhr-pop-host"></div>
<div id="click-pop-host"></div>
<script>
  // Case A: Already in HTML, hidden until a 30s timer flips its class.
  setTimeout(() => {
    document.getElementById('dom-delayed-pop').classList.add('open');
  }, 30000);
  // Case B: Not in HTML until a 10s timer fetches from the network and injects a modal.
  setTimeout(() => {
    fetch('/api/deferred-offer').then(r => r.json()).then(d => {
      document.getElementById('xhr-pop-host').innerHTML =
        '<div role="dialog" style="position:fixed;left:20px;bottom:20px;width:360px;padding:16px;background:#222;color:#fff;z-index:9100;"><h2>' + d.title + '</h2><p>' + d.detail + '</p></div>';
    });
  }, 10000);
  // Case C: Slow post-click modal (350ms timer + 250ms XHR).
  document.getElementById('open-click-modal').addEventListener('click', () => {
    setTimeout(() => {
      fetch('/api/deferred-offer').then(r => r.json()).then(d => {
        document.getElementById('click-pop-host').innerHTML =
          '<section id="click-deal-card"><h3>Click Deal Unlocked</h3><p>' + d.detail + '</p></section>';
      });
    }, 350);
  });
</script>
</body></html>"#;
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", None, doc).await?;
        }
        "/overlay-and-settle-edge-cases" => {
            let doc = br#"<!DOCTYPE html><html><body>
<main><h1>Property Home</h1><div id="ticker" style="opacity:1;">Featured Units</div></main>
<!-- Case 1: Promo slide-up banner covered by a higher-z cookie-consent dimming layer -->
<div id="promo-banner" style="position:fixed;left:0;right:0;bottom:0;height:110px;background:#0a3;color:#fff;z-index:900;padding:16px;">
  Receive 1/2 OFF Your First 4 Months of Rent!
</div>
<div id="cookie-dimmer" style="position:fixed;inset:0;background:rgba(0,0,0,0.55);z-index:99999;"></div>
<div id="cookie-dialog" role="dialog" style="position:fixed;left:40px;bottom:40px;width:420px;padding:16px;background:#222;color:#fff;z-index:100000;">
  We use cookies. <button>Accept All</button>
</div>
<!-- Case 2: Zero-height overflow:hidden ancestor containing a position:fixed modal (WordPress Popup Maker pattern) -->
<div id="pum-wrapper" style="height:0;overflow:hidden;">
  <div id="pum-modal" style="position:fixed;top:120px;left:320px;width:540px;padding:24px;background:#fff;color:#111;z-index:9500;">
    <h2>December Rent Special: Waived Admin Fee</h2>
  </div>
</div>
<script>
  // Case 3: Continuous style/class animation + repeating heartbeat timer must NOT stall goto_ready.
  let tick = 0;
  function pulse() {
    tick++;
    const el = document.getElementById('ticker');
    el.style.transform = 'translateX(' + (tick % 5) + 'px)';
    el.className = 'pulse-' + (tick % 2);
    setTimeout(pulse, 120);
  }
  setTimeout(pulse, 120);
</script>
</body></html>"#;
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", None, doc).await?;
        }
        "/dynamic-disclosures" => {
            let doc = br#"<!DOCTYPE html><html><body>
<main>
  <h1>Dynamic Disclosures Demo</h1>
  <div role="tablist">
    <button id="tab-overview" role="tab" aria-selected="true" aria-controls="panel-overview">Overview</button>
    <button id="tab-specials" role="tab" aria-selected="false" aria-controls="panel-specials">Specials</button>
  </div>
  <div id="panel-overview"><p>Standard studio and 1BR apartments.</p></div>
  <div id="panel-specials"></div>
  <div id="fees-box"><button id="btn-load-fees" type="button">Load More Fees</button></div>
  <div class="carousel">
    <button id="carousel-dot" role="tab" aria-selected="false" onclick="window.__badClick = 'carousel-dot';"></button>
  </div>
  <div id="cookie-consent-banner" role="dialog" style="position:fixed;left:0;right:0;bottom:0;background:#111;color:#fff;padding:12px;z-index:9999;">
    <span>We use cookies to improve your experience.</span>
    <button id="btn-cookie-prefs" type="button" aria-haspopup="dialog" onclick="window.__badClick = 'cookie-prefs';">Manage Preferences</button>
    <button id="btn-cookie-accept" type="button" onclick="window.__cookieDismissed = true; document.getElementById('cookie-consent-banner').style.display='none';">Accept All</button>
  </div>
  <div id="guards">
    <button id="btn-sort" aria-expanded="false" onclick="window.__badClick = 'sort';">Sorted by: Price</button>
    <button id="btn-beds" aria-expanded="false" onclick="window.__badClick = 'beds';">All Beds</button>
    <button id="btn-less" data-bs-toggle="collapse" aria-expanded="true" onclick="window.__badClick = 'less';">Read less</button>
    <button id="btn-photos" type="button" onclick="window.__badClick = 'photos';">View All Photos</button>
    <button id="btn-apply" type="button" onclick="window.__badClick = 'apply';">Apply Now</button>
    <a id="link-nav" href="/suite">View All Specials</a>
  </div>
</main>
<script>
  // Switching to Specials tab HIDES Overview panel (tests monotonic snapshot merging: Overview must NOT be lost!).
  document.getElementById('tab-specials').addEventListener('click', () => {
    document.getElementById('panel-overview').style.display = 'none';
    fetch('/api/deferred-offer').then(r => r.json()).then(d => {
      document.getElementById('panel-specials').innerHTML = '<p>Tab XHR Special: ' + d.detail + '</p>';
    });
  });
  // Double-nested reveal: Load More Fees mounts fees + a nested View Restrictions button.
  document.getElementById('btn-load-fees').addEventListener('click', () => {
    setTimeout(() => {
      const box = document.getElementById('fees-box');
      const p = document.createElement('p');
      p.textContent = 'Monthly Trash Fee: $25/mo | Pest Control: $10/mo';
      box.appendChild(p);
      const nestedBtn = document.createElement('button');
      nestedBtn.type = 'button';
      nestedBtn.textContent = 'View Restrictions';
      nestedBtn.addEventListener('click', () => {
        const r = document.createElement('p');
        r.textContent = 'Nested Restriction: 12-month lease minimum';
        box.appendChild(r);
      });
      box.appendChild(nestedBtn);
    }, 150);
  });
</script>
</body></html>"#;
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", None, doc).await?;
        }
        "/fixed-banner-loop" => {
            let doc = br#"<!DOCTYPE html><html><body>
<main><h1>Main Content Under Cookie Banner</h1><p>Visible pricing: $1,950/mo</p></main>
<div id="cookie-banner" role="dialog" style="position:fixed;left:0;right:0;bottom:0;height:140px;background:#111;color:#fff;z-index:9999;padding:16px;">
  We use cookies to personalize content. <button>Accept</button>
</div>
<script>
  // Mimics jQuery measuring a `display: none` element on every style mutation (causes infinite hang).
  const banner = document.getElementById('cookie-banner');
  new MutationObserver(() => {
    if (getComputedStyle(banner).display === 'none') {
      while (true) {}
    }
  }).observe(banner, { attributes: true, attributeFilter: ['style', 'class'] });
</script>
</body></html>"#;
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", None, doc).await?;
        }
        "/product-thumb.png" | "/deep-spot-thumb.png" => {
            if path == "/product-thumb.png" {
                top_img_counter.fetch_add(1, Ordering::Relaxed);
            } else {
                deep_img_counter.fetch_add(1, Ordering::Relaxed);
            }
            let bytes = B64.decode(TINY_BLUE_PNG_B64)?;
            write_resp(&mut stream, "200 OK", "image/png", None, &bytes).await?;
        }
        "/" | "/suite" => {
            write_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                None,
                SUITE_HTML.as_bytes(),
            )
            .await?;
        }
        "/styles.css" => {
            write_resp(
                &mut stream,
                "200 OK",
                "text/css; charset=utf-8",
                None,
                SUITE_CSS.as_bytes(),
            )
            .await?;
        }
        "/hydrate.js" => {
            write_resp(
                &mut stream,
                "200 OK",
                "application/javascript; charset=utf-8",
                None,
                SUITE_JS.as_bytes(),
            )
            .await?;
        }
        "/api/live-stock" => {
            let payload = br#"{"memberPrice":"$219.00","warehouse":"US-EAST-1","units":42}"#;
            write_resp(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                None,
                payload,
            )
            .await?;
        }
        "/echo-headers" => {
            let doc = format!(
                "<!DOCTYPE html><html><body><pre id=\"hdrs\">{}</pre></body></html>",
                json!({ "requestLine": req_line, "headers": headers })
            );
            write_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                None,
                doc.as_bytes(),
            )
            .await?;
        }
        "/cookie-test" => {
            let val = raw_path
                .split("val=")
                .nth(1)
                .unwrap_or("NONE")
                .split('&')
                .next()
                .unwrap_or("NONE");
            let doc =
                format!("<!DOCTYPE html><html><body><div id=\"ck\">{val}</div></body></html>");
            let cookie_hdr = format!("Set-Cookie: session_tag={val}; Path=/\r\n");
            write_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                Some(&cookie_hdr),
                doc.as_bytes(),
            )
            .await?;
        }
        "/dynamic-suite" => {
            write_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                None,
                DYNAMIC_SUITE_HTML.as_bytes(),
            )
            .await?;
        }
        "/multi-step-shadow" => {
            write_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                None,
                MULTI_STEP_SHADOW_HTML.as_bytes(),
            )
            .await?;
        }
        "/shadow-iframe" => {
            write_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                None,
                SHADOW_IFRAME_HTML.as_bytes(),
            )
            .await?;
        }
        "/api/search" => {
            let query = raw_path
                .split("q=")
                .nth(1)
                .and_then(|s| s.split('&').next())
                .unwrap_or("");
            let tier = raw_path
                .split("tier=")
                .nth(1)
                .and_then(|s| s.split('&').next())
                .unwrap_or("standard");
            let body =
                format!(r#"{{"query":"{query}","tier":"{tier}","price":499,"inStock":true}}"#);
            write_resp(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                None,
                body.as_bytes(),
            )
            .await?;
        }
        "/blocked-tracker.js" => {
            write_resp(
                &mut stream,
                "200 OK",
                "application/javascript; charset=utf-8",
                None,
                b"window.__TRACKER_LOADED__ = true;",
            )
            .await?;
        }
        "/googletagmanager.com/gtm.js" => {
            write_resp(
                &mut stream,
                "200 OK",
                "application/javascript; charset=utf-8",
                None,
                b"window.__GTM_POPUP_READY__ = true;",
            )
            .await?;
        }
        "/cf-block" => {
            let body = br#"<!DOCTYPE html><html><head><title>Just a moment...</title></head><body><div id="challenge-running">Checking if the site connection is secure</div><script>setInterval(() => {}, 500);</script></body></html>"#;
            write_resp(
                &mut stream,
                "403 Forbidden",
                "text/html; charset=utf-8",
                Some("cf-ray: 8899abcd1234-DFW\r\n"),
                body,
            )
            .await?;
        }
        "/akamai-block" => {
            let body = br#"<!DOCTYPE html><html><head><title>Access Denied</title></head><body><h1>Access Denied</h1><p>You don't have permission to access this server. Reference #18.2a3b4c5d.1700000000.abcdef</p></body></html>"#;
            write_resp(
                &mut stream,
                "403 Forbidden",
                "text/html; charset=utf-8",
                None,
                body,
            )
            .await?;
        }
        "/slow-hydrate" => {
            write_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                None,
                SLOW_HYDRATE_HTML.as_bytes(),
            )
            .await?;
        }
        "/slow-data.js" => {
            tokio::time::sleep(std::time::Duration::from_millis(220)).await;
            let js = br#"
window.__SLOW_JS_LOADED__ = true;
fetch('/api/slow-hydrate')
  .then(r => r.json())
  .then(d => {
    setTimeout(() => {
      const box = document.getElementById('hydrated-root');
      if (box) {
        box.innerHTML = '<article id="late-floorplans"><h2>' + d.headline + '</h2><p>' + d.units + ' Units Available</p></article>';
      }
    }, 240);
  });
"#;
            write_resp(
                &mut stream,
                "200 OK",
                "application/javascript; charset=utf-8",
                None,
                js,
            )
            .await?;
        }
        "/api/slow-hydrate" => {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let body = br#"{"headline":"Late Hydrated Floorplans","units":18}"#;
            write_resp(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                None,
                body,
            )
            .await?;
        }
        "/carousel" => {
            write_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                None,
                CAROUSEL_HTML.as_bytes(),
            )
            .await?;
        }
        "/disclosures" => {
            write_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                None,
                DISCLOSURES_HTML.as_bytes(),
            )
            .await?;
        }
        _ => {
            write_resp(
                &mut stream,
                "404 Not Found",
                "text/plain",
                None,
                b"not found",
            )
            .await?;
        }
    }
    Ok(())
}

async fn write_resp(
    stream: &mut TcpStream,
    status: &str,
    ctype: &str,
    extra_headers: Option<&str>,
    body: &[u8],
) -> Result<()> {
    let extra = extra_headers.unwrap_or("");
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\n{extra}Content-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    Ok(())
}

pub fn verify_png_signature(bytes: &[u8]) -> Result<(u32, u32)> {
    if bytes.len() < 24 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" {
        bail!("Invalid PNG signature (len={})", bytes.len());
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Ok((w, h))
}

pub fn verify_jpeg_signature(bytes: &[u8]) -> Result<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 || bytes[2] != 0xFF {
        bail!("Invalid JPEG signature (len={})", bytes.len());
    }
    let mut i = 2usize;
    while i + 1 < bytes.len() {
        if bytes[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        if marker == 0xD9 || marker == 0xDA || i + 1 >= bytes.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            break;
        }
        if matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        ) && seg_len >= 7
        {
            let h = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
            let w = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
            return Ok((w, h));
        }
        i += seg_len;
    }
    bail!("JPEG missing SOF dimensions (len={})", bytes.len());
}

const SUITE_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <title>Anthobrowse Zero-Paint &amp; Visibility Suite</title>
  <link rel="stylesheet" href="/styles.css" />
</head>
<body>
  <header class="sticky-banner" id="sticky-top-banner">
    <span>Announcement Bar — Free Express Shipping</span>
  </header>

  <main class="shell">
    <section class="card hero-card" id="hero-card">
      <img src="/product-thumb.png" width="48" height="48" alt="Product thumb" id="hero-img" />
      <div>
        <h1>Anthobrowse Precision Sensor</h1>
        <p class="price" id="target-visible-hero">$249.00</p>
      </div>
    </section>

    <section class="card">
      <div class="is-display-none" id="target-display-none">Draft $99</div>
      <div class="is-visibility-hidden" id="target-visibility-hidden">Hidden SKU</div>
    </section>

    <section class="card is-opacity-zero">
      <div id="target-opacity-zero">Invisible Promo</div>
    </section>

    <section class="card">
      <div class="zero-box" id="target-zero-box">Zero box text</div>
    </section>

    <div class="offscreen-trap" id="target-offscreen">Offscreen honeypot</div>

    <section class="clip-container">
      <div class="clip-spacer">Visible clip header</div>
      <div class="clipped-child" id="target-ancestor-clipped">Clipped below overflow:hidden</div>
    </section>

    <section class="card modal-victim-zone">
      <div class="victim-box" id="target-under-modal">Verified Stock: 42 Units Ready</div>
    </section>

    <div class="under-bottom-bar" id="target-under-sticky-bar">Annual Renewal: $249/yr</div>

    <section class="card honeypot-wrapper">
      <div class="honeypot-bait" id="target-occluded-honeypot">TRAP_DO_NOT_SCRAPE</div>
      <div class="honeypot-cover">Public Spec: Titanium Housing</div>
    </section>

    <section class="card" id="hydration-root">
      <div>Hydrating Next.js RSC stream...</div>
    </section>

    <section class="grid-layout">
      <div class="grid-cell">Throughput</div>
      <div class="grid-cell flex-row">
        <span>Bandwidth:</span>
        <strong id="target-grid-flex">1,280 GB/s</strong>
      </div>
    </section>

    <!-- 2,600px vertical spacer pushing #deep-spot-card far below the 1080px viewport -->
    <div style="height: 2600px;"></div>

    <section class="card deep-spot-card" id="deep-spot-card">
      <img src="/deep-spot-thumb.png" width="40" height="40" alt="Deep spot icon" />
      <div>
        <h3>Below-the-Fold Technical Spec Table (y ~ 3,400px)</h3>
        <p id="deep-lazy-status">Waiting for IntersectionObserver scroll...</p>
      </div>
    </section>
  </main>

  <div class="modal-backdrop" id="cookie-backdrop">
    <div class="modal-dialog" role="dialog" aria-modal="true">
      <h2>Newsletter &amp; Cookie Consent</h2>
      <p>Covering the center stock widget without needing a click to detect or strip!</p>
    </div>
  </div>

  <div class="fixed-bottom-bar" id="consent-bottom-bar" role="dialog">
    Cookie preferences banner covering bottom region.
  </div>

  <script id="__NEXT_DATA__" type="application/json">
    {"props":{"pageProps":{"sku":"GF-249"}}}
  </script>
  <script src="/hydrate.js"></script>
</body>
</html>"#;

const SUITE_CSS: &str = r#"
/* Intentionally set smooth scrolling to prove `behavior: 'instant'` overrides it cleanly! */
html { scroll-behavior: smooth; }
* { box-sizing: border-box; margin: 0; padding: 0; }
body { font-family: system-ui, sans-serif; background: #f8fafc; color: #0f172a; }
.sticky-banner { position: sticky; top: 0; height: 42px; background: #0f172a; color: #fff; z-index: 500; display: flex; align-items: center; padding: 0 20px; }
.shell { width: 920px; margin: 16px auto; display: flex; flex-direction: column; gap: 12px; }
.card { border: 1px solid #cbd5e1; border-radius: 8px; padding: 14px; background: #ffffff; position: relative; }
.hero-card { display: flex; align-items: center; gap: 16px; background: #eff6ff; border-color: #93c5fd; }
.deep-spot-card { display: flex; align-items: center; gap: 16px; background: #fef3c7; border: 2px solid #f59e0b; padding: 18px; }
.price { font-size: 22px; font-weight: 700; color: #1d4ed8; }
.is-display-none { display: none !important; }
.is-visibility-hidden { visibility: hidden; }
.is-opacity-zero { opacity: 0; }
.zero-box { width: 0; height: 0; overflow: hidden; }
.offscreen-trap { position: absolute; left: -9999px; top: -9999px; width: 120px; height: 24px; }
.clip-container { height: 56px; overflow: hidden; border: 1px solid #94a3b8; background: #fff; }
.clip-spacer { height: 84px; background: #e2e8f0; padding: 8px; }
.clipped-child { height: 28px; }
.modal-victim-zone { position: fixed; top: 240px; left: 260px; width: 380px; height: 84px; z-index: 10; background: #dcfce7; border-color: #86efac; }
.victim-box { width: 330px; height: 50px; font-weight: 600; color: #166534; }
.under-bottom-bar { position: fixed; bottom: 10px; left: 140px; width: 340px; height: 36px; z-index: 5; background: #fef9c3; padding: 6px; }
.honeypot-wrapper { position: relative; height: 70px; width: 420px; }
.honeypot-bait { position: absolute; top: 10px; left: 10px; width: 300px; height: 40px; z-index: 1; }
.honeypot-cover { position: absolute; top: 0; left: 0; width: 390px; height: 64px; background-color: rgb(255, 255, 255); z-index: 2; padding: 14px; font-weight: 600; }
.grid-layout { display: grid; grid-template-columns: 1fr 2fr; gap: 10px; width: 640px; }
.grid-cell { padding: 10px; background: #e2e8f0; border-radius: 6px; }
.flex-row { display: flex; align-items: center; justify-content: space-between; }
.modal-backdrop { position: fixed; top: 210px; left: 220px; width: 520px; height: 165px; background-color: rgba(15, 23, 42, 0.93); z-index: 9000; display: flex; align-items: center; justify-content: center; border-radius: 12px; }
.modal-dialog { width: 480px; height: 130px; background-color: rgb(255, 255, 255); z-index: 9001; padding: 18px; border-radius: 8px; }
.fixed-bottom-bar { position: fixed; bottom: 0; left: 0; width: 100vw; height: 62px; background-color: rgb(30, 41, 59); color: #fff; z-index: 8500; display: flex; align-items: center; padding: 0 24px; }
"#;

const SUITE_JS: &str = r#"
(function() {
  fetch('/api/live-stock')
    .then(r => r.json())
    .then(data => {
      requestAnimationFrame(() => {
        const root = document.getElementById('hydration-root');
        if (!root) return;
        root.innerHTML = '';
        const el = document.createElement('div');
        el.id = 'target-hydrated-nextjs';
        el.style.width = '360px';
        el.style.height = '36px';
        el.style.fontWeight = '600';
        el.style.color = '#0369a1';
        el.textContent = 'Member Hydrated Deal: ' + data.memberPrice + ' [' + data.warehouse + ']';
        root.appendChild(el);
        window.__HYDRATED__ = true;
      });
    });

  // Below-the-fold lazy IntersectionObserver mount
  const deepCard = document.getElementById('deep-spot-card');
  if (deepCard && typeof IntersectionObserver === 'function') {
    const io = new IntersectionObserver((entries) => {
      for (const entry of entries) {
        if (entry.isIntersecting) {
          const st = document.getElementById('deep-lazy-status');
          if (st) {
            st.textContent = 'LAZY_MOUNTED: Sub-millisecond Latency Confirmed ($199 Tier)';
            st.style.color = '#b45309';
            st.style.fontWeight = '700';
          }
          window.__DEEP_INTERSECTED__ = true;
          io.disconnect();
        }
      }
    });
    io.observe(deepCard);
  }
})();
"#;

const DYNAMIC_SUITE_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <title>Dynamic Scroll &amp; Timer Suite</title>
  <style>
    html { scroll-behavior: smooth; }
    .reveal-box { opacity: 0; transition: opacity 2.5s ease; padding: 16px; border: 1px solid #cbd5e1; }
    .reveal-box.is-revealed { opacity: 1; }
  </style>
</head>
<body>
  <main>
    <h1>Dynamic Page Header</h1>
    <div id="timer-slot">Waiting on 4s timer...</div>
    <div style="height: 2600px;"></div>
    <section id="scroll-fetch-section" class="reveal-box">
      <div id="scroll-fetch-slot">Not scrolled yet</div>
    </section>
  </main>
  <script>
    // 1. Multi-second delayed promo (normally waits 4,000ms)
    setTimeout(() => {
      const slot = document.getElementById('timer-slot');
      if (slot) slot.innerHTML = '<p id="delayed-promo">4s Delayed Promo: 2 Months Free</p>';
      window.__TIMER_FIRED__ = true;
    }, 4000);

    // 2. Scroll-triggered IntersectionObserver + slow CSS transition + async fetch()
    const sec = document.getElementById('scroll-fetch-section');
    const io = new IntersectionObserver((entries) => {
      for (const e of entries) {
        if (e.isIntersecting) {
          sec.classList.add('is-revealed');
          fetch('/api/live-stock')
            .then(r => r.json())
            .then(data => {
              document.getElementById('scroll-fetch-slot').textContent =
                'Scroll-Triggered Live Price: ' + data.memberPrice + ' (' + data.units + ' units)';
              window.__SCROLL_FETCH_DONE__ = true;
            });
          io.disconnect();
        }
      }
    });
    io.observe(sec);
  </script>
</body>
</html>"#;

const SHADOW_IFRAME_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head><meta charset="utf-8" /></head>
<body style="margin:0;padding:8px;font-family:sans-serif;background:#eef6ff">
  <div id="iframe-badge">Embedded Iframe Widget: Synced</div>
</body>
</html>"#;

const MULTI_STEP_SHADOW_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <title>Multi-Step Shadow Suite</title>
  <script defer src="/blocked-tracker.js"></script>
  <script defer src="/googletagmanager.com/gtm.js"></script>
</head>
<body style="font-family:sans-serif;margin:20px;min-height:2200px">
  <header id="sticky-site-nav" style="position:sticky;top:0;width:100%;height:48px;z-index:500;background:#123;color:#fff"><span style="visibility:visible !important">Nav</span></header>
  <div id="empty-tracker-anchor" style="position:fixed;inset:0;z-index:9999;background:rgba(0,0,0,0);pointer-events:none"></div>
  <div id="offscreen-drawer" style="position:fixed;top:0;left:-500px;width:360px;height:900px;background:#fff;z-index:2000">Offscreen Nav</div>
  <div id="floating-cookie-box" style="position:fixed;bottom:16px;right:16px;width:360px;height:140px;background:#fff;z-index:2000;border:1px solid #333;padding:12px">Accept Cookies</div>
  <div id="hidden-seo" style="display:none">Hidden CMS SEO Junk</div>
  <section id="hero-bg" style="height:100vh;background-image:url('/deep-spot-thumb.png');background-size:cover;padding:24px">
    <div id="host-wrap">
      <div id="shadow-host"><span id="slotted-badge">Slotted Offer Badge</span></div>
    </div>
    <iframe id="inner-frame" src="/shadow-iframe" style="width:320px;height:60px;border:1px solid #ccc;display:block;margin:12px 0"></iframe>

    <form id="search-form" onsubmit="return false;">
      <input id="query-input" type="text" placeholder="Search SKU" />
      <select id="tier-select">
        <option value="standard">Standard</option>
        <option value="pro">Pro</option>
      </select>
      <button id="submit-search" type="button">Search Catalog</button>
    </form>
    <div id="async-mount"></div>
    <div id="search-result"></div>
  </section>
  <div id="concession-dialog" role="dialog" aria-modal="true" style="position:fixed;top:64px;right:24px;width:280px;padding:12px;background:#fff;border:2px solid #222;z-index:900">
    <strong>Concession Special: 11 Weeks Free</strong>
  </div>
  <footer id="deep-shadow-footer" style="margin-top:1100px">Bottom Gallery End</footer>

  <script>
    const host = document.getElementById('shadow-host');
    const root = host.attachShadow({ mode: 'open' });
    root.innerHTML = '<div id="shadow-card" style="padding:12px;border:1px solid #333"><h2 id="shadow-title">Shadow Component Visible Title</h2><slot></slot></div>';

    setTimeout(() => {
      document.getElementById('async-mount').innerHTML = '<div id="ready-target">Hydrated Ready Target</div>';
    }, 100);

    document.getElementById('submit-search').addEventListener('click', async () => {
      const q = document.getElementById('query-input').value;
      const tier = document.getElementById('tier-select').value;
      const resp = await fetch('/api/search?q=' + encodeURIComponent(q) + '&tier=' + encodeURIComponent(tier));
      const data = await resp.json();
      document.getElementById('search-result').innerHTML =
        '<div id="result-banner">Result: ' + data.query + ' [' + data.tier + '] $' + data.price + '</div>';
    });
  </script>
</body>
</html>"#;

const SLOW_HYDRATE_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <title>Async Slow Hydration Fixture</title>
</head>
<body>
  <header><h1>SSR Shell Header</h1></header>
  <main id="hydrated-root"><p id="loading-placeholder">Loading inventory...</p></main>
  <script>
    // Kicks off chained async script -> fetch -> setTimeout DOM mutation after readyState === 'complete'
    window.addEventListener('load', () => {
      setTimeout(() => {
        const s = document.createElement('script');
        s.src = '/slow-data.js';
        document.body.appendChild(s);
      }, 60);
    });
  </script>
</body>
</html>"#;

const CAROUSEL_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <title>Carousel Visibility Fixture</title>
  <style>
    * { box-sizing: border-box; margin: 0; padding: 0; }
    .hero-carousel { width: 1000px; height: 320px; overflow: hidden; }
    .i-amphtml-slides-container { display: flex; width: 1000px; height: 320px; overflow-x: auto; overflow-y: hidden; }
    .i-amphtml-slide-item { flex: 0 0 1000px; width: 1000px; height: 320px; padding: 24px; }
  </style>
</head>
<body>
  <amp-carousel id="hero-banner" class="hero-carousel">
    <div id="slides-track" class="i-amphtml-slides-container">
      <div class="i-amphtml-slide-item">
        <h2>Military Concession $1000 Off</h2>
      </div>
      <div class="i-amphtml-slide-item">
        <h2>Welcome Home Tour</h2>
      </div>
      <div class="i-amphtml-slide-item">
        <h2>1 Month Free Lease Special</h2>
        <img src="/logo.png" alt="Special Banner" style="width:200px;height:80px" />
      </div>
      <div class="i-amphtml-slide-item" style="display:none">
        <div style="overflow:hidden"><h2>Nurse Appreciation Bonus $500</h2></div>
        <span style="display:none">SLIDE_INNER_TRAP</span>
      </div>
    </div>
  </amp-carousel>
  <div class="carousel" style="display:none">
    <div class="carousel-item"><h2>HIDDEN_MOBILE_CAROUSEL</h2></div>
  </div>
  <div style="position:absolute;left:-2000px;top:40px">OUTSIDE_OFFSCREEN_TRAP</div>
  <script>
    const track = document.getElementById('slides-track');
    if (track) track.scrollLeft = 1000;
  </script>
</body>
</html>"#;

const DISCLOSURES_HTML: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <title>Disclosure Visibility Fixture</title>
</head>
<body>
  <header>
    <nav>
      <button aria-expanded="false" aria-controls="nav-menu">Menu</button>
      <div id="nav-menu" style="display:none">NAV_MEGA_MENU_TRAP</div>
    </nav>
  </header>

  <main>
    <section class="fees-tabs">
      <div role="tablist">
        <button role="tab" aria-selected="true" aria-controls="tab-overview">Overview</button>
        <button role="tab" aria-selected="false" aria-controls="tab-fees">Pet Fees</button>
        <button role="tab" aria-selected="false">Amenities Tab</button>
      </div>
      <div id="tab-overview" role="tabpanel"><p>Monthly Base Rent: $1800</p></div>
      <div id="tab-fees" role="tabpanel" hidden style="display:none">
        <p>Pet Fee $350 and Pet Rent $35/mo</p>
        <span style="display:none">INNER_PANEL_TRAP</span>
        <span style="clip:rect(0px,0px,0px,0px);position:absolute">SR_PANEL_TRAP</span>
      </div>
      <div class="tab-pane" style="display:none">
        <p>Amenity Fee $50 Package</p>
      </div>
    </section>

    <details>
      <summary>Parking & Storage</summary>
      <p>Garage Parking $125/mo</p>
    </details>

    <section class="accordion">
      <h3><button aria-expanded="false">Application & Admin</button></h3>
      <div style="max-height:0;overflow:hidden">
        <p>Application & Admin Fee $250</p>
      </div>
    </section>

    <section class="about">
      <p>Short intro... <a href="#" aria-label="Read More">Read More »</a></p>
      <p style="display:none">Full amenity list includes rooftop pool and co-working lounge.</p>
    </section>

    <section class="scroll-reveals">
      <div class="wow fadeIn" style="visibility:hidden;animation-name:none">
        <p>Rooftop Pool &amp; Sky Lounge</p>
      </div>
      <div class="aos-init" data-aos="fade-up" style="opacity:0">
        <p>24-Hour Fitness Center</p>
      </div>
      <div class="jch-amenities__amenity">
        <div>Yoga Studio</div>
        <button type="button" class="jch-amenities__more-icon" onclick="this.parentElement.classList.toggle('active')">+</button>
        <div class="jch-amenities__description" style="opacity:0">Infrared sauna &amp; meditation deck</div>
      </div>
      <ul>
        <li>Resort Pool</li>
        <li style="display:none">EV Charging Stations</li>
      </ul>
      <button type="button">Show more</button>
    </section>

    <a href="#amenitiesModal" data-toggle="modal">+ More Amenities</a>
    <div id="amenitiesModal" class="modal fade" role="dialog" style="display:none">
      <p>Stainless Steel Appliances &amp; Quartz Counters</p>
    </div>

    <a href="#inquiryModal" class="open-modal" data-toggle="modal">Inquire</a>
    <div id="inquiryModal" class="modal" role="dialog" style="display:none">
      <form><input type="email" placeholder="Email" /><span>MODAL_FORM_TRAP</span></form>
    </div>

    <div style="display:none">
      <button aria-expanded="false" aria-controls="hidden-mob">Mob</button>
      <div id="hidden-mob" style="display:none">HIDDEN_MOBILE_ACCORDION_TRAP</div>
    </div>
  </main>
</body>
</html>"##;
