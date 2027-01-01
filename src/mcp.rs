use crate::daemon::{execute_crawl_request, DaemonCrawlRequest, DaemonScreenshotSpec};
use crate::engine::{AnthoEngine, EngineConfig};
use crate::session::DynamicLoadOptions;
use crate::visibility::VisibleExtractOptions;
use anyhow::Result;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use serde_json::{json, Value};
use std::io::{BufRead as _, Write as _};
use std::sync::Arc;
use tokio::sync::OnceCell;

/// Configuration for `anthobrowse mcp` (Model Context Protocol JSON-RPC 2.0 stdio server).
#[derive(Clone, Debug)]
pub struct McpServerConfig {
    pub engine_config: EngineConfig,
    pub default_bandwidth_saver: bool,
    pub default_http_first: bool,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            engine_config: EngineConfig {
                worker_processes: 1,
                prewarm_tabs_per_worker: 1,
                ..Default::default()
            },
            default_bandwidth_saver: true,
            default_http_first: true,
        }
    }
}

/// Returns the static MCP `tools/list` schema for Anthobrowse.
pub fn mcp_tools_schema() -> Value {
    #[allow(unused_mut)]
    let mut tools = vec![
        json!({
            "name": "anthobrowse_crawl",
            "description": "Crawl a URL using Anthobrowse (0-FPS headless Chrome with optional HTTP-first static/PDF fast path, visible-only text extraction, JSON-LD/OpenGraph/__NEXT_DATA__ structured extraction, and change-detection).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Target HTTP(S) URL to crawl." },
                    "visible_only": { "type": "boolean", "default": true, "description": "Extract human-visible text blocks and overlays." },
                    "extract_structured": { "type": "boolean", "default": true, "description": "Extract JSON-LD, OpenGraph, canonical, and __NEXT_DATA__." },
                    "http_first": { "type": "boolean", "default": true, "description": "Try plain HTTP/PDF fast path before spawning Chrome." },
                    "bandwidth_saver": { "type": "boolean", "default": true, "description": "Enable shared compressed cache + analytics/social stubbing." },
                    "force_dynamic": { "type": "boolean", "default": false, "description": "Trigger lazy-load scroll, deferred timers, and cookie dismissal." },
                    "if_none_match": { "type": "string", "description": "Optional ETag for HTTP 304 conditional fetch." },
                    "previous_content_hash": { "type": "string", "description": "Optional prior content_hash to detect unchanged pages." }
                },
                "required": ["url"]
            }
        }),
        json!({
            "name": "anthobrowse_extract_pdf",
            "description": "Fetch a PDF URL and extract its text in pure Rust (zero Chrome CPU).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "HTTP(S) URL pointing to a PDF document." }
                },
                "required": ["url"]
            }
        }),
        json!({
            "name": "anthobrowse_screenshot",
            "description": "Capture an on-demand JPEG screenshot of a URL with optional overlay stripping and full-page capture.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Target HTTP(S) URL." },
                    "full_page": { "type": "boolean", "default": false },
                    "strip_overlays": { "type": "boolean", "default": true }
                },
                "required": ["url"]
            }
        }),
    ];

    #[cfg(feature = "decision")]
    tools.push(json!({
        "name": "anthobrowse_investigate",
        "description": "Run an autonomous decision-model investigation on a website to answer a goal or audit checklist.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "url": { "type": "string", "description": "Starting HTTP(S) URL." },
                "goal": { "type": "string", "description": "Natural-language investigation goal." },
                "max_steps": { "type": "integer", "default": 6 },
                "parallel_branches": { "type": "integer", "default": 1 }
            },
            "required": ["url", "goal"]
        }
    }));

    json!({ "tools": tools })
}

/// Handle a single JSON-RPC 2.0 MCP message. Returns `None` for notifications that require no reply.
pub async fn handle_mcp_request(
    msg: Value,
    cfg: &McpServerConfig,
    engine_cell: &OnceCell<Arc<AnthoEngine>>,
) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");

    // Notifications have no `id` and expect no response.
    if id.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let id = id.unwrap();

    match method {
        "initialize" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "anthobrowse",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        })),
        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        })),
        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": mcp_tools_schema()
        })),
        "tools/call" => {
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let res = dispatch_tool_call(name, &args, cfg, engine_cell).await;
            match res {
                Ok(tool_result) => Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": tool_result
                })),
                Err(err) => Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "isError": true,
                        "content": [{ "type": "text", "text": format!("{err:#}") }]
                    }
                })),
            }
        }
        _ => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("Method not found: {method}")
            }
        })),
    }
}

async fn get_or_launch_engine(
    cfg: &McpServerConfig,
    cell: &OnceCell<Arc<AnthoEngine>>,
) -> Result<Arc<AnthoEngine>> {
    cell.get_or_try_init(|| async { AnthoEngine::launch(cfg.engine_config.clone()).await })
        .await
        .cloned()
}

async fn dispatch_tool_call(
    name: &str,
    args: &Value,
    cfg: &McpServerConfig,
    engine_cell: &OnceCell<Arc<AnthoEngine>>,
) -> Result<Value> {
    match name {
        "anthobrowse_extract_pdf" => {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("Missing required argument `url`"))?;
            let pdf = crate::pdf::fetch_and_extract_pdf(url, None, false, 20_000).await?;
            let text = serde_json::to_string_pretty(&pdf)?;
            Ok(json!({
                "content": [{ "type": "text", "text": text }]
            }))
        }
        "anthobrowse_crawl" => {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("Missing required argument `url`"))?
                .to_string();
            let visible_only = args
                .get("visible_only")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let extract_structured = args
                .get("extract_structured")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let http_first = args
                .get("http_first")
                .and_then(Value::as_bool)
                .unwrap_or(cfg.default_http_first);
            let bandwidth_saver = args
                .get("bandwidth_saver")
                .and_then(Value::as_bool)
                .unwrap_or(cfg.default_bandwidth_saver);
            let force_dynamic = args
                .get("force_dynamic")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let req = DaemonCrawlRequest {
                url,
                extract_visible: visible_only.then(VisibleExtractOptions::default),
                extract_structured,
                http_first,
                bandwidth_saver,
                force_dynamic: force_dynamic.then(DynamicLoadOptions::default),
                if_none_match: args
                    .get("if_none_match")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                previous_content_hash: args
                    .get("previous_content_hash")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                ..Default::default()
            };
            let engine = get_or_launch_engine(cfg, engine_cell).await?;
            let (meta, _) = execute_crawl_request(&engine, req).await;
            let text = serde_json::to_string_pretty(&meta)?;
            Ok(json!({
                "isError": !meta.ok,
                "content": [{ "type": "text", "text": text }]
            }))
        }
        "anthobrowse_screenshot" => {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("Missing required argument `url`"))?
                .to_string();
            let full_page = args
                .get("full_page")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let strip_overlays = args
                .get("strip_overlays")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let req = DaemonCrawlRequest {
                url,
                bandwidth_saver: cfg.default_bandwidth_saver,
                screenshot: Some(DaemonScreenshotSpec {
                    full_page,
                    strip_overlays,
                    ..Default::default()
                }),
                ..Default::default()
            };
            let engine = get_or_launch_engine(cfg, engine_cell).await?;
            let (meta, img_bytes) = execute_crawl_request(&engine, req).await;
            if !meta.ok {
                return Ok(json!({
                    "isError": true,
                    "content": [{ "type": "text", "text": meta.error.unwrap_or_else(|| "Screenshot failed".to_string()) }]
                }));
            }
            let b64 = B64.encode(&img_bytes);
            Ok(json!({
                "content": [
                    { "type": "image", "data": b64, "mimeType": "image/jpeg" },
                    { "type": "text", "text": format!("Captured {} ({} bytes)", meta.title.unwrap_or_default(), img_bytes.len()) }
                ]
            }))
        }
        #[cfg(feature = "decision")]
        "anthobrowse_investigate" => {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("Missing required argument `url`"))?;
            let goal = args
                .get("goal")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("Missing required argument `goal`"))?;
            let max_steps = args
                .get("max_steps")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .unwrap_or(6);
            let parallel_branches = args
                .get("parallel_branches")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .unwrap_or(1);

            let backend = crate::decision::build_backend_from_env(None, None, None, None)?;
            let engine = get_or_launch_engine(cfg, engine_cell).await?;
            let opts = crate::decision::InvestigationOptions {
                max_steps,
                parallel_branches,
                ..Default::default()
            };
            let report =
                crate::decision::investigate_url(&engine, &backend, url, goal, &opts).await;
            let text = serde_json::to_string_pretty(&report)?;
            Ok(json!({
                "content": [{ "type": "text", "text": text }]
            }))
        }
        other => anyhow::bail!("Unknown MCP tool: {other}"),
    }
}

/// Runs the MCP JSON-RPC 2.0 server over stdin/stdout until EOF, cleanly shutting down
/// any lazily-launched Chrome workers before exit.
pub async fn run_mcp_stdio(cfg: McpServerConfig) -> Result<()> {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(32);
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(l) => {
                    if tx.blocking_send(l).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let engine_cell: OnceCell<Arc<AnthoEngine>> = OnceCell::new();

    while let Some(line) = rx.recv().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                });
                let mut out = std::io::stdout().lock();
                writeln!(out, "{}", serde_json::to_string(&err_resp)?)?;
                out.flush()?;
                continue;
            }
        };
        if let Some(reply) = handle_mcp_request(msg, &cfg, &engine_cell).await {
            let mut out = std::io::stdout().lock();
            writeln!(out, "{}", serde_json::to_string(&reply)?)?;
            out.flush()?;
        }
    }

    if let Some(engine) = engine_cell.get() {
        engine.shutdown().await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mcp_handles_initialize_tools_list_and_unknown_method() {
        let cfg = McpServerConfig::default();
        let cell = OnceCell::new();

        let init = handle_mcp_request(
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
            &cfg,
            &cell,
        )
        .await
        .expect("initialize response");
        assert_eq!(init["id"], 1);
        assert_eq!(init["result"]["serverInfo"]["name"], "anthobrowse");

        let notif = handle_mcp_request(
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            &cfg,
            &cell,
        )
        .await;
        assert!(notif.is_none());

        let list = handle_mcp_request(
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            &cfg,
            &cell,
        )
        .await
        .expect("tools/list response");
        let tools = list["result"]["tools"].as_array().expect("tools array");
        assert!(tools.iter().any(|t| t["name"] == "anthobrowse_crawl"));
        assert!(tools.iter().any(|t| t["name"] == "anthobrowse_extract_pdf"));
        assert!(tools.iter().any(|t| t["name"] == "anthobrowse_screenshot"));

        let bad = handle_mcp_request(
            json!({"jsonrpc": "2.0", "id": 3, "method": "nonexistent/method"}),
            &cfg,
            &cell,
        )
        .await
        .expect("error response");
        assert_eq!(bad["error"]["code"], -32601);
    }
}
