use crate::engine::{AnthoEngine, EngineMetricsSnapshot};
use anyhow::{Context, Result};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Spawns a lightweight zero-dependency HTTP observability + REST crawl server exposing:
/// - `GET /healthz` — JSON liveness check (`200 OK` when >= 1 worker is healthy, `503` otherwise)
/// - `GET /metrics` — Prometheus text exposition format (`workers`, `active_sessions`, `recycles`, `escalated_hosts`, `asset_cache_*`)
/// - `GET /metrics.json` / `GET /stats` — full JSON [`EngineMetricsSnapshot`]
/// - `POST /crawl` — JSON API accepting [`crate::daemon::DaemonCrawlRequest`] and returning [`crate::daemon::DaemonCrawlMeta`] (+ optional `screenshot_base64`)
/// - `POST /crawl/batch` — Concurrent batch JSON API accepting `[DaemonCrawlRequest, ...]` or `{"requests": [...], "concurrency": N}`
pub async fn serve_metrics_http(bind_addr: &str, engine: Arc<AnthoEngine>) -> Result<SocketAddr> {
    let listener = TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("Failed binding metrics HTTP listener on {bind_addr}"))?;
    let local = listener.local_addr()?;

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let _ = stream.set_nodelay(true);
            let eng = engine.clone();
            tokio::spawn(async move {
                let _ = handle_metrics_conn(stream, eng).await;
            });
        }
    });

    Ok(local)
}

const MAX_HTTP_BODY_BYTES: usize = 4 * 1024 * 1024;

async fn read_http_request(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
) -> Result<Option<(String, String, Vec<u8>, bool)>> {
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break Some(pos + 4);
        }
        let n = tokio::time::timeout(std::time::Duration::from_secs(30), stream.read(&mut tmp))
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or(0);
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 64 * 1024 && !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            return Ok(None);
        }
    };

    let Some(body_start) = header_end else {
        return Ok(None);
    };

    let header_str = String::from_utf8_lossy(&buf[..body_start]);
    let mut lines = header_str.lines();
    let first_line = lines.next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_ascii_uppercase();
    let raw_path = parts.next().unwrap_or("/");
    let version = parts.next().unwrap_or("HTTP/1.1");
    let path = raw_path.split('?').next().unwrap_or("/").to_string();

    let mut content_length: usize = 0;
    let mut keep_alive = version.eq_ignore_ascii_case("HTTP/1.1");
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap_or(0);
            } else if k.trim().eq_ignore_ascii_case("connection") {
                let lv = v.trim().to_ascii_lowercase();
                if lv.contains("close") {
                    keep_alive = false;
                } else if lv.contains("keep-alive") {
                    keep_alive = true;
                }
            }
        }
    }

    if content_length > MAX_HTTP_BODY_BYTES {
        write_http(
            stream,
            "413 Payload Too Large",
            "application/json",
            br#"{"ok":false,"error":"request body exceeds 4 MiB limit"}"#,
            false,
        )
        .await?;
        return Ok(None);
    }

    while buf.len() < body_start + content_length {
        let to_read = (body_start + content_length - buf.len()).min(tmp.len());
        let n = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            stream.read(&mut tmp[..to_read]),
        )
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let total_end = (body_start + content_length).min(buf.len());
    let body = buf[body_start..total_end].to_vec();
    buf.drain(..total_end);

    Ok(Some((method, path, body, keep_alive)))
}

fn crawl_result_to_json(
    meta: &crate::daemon::DaemonCrawlMeta,
    img_bytes: &[u8],
) -> serde_json::Value {
    let mut val = serde_json::to_value(meta).unwrap_or_else(|_| serde_json::json!({}));
    if !img_bytes.is_empty() {
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD.encode(img_bytes);
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "screenshot_base64".to_string(),
                serde_json::Value::String(b64),
            );
        }
    }
    val
}

async fn handle_metrics_conn(mut stream: TcpStream, engine: Arc<AnthoEngine>) -> Result<()> {
    let mut read_buf = Vec::with_capacity(4096);
    for _ in 0..100 {
        let Some((method, path, body, keep_alive)) =
            read_http_request(&mut stream, &mut read_buf).await?
        else {
            break;
        };

        if method == "POST" && path == "/crawl" {
            let req: crate::daemon::DaemonCrawlRequest = match serde_json::from_slice(&body) {
                Ok(r) => r,
                Err(e) => {
                    let err_body = serde_json::json!({
                        "ok": false,
                        "error": format!("Invalid JSON body: {e}")
                    })
                    .to_string();
                    write_http(
                        &mut stream,
                        "400 Bad Request",
                        "application/json",
                        err_body.as_bytes(),
                        keep_alive,
                    )
                    .await?;
                    if !keep_alive {
                        break;
                    }
                    continue;
                }
            };
            let (meta, img_bytes) = crate::daemon::execute_crawl_request(&engine, req).await;
            let val = crawl_result_to_json(&meta, &img_bytes);
            let resp_body = serde_json::to_string(&val).unwrap_or_else(|_| "{}".to_string());
            write_http(
                &mut stream,
                "200 OK",
                "application/json",
                resp_body.as_bytes(),
                keep_alive,
            )
            .await?;
            if !keep_alive {
                break;
            }
            continue;
        }

        if method == "POST" && path == "/crawl/batch" {
            use futures_util::StreamExt as _;
            let parsed: Result<(Vec<crate::daemon::DaemonCrawlRequest>, usize), String> =
                match serde_json::from_slice::<serde_json::Value>(&body) {
                    Ok(serde_json::Value::Array(arr)) => {
                        serde_json::from_value(serde_json::Value::Array(arr))
                            .map(|reqs| (reqs, 8usize))
                            .map_err(|e| format!("Invalid batch array: {e}"))
                    }
                    Ok(serde_json::Value::Object(mut obj)) => {
                        let conc = obj
                            .get("concurrency")
                            .and_then(|v| v.as_u64())
                            .map(|v| v as usize)
                            .unwrap_or(8)
                            .clamp(1, 32);
                        let reqs_val = obj.remove("requests").unwrap_or(serde_json::Value::Null);
                        serde_json::from_value(reqs_val)
                            .map(|reqs| (reqs, conc))
                            .map_err(|e| format!("Invalid `requests` array: {e}"))
                    }
                    Ok(_) => Err("Expected JSON array or {\"requests\": [...]}".to_string()),
                    Err(e) => Err(format!("Invalid JSON body: {e}")),
                };
            let (reqs, conc) = match parsed {
                Ok(v) => v,
                Err(msg) => {
                    let err_body = serde_json::json!({ "ok": false, "error": msg }).to_string();
                    write_http(
                        &mut stream,
                        "400 Bad Request",
                        "application/json",
                        err_body.as_bytes(),
                        keep_alive,
                    )
                    .await?;
                    if !keep_alive {
                        break;
                    }
                    continue;
                }
            };
            let indexed: Vec<(usize, crate::daemon::DaemonCrawlRequest)> =
                reqs.into_iter().enumerate().collect();
            let mut results: Vec<(usize, serde_json::Value)> = futures_util::stream::iter(indexed)
                .map(|(idx, req)| {
                    let eng = engine.clone();
                    async move {
                        let (meta, img_bytes) =
                            crate::daemon::execute_crawl_request(&eng, req).await;
                        (idx, crawl_result_to_json(&meta, &img_bytes))
                    }
                })
                .buffer_unordered(conc)
                .collect()
                .await;
            results.sort_by_key(|(idx, _)| *idx);
            let ordered: Vec<serde_json::Value> = results.into_iter().map(|(_, v)| v).collect();
            let resp_body = serde_json::to_string(&ordered).unwrap_or_else(|_| "[]".to_string());
            write_http(
                &mut stream,
                "200 OK",
                "application/json",
                resp_body.as_bytes(),
                keep_alive,
            )
            .await?;
            if !keep_alive {
                break;
            }
            continue;
        }

        let snap = engine.metrics_snapshot().await;
        match path.as_str() {
            "/healthz" | "/health" => {
                let ok = snap.healthy_workers > 0;
                let status = if ok {
                    "200 OK"
                } else {
                    "503 Service Unavailable"
                };
                let body = serde_json::json!({
                    "ok": ok,
                    "healthy_workers": snap.healthy_workers,
                    "total_workers": snap.total_workers,
                    "active_sessions": snap.active_sessions,
                })
                .to_string();
                write_http(
                    &mut stream,
                    status,
                    "application/json",
                    body.as_bytes(),
                    keep_alive,
                )
                .await?;
            }
            "/metrics" => {
                let body = render_prometheus(&snap);
                write_http(
                    &mut stream,
                    "200 OK",
                    "text/plain; version=0.0.4; charset=utf-8",
                    body.as_bytes(),
                    keep_alive,
                )
                .await?;
            }
            "/metrics.json" | "/stats" => {
                let body = serde_json::to_string_pretty(&snap).unwrap_or_else(|_| "{}".to_string());
                write_http(
                    &mut stream,
                    "200 OK",
                    "application/json",
                    body.as_bytes(),
                    keep_alive,
                )
                .await?;
            }
            _ => {
                write_http(
                    &mut stream,
                    "404 Not Found",
                    "text/plain; charset=utf-8",
                    b"Not Found. Try GET /healthz, /metrics, /metrics.json, or POST /crawl, /crawl/batch\n",
                    keep_alive,
                )
                .await?;
            }
        }
        if !keep_alive {
            break;
        }
    }
    Ok(())
}

async fn write_http(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    keep_alive: bool,
) -> Result<()> {
    let conn_hdr = if keep_alive {
        "Connection: keep-alive\r\nKeep-Alive: timeout=30, max=100"
    } else {
        "Connection: close"
    };
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{conn_hdr}\r\nCache-Control: no-store\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    Ok(())
}

pub fn render_prometheus(snap: &EngineMetricsSnapshot) -> String {
    let mut out = String::with_capacity(1024);
    out.push_str(
        "# HELP anthobrowse_workers_healthy Number of healthy browser worker processes.\n",
    );
    out.push_str("# TYPE anthobrowse_workers_healthy gauge\n");
    out.push_str(&format!(
        "anthobrowse_workers_healthy {}\n",
        snap.healthy_workers
    ));
    out.push_str("# HELP anthobrowse_workers_total Total configured browser worker processes.\n");
    out.push_str("# TYPE anthobrowse_workers_total gauge\n");
    out.push_str(&format!(
        "anthobrowse_workers_total {}\n",
        snap.total_workers
    ));
    out.push_str("# HELP anthobrowse_active_sessions Currently active browser tabs/sessions.\n");
    out.push_str("# TYPE anthobrowse_active_sessions gauge\n");
    out.push_str(&format!(
        "anthobrowse_active_sessions {}\n",
        snap.active_sessions
    ));
    out.push_str(
        "# HELP anthobrowse_peak_active_sessions Peak concurrent sessions observed per worker sum.\n",
    );
    out.push_str("# TYPE anthobrowse_peak_active_sessions gauge\n");
    out.push_str(&format!(
        "anthobrowse_peak_active_sessions {}\n",
        snap.peak_active_sessions
    ));
    out.push_str("# HELP anthobrowse_recycles_total Total zero-downtime worker recycles.\n");
    out.push_str("# TYPE anthobrowse_recycles_total counter\n");
    out.push_str(&format!(
        "anthobrowse_recycles_total {}\n",
        snap.total_recycles
    ));
    out.push_str("# HELP anthobrowse_cached_contexts Currently warm keyed BrowserContexts.\n");
    out.push_str("# TYPE anthobrowse_cached_contexts gauge\n");
    out.push_str(&format!(
        "anthobrowse_cached_contexts {}\n",
        snap.cached_contexts
    ));
    out.push_str(
        "# HELP anthobrowse_escalated_hosts Number of domains currently routed to the fallback proxy.\n",
    );
    out.push_str("# TYPE anthobrowse_escalated_hosts gauge\n");
    out.push_str(&format!(
        "anthobrowse_escalated_hosts {}\n",
        snap.escalated_hosts
    ));
    if let Some(ref c) = snap.asset_cache {
        out.push_str(
            "# HELP anthobrowse_asset_cache_entries Entries in SharedAssetCache RAM LRU.\n",
        );
        out.push_str("# TYPE anthobrowse_asset_cache_entries gauge\n");
        out.push_str(&format!("anthobrowse_asset_cache_entries {}\n", c.entries));
        out.push_str("# HELP anthobrowse_asset_cache_hits_total SharedAssetCache hits.\n");
        out.push_str("# TYPE anthobrowse_asset_cache_hits_total counter\n");
        out.push_str(&format!("anthobrowse_asset_cache_hits_total {}\n", c.hits));
        out.push_str(
            "# HELP anthobrowse_asset_cache_l1_hits_total Hot L1 pre-Base64 cache hits (zero decompression).\n",
        );
        out.push_str("# TYPE anthobrowse_asset_cache_l1_hits_total counter\n");
        out.push_str(&format!(
            "anthobrowse_asset_cache_l1_hits_total {}\n",
            c.l1_hits
        ));
        out.push_str("# HELP anthobrowse_asset_cache_misses_total SharedAssetCache misses.\n");
        out.push_str("# TYPE anthobrowse_asset_cache_misses_total counter\n");
        out.push_str(&format!(
            "anthobrowse_asset_cache_misses_total {}\n",
            c.misses
        ));
        out.push_str(
            "# HELP anthobrowse_asset_cache_compressed_bytes Compressed bytes stored in RAM.\n",
        );
        out.push_str("# TYPE anthobrowse_asset_cache_compressed_bytes gauge\n");
        out.push_str(&format!(
            "anthobrowse_asset_cache_compressed_bytes {}\n",
            c.compressed_bytes
        ));
        out.push_str(
            "# HELP anthobrowse_asset_cache_uncompressed_bytes Uncompressed bytes represented in RAM.\n",
        );
        out.push_str("# TYPE anthobrowse_asset_cache_uncompressed_bytes gauge\n");
        out.push_str(&format!(
            "anthobrowse_asset_cache_uncompressed_bytes {}\n",
            c.uncompressed_bytes
        ));
        out.push_str(
            "# HELP anthobrowse_asset_cache_bytes_saved_total Uncompressed asset bytes served from cache.\n",
        );
        out.push_str("# TYPE anthobrowse_asset_cache_bytes_saved_total counter\n");
        out.push_str(&format!(
            "anthobrowse_asset_cache_bytes_saved_total {}\n",
            c.bytes_saved
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::AssetCacheStats;

    #[test]
    fn renders_prometheus_metrics_with_cache_and_escalation() {
        let snap = EngineMetricsSnapshot {
            healthy_workers: 2,
            total_workers: 2,
            active_sessions: 3,
            peak_active_sessions: 8,
            total_recycles: 5,
            cached_contexts: 4,
            escalated_hosts: 2,
            asset_cache: Some(AssetCacheStats {
                entries: 42,
                hits: 100,
                l1_hits: 75,
                misses: 20,
                compressed_bytes: 250_000,
                uncompressed_bytes: 1_200_000,
                bytes_saved: 5_000_000,
            }),
        };
        let prom = render_prometheus(&snap);
        assert!(prom.contains("anthobrowse_workers_healthy 2"));
        assert!(prom.contains("anthobrowse_escalated_hosts 2"));
        assert!(prom.contains("anthobrowse_asset_cache_hits_total 100"));
        assert!(prom.contains("anthobrowse_asset_cache_l1_hits_total 75"));
        assert!(prom.contains("anthobrowse_asset_cache_bytes_saved_total 5000000"));
    }
}
