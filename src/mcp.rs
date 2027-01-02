use crate::action_probe::{ActionKind, ActionProbeOptions, ActionSnapshot};
use crate::daemon::{execute_crawl_request, DaemonCrawlRequest, DaemonScreenshotSpec};
use crate::engine::{AnthoEngine, EngineConfig};
use crate::proxy::UpstreamProxy;
use crate::session::{
    CrawlSession, CrawlStep, DynamicLoadOptions, ImageFormat, ScreenshotOptions, SessionOptions,
};
use crate::visibility::VisibleExtractOptions;
use anyhow::{anyhow, bail, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead as _, Write as _};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, OnceCell};

const MAX_LIVE_MCP_SESSIONS: usize = 8;
const MCP_SESSION_IDLE_TTL: Duration = Duration::from_secs(600);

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

struct LiveMcpSession {
    session: Arc<Mutex<Option<CrawlSession>>>,
    last_used: Instant,
    last_snapshot: Option<ActionSnapshot>,
}

/// Manages persistent interactive browser sessions opened by MCP agents (`anthobrowse_session_*`).
#[derive(Default)]
pub struct McpSessionPool {
    next_id: AtomicU64,
    sessions: Mutex<HashMap<String, LiveMcpSession>>,
}

impl McpSessionPool {
    pub fn new() -> Self {
        Self::default()
    }

    async fn reap_idle(&self) {
        let stale: Vec<Arc<Mutex<Option<CrawlSession>>>> = {
            let mut map = self.sessions.lock().await;
            let expired_keys: Vec<String> = map
                .iter()
                .filter(|(_, entry)| entry.last_used.elapsed() > MCP_SESSION_IDLE_TTL)
                .map(|(k, _)| k.clone())
                .collect();
            expired_keys
                .into_iter()
                .filter_map(|k| map.remove(&k).map(|e| e.session))
                .collect()
        };
        for cell in stale {
            if let Some(sess) = cell.lock().await.take() {
                let _ = sess.close().await;
            }
        }
    }

    async fn close_all(&self) {
        let all: Vec<Arc<Mutex<Option<CrawlSession>>>> = {
            let mut map = self.sessions.lock().await;
            map.drain().map(|(_, e)| e.session).collect()
        };
        for cell in all {
            if let Some(sess) = cell.lock().await.take() {
                let _ = sess.close().await;
            }
        }
    }
}

/// Returns the static MCP `tools/list` schema for Anthobrowse.
pub fn mcp_tools_schema() -> Value {
    #[allow(unused_mut)]
    let mut tools = vec![
        json!({
            "name": "anthobrowse_crawl",
            "description": "One-shot crawl of a URL using Anthobrowse (0-FPS headless Chrome or Firefox BiDi, optional HTTP-first TLS-impersonated static/PDF fast path, visibility-filtered Markdown, JSON-LD/OpenGraph/__NEXT_DATA__ structured extraction, compact @a_NNN action handles, and change-detection).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Target HTTP(S) URL to crawl." },
                    "markdown": { "type": "boolean", "default": true, "description": "Return clean, visibility-filtered Markdown." },
                    "main_content_only": { "type": "boolean", "default": false, "description": "Skip <nav>, <footer>, <aside>, and navigation/complementary landmark boilerplate while preserving <main>/<article> and active overlays." },
                    "visible_only": { "type": "boolean", "default": false, "description": "Include raw main_blocks/overlays JSON alongside Markdown." },
                    "actions": { "type": "boolean", "default": false, "description": "Include compact @a_NNN interactive action handles (buttons, links, tabs, inputs, PDFs)." },
                    "extract_structured": { "type": "boolean", "default": true, "description": "Extract JSON-LD, OpenGraph, canonical, and __NEXT_DATA__." },
                    "http_first": { "type": "boolean", "default": true, "description": "Try plain HTTP/PDF fast path before spawning Chrome." },
                    "http_profile": { "type": "string", "description": "HTTP/TLS profile (auto, random, chrome, edge, firefox, safari, chrome_149_win, safari_26_4_mac, etc.)." },
                    "decision_escalate": { "type": "boolean", "default": false, "description": "Opt-in second-stage decision-model gate on borderline HTTP-first pages (dynamic hints or non-visible embedded JSON) to decide whether to escalate to a real browser." },
                    "escalation_goal": { "type": "string", "description": "Optional target goal for decision_escalate (e.g. 'pricing and move-in specials')." },
                    "escalation_threshold": { "type": "number", "default": 0.55, "description": "Optional probability threshold (0.1..0.99) for decision_escalate." },
                    "engine": { "type": "string", "enum": ["chrome", "firefox"], "description": "Browser engine (default chrome)." },
                    "profile": { "type": "string", "description": "Browser stealth preset (e.g. random, random_host, linux_amd_1440, win11_desktop_1080, mac_m3_pro, android_pixel_9)." },
                    "timezone": { "type": "string", "description": "Optional IANA timezone (e.g. Europe/London) or 'auto' for cached proxy GeoIP." },
                    "locale": { "type": "string", "description": "Optional BCP-47 locale (e.g. en-GB, de-DE, ja-JP)." },
                    "fingerprint_noise": { "type": "boolean", "default": false, "description": "Enable deterministic per-session Canvas & AudioContext micro-noise." },
                    "proxy": { "type": "string", "description": "Optional HTTP or SOCKS5 proxy URL." },
                    "bandwidth_saver": { "type": "boolean", "default": true, "description": "Enable shared compressed cache + analytics/social stubbing." },
                    "force_dynamic": { "type": "boolean", "default": false, "description": "Trigger lazy-load scroll, deferred timers, and cookie dismissal." },
                    "if_none_match": { "type": "string", "description": "Optional ETag for HTTP 304 conditional fetch." },
                    "previous_content_hash": { "type": "string", "description": "Optional prior content_hash to detect unchanged pages." },
                    "extract_prompt": { "type": "string", "description": "Optional one-shot LLM structured extraction prompt (returns JSON in extracted; auto-attaches a screenshot when an image-only overlay is present)." },
                    "extract_schema": { "type": "object", "description": "Optional JSON Schema enforced on one-shot LLM structured extraction." },
                    "extract_model": { "type": "string", "description": "Optional model override for one-shot structured extraction." },
                    "allow_private_network": { "type": "boolean", "default": false, "description": "Allow localhost/RFC1918/private IP URLs (default false for SSRF safety)." }
                },
                "required": ["url"]
            }
        }),
        json!({
            "name": "anthobrowse_session_open",
            "description": "Open a persistent, stateful 0-FPS browser session for interactive multi-step research by any agent/model. Returns session_id, clean visibility-filtered Markdown, and compact @a_NNN interactive handles (links, buttons, tabs, inputs, select options, PDFs).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Initial HTTP(S) URL to open." },
                    "profile": { "type": "string", "description": "Browser stealth preset (default host profile; e.g. random, linux_amd_1440, android_pixel_9)." },
                    "timezone": { "type": "string", "description": "Optional IANA timezone or 'auto'." },
                    "locale": { "type": "string", "description": "Optional BCP-47 locale (e.g. en-GB, de-DE)." },
                    "fingerprint_noise": { "type": "boolean", "default": false },
                    "proxy": { "type": "string", "description": "Optional HTTP or SOCKS5 proxy URL." },
                    "force_dynamic": { "type": "boolean", "default": true, "description": "Trigger lazy-load scroll, deferred timers, and cookie dismissal on load." },
                    "dismiss_cookies": { "type": "boolean", "default": true },
                    "max_actions": { "type": "integer", "default": 60, "description": "Maximum number of @a_NNN handles to include in the observation." },
                    "allow_private_network": { "type": "boolean", "default": false, "description": "Allow localhost/RFC1918 URLs (default false for SSRF safety)." },
                    "capture_url_patterns": { "type": "array", "items": { "type": "string" }, "description": "Optional wildcard URL patterns (e.g. ['*api*', '*pricing*']) to capture background XHR/Fetch JSON responses into embedded reconciliation." }
                },
                "required": ["url"]
            }
        }),
        json!({
            "name": "anthobrowse_session_act",
            "description": "Interact with an open stateful Anthobrowse session using humanized isTrusted:true CDP input (click, fill, select, goto, scroll, back, dismiss_cookies, force_dynamic, or snapshot) and return the updated Markdown + @a_NNN handles.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Session ID returned by anthobrowse_session_open." },
                    "action": {
                        "type": "string",
                        "enum": ["click", "fill", "select", "goto", "scroll", "back", "dismiss_cookies", "force_dynamic", "snapshot"],
                        "description": "Action to perform inside the live browser session."
                    },
                    "handle": { "type": "string", "description": "Action handle from the last observation (e.g. '@a_005' or 'a_005')." },
                    "selector": { "type": "string", "description": "Optional CSS selector fallback when not using a handle." },
                    "value": { "type": "string", "description": "Text to type (for 'fill'), option value (for 'select'), or target URL (for 'goto')." },
                    "scroll_y": { "type": "integer", "default": 900, "description": "Vertical scroll delta in pixels for action='scroll'." },
                    "max_actions": { "type": "integer", "default": 60 }
                },
                "required": ["session_id", "action"]
            }
        }),
        json!({
            "name": "anthobrowse_session_screenshot",
            "description": "Capture an on-demand 1-frame JPEG screenshot of an open stateful session (returned as a native MCP image block for multimodal models).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Session ID returned by anthobrowse_session_open." },
                    "full_page": { "type": "boolean", "default": false },
                    "strip_overlays": { "type": "boolean", "default": true },
                    "output_width": { "type": "integer", "description": "Optional downscale width in pixels (e.g. 1024)." }
                },
                "required": ["session_id"]
            }
        }),
        json!({
            "name": "anthobrowse_session_export",
            "description": "Export cookies (including HttpOnly), matching User-Agent, and extra headers from an open stateful browser session for Browser -> HTTP handoff.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Session ID returned by anthobrowse_session_open." }
                },
                "required": ["session_id"]
            }
        }),
        json!({
            "name": "anthobrowse_session_close",
            "description": "Close an open stateful browser session and release its resources.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Session ID returned by anthobrowse_session_open." }
                },
                "required": ["session_id"]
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
            "description": "One-shot on-demand JPEG screenshot of a URL with optional overlay stripping, full-page capture, stealth profile, and engine selection.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Target HTTP(S) URL." },
                    "full_page": { "type": "boolean", "default": false },
                    "strip_overlays": { "type": "boolean", "default": true },
                    "profile": { "type": "string" },
                    "timezone": { "type": "string" },
                    "locale": { "type": "string" },
                    "engine": { "type": "string", "enum": ["chrome", "firefox"] },
                    "proxy": { "type": "string" }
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

/// Handle a single JSON-RPC 2.0 MCP message (stateless convenience wrapper).
pub async fn handle_mcp_request(
    msg: Value,
    cfg: &McpServerConfig,
    engine_cell: &OnceCell<Arc<AnthoEngine>>,
) -> Option<Value> {
    let ephemeral_pool = McpSessionPool::new();
    handle_mcp_request_with_sessions(msg, cfg, engine_cell, &ephemeral_pool).await
}

/// Handle a single JSON-RPC 2.0 MCP message with a persistent [`McpSessionPool`].
/// Returns `None` for notifications that require no reply.
pub async fn handle_mcp_request_with_sessions(
    msg: Value,
    cfg: &McpServerConfig,
    engine_cell: &OnceCell<Arc<AnthoEngine>>,
    session_pool: &McpSessionPool,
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
            let res = dispatch_tool_call(name, &args, cfg, engine_cell, session_pool).await;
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

fn format_compact_actions(snapshot: &ActionSnapshot, max_actions: usize) -> String {
    let mut out = String::new();
    for item in snapshot.actions.iter().take(max_actions) {
        out.push_str(&format!(
            "- @{} [{}] {}",
            item.id,
            item.kind.short_tag(),
            item.label.trim()
        ));
        if let Some(ref u) = item.url {
            out.push_str(&format!(" -> {u}"));
        }
        if let Some(ref sv) = item.select_value {
            out.push_str(&format!(" (value={sv})"));
        }
        if item.requires_confirmation {
            out.push_str(" [CONFIRM]");
        }
        out.push('\n');
    }
    out
}

async fn observe_live_session(
    session: &CrawlSession,
    session_id: &str,
    max_actions: usize,
) -> Result<(String, ActionSnapshot)> {
    // 3 pipelined CDP calls + local XHR drain (snapshot already provides url + title).
    let vis_fut = session.extract_visible(VisibleExtractOptions::default());
    let struct_fut = session.extract_structured();
    let probe_opts = ActionProbeOptions {
        max_actions,
        ..Default::default()
    };
    let act_fut = session.probe_actions(&probe_opts);
    let xhr_fut = session.take_captured_responses();
    let (vis_res, struct_res, act_res, xhr_res) =
        tokio::join!(vis_fut, struct_fut, act_fut, xhr_fut);
    let vis = vis_res?;
    let snapshot = act_res?;
    let cur_url = snapshot.url.clone();
    let title = (!snapshot.title.trim().is_empty()).then(|| snapshot.title.clone());
    let md = vis.to_markdown(title.as_deref(), Some(&cur_url));
    let actions_md = format_compact_actions(&snapshot, max_actions);
    let captured_xhr = xhr_res.unwrap_or_default();
    let xhr_pairs: Vec<(String, String)> = captured_xhr
        .iter()
        .filter_map(|r| {
            r.body_text
                .as_ref()
                .map(|b| (r.url.clone(), b.clone()))
                .or_else(|| r.json.as_ref().map(|j| (r.url.clone(), j.to_string())))
        })
        .collect();
    let structured = struct_res.ok().unwrap_or_default();
    let rec_md = if !structured.is_empty() || !xhr_pairs.is_empty() {
        crate::structured::reconcile_embedded_with_visible(&structured, &xhr_pairs, &md, None, 15)
            .to_markdown_section(15)
    } else {
        String::new()
    };

    let mut rendered = format!("session_id: {session_id}\nurl: {cur_url}\n");
    if let Some(ref t) = title {
        rendered.push_str(&format!("title: {t}\n"));
    }
    if !captured_xhr.is_empty() {
        rendered.push_str(&format!("captured_xhr: {}\n", captured_xhr.len()));
    }
    rendered.push_str("\n---\n\n");
    rendered.push_str(&md);
    if !rec_md.is_empty() {
        rendered.push('\n');
        rendered.push_str(&rec_md);
    }
    if !actions_md.is_empty() {
        rendered.push_str("\n\n## Interactive Handles\n\n");
        rendered.push_str(&actions_md);
    }
    Ok((rendered, snapshot))
}

async fn dispatch_tool_call(
    name: &str,
    args: &Value,
    cfg: &McpServerConfig,
    engine_cell: &OnceCell<Arc<AnthoEngine>>,
    session_pool: &McpSessionPool,
) -> Result<Value> {
    let opt_str = |k: &str| {
        args.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };

    match name {
        "anthobrowse_extract_pdf" => {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("Missing required argument `url`"))?;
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
                .ok_or_else(|| anyhow!("Missing required argument `url`"))?
                .to_string();
            let want_markdown = args
                .get("markdown")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let visible_only = args
                .get("visible_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let main_content_only = args
                .get("main_content_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let want_actions = args
                .get("actions")
                .and_then(Value::as_bool)
                .unwrap_or(false);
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
            let fingerprint_noise = args
                .get("fingerprint_noise")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let allow_private = args
                .get("allow_private_network")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let req = DaemonCrawlRequest {
                url,
                extract_visible: (visible_only || main_content_only).then(|| {
                    VisibleExtractOptions {
                        main_content_only,
                        ..Default::default()
                    }
                }),
                extract_markdown: want_markdown,
                probe_actions: want_actions.then(ActionProbeOptions::default),
                extract_structured,
                http_first,
                http_profile: opt_str("http_profile")
                    .as_deref()
                    .map(crate::http_first::HttpProfile::parse)
                    .transpose()?,
                decision_escalate: args
                    .get("decision_escalate")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                escalation_goal: opt_str("escalation_goal"),
                escalation_threshold: args.get("escalation_threshold").and_then(Value::as_f64),
                engine: opt_str("engine"),
                profile: opt_str("profile"),
                timezone: opt_str("timezone"),
                locale: opt_str("locale"),
                fingerprint_noise,
                proxy: opt_str("proxy"),
                bandwidth_saver,
                block_private_network: !allow_private,
                force_dynamic: force_dynamic.then(DynamicLoadOptions::default),
                if_none_match: opt_str("if_none_match"),
                previous_content_hash: opt_str("previous_content_hash"),
                extract_prompt: opt_str("extract_prompt"),
                extract_schema: args.get("extract_schema").cloned(),
                extract_model: opt_str("extract_model"),
                ..Default::default()
            };
            let engine = get_or_launch_engine(cfg, engine_cell).await?;
            let (meta, _) = execute_crawl_request(&engine, req).await;
            let text = if meta.ok
                && want_markdown
                && !visible_only
                && !want_actions
                && meta.extracted.is_none()
                && meta.markdown.is_some()
            {
                let mut md = meta.markdown.unwrap_or_default();
                if let Some(ref sd) = meta.structured_data {
                    if !sd.is_empty() {
                        let rec_md = crate::structured::reconcile_embedded_with_visible(
                            sd,
                            &[],
                            &md,
                            None,
                            15,
                        )
                        .to_markdown_section(15);
                        if !rec_md.is_empty() {
                            md.push('\n');
                            md.push_str(&rec_md);
                        }
                        if let Ok(s) = serde_json::to_string_pretty(sd) {
                            md.push_str("\n\n## Structured Data\n\n```json\n");
                            md.push_str(&s);
                            md.push_str("\n```");
                        }
                    }
                }
                md
            } else {
                serde_json::to_string_pretty(&meta)?
            };
            Ok(json!({
                "isError": !meta.ok,
                "content": [{ "type": "text", "text": text }]
            }))
        }
        "anthobrowse_session_open" => {
            session_pool.reap_idle().await;
            {
                let map = session_pool.sessions.lock().await;
                if map.len() >= MAX_LIVE_MCP_SESSIONS {
                    bail!("Maximum live MCP sessions ({MAX_LIVE_MCP_SESSIONS}) reached; close an existing session first");
                }
            }
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("Missing required argument `url`"))?;
            let force_dynamic = args
                .get("force_dynamic")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let dismiss_cookies = args
                .get("dismiss_cookies")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let max_actions = args
                .get("max_actions")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(10, 200))
                .unwrap_or(60);
            let allow_private = args
                .get("allow_private_network")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let proxy = opt_str("proxy")
                .as_deref()
                .map(UpstreamProxy::parse)
                .transpose()?;

            let capture_url_patterns: Vec<String> = args
                .get("capture_url_patterns")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();

            let engine = get_or_launch_engine(cfg, engine_cell).await?;
            let opts = SessionOptions {
                proxy,
                profile: opt_str("profile"),
                timezone: opt_str("timezone"),
                locale: opt_str("locale"),
                fingerprint_noise: args
                    .get("fingerprint_noise")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                block_private_network: !allow_private,
                block_analytics_keep_gtm: cfg.default_bandwidth_saver,
                block_social_and_widgets: cfg.default_bandwidth_saver,
                stub_blocked_resources: cfg.default_bandwidth_saver,
                use_shared_cache: cfg.default_bandwidth_saver,
                capture_url_patterns,
                ..Default::default()
            };
            let session = engine.new_session(opts).await?;
            if let Err(e) = session.goto_ready(url, None, None).await {
                let _ = session.close().await;
                return Err(e);
            }
            if force_dynamic {
                let _ = session
                    .force_dynamic_load(&DynamicLoadOptions {
                        dismiss_cookies,
                        ..Default::default()
                    })
                    .await;
            } else if dismiss_cookies {
                let _ = session.dismiss_cookie_banners().await;
            }

            let sid = format!(
                "s_{}",
                session_pool.next_id.fetch_add(1, Ordering::Relaxed) + 1
            );
            let (rendered, snapshot) = observe_live_session(&session, &sid, max_actions).await?;
            session_pool.sessions.lock().await.insert(
                sid,
                LiveMcpSession {
                    session: Arc::new(Mutex::new(Some(session))),
                    last_used: Instant::now(),
                    last_snapshot: Some(snapshot),
                },
            );
            Ok(json!({
                "content": [{ "type": "text", "text": rendered }]
            }))
        }
        "anthobrowse_session_act" => {
            session_pool.reap_idle().await;
            let sid = args
                .get("session_id")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("Missing required argument `session_id`"))?;
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("Missing required argument `action`"))?
                .trim()
                .to_ascii_lowercase();
            let max_actions = args
                .get("max_actions")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(10, 200))
                .unwrap_or(60);

            let (session_cell, resolved_item) = {
                let mut map = session_pool.sessions.lock().await;
                let entry = map
                    .get_mut(sid)
                    .ok_or_else(|| anyhow!("Unknown or expired session_id '{sid}'"))?;
                entry.last_used = Instant::now();
                let item = opt_str("handle").and_then(|raw_h| {
                    let clean = raw_h.trim_start_matches('@');
                    entry.last_snapshot.as_ref().and_then(|snap| {
                        snap.actions
                            .iter()
                            .find(|a| a.id.eq_ignore_ascii_case(clean))
                            .cloned()
                    })
                });
                (entry.session.clone(), item)
            };

            let selector = opt_str("selector")
                .or_else(|| resolved_item.as_ref().and_then(|i| i.selector_hint.clone()));
            let value = opt_str("value");
            let guard = session_cell.lock().await;
            let session = guard
                .as_ref()
                .ok_or_else(|| anyhow!("Session '{sid}' has been closed"))?;

            match action.as_str() {
                "click" => {
                    if let Some(ref item) = resolved_item {
                        if item.kind == ActionKind::SelectOption {
                            if let (Some(sel), Some(sv)) =
                                (item.selector_hint.as_deref(), item.select_value.as_deref())
                            {
                                let _ = session
                                    .run_steps_with_options(
                                        &[CrawlStep::Select {
                                            selector: sel.to_string(),
                                            value: sv.to_string(),
                                        }],
                                        true,
                                    )
                                    .await?;
                            }
                        } else if let Some(sel) = selector {
                            let step_res = session
                                .run_steps_with_options(&[CrawlStep::Click { selector: sel }], true)
                                .await;
                            if step_res.is_err() {
                                if let Some(ref nav_url) = item.url {
                                    session.goto_ready(nav_url, None, None).await?;
                                } else {
                                    step_res?;
                                }
                            }
                        } else if let Some(ref nav_url) = item.url {
                            session.goto_ready(nav_url, None, None).await?;
                        } else {
                            bail!("Handle has neither selector nor URL");
                        }
                    } else if let Some(sel) = selector {
                        session
                            .run_steps_with_options(&[CrawlStep::Click { selector: sel }], true)
                            .await?;
                    } else {
                        bail!("action='click' requires `handle` or `selector`");
                    }
                }
                "fill" => {
                    let sel = selector
                        .ok_or_else(|| anyhow!("action='fill' requires `handle` or `selector`"))?;
                    let val = value.ok_or_else(|| anyhow!("action='fill' requires `value`"))?;
                    session
                        .run_steps_with_options(
                            &[CrawlStep::Fill {
                                selector: sel,
                                value: val,
                            }],
                            true,
                        )
                        .await?;
                }
                "select" => {
                    let sel = selector.ok_or_else(|| {
                        anyhow!("action='select' requires `handle` or `selector`")
                    })?;
                    let val = value
                        .or_else(|| resolved_item.as_ref().and_then(|i| i.select_value.clone()))
                        .ok_or_else(|| anyhow!("action='select' requires `value`"))?;
                    session
                        .run_steps_with_options(
                            &[CrawlStep::Select {
                                selector: sel,
                                value: val,
                            }],
                            true,
                        )
                        .await?;
                }
                "goto" => {
                    let target = value
                        .or_else(|| resolved_item.as_ref().and_then(|i| i.url.clone()))
                        .ok_or_else(|| anyhow!("action='goto' requires `value` (URL)"))?;
                    session.goto_ready(&target, None, None).await?;
                }
                "scroll" => {
                    if let Some(sel) = selector {
                        session
                            .run_steps_with_options(
                                &[CrawlStep::ScrollTo {
                                    target: crate::session::ScrollTarget::Selector(sel),
                                }],
                                true,
                            )
                            .await?;
                    } else {
                        let dy = args.get("scroll_y").and_then(Value::as_i64).unwrap_or(900);
                        let _ = session
                            .evaluate(&format!("window.scrollBy(0, {dy})"))
                            .await?;
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                }
                "back" => {
                    let _ = session.evaluate("history.back()").await;
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                "dismiss_cookies" => {
                    let _ = session.dismiss_cookie_banners().await;
                }
                "force_dynamic" => {
                    let _ = session
                        .force_dynamic_load(&DynamicLoadOptions::default())
                        .await;
                }
                "snapshot" => {}
                other => bail!("Unsupported session action '{other}'"),
            }

            let (rendered, snapshot) = observe_live_session(session, sid, max_actions).await?;
            drop(guard);
            if let Some(entry) = session_pool.sessions.lock().await.get_mut(sid) {
                entry.last_used = Instant::now();
                entry.last_snapshot = Some(snapshot);
            }
            Ok(json!({
                "content": [{ "type": "text", "text": rendered }]
            }))
        }
        "anthobrowse_session_screenshot" => {
            session_pool.reap_idle().await;
            let sid = args
                .get("session_id")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("Missing required argument `session_id`"))?;
            let session_cell = {
                let mut map = session_pool.sessions.lock().await;
                let entry = map
                    .get_mut(sid)
                    .ok_or_else(|| anyhow!("Unknown or expired session_id '{sid}'"))?;
                entry.last_used = Instant::now();
                entry.session.clone()
            };
            let full_page = args
                .get("full_page")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let strip_overlays = args
                .get("strip_overlays")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let output_width = args
                .get("output_width")
                .and_then(Value::as_u64)
                .map(|v| v as u32);
            let guard = session_cell.lock().await;
            let session = guard
                .as_ref()
                .ok_or_else(|| anyhow!("Session '{sid}' has been closed"))?;
            let img_bytes = session
                .capture_screenshot(ScreenshotOptions {
                    format: ImageFormat::Jpeg(82),
                    full_page,
                    strip_overlays,
                    output_width,
                    ..Default::default()
                })
                .await?;
            let b64 = B64.encode(&img_bytes);
            Ok(json!({
                "content": [
                    { "type": "image", "data": b64, "mimeType": "image/jpeg" },
                    { "type": "text", "text": format!("Captured session {sid} ({} bytes)", img_bytes.len()) }
                ]
            }))
        }
        "anthobrowse_session_export" => {
            session_pool.reap_idle().await;
            let sid = args
                .get("session_id")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("Missing required argument `session_id`"))?;
            let session_cell = {
                let mut map = session_pool.sessions.lock().await;
                let entry = map
                    .get_mut(sid)
                    .ok_or_else(|| anyhow!("Unknown or expired session_id '{sid}'"))?;
                entry.last_used = Instant::now();
                entry.session.clone()
            };
            let guard = session_cell.lock().await;
            let session = guard
                .as_ref()
                .ok_or_else(|| anyhow!("Session '{sid}' has been closed"))?;
            let handoff = session.export_session_handoff(None).await?;
            Ok(json!({
                "content": [{ "type": "text", "text": serde_json::to_string_pretty(&handoff)? }]
            }))
        }
        "anthobrowse_session_close" => {
            let sid = args
                .get("session_id")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("Missing required argument `session_id`"))?;
            let removed = session_pool.sessions.lock().await.remove(sid);
            if let Some(entry) = removed {
                if let Some(sess) = entry.session.lock().await.take() {
                    let _ = sess.close().await;
                }
                Ok(json!({
                    "content": [{ "type": "text", "text": format!("Closed session {sid}") }]
                }))
            } else {
                Ok(json!({
                    "content": [{ "type": "text", "text": format!("Session {sid} already closed or not found") }]
                }))
            }
        }
        "anthobrowse_screenshot" => {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("Missing required argument `url`"))?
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
                profile: opt_str("profile"),
                timezone: opt_str("timezone"),
                locale: opt_str("locale"),
                engine: opt_str("engine"),
                proxy: opt_str("proxy"),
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
                .ok_or_else(|| anyhow!("Missing required argument `url`"))?;
            let goal = args
                .get("goal")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("Missing required argument `goal`"))?;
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

            let backend = {
                static BACKEND: std::sync::OnceLock<Arc<dyn crate::decision::DecisionBackend>> =
                    std::sync::OnceLock::new();
                if let Some(b) = BACKEND.get() {
                    Arc::clone(b)
                } else {
                    let fresh = crate::decision::build_backend_from_env(None, None, None, None)?;
                    let _ = BACKEND.set(Arc::clone(&fresh));
                    fresh
                }
            };
            let engine = get_or_launch_engine(cfg, engine_cell).await?;
            let opts = crate::decision::InvestigationOptions {
                max_steps,
                parallel_branches,
                ..Default::default()
            };
            let report =
                crate::decision::investigate_url(&engine, backend.as_ref(), url, goal, &opts).await;
            let text = serde_json::to_string_pretty(&report)?;
            Ok(json!({
                "content": [{ "type": "text", "text": text }]
            }))
        }
        other => bail!("Unknown MCP tool: {other}"),
    }
}

/// Runs the MCP JSON-RPC 2.0 server over stdin/stdout until EOF, cleanly closing all live
/// sessions and shutting down any lazily-launched Chrome workers before exit.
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
    let session_pool = McpSessionPool::new();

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
        if let Some(reply) =
            handle_mcp_request_with_sessions(msg, &cfg, &engine_cell, &session_pool).await
        {
            let mut out = std::io::stdout().lock();
            writeln!(out, "{}", serde_json::to_string(&reply)?)?;
            out.flush()?;
        }
    }

    session_pool.close_all().await;
    if let Some(engine) = engine_cell.get() {
        engine.shutdown().await;
    }
    Ok(())
}

/// Runs the MCP JSON-RPC 2.0 server over Streamable HTTP (`POST /mcp` or `POST /`, plus
/// `GET /health`), with optional `Authorization: Bearer <token>` authentication.
pub async fn run_mcp_http(
    bind_addr: &str,
    cfg: McpServerConfig,
    auth_token: Option<String>,
) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;
    eprintln!(
        "Anthobrowse MCP HTTP server listening on http://{local_addr}/mcp (auth={})",
        if auth_token.as_deref().is_some_and(|t| !t.is_empty()) {
            "bearer"
        } else {
            "none"
        }
    );

    let cfg = Arc::new(cfg);
    let engine_cell = Arc::new(OnceCell::<Arc<AnthoEngine>>::new());
    let session_pool = Arc::new(McpSessionPool::new());
    let expected_token: Option<Arc<String>> = auth_token
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .map(Arc::new);

    loop {
        let (mut stream, _) = listener.accept().await?;
        let cfg = Arc::clone(&cfg);
        let engine_cell = Arc::clone(&engine_cell);
        let session_pool = Arc::clone(&session_pool);
        let expected_token = expected_token.clone();

        tokio::spawn(async move {
            let _ = stream.set_nodelay(true);
            let mut buf = Vec::with_capacity(4096);
            let mut tmp = [0u8; 4096];

            loop {
                let header_end = loop {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                    if buf.len() > 64 * 1024 {
                        let _ = write_mcp_http_response(
                            &mut stream,
                            "431 Request Header Fields Too Large",
                            "application/json",
                            br#"{"error":"headers too large"}"#,
                            false,
                        )
                        .await;
                        return;
                    }
                    match tokio::time::timeout(Duration::from_secs(30), stream.read(&mut tmp)).await
                    {
                        Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return,
                        Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
                    }
                };

                let header_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                let mut lines = header_str.lines();
                let request_line = lines.next().unwrap_or("");
                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("/");
                let version = parts.next().unwrap_or("HTTP/1.1");

                let mut content_length = 0usize;
                let mut auth_header: Option<String> = None;
                let mut origin_header: Option<String> = None;
                let mut content_type_header: Option<String> = None;
                let mut conn_header = String::new();
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        let kl = k.trim().to_ascii_lowercase();
                        if kl == "content-length" {
                            content_length = v.trim().parse().unwrap_or(0);
                        } else if kl == "authorization" {
                            auth_header = Some(v.trim().to_string());
                        } else if kl == "origin" {
                            origin_header = Some(v.trim().to_string());
                        } else if kl == "content-type" {
                            content_type_header = Some(v.trim().to_ascii_lowercase());
                        } else if kl == "connection" {
                            conn_header = v.trim().to_ascii_lowercase();
                        }
                    }
                }

                let keep_alive = if version.eq_ignore_ascii_case("HTTP/1.0") {
                    conn_header.contains("keep-alive")
                } else {
                    !conn_header.contains("close")
                };

                if content_length > 8 * 1024 * 1024 {
                    let _ = write_mcp_http_response(
                        &mut stream,
                        "413 Payload Too Large",
                        "application/json",
                        br#"{"error":"payload too large"}"#,
                        false,
                    )
                    .await;
                    return;
                }

                while buf.len().saturating_sub(header_end) < content_length {
                    match tokio::time::timeout(Duration::from_secs(30), stream.read(&mut tmp)).await
                    {
                        Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return,
                        Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
                    }
                }

                let body = buf[header_end..header_end + content_length].to_vec();
                buf.drain(..header_end + content_length);

                // MCP Streamable HTTP DNS-rebinding & CSRF protection: if a browser sends an
                // `Origin` header, only allow loopback origins (`localhost`, `127.0.0.1`, `[::1]`).
                if let Some(ref origin) = origin_header {
                    let allowed_origin = crate::security::parse_http_authority(origin)
                        .map(|a| matches!(a.host.as_str(), "localhost" | "127.0.0.1" | "::1"))
                        .unwrap_or(false);
                    if !allowed_origin {
                        let _ = write_mcp_http_response(
                            &mut stream,
                            "403 Forbidden",
                            "application/json",
                            br#"{"error":"forbidden origin"}"#,
                            false,
                        )
                        .await;
                        return;
                    }
                }

                if method == "GET" && (path == "/health" || path == "/healthz") {
                    if write_mcp_http_response(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        br#"{"ok":true,"transport":"mcp-http"}"#,
                        keep_alive,
                    )
                    .await
                    .is_err()
                        || !keep_alive
                    {
                        break;
                    }
                    continue;
                }

                if let Some(ref expected) = expected_token {
                    let provided = auth_header
                        .as_deref()
                        .and_then(|h| {
                            h.strip_prefix("Bearer ")
                                .or_else(|| h.strip_prefix("bearer "))
                        })
                        .unwrap_or("");
                    if !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
                        let _ = write_mcp_http_response(
                            &mut stream,
                            "401 Unauthorized",
                            "application/json",
                            br#"{"error":"unauthorized"}"#,
                            keep_alive,
                        )
                        .await;
                        if !keep_alive {
                            break;
                        }
                        continue;
                    }
                }

                if method != "POST" || (path != "/mcp" && path != "/") {
                    if write_mcp_http_response(
                        &mut stream,
                        "404 Not Found",
                        "application/json",
                        br#"{"error":"use POST /mcp or GET /health"}"#,
                        keep_alive,
                    )
                    .await
                    .is_err()
                        || !keep_alive
                    {
                        break;
                    }
                    continue;
                }

                if let Some(ref ct) = content_type_header {
                    if !ct.starts_with("application/json") {
                        let _ = write_mcp_http_response(
                            &mut stream,
                            "415 Unsupported Media Type",
                            "application/json",
                            br#"{"error":"Content-Type must be application/json"}"#,
                            keep_alive,
                        )
                        .await;
                        if !keep_alive {
                            break;
                        }
                        continue;
                    }
                }

                let msg: Value = match serde_json::from_slice(&body) {
                    Ok(v) => v,
                    Err(e) => {
                        let err_json = json!({
                            "jsonrpc": "2.0",
                            "id": null,
                            "error": { "code": -32700, "message": format!("Parse error: {e}") }
                        });
                        let bytes = serde_json::to_vec(&err_json).unwrap_or_default();
                        if write_mcp_http_response(
                            &mut stream,
                            "400 Bad Request",
                            "application/json",
                            &bytes,
                            keep_alive,
                        )
                        .await
                        .is_err()
                            || !keep_alive
                        {
                            break;
                        }
                        continue;
                    }
                };

                let write_res =
                    match handle_mcp_request_with_sessions(msg, &cfg, &engine_cell, &session_pool)
                        .await
                    {
                        Some(reply) => {
                            let bytes = serde_json::to_vec(&reply).unwrap_or_default();
                            write_mcp_http_response(
                                &mut stream,
                                "200 OK",
                                "application/json",
                                &bytes,
                                keep_alive,
                            )
                            .await
                        }
                        None => {
                            write_mcp_http_response(
                                &mut stream,
                                "202 Accepted",
                                "application/json",
                                b"",
                                keep_alive,
                            )
                            .await
                        }
                    };
                if write_res.is_err() || !keep_alive {
                    break;
                }
            }
            let _ = stream.shutdown().await;
        });
    }
}

async fn write_mcp_http_response(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    keep_alive: bool,
) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let conn_hdr = if keep_alive {
        "Connection: keep-alive\r\nKeep-Alive: timeout=30"
    } else {
        "Connection: close"
    };
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{conn_hdr}\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    if !body.is_empty() {
        stream.write_all(body).await?;
    }
    stream.flush().await?;
    Ok(())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::visibility::{
        BoundingRect, VisibleExtractionStats, VisibleLink, VisibleOverlaySection,
        VisiblePageExtraction, VisibleTextBlock,
    };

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
        for expected in [
            "anthobrowse_crawl",
            "anthobrowse_session_open",
            "anthobrowse_session_act",
            "anthobrowse_session_screenshot",
            "anthobrowse_session_export",
            "anthobrowse_session_close",
            "anthobrowse_extract_pdf",
            "anthobrowse_screenshot",
        ] {
            assert!(
                tools.iter().any(|t| t["name"] == expected),
                "missing MCP tool {expected}"
            );
        }

        let bad = handle_mcp_request(
            json!({"jsonrpc": "2.0", "id": 3, "method": "nonexistent/method"}),
            &cfg,
            &cell,
        )
        .await
        .expect("error response");
        assert_eq!(bad["error"]["code"], -32601);
    }

    #[test]
    fn renders_visible_page_to_clean_markdown() {
        let rect = BoundingRect {
            x: 0.0,
            y: 0.0,
            w: 100.0,
            h: 20.0,
        };
        let vp = VisiblePageExtraction {
            main_blocks: vec![
                VisibleTextBlock {
                    tag: "h1".into(),
                    text: "Floor Plans".into(),
                    href: None,
                    rect: rect.clone(),
                    under_overlay: false,
                    frame_url: None,
                },
                VisibleTextBlock {
                    tag: "li".into(),
                    text: "1 Bed — $1,850/mo".into(),
                    href: None,
                    rect: rect.clone(),
                    under_overlay: false,
                    frame_url: None,
                },
                VisibleTextBlock {
                    tag: "a".into(),
                    text: "Apply Now".into(),
                    href: Some("https://example.com/apply".into()),
                    rect: rect.clone(),
                    under_overlay: false,
                    frame_url: Some("https://widget.example.com/embed".into()),
                },
            ],
            overlays: vec![
                VisibleOverlaySection {
                    kind: "banner".into(),
                    selector_hint: ".promo".into(),
                    rect: rect.clone(),
                    text: "1 Month Free!".into(),
                    links: vec![VisibleLink {
                        text: "Details".into(),
                        href: "https://example.com/specials".into(),
                    }],
                    image_urls: Vec::new(),
                    image_only: false,
                },
                VisibleOverlaySection {
                    kind: "drawer".into(),
                    selector_hint: "#promo-tab".into(),
                    rect,
                    text: String::new(),
                    links: Vec::new(),
                    image_urls: vec!["https://example.com/promo-banner.jpg".into()],
                    image_only: true,
                },
            ],
            stats: VisibleExtractionStats {
                total_dom_elements: 10,
                hidden_elements_skipped: 2,
                occluded_elements_skipped: 0,
                main_blocks_count: 3,
                overlays_count: 2,
            },
        };
        assert!(vp.has_image_only_overlay());
        let md = vp.to_markdown(Some("Example Apts"), Some("https://example.com"));
        assert!(md.contains("# Example Apts"));
        assert!(md.contains("Source: https://example.com"));
        assert!(md.contains("# Floor Plans"));
        assert!(md.contains("- 1 Bed — $1,850/mo"));
        assert!(md.contains("### Embedded Frame (https://widget.example.com/embed)"));
        assert!(md.contains("[Apply Now](https://example.com/apply)"));
        assert!(md.contains("## Overlays & Popups"));
        assert!(md.contains("1 Month Free! [Details](https://example.com/specials)"));
        assert!(md.contains("[image-only overlay] ![](https://example.com/promo-banner.jpg)"));
    }
}
