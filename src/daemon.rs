use crate::action_probe::{ActionProbeOptions, ActionSnapshot};
use crate::engine::AnthoEngine;
use crate::proxy::UpstreamProxy;
use crate::session::{
    CapturedNetworkResponse, CrawlStep, DynamicLoadOptions, ImageFormat, ScreenshotOptions,
    ScrollTarget, SessionOptions, SessionTelemetry, StepOutput,
};
use crate::visibility::{
    ElementVisibility, HtmlExtractOptions, VisibleExtractOptions, VisiblePageExtraction,
};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DaemonScreenshotSpec {
    #[serde(default = "default_jpeg")]
    pub format: String,
    #[serde(default = "default_quality")]
    pub quality: u8,
    #[serde(default)]
    pub strip_overlays: bool,
    #[serde(default)]
    pub only_if_overlays: bool,
    #[serde(default = "default_true")]
    pub hydrate_blocked_images: bool,
    #[serde(default)]
    pub full_page: bool,
    #[serde(default)]
    pub scroll_to: Option<ScrollTarget>,
    #[serde(default)]
    pub selector_clip: Option<String>,
    #[serde(default)]
    pub viewport_width: Option<u32>,
    #[serde(default)]
    pub output_width: Option<u32>,
}

impl Default for DaemonScreenshotSpec {
    fn default() -> Self {
        Self {
            format: default_jpeg(),
            quality: default_quality(),
            strip_overlays: false,
            only_if_overlays: false,
            hydrate_blocked_images: true,
            full_page: false,
            scroll_to: None,
            selector_clip: None,
            viewport_width: None,
            output_width: None,
        }
    }
}

impl DaemonScreenshotSpec {
    fn to_options(&self) -> ScreenshotOptions {
        let format = if self.format.eq_ignore_ascii_case("jpeg")
            || self.format.eq_ignore_ascii_case("jpg")
        {
            ImageFormat::Jpeg(self.quality)
        } else {
            ImageFormat::Png
        };
        ScreenshotOptions {
            format,
            strip_overlays: self.strip_overlays,
            only_if_overlays: self.only_if_overlays,
            hydrate_blocked_images: self.hydrate_blocked_images,
            full_page: self.full_page,
            scroll_to: self.scroll_to.clone(),
            selector_clip: self.selector_clip.clone(),
            viewport_width: self.viewport_width,
            output_width: self.output_width,
        }
    }
}

fn default_jpeg() -> String {
    "jpeg".to_string()
}
fn default_quality() -> u8 {
    82
}
fn default_true() -> bool {
    true
}
fn default_max_steps() -> usize {
    6
}
fn default_harvest_bands() -> usize {
    4
}
fn default_visual_frames() -> usize {
    2
}

/// Wire specification for running an autonomous decision-driven investigation over the daemon.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DaemonInvestigateSpec {
    #[serde(default)]
    pub goal: String,
    #[serde(default = "default_max_steps")]
    pub max_steps: usize,
    #[serde(default = "default_true")]
    pub follow_relevant_embeds: bool,
    #[serde(default = "default_true")]
    pub enable_backtracking: bool,
    #[serde(default = "default_true")]
    pub auto_dismiss_overlays: bool,
    #[serde(default = "default_true")]
    pub harvest_full_scroll: bool,
    #[serde(default = "default_harvest_bands")]
    pub max_harvest_bands: usize,
    #[serde(default = "default_true")]
    pub multimodal_fallback: bool,
    #[serde(default = "default_visual_frames")]
    pub max_visual_frames: usize,
    #[serde(default = "default_true")]
    pub capture_xhr_json: bool,
    #[serde(default)]
    pub allow_private_network: bool,
    #[serde(default)]
    pub form_inputs: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub max_input_tokens: Option<u64>,
    #[serde(default)]
    pub max_wall_time_ms: Option<u64>,
    #[serde(default = "default_true")]
    pub hybrid_deterministic_first: bool,
    #[serde(default = "default_one")]
    pub parallel_branches: usize,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub checks: Vec<serde_json::Value>,
    #[serde(default)]
    pub extract: Option<serde_json::Value>,
}

fn default_one() -> usize {
    1
}

impl Default for DaemonInvestigateSpec {
    fn default() -> Self {
        Self {
            goal: String::new(),
            max_steps: default_max_steps(),
            follow_relevant_embeds: true,
            enable_backtracking: true,
            auto_dismiss_overlays: true,
            harvest_full_scroll: true,
            max_harvest_bands: default_harvest_bands(),
            multimodal_fallback: true,
            max_visual_frames: default_visual_frames(),
            capture_xhr_json: true,
            allow_private_network: false,
            form_inputs: std::collections::BTreeMap::new(),
            max_input_tokens: None,
            max_wall_time_ms: None,
            hybrid_deterministic_first: true,
            parallel_branches: 1,
            provider: None,
            model: None,
            checks: Vec::new(),
            extract: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DaemonScreenshotSlice {
    pub step_index: usize,
    pub byte_offset: usize,
    pub byte_len: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DaemonCrawlRequest {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub selectors: Vec<String>,
    #[serde(default)]
    pub ready_js: Option<String>,
    #[serde(default)]
    pub ready_selector: Option<String>,
    #[serde(default)]
    pub extract_js: Option<String>,
    #[serde(default)]
    pub extract_visible: Option<VisibleExtractOptions>,
    #[serde(default)]
    pub extract_html: Option<HtmlExtractOptions>,
    #[serde(default)]
    pub probe_actions: Option<ActionProbeOptions>,
    #[serde(default)]
    pub investigate: Option<DaemonInvestigateSpec>,
    #[serde(default)]
    pub force_dynamic: Option<DynamicLoadOptions>,
    #[serde(default)]
    pub flush_deferred_timers_ms: Option<u64>,
    #[serde(default)]
    pub dismiss_cookies: Option<bool>,
    #[serde(default)]
    pub expand_disclosures_clicks: Option<usize>,
    #[serde(default)]
    pub accelerate_timers: bool,
    #[serde(default = "default_true")]
    pub block_media_during_crawl: bool,
    #[serde(default = "default_true")]
    pub block_video: bool,
    #[serde(default)]
    pub block_fonts: bool,
    #[serde(default)]
    pub block_trackers: bool,
    #[serde(default)]
    pub block_analytics_keep_gtm: bool,
    #[serde(default)]
    pub block_social_and_widgets: bool,
    #[serde(default)]
    pub stub_blocked_resources: bool,
    #[serde(default)]
    pub use_shared_cache: bool,
    /// Convenience preset enabling `use_shared_cache`, `stub_blocked_resources`,
    /// `block_analytics_keep_gtm`, `block_social_and_widgets`, and `block_fonts`.
    #[serde(default)]
    pub bandwidth_saver: bool,
    #[serde(default)]
    pub navigation_timeout_ms: Option<u64>,
    #[serde(default)]
    pub ready_timeout_ms: Option<u64>,
    #[serde(default)]
    pub dom_settle_ms: Option<u64>,
    #[serde(default = "default_true")]
    pub fail_fast_on_block: bool,
    #[serde(default)]
    pub fail_fast_on_not_found: bool,
    #[serde(default)]
    pub block_private_network: bool,
    #[serde(default)]
    pub proxy: Option<String>,
    /// Optional tier-2 fallback proxy (overrides `EngineConfig::fallback_proxy`) used automatically
    /// when a direct/primary crawl hits a `401`/`403`/`429` or anti-bot block.
    #[serde(default)]
    pub fallback_proxy: Option<String>,
    /// Try plain HTTP GET first: returns immediately on rich static HTML (0 browser CPU), or feeds
    /// the already-fetched HTML into `goto_document` when browser JS/screenshots are needed.
    #[serde(default)]
    pub http_first: bool,
    /// Optional browser TLS/HTTP2 impersonation profile for `--http-first` (`auto`, `chrome`,
    /// `firefox`, or `safari`). Full BoringSSL JA3/JA4 + HTTP/2 emulation requires compiling with
    /// `--features tls-impersonate`; default builds apply matching browser headers + Brotli.
    #[serde(default)]
    pub http_profile: Option<crate::http_first::HttpProfile>,
    /// Opt-in per-request second-stage decision-model browser escalation for `--http-first`.
    /// When `true` and `--http-first` returns `StaticReady` on a borderline page (dynamic hints
    /// or non-visible embedded JSON), asks the configured `DecisionBackend` whether to escalate
    /// to a real browser. Clean static pages still cost $0 and 0 extra ms. Default `false`.
    #[serde(default)]
    pub decision_escalate: bool,
    /// Optional goal passed to the decision-model escalation gate (e.g. `"pricing and specials"`).
    #[serde(default)]
    pub escalation_goal: Option<String>,
    /// Optional probability threshold (`0.1..=0.99`, default `0.55`) for `decision_escalate`.
    #[serde(default)]
    pub escalation_threshold: Option<f64>,
    /// Optional IANA timezone override (e.g. `"Europe/London"`), or `"auto"` (opt-in cached GeoIP
    /// lookup through the session's proxy). `None` inherits the host OS / `TZ` timezone.
    #[serde(default)]
    pub timezone: Option<String>,
    /// Optional `If-None-Match` ETag validator for conditional `--http-first` requests (`304 Not Modified`).
    #[serde(default)]
    pub if_none_match: Option<String>,
    /// Optional `If-Modified-Since` validator for conditional `--http-first` requests (`304 Not Modified`).
    #[serde(default)]
    pub if_modified_since: Option<String>,
    /// Optional previous normalized `content_hash` from an earlier audit; when the newly computed
    /// `content_hash` matches, sets `not_modified: true` so callers can skip downstream LLM calls.
    #[serde(default)]
    pub previous_content_hash: Option<String>,
    /// Extract JSON-LD, OpenGraph/Twitter meta, canonical URL, `__NEXT_DATA__`, and small
    /// embedded hydration globals at zero extra network/paint cost.
    #[serde(default)]
    pub extract_structured: bool,
    /// Cross-check embedded/XHR JSON against the rendered visibility pass (`verified_visible`,
    /// `embedded_only`, `visible_only_highlights`) and attach `meta.reconciliation`.
    #[serde(default)]
    pub reconcile_embedded: bool,
    /// Optional goal/keywords to prioritize when computing `meta.reconciliation`.
    #[serde(default)]
    pub reconcile_goal: Option<String>,
    /// Optional one-shot LLM structured extraction prompt (requires `--features decision` and a
    /// configured decision backend; uses visibility-filtered Markdown + reconciled embedded JSON,
    /// and auto-attaches a JPEG screenshot when an image-only overlay is detected).
    #[serde(default)]
    pub extract_prompt: Option<String>,
    /// Optional JSON Schema enforced on one-shot LLM structured extraction (`meta.extracted`).
    #[serde(default)]
    pub extract_schema: Option<serde_json::Value>,
    /// Optional model override for one-shot structured extraction (defaults to `DEFAULT_EXTRACTION_MODEL`).
    #[serde(default)]
    pub extract_model: Option<String>,
    /// Optional stateful persistent session command (`open`, `act`, `screenshot`, `export`, `close`).
    #[serde(default)]
    pub session_cmd: Option<DaemonSessionCommand>,
    #[serde(default)]
    pub proxy_bypass_list: Option<String>,
    #[serde(default)]
    pub proxy_connect_timeout_ms: Option<u64>,
    #[serde(default)]
    pub context_key: Option<String>,
    #[serde(default)]
    pub context_ttl_secs: Option<u64>,
    #[serde(default)]
    pub clear_cookies_on_reuse: bool,
    #[serde(default)]
    pub reset_context: bool,
    #[serde(default)]
    pub extra_blocked_urls: Vec<String>,
    #[serde(default)]
    pub capture_url_patterns: Vec<String>,
    #[serde(default)]
    pub steps: Vec<CrawlStep>,
    #[serde(default)]
    pub strict_steps: bool,
    #[serde(default)]
    pub viewport_width: Option<u32>,
    /// Optional named browser stealth preset (e.g. `"win11_desktop_1080"`, `"mac_m3_pro"`, `"android_pixel_9"`, `"random"`).
    #[serde(default)]
    pub profile: Option<String>,
    /// Optional BCP-47 locale override (e.g. `"en-GB"`, `"de-DE"`, `"ja-JP"`).
    #[serde(default)]
    pub locale: Option<String>,
    /// Enable deterministic per-session Canvas & AudioContext micro-noise.
    #[serde(default)]
    pub fingerprint_noise: bool,
    /// Render visibility-filtered content into clean Markdown (`DaemonCrawlMeta::markdown`).
    #[serde(default)]
    pub extract_markdown: bool,
    /// Browser engine to use for this request: `"chrome"` (default) or `"firefox"` (WebDriver BiDi).
    #[serde(default)]
    pub engine: Option<String>,
    #[serde(default)]
    pub screenshot: Option<DaemonScreenshotSpec>,
    /// When `true`, exports Chrome cookies (including `HttpOnly`), matching `User-Agent`, and
    /// `extra_headers` in `DaemonCrawlMeta::session_state` for Browser → HTTP handoff.
    #[serde(default)]
    pub export_session: bool,
    /// Extra HTTP headers (`Authorization`, `X-Api-Key`, etc.) injected into both `--http-first`
    /// and Chrome (`Network.setExtraHTTPHeaders`).
    #[serde(default)]
    pub extra_headers: std::collections::BTreeMap<String, String>,
    /// Optional cookies injected into `--http-first` (`Cookie` header) or Chrome (`Network.setCookies`).
    #[serde(default)]
    pub cookies: Vec<crate::session::SessionCookie>,
}

/// Stateful persistent browser session command over the multiplexed daemon protocol.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DaemonSessionCommand {
    /// Open a persistent browser session at `req.url`, returning `session_id`, `markdown`,
    /// `reconciliation`, and `action_snapshot`.
    Open {
        #[serde(default)]
        max_actions: Option<usize>,
    },
    /// Execute an action (`click`, `fill`, `select`, `goto`, `scroll`, `back`,
    /// `dismiss_cookies`, `force_dynamic`, `snapshot`) by `@a_NNN` handle or CSS selector.
    Act {
        session_id: String,
        action: String,
        #[serde(default)]
        handle: Option<String>,
        #[serde(default)]
        selector: Option<String>,
        #[serde(default)]
        value: Option<String>,
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        max_actions: Option<usize>,
    },
    /// Capture raw zero-Base64 JPEG bytes from an open session.
    Screenshot {
        session_id: String,
        #[serde(default)]
        full_page: Option<bool>,
        #[serde(default)]
        strip_overlays: Option<bool>,
    },
    /// Export cookies, matching `User-Agent`, and headers into `meta.session_state`.
    Export { session_id: String },
    /// Close and release an open persistent session.
    Close { session_id: String },
}

impl Default for DaemonCrawlRequest {
    fn default() -> Self {
        Self {
            url: String::new(),
            selectors: Vec::new(),
            ready_js: None,
            ready_selector: None,
            extract_js: None,
            extract_visible: None,
            extract_html: None,
            probe_actions: None,
            investigate: None,
            force_dynamic: None,
            flush_deferred_timers_ms: None,
            dismiss_cookies: None,
            expand_disclosures_clicks: None,
            accelerate_timers: false,
            block_media_during_crawl: true,
            block_video: true,
            block_fonts: false,
            block_trackers: false,
            block_analytics_keep_gtm: false,
            block_social_and_widgets: false,
            stub_blocked_resources: false,
            use_shared_cache: false,
            bandwidth_saver: false,
            navigation_timeout_ms: None,
            ready_timeout_ms: None,
            dom_settle_ms: None,
            fail_fast_on_block: true,
            fail_fast_on_not_found: false,
            block_private_network: false,
            proxy: None,
            fallback_proxy: None,
            http_first: false,
            http_profile: None,
            decision_escalate: false,
            escalation_goal: None,
            escalation_threshold: None,
            if_none_match: None,
            if_modified_since: None,
            previous_content_hash: None,
            extract_structured: false,
            reconcile_embedded: false,
            reconcile_goal: None,
            extract_prompt: None,
            extract_schema: None,
            extract_model: None,
            session_cmd: None,
            proxy_bypass_list: None,
            proxy_connect_timeout_ms: None,
            context_key: None,
            context_ttl_secs: None,
            clear_cookies_on_reuse: false,
            reset_context: false,
            extra_blocked_urls: Vec::new(),
            capture_url_patterns: Vec::new(),
            steps: Vec::new(),
            strict_steps: false,
            viewport_width: None,
            profile: None,
            locale: None,
            fingerprint_noise: false,
            extract_markdown: false,
            engine: None,
            timezone: None,
            screenshot: None,
            export_session: false,
            extra_headers: std::collections::BTreeMap::new(),
            cookies: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DaemonCrawlMeta {
    pub ok: bool,
    pub error: Option<String>,
    /// Persistent session identifier returned by `DaemonSessionCommand` operations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_html: Option<String>,
    pub extracted: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_page: Option<VisiblePageExtraction>,
    /// Clean, visibility-filtered Markdown rendered when `extract_markdown: true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub markdown: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_data: Option<crate::structured::StructuredPageData>,
    /// Cross-check diff between non-visible embedded/XHR JSON and the rendered visible UI pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconciliation: Option<crate::structured::VisibilityReconciliation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_snapshot: Option<ActionSnapshot>,
    #[cfg(feature = "decision")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub investigation: Option<crate::decision::InvestigationReport>,
    /// Optional decision-model HTTP-first escalation telemetry when `decision_escalate: true` ran.
    #[cfg(feature = "decision")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalation: Option<crate::decision::EscalationDecision>,
    #[serde(default)]
    pub visibility: Vec<ElementVisibility>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub captured_responses: Vec<CapturedNetworkResponse>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub step_results: Vec<StepOutput>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub step_screenshots: Vec<DaemonScreenshotSlice>,
    /// True when the server returned `304 Not Modified` or `content_hash` matched `previous_content_hash`.
    #[serde(default)]
    pub not_modified: bool,
    /// Stable 64-bit hex fingerprint of normalized visible text & structured data for change detection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    /// Exported cookies, matching `User-Agent`, and `extra_headers` when `export_session: true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_state: Option<crate::session::SessionHandoff>,
    pub telemetry: Option<SessionTelemetry>,
}

impl DaemonCrawlMeta {
    fn ok_empty() -> Self {
        Self {
            ok: true,
            error: None,
            session_id: None,
            title: None,
            html: None,
            visible_html: None,
            extracted: None,
            visible_page: None,
            markdown: None,
            structured_data: None,
            reconciliation: None,
            action_snapshot: None,
            #[cfg(feature = "decision")]
            investigation: None,
            #[cfg(feature = "decision")]
            escalation: None,
            visibility: Vec::new(),
            captured_responses: Vec::new(),
            step_results: Vec::new(),
            step_screenshots: Vec::new(),
            not_modified: false,
            content_hash: None,
            etag: None,
            last_modified: None,
            session_state: None,
            telemetry: None,
        }
    }

    fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(msg.into()),
            ..Self::ok_empty()
        }
    }
}

pub struct DaemonCrawlResult {
    pub meta: DaemonCrawlMeta,
    pub screenshot_bytes: Vec<u8>,
}

/// Binary multiplexed wire protocol (zero Base64):
/// - Request:  `[u32 req_id][u32 json_len][json_bytes]`
/// - Response: `[u32 req_id][u32 json_len][u32 image_len][json_bytes][raw_image_bytes]`
pub async fn serve_tcp(bind_addr: &str, engine: Arc<AnthoEngine>) -> Result<SocketAddr> {
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let _ = stream.set_nodelay(true);
            let eng = engine.clone();
            tokio::spawn(async move {
                let _ = handle_multiplexed_stream(stream, eng).await;
            });
        }
    });

    Ok(local_addr)
}

#[cfg(unix)]
pub async fn serve_unix(sock_path: &std::path::Path, engine: Arc<AnthoEngine>) -> Result<()> {
    let _ = std::fs::remove_file(sock_path);
    let listener = tokio::net::UnixListener::bind(sock_path)?;
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let eng = engine.clone();
            tokio::spawn(async move {
                let _ = handle_multiplexed_stream(stream, eng).await;
            });
        }
    });
    Ok(())
}

async fn handle_multiplexed_stream<S>(stream: S, engine: Arc<AnthoEngine>) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    let (resp_tx, mut resp_rx) = mpsc::unbounded_channel::<(u32, Vec<u8>, Vec<u8>)>();

    tokio::spawn(async move {
        while let Some((req_id, meta_bytes, img_bytes)) = resp_rx.recv().await {
            let mut hdr = [0u8; 12];
            hdr[0..4].copy_from_slice(&req_id.to_be_bytes());
            hdr[4..8].copy_from_slice(&(meta_bytes.len() as u32).to_be_bytes());
            hdr[8..12].copy_from_slice(&(img_bytes.len() as u32).to_be_bytes());
            if writer.write_all(&hdr).await.is_err()
                || writer.write_all(&meta_bytes).await.is_err()
                || (!img_bytes.is_empty() && writer.write_all(&img_bytes).await.is_err())
            {
                break;
            }
        }
    });

    loop {
        let mut hdr = [0u8; 8];
        if reader.read_exact(&mut hdr).await.is_err() {
            break;
        }
        let req_id = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let json_len = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
        if json_len > 16 * 1024 * 1024 {
            bail!("Oversized request JSON ({json_len} bytes)");
        }
        let mut json_buf = vec![0u8; json_len];
        reader.read_exact(&mut json_buf).await?;

        let eng = engine.clone();
        let tx = resp_tx.clone();
        tokio::spawn(async move {
            let (meta, img) = match serde_json::from_slice::<DaemonCrawlRequest>(&json_buf) {
                Ok(req) => execute_crawl_request(&eng, req).await,
                Err(e) => (
                    DaemonCrawlMeta::err(format!("Invalid request JSON: {e}")),
                    Vec::new(),
                ),
            };
            let meta_bytes = serde_json::to_vec(&meta).unwrap_or_default();
            let _ = tx.send((req_id, meta_bytes, img));
        });
    }

    Ok(())
}

#[cfg(feature = "decision")]
fn shared_daemon_decisions_client() -> Result<crate::decision::DecisionsClient> {
    static CLIENT: std::sync::OnceLock<crate::decision::DecisionsClient> =
        std::sync::OnceLock::new();
    if let Some(c) = CLIENT.get() {
        return Ok(c.clone());
    }
    let fresh = crate::decision::DecisionsClient::from_env()?;
    let _ = CLIENT.set(fresh.clone());
    Ok(fresh)
}

#[cfg(feature = "decision")]
fn shared_daemon_decision_backend() -> Result<Arc<dyn crate::decision::DecisionBackend>> {
    static BACKEND: std::sync::OnceLock<Arc<dyn crate::decision::DecisionBackend>> =
        std::sync::OnceLock::new();
    if let Some(b) = BACKEND.get() {
        return Ok(Arc::clone(b));
    }
    let fresh = crate::decision::build_backend_from_env(None, None, None, None)?;
    let _ = BACKEND.set(Arc::clone(&fresh));
    Ok(fresh)
}

#[cfg(feature = "decision")]
async fn run_one_shot_schema_extraction(
    req: &DaemonCrawlRequest,
    url: &str,
    title: Option<&str>,
    visible_md: &str,
    reconciliation: Option<crate::structured::VisibilityReconciliation>,
    screenshot_bytes: Option<&[u8]>,
) -> Option<serde_json::Value> {
    if req.extract_prompt.is_none() && req.extract_schema.is_none() {
        return None;
    }
    let backend = shared_daemon_decision_backend().ok()?;
    let prompt = req
        .extract_prompt
        .clone()
        .unwrap_or_else(|| "Extract the requested structured fields from the page.".to_string());
    let model = req
        .extract_model
        .clone()
        .unwrap_or_else(|| crate::decision::DEFAULT_EXTRACTION_MODEL.to_string());
    let spec = crate::decision::ExtractionSpec {
        prompt: prompt.clone(),
        response_schema: req.extract_schema.clone(),
        model,
    };
    let (media_mime_type, media_base64) = match screenshot_bytes {
        Some(bytes) if !bytes.is_empty() => {
            use base64::Engine as _;
            let mime = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                "image/png"
            } else {
                "image/jpeg"
            };
            (
                Some(mime.to_string()),
                Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
            )
        }
        _ => (None, None),
    };
    let ev = crate::decision::EvidencePage {
        url: url.to_string(),
        title: title.unwrap_or_default().to_string(),
        reason: "one_shot_crawl".to_string(),
        modality: if media_base64.is_some() {
            "multimodal".to_string()
        } else {
            "text".to_string()
        },
        has_target_data: 1.0,
        page_relevance: 1.0,
        embeds_found: Vec::new(),
        captured_apis: Vec::new(),
        signals: crate::action_probe::ExtractedSignals::default(),
        reconciliation,
        text: visible_md.to_string(),
        media_mime_type,
        media_base64,
    };
    let goal = req.reconcile_goal.as_deref().unwrap_or(prompt.as_str());
    backend
        .extract_structured(&spec, goal, &[ev])
        .await
        .ok()
        .map(|r| r.data)
}

async fn shared_daemon_firefox_engine() -> Result<Arc<crate::bidi::FirefoxEngine>> {
    static FF_ENGINE: tokio::sync::OnceCell<Arc<crate::bidi::FirefoxEngine>> =
        tokio::sync::OnceCell::const_new();
    FF_ENGINE
        .get_or_try_init(|| async {
            let binary_path = std::env::var("ANTHOBROWSE_FIREFOX_BIN")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .map(std::path::PathBuf::from);
            crate::bidi::FirefoxEngine::launch(crate::bidi::FirefoxConfig { binary_path }).await
        })
        .await
        .cloned()
}

struct LiveDaemonSession {
    session: Arc<tokio::sync::Mutex<Option<crate::session::CrawlSession>>>,
    last_used: std::time::Instant,
    last_snapshot: Option<ActionSnapshot>,
}

struct DaemonSessionPool {
    next_id: AtomicU32,
    live_count: std::sync::atomic::AtomicUsize,
    sessions: tokio::sync::Mutex<HashMap<String, LiveDaemonSession>>,
}

const MAX_LIVE_DAEMON_SESSIONS: usize = 16;
const DAEMON_SESSION_IDLE_TTL: std::time::Duration = std::time::Duration::from_secs(600);

fn shared_daemon_session_pool() -> &'static DaemonSessionPool {
    static POOL: std::sync::OnceLock<DaemonSessionPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| DaemonSessionPool {
        next_id: AtomicU32::new(1),
        live_count: std::sync::atomic::AtomicUsize::new(0),
        sessions: tokio::sync::Mutex::new(HashMap::new()),
    })
}

/// Lock-free count of currently live persistent daemon sessions (for `/healthz` and `/metrics`).
pub fn live_daemon_sessions_count() -> usize {
    shared_daemon_session_pool()
        .live_count
        .load(Ordering::Relaxed)
}

impl DaemonSessionPool {
    async fn reap_idle(&self) {
        let now = std::time::Instant::now();
        let expired: Vec<Arc<tokio::sync::Mutex<Option<crate::session::CrawlSession>>>> = {
            let mut map = self.sessions.lock().await;
            let keys: Vec<String> = map
                .iter()
                .filter(|(_, s)| now.duration_since(s.last_used) > DAEMON_SESSION_IDLE_TTL)
                .map(|(k, _)| k.clone())
                .collect();
            let removed: Vec<_> = keys
                .into_iter()
                .filter_map(|k| map.remove(&k).map(|v| v.session))
                .collect();
            self.live_count.store(map.len(), Ordering::Relaxed);
            removed
        };
        for cell in expired {
            let maybe = cell.lock().await.take();
            if let Some(sess) = maybe {
                let _ = sess.close().await;
            }
        }
    }
}

async fn observe_daemon_session(
    session: &crate::session::CrawlSession,
    sid: &str,
    max_actions: usize,
    reconcile_goal: Option<&str>,
) -> Result<(DaemonCrawlMeta, ActionSnapshot)> {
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
    let structured_data = struct_res.ok().filter(|s| !s.is_empty());
    let captured_responses = xhr_res.unwrap_or_default();
    let xhr_pairs: Vec<(String, String)> = captured_responses
        .iter()
        .filter_map(|r| {
            r.body_text
                .as_ref()
                .map(|b| (r.url.clone(), b.clone()))
                .or_else(|| r.json.as_ref().map(|j| (r.url.clone(), j.to_string())))
        })
        .collect();
    let reconciliation = if structured_data.is_some() || !xhr_pairs.is_empty() {
        let sd_ref = structured_data.as_ref().cloned().unwrap_or_default();
        let rec = crate::structured::reconcile_embedded_with_visible(
            &sd_ref,
            &xhr_pairs,
            &md,
            reconcile_goal,
            24,
        );
        (!rec.is_empty()).then_some(rec)
    } else {
        None
    };

    let mut meta = DaemonCrawlMeta::ok_empty();
    meta.session_id = Some(sid.to_string());
    meta.title = title;
    meta.markdown = Some(md);
    meta.structured_data = structured_data;
    meta.reconciliation = reconciliation;
    meta.captured_responses = captured_responses;
    meta.action_snapshot = Some(snapshot.clone());
    meta.telemetry = Some(session.telemetry());
    Ok((meta, snapshot))
}

async fn execute_daemon_session_command(
    engine: &Arc<AnthoEngine>,
    req: DaemonCrawlRequest,
    cmd: DaemonSessionCommand,
) -> (DaemonCrawlMeta, Vec<u8>) {
    let pool = shared_daemon_session_pool();
    pool.reap_idle().await;

    match cmd {
        DaemonSessionCommand::Open { max_actions } => {
            if pool.sessions.lock().await.len() >= MAX_LIVE_DAEMON_SESSIONS {
                return (
                    DaemonCrawlMeta::err(format!(
                        "Maximum live daemon sessions ({MAX_LIVE_DAEMON_SESSIONS}) reached; close an existing session first"
                    )),
                    Vec::new(),
                );
            }
            let proxy = match req.proxy.as_deref().map(UpstreamProxy::parse).transpose() {
                Ok(p) => p,
                Err(e) => return (DaemonCrawlMeta::err(e.to_string()), Vec::new()),
            };
            let opts = SessionOptions {
                proxy,
                profile: req.profile.clone(),
                timezone: req.timezone.clone(),
                locale: req.locale.clone(),
                fingerprint_noise: req.fingerprint_noise,
                block_private_network: req.block_private_network,
                block_analytics_keep_gtm: req.bandwidth_saver || req.block_analytics_keep_gtm,
                block_social_and_widgets: req.bandwidth_saver || req.block_social_and_widgets,
                stub_blocked_resources: req.bandwidth_saver || req.stub_blocked_resources,
                use_shared_cache: req.bandwidth_saver || req.use_shared_cache,
                capture_url_patterns: req.capture_url_patterns.clone(),
                extra_headers: req.extra_headers.clone(),
                initial_cookies: req.cookies.clone(),
                ..Default::default()
            };
            let session = match engine.new_session(opts).await {
                Ok(s) => s,
                Err(e) => return (DaemonCrawlMeta::err(format!("{e:#}")), Vec::new()),
            };
            if let Err(e) = session
                .goto_ready(
                    &req.url,
                    req.ready_js.as_deref(),
                    req.ready_selector.as_deref(),
                )
                .await
            {
                let _ = session.close().await;
                return (DaemonCrawlMeta::err(format!("{e:#}")), Vec::new());
            }
            if let Some(ref dyn_opts) = req.force_dynamic {
                let _ = session.force_dynamic_load(dyn_opts).await;
            } else if req.dismiss_cookies == Some(true) {
                let _ = session.dismiss_cookie_banners().await;
            }
            let sid = format!("ds_{}", pool.next_id.fetch_add(1, Ordering::Relaxed));
            let max_a = max_actions.unwrap_or(60).clamp(10, 200);
            match observe_daemon_session(&session, &sid, max_a, req.reconcile_goal.as_deref()).await
            {
                Ok((meta, snap)) => {
                    let mut map = pool.sessions.lock().await;
                    map.insert(
                        sid,
                        LiveDaemonSession {
                            session: Arc::new(tokio::sync::Mutex::new(Some(session))),
                            last_used: std::time::Instant::now(),
                            last_snapshot: Some(snap),
                        },
                    );
                    pool.live_count.store(map.len(), Ordering::Relaxed);
                    (meta, Vec::new())
                }
                Err(e) => {
                    let _ = session.close().await;
                    (DaemonCrawlMeta::err(format!("{e:#}")), Vec::new())
                }
            }
        }
        DaemonSessionCommand::Act {
            session_id,
            action,
            handle,
            selector,
            value,
            url,
            max_actions,
        } => {
            let (cell, resolved_item) = {
                let mut map = pool.sessions.lock().await;
                let Some(entry) = map.get_mut(&session_id) else {
                    return (
                        DaemonCrawlMeta::err(format!(
                            "Unknown or expired session_id '{session_id}'"
                        )),
                        Vec::new(),
                    );
                };
                entry.last_used = std::time::Instant::now();
                let item = handle.as_deref().and_then(|raw_h| {
                    let clean = raw_h.trim().trim_start_matches('@');
                    entry
                        .last_snapshot
                        .as_ref()
                        .and_then(|s| s.actions.iter().find(|a| a.id == clean).cloned())
                });
                (Arc::clone(&entry.session), item)
            };
            let guard = cell.lock().await;
            let Some(session) = guard.as_ref() else {
                return (
                    DaemonCrawlMeta::err(format!("Session '{session_id}' is already closed")),
                    Vec::new(),
                );
            };
            let eff_selector =
                selector.or_else(|| resolved_item.as_ref().and_then(|a| a.selector_hint.clone()));
            let eff_url = url.or_else(|| resolved_item.as_ref().and_then(|a| a.url.clone()));
            let act_res: Result<()> = match action.trim().to_ascii_lowercase().as_str() {
                "click" => {
                    if let Some(sel) = eff_selector {
                        session
                            .run_steps_with_options(&[CrawlStep::Click { selector: sel }], true)
                            .await
                            .map(|_| ())
                    } else if let Some(u) = eff_url {
                        session.goto_ready(&u, None, None).await.map(|_| ())
                    } else {
                        Err(anyhow::anyhow!("click requires `handle` or `selector`"))
                    }
                }
                "fill" => {
                    let Some(sel) = eff_selector else {
                        return (
                            DaemonCrawlMeta::err("fill requires `handle` or `selector`"),
                            Vec::new(),
                        );
                    };
                    let val = value.unwrap_or_default();
                    session
                        .run_steps_with_options(
                            &[CrawlStep::Fill {
                                selector: sel,
                                value: val,
                            }],
                            true,
                        )
                        .await
                        .map(|_| ())
                }
                "select" => {
                    let Some(sel) = eff_selector else {
                        return (
                            DaemonCrawlMeta::err("select requires `handle` or `selector`"),
                            Vec::new(),
                        );
                    };
                    let val = value.unwrap_or_default();
                    session.select_option(&sel, &val).await.map(|_| ())
                }
                "goto" => {
                    let Some(u) = eff_url else {
                        return (DaemonCrawlMeta::err("goto requires `url`"), Vec::new());
                    };
                    session.goto_ready(&u, None, None).await.map(|_| ())
                }
                "scroll" => {
                    let target = match eff_selector {
                        Some(sel) => crate::session::ScrollTarget::Selector(sel),
                        None => crate::session::ScrollTarget::Coordinates { x: 0.0, y: 800.0 },
                    };
                    session
                        .run_steps_with_options(&[CrawlStep::ScrollTo { target }], true)
                        .await
                        .map(|_| ())
                }
                "back" => {
                    let _ = session.evaluate("history.back()").await;
                    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                    Ok(())
                }
                "dismiss_cookies" => session.dismiss_cookie_banners().await.map(|_| ()),
                "force_dynamic" => session
                    .force_dynamic_load(&DynamicLoadOptions::default())
                    .await
                    .map(|_| ()),
                "snapshot" => Ok(()),
                other => Err(anyhow::anyhow!("Unknown session action '{other}'")),
            };
            if let Err(e) = act_res {
                return (DaemonCrawlMeta::err(format!("{e:#}")), Vec::new());
            }
            let max_a = max_actions.unwrap_or(60).clamp(10, 200);
            match observe_daemon_session(session, &session_id, max_a, req.reconcile_goal.as_deref())
                .await
            {
                Ok((meta, snap)) => {
                    drop(guard);
                    if let Some(entry) = pool.sessions.lock().await.get_mut(&session_id) {
                        entry.last_snapshot = Some(snap);
                        entry.last_used = std::time::Instant::now();
                    }
                    (meta, Vec::new())
                }
                Err(e) => (DaemonCrawlMeta::err(format!("{e:#}")), Vec::new()),
            }
        }
        DaemonSessionCommand::Screenshot {
            session_id,
            full_page,
            strip_overlays,
        } => {
            let cell = {
                let mut map = pool.sessions.lock().await;
                let Some(entry) = map.get_mut(&session_id) else {
                    return (
                        DaemonCrawlMeta::err(format!(
                            "Unknown or expired session_id '{session_id}'"
                        )),
                        Vec::new(),
                    );
                };
                entry.last_used = std::time::Instant::now();
                Arc::clone(&entry.session)
            };
            let guard = cell.lock().await;
            let Some(session) = guard.as_ref() else {
                return (
                    DaemonCrawlMeta::err(format!("Session '{session_id}' is already closed")),
                    Vec::new(),
                );
            };
            match session
                .capture_screenshot(ScreenshotOptions {
                    format: ImageFormat::Jpeg(82),
                    full_page: full_page.unwrap_or(false),
                    strip_overlays: strip_overlays.unwrap_or(true),
                    ..Default::default()
                })
                .await
            {
                Ok(bytes) => {
                    let mut meta = DaemonCrawlMeta::ok_empty();
                    meta.session_id = Some(session_id);
                    meta.telemetry = Some(session.telemetry());
                    (meta, bytes)
                }
                Err(e) => (DaemonCrawlMeta::err(format!("{e:#}")), Vec::new()),
            }
        }
        DaemonSessionCommand::Export { session_id } => {
            let cell = {
                let mut map = pool.sessions.lock().await;
                let Some(entry) = map.get_mut(&session_id) else {
                    return (
                        DaemonCrawlMeta::err(format!(
                            "Unknown or expired session_id '{session_id}'"
                        )),
                        Vec::new(),
                    );
                };
                entry.last_used = std::time::Instant::now();
                Arc::clone(&entry.session)
            };
            let guard = cell.lock().await;
            let Some(session) = guard.as_ref() else {
                return (
                    DaemonCrawlMeta::err(format!("Session '{session_id}' is already closed")),
                    Vec::new(),
                );
            };
            match session.export_session_handoff(None).await {
                Ok(handoff) => {
                    let mut meta = DaemonCrawlMeta::ok_empty();
                    meta.session_id = Some(session_id);
                    meta.session_state = Some(handoff);
                    meta.telemetry = Some(session.telemetry());
                    (meta, Vec::new())
                }
                Err(e) => (DaemonCrawlMeta::err(format!("{e:#}")), Vec::new()),
            }
        }
        DaemonSessionCommand::Close { session_id } => {
            let removed = {
                let mut map = pool.sessions.lock().await;
                let r = map.remove(&session_id);
                pool.live_count.store(map.len(), Ordering::Relaxed);
                r
            };
            if let Some(entry) = removed {
                let maybe = entry.session.lock().await.take();
                if let Some(sess) = maybe {
                    let _ = sess.close().await;
                }
            }
            let mut meta = DaemonCrawlMeta::ok_empty();
            meta.session_id = Some(session_id);
            (meta, Vec::new())
        }
    }
}

async fn execute_firefox_daemon_crawl(
    req: DaemonCrawlRequest,
    sess_opts: SessionOptions,
    proxy_escalated: bool,
) -> (DaemonCrawlMeta, Vec<u8>) {
    let ff = match shared_daemon_firefox_engine().await {
        Ok(e) => e,
        Err(e) => return (DaemonCrawlMeta::err(format!("{e:#}")), Vec::new()),
    };
    let session = match ff.new_session(sess_opts).await {
        Ok(s) => s,
        Err(e) => return (DaemonCrawlMeta::err(format!("{e:#}")), Vec::new()),
    };
    if let Err(e) = session
        .goto_ready(
            &req.url,
            req.ready_js.as_deref(),
            req.ready_selector.as_deref(),
        )
        .await
    {
        let mut tel = session.telemetry();
        tel.proxy_escalated = proxy_escalated;
        let _ = session.close().await;
        let mut meta = DaemonCrawlMeta::err(format!("{e:#}"));
        meta.telemetry = Some(tel);
        return (meta, Vec::new());
    }
    if req.dismiss_cookies == Some(true) || req.force_dynamic.is_some() {
        let _ = session.dismiss_cookie_banners().await;
    }

    let mut meta = DaemonCrawlMeta {
        title: session
            .evaluate("document.title")
            .await
            .ok()
            .and_then(|v| v.as_str().map(str::to_string)),
        ..DaemonCrawlMeta::ok_empty()
    };
    if !req.selectors.is_empty() {
        let refs: Vec<&str> = req.selectors.iter().map(String::as_str).collect();
        match session.query_visibility(&refs).await {
            Ok(v) => meta.visibility = v,
            Err(e) => {
                let _ = session.close().await;
                return (DaemonCrawlMeta::err(format!("{e:#}")), Vec::new());
            }
        }
    }
    if let Some(ref js) = req.extract_js {
        match session.evaluate(js).await {
            Ok(v) => meta.extracted = Some(v),
            Err(e) => {
                let _ = session.close().await;
                return (DaemonCrawlMeta::err(format!("{e:#}")), Vec::new());
            }
        }
    }
    let want_schema_extract = req.extract_prompt.is_some() || req.extract_schema.is_some();
    let vis_opts_opt = req.extract_visible.clone().or_else(|| {
        (req.extract_markdown || req.reconcile_embedded || want_schema_extract)
            .then(VisibleExtractOptions::default)
    });
    let mut vis_text_for_reconcile: Option<String> = None;
    let mut has_image_only_overlay = false;
    if let Some(vis_opts) = vis_opts_opt {
        match session.extract_visible(vis_opts).await {
            Ok(vp) => {
                has_image_only_overlay = vp.has_image_only_overlay();
                let md = vp.to_markdown(meta.title.as_deref(), Some(&req.url));
                if req.reconcile_embedded || want_schema_extract {
                    vis_text_for_reconcile = Some(md.clone());
                }
                if req.extract_markdown {
                    meta.markdown = Some(md);
                }
                if req.extract_visible.is_some() {
                    meta.visible_page = Some(vp);
                }
            }
            Err(e) => {
                let _ = session.close().await;
                return (DaemonCrawlMeta::err(format!("{e:#}")), Vec::new());
            }
        }
    }
    if let Some(html_opts) = req.extract_html.clone() {
        match session.extract_html(html_opts).await {
            Ok(h) => {
                meta.html = h.html;
                meta.visible_html = h.visible_html;
            }
            Err(e) => {
                let _ = session.close().await;
                return (DaemonCrawlMeta::err(format!("{e:#}")), Vec::new());
            }
        }
    }
    if let Some(ref probe_opts) = req.probe_actions {
        if let Ok(p) = session.probe_actions(probe_opts).await {
            meta.action_snapshot = Some(p);
        }
    }
    if req.extract_structured || req.reconcile_embedded || want_schema_extract {
        if let Ok(sd) = session.extract_structured().await {
            if req.reconcile_embedded || want_schema_extract {
                if let Some(ref vt) = vis_text_for_reconcile {
                    let rec = crate::structured::reconcile_embedded_with_visible(
                        &sd,
                        &[],
                        vt,
                        req.reconcile_goal.as_deref(),
                        24,
                    );
                    if !rec.is_empty() {
                        meta.reconciliation = Some(rec);
                    }
                }
            }
            if req.extract_structured {
                meta.structured_data = Some(sd);
            }
        }
    }
    let mut img = Vec::new();
    if let Some(ss) = req.screenshot.clone() {
        let fmt = if ss.format.eq_ignore_ascii_case("png") {
            ImageFormat::Png
        } else {
            ImageFormat::Jpeg(ss.quality)
        };
        match session
            .capture_screenshot(ScreenshotOptions {
                format: fmt,
                full_page: ss.full_page,
                strip_overlays: ss.strip_overlays,
                output_width: ss.output_width,
                ..Default::default()
            })
            .await
        {
            Ok(bytes) => {
                img = bytes;
            }
            Err(e) => {
                let _ = session.close().await;
                return (DaemonCrawlMeta::err(format!("{e:#}")), Vec::new());
            }
        }
    }
    #[cfg(feature = "decision")]
    if want_schema_extract && meta.extracted.is_none() {
        let vision_shot: Option<Vec<u8>> = if !img.is_empty() {
            None
        } else if has_image_only_overlay {
            session
                .capture_screenshot(ScreenshotOptions::default())
                .await
                .ok()
        } else {
            None
        };
        let shot_ref = if !img.is_empty() {
            Some(img.as_slice())
        } else {
            vision_shot.as_deref()
        };
        let md_for_ext = vis_text_for_reconcile
            .as_deref()
            .or(meta.markdown.as_deref())
            .unwrap_or("");
        meta.extracted = run_one_shot_schema_extraction(
            &req,
            &req.url,
            meta.title.as_deref(),
            md_for_ext,
            meta.reconciliation.clone(),
            shot_ref,
        )
        .await;
    }
    #[cfg(not(feature = "decision"))]
    let _ = has_image_only_overlay;
    if req.export_session {
        meta.session_state = session.export_session().await.ok();
    }
    meta.content_hash = crate::http_first::compute_content_hash(
        meta.visible_page.as_ref(),
        meta.structured_data.as_ref(),
        meta.html.as_deref(),
    );
    meta.not_modified = req
        .previous_content_hash
        .as_deref()
        .zip(meta.content_hash.as_deref())
        .is_some_and(|(prev, cur)| prev == cur);
    let mut tel = session.telemetry();
    tel.proxy_escalated = proxy_escalated;
    meta.telemetry = Some(tel);
    let _ = session.close().await;
    (meta, img)
}

pub(crate) async fn execute_crawl_request(
    engine: &Arc<AnthoEngine>,
    req: DaemonCrawlRequest,
) -> (DaemonCrawlMeta, Vec<u8>) {
    if let Some(cmd) = req.session_cmd.clone() {
        return execute_daemon_session_command(engine, req, cmd).await;
    }
    let primary_proxy = match req.proxy.as_deref().map(UpstreamProxy::parse).transpose() {
        Ok(p) => p,
        Err(e) => return (DaemonCrawlMeta::err(e.to_string()), Vec::new()),
    };
    let fallback_proxy = match req
        .fallback_proxy
        .as_deref()
        .map(UpstreamProxy::parse)
        .transpose()
    {
        Ok(Some(p)) => Some(p),
        Ok(None) => engine.fallback_proxy(),
        Err(e) => return (DaemonCrawlMeta::err(e.to_string()), Vec::new()),
    };

    let target_url = if !req.url.is_empty() {
        req.url.as_str()
    } else {
        req.steps
            .iter()
            .find_map(|s| match s {
                CrawlStep::Goto { url, .. } | CrawlStep::GotoDocument { url, .. } => {
                    Some(url.as_str())
                }
                _ => None,
            })
            .unwrap_or("")
    };

    let pre_escalated = primary_proxy.is_none()
        && fallback_proxy.is_some()
        && engine.should_use_fallback_proxy(target_url);
    let initial_proxy = if pre_escalated {
        fallback_proxy.clone()
    } else {
        primary_proxy
    };

    let (meta, img) =
        execute_crawl_attempt(engine, req.clone(), initial_proxy, pre_escalated).await;

    let should_escalate = !pre_escalated
        && fallback_proxy.is_some()
        && !meta.ok
        && meta
            .telemetry
            .as_ref()
            .and_then(|t| t.blocked_by.as_ref())
            .is_some();
    if should_escalate {
        engine.mark_host_escalated(target_url);
        return execute_crawl_attempt(engine, req, fallback_proxy, true).await;
    }
    (meta, img)
}

async fn execute_crawl_attempt(
    engine: &Arc<AnthoEngine>,
    req: DaemonCrawlRequest,
    proxy: Option<UpstreamProxy>,
    proxy_escalated: bool,
) -> (DaemonCrawlMeta, Vec<u8>) {
    let defaults = SessionOptions::default();
    let sess_opts = SessionOptions {
        proxy: proxy.clone(),
        stealth: None,
        block_media_during_crawl: req.block_media_during_crawl,
        block_video: req.block_video,
        block_fonts: req.block_fonts || req.bandwidth_saver,
        block_trackers: req.block_trackers,
        block_analytics_keep_gtm: req.block_analytics_keep_gtm || req.bandwidth_saver,
        block_social_and_widgets: req.block_social_and_widgets || req.bandwidth_saver,
        stub_blocked_resources: req.stub_blocked_resources || req.bandwidth_saver,
        use_shared_cache: req.use_shared_cache || req.bandwidth_saver,
        accelerate_timers: req.accelerate_timers,
        proxy_bypass_list: req.proxy_bypass_list.clone().unwrap_or_default(),
        proxy_connect_timeout_ms: req
            .proxy_connect_timeout_ms
            .unwrap_or(defaults.proxy_connect_timeout_ms),
        navigation_timeout_ms: req
            .navigation_timeout_ms
            .unwrap_or(defaults.navigation_timeout_ms),
        ready_timeout_ms: req.ready_timeout_ms.unwrap_or(defaults.ready_timeout_ms),
        dom_settle_ms: req.dom_settle_ms.unwrap_or(defaults.dom_settle_ms),
        fail_fast_on_block: req.fail_fast_on_block,
        fail_fast_on_not_found: req.fail_fast_on_not_found,
        block_private_network: req.block_private_network,
        viewport_width: req.viewport_width,
        timezone: req.timezone.clone(),
        profile: req.profile.clone(),
        locale: req.locale.clone(),
        fingerprint_noise: req.fingerprint_noise,
        extra_blocked_urls: req.extra_blocked_urls.clone(),
        capture_url_patterns: req.capture_url_patterns.clone(),
        context_key: req.context_key.clone(),
        context_ttl_secs: req.context_ttl_secs.unwrap_or(defaults.context_ttl_secs),
        clear_cookies_on_reuse: req.clear_cookies_on_reuse,
        reset_context: req.reset_context,
        extra_headers: req.extra_headers.clone(),
        initial_cookies: req.cookies.clone(),
    };

    if let Some(eng) = req
        .engine
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if eng.eq_ignore_ascii_case("firefox")
            || eng.eq_ignore_ascii_case("gecko")
            || eng.eq_ignore_ascii_case("bidi")
        {
            return execute_firefox_daemon_crawl(req, sess_opts, proxy_escalated).await;
        }
        if !eng.eq_ignore_ascii_case("chrome") && !eng.eq_ignore_ascii_case("chromium") {
            return (
                DaemonCrawlMeta::err(format!(
                    "Unknown engine '{eng}' (expected chrome or firefox)"
                )),
                Vec::new(),
            );
        }
    }

    if let Some(inv_spec) = req.investigate {
        #[cfg(not(feature = "decision"))]
        {
            let _ = inv_spec;
            return (
                DaemonCrawlMeta::err(
                    "Daemon was built without `--features decision`; rebuild with `cargo build --release --features decision`",
                ),
                Vec::new(),
            );
        }
        #[cfg(feature = "decision")]
        {
            let prov = inv_spec
                .provider
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(crate::decision::DEFAULT_DECISION_PROVIDER);
            let backend: Arc<dyn crate::decision::DecisionBackend> = if prov
                .eq_ignore_ascii_case("gemini")
                || prov.eq_ignore_ascii_case("gemini-decision")
            {
                let mut client = match shared_daemon_decisions_client() {
                    Ok(c) => c,
                    Err(e) => return (DaemonCrawlMeta::err(format!("{e:#}")), Vec::new()),
                };
                if let Some(ref m) = inv_spec.model {
                    if !m.trim().is_empty() {
                        client = client.with_model(m.trim());
                    }
                }
                Arc::new(client)
            } else {
                match crate::decision::build_backend_from_env(
                    Some(prov),
                    inv_spec.model.as_deref(),
                    None,
                    None,
                ) {
                    Ok(b) => b,
                    Err(e) => return (DaemonCrawlMeta::err(format!("{e:#}")), Vec::new()),
                }
            };
            let mut checks = Vec::with_capacity(inv_spec.checks.len());
            for raw_chk in inv_spec.checks {
                match serde_json::from_value::<crate::decision::AuditCheck>(raw_chk) {
                    Ok(c) => checks.push(c),
                    Err(e) => {
                        return (
                            DaemonCrawlMeta::err(format!("Invalid investigate.checks entry: {e}")),
                            Vec::new(),
                        )
                    }
                }
            }
            let extract = match inv_spec.extract {
                Some(raw_ext) => {
                    match serde_json::from_value::<crate::decision::ExtractionSpec>(raw_ext) {
                        Ok(ext) => Some(ext),
                        Err(e) => {
                            return (
                                DaemonCrawlMeta::err(format!("Invalid investigate.extract: {e}")),
                                Vec::new(),
                            )
                        }
                    }
                }
                None => None,
            };

            let opts = crate::decision::InvestigationOptions {
                max_steps: inv_spec.max_steps,
                follow_relevant_embeds: inv_spec.follow_relevant_embeds,
                enable_backtracking: inv_spec.enable_backtracking,
                auto_dismiss_overlays: inv_spec.auto_dismiss_overlays,
                harvest_full_scroll: inv_spec.harvest_full_scroll,
                max_harvest_bands: inv_spec.max_harvest_bands,
                multimodal_fallback: inv_spec.multimodal_fallback,
                max_visual_frames: inv_spec.max_visual_frames,
                capture_xhr_json: inv_spec.capture_xhr_json,
                allow_private_network: inv_spec.allow_private_network,
                form_inputs: inv_spec.form_inputs,
                max_input_tokens: inv_spec.max_input_tokens,
                max_wall_time_ms: inv_spec.max_wall_time_ms,
                hybrid_deterministic_first: inv_spec.hybrid_deterministic_first,
                parallel_branches: inv_spec.parallel_branches,
                checks,
                extract,
                probe: req.probe_actions.unwrap_or_default(),
                dynamic_load: req.force_dynamic.unwrap_or_default(),
                session: sess_opts,
                ..Default::default()
            };

            let report =
                crate::decision::investigate_url(engine, &backend, &req.url, &inv_spec.goal, &opts)
                    .await;
            let ok = report.status != crate::decision::InvestigationStatus::Error;
            let err = if ok { None } else { report.error.clone() };
            return (
                DaemonCrawlMeta {
                    ok,
                    error: err,
                    title: report.evidence.first().map(|e| e.title.clone()),
                    extracted: report.extraction.as_ref().map(|e| e.data.clone()),
                    investigation: Some(report),
                    ..DaemonCrawlMeta::ok_empty()
                },
                Vec::new(),
            );
        }
    }

    // Optional built-in HTTP-first fast path: returns immediately on `304 Not Modified`,
    // rich static HTML, or PDF documents (0 browser CPU), or hands already-fetched HTML
    // into `goto_document` without fetching twice.
    type PrefetchedDoc = (String, Vec<(String, String)>, String);
    let mut prefetched_doc: Option<PrefetchedDoc> = None;
    let mut doc_etag: Option<String> = None;
    let mut doc_last_modified: Option<String> = None;
    let cond_requested = req.if_none_match.is_some() || req.if_modified_since.is_some();
    let is_pdf_hint = req.url.to_ascii_lowercase().contains(".pdf");
    let skip_known_spa = !cond_requested && !is_pdf_hint && engine.should_skip_http_first(&req.url);
    if (req.http_first || cond_requested)
        && !skip_known_spa
        && req.steps.is_empty()
        && !req.url.is_empty()
    {
        let force_browser = req.screenshot.is_some()
            || req.probe_actions.is_some()
            || req.force_dynamic.is_some()
            || req.extract_js.is_some()
            || !req.selectors.is_empty()
            || req.ready_js.is_some()
            || req.ready_selector.is_some()
            || req.expand_disclosures_clicks.is_some_and(|c| c > 0);
        let http_proxy = if proxy_escalated {
            req.fallback_proxy.clone()
        } else {
            req.proxy.clone()
        };
        // Merge cached `context_key` browser session handoff (cookies + User-Agent + headers)
        // with any explicit `cookies` / `extra_headers` supplied on this request.
        let cached_handoff = req
            .context_key
            .as_deref()
            .filter(|_| !req.reset_context && !req.clear_cookies_on_reuse)
            .and_then(|k| engine.get_session_handoff(k));
        let mut merged_headers = cached_handoff
            .as_ref()
            .map(|h| h.extra_headers.clone())
            .unwrap_or_default();
        for (k, v) in &req.extra_headers {
            merged_headers.insert(k.clone(), v.clone());
        }
        let mut cookie_parts: Vec<String> = Vec::new();
        if let Some(ref h) = cached_handoff {
            if let Some(ch) = h.cookie_header_for_url(&req.url) {
                cookie_parts.push(ch);
            }
        }
        if !req.cookies.is_empty() {
            let explicit_handoff = crate::session::SessionHandoff {
                cookies: req.cookies.clone(),
                ..Default::default()
            };
            if let Some(ch) = explicit_handoff.cookie_header_for_url(&req.url) {
                cookie_parts.push(ch);
            }
        }
        let cookie_header = (!cookie_parts.is_empty()).then(|| cookie_parts.join("; "));
        let user_agent = cached_handoff
            .as_ref()
            .map(|h| h.user_agent.clone())
            .filter(|s| !s.is_empty());

        if let Ok(outcome) = crate::http_first::fetch_http_first_conditional(
            &req.url,
            http_proxy,
            !req.block_private_network,
            sess_opts.navigation_timeout_ms,
            force_browser,
            crate::http_first::ConditionalHeaders {
                if_none_match: req.if_none_match.clone(),
                if_modified_since: req.if_modified_since.clone(),
                cookie_header,
                user_agent,
                extra_headers: merged_headers,
                http_profile: req.http_profile.unwrap_or_default(),
            },
        )
        .await
        {
            match outcome {
                crate::http_first::HttpFirstOutcome::NotModified {
                    final_url,
                    status,
                    etag,
                    last_modified,
                } => {
                    let tel = SessionTelemetry {
                        worker_seq: 0,
                        worker_pid: 0,
                        paintless_ticks: 0,
                        painted_frames: 0,
                        main_status_code: Some(status),
                        final_url: Some(final_url),
                        network_requests: 1,
                        network_encoded_bytes: 0,
                        cache_hits: 0,
                        cache_bytes_saved: 0,
                        stubbed_requests: 0,
                        bytes_by_type: std::collections::BTreeMap::new(),
                        top_hosts_by_bytes: Vec::new(),
                        proxy_connect_ms: None,
                        proxy_errors: 0,
                        proxy_last_error: None,
                        context_reused: false,
                        context_key: None,
                        blocked_by: None,
                        proxy_escalated,
                        http_first_hit: true,
                    };
                    return (
                        DaemonCrawlMeta {
                            not_modified: true,
                            content_hash: req.previous_content_hash.clone(),
                            etag,
                            last_modified,
                            telemetry: Some(tel),
                            ..DaemonCrawlMeta::ok_empty()
                        },
                        Vec::new(),
                    );
                }
                crate::http_first::HttpFirstOutcome::StaticReady {
                    final_url,
                    status,
                    title,
                    html,
                    visible_page,
                    encoded_bytes,
                    etag,
                    last_modified,
                } => {
                    let structured_for_gate = if req.extract_structured
                        || req.decision_escalate
                        || req.reconcile_embedded
                    {
                        Some(crate::structured::extract_structured_from_html(&html))
                    } else {
                        None
                    };
                    #[allow(unused_mut)]
                    let mut escalated_by_decision = false;
                    #[cfg(feature = "decision")]
                    let mut escalation_telemetry: Option<
                        crate::decision::EscalationDecision,
                    > = None;
                    #[cfg(feature = "decision")]
                    if req.decision_escalate {
                        let vis_text = visible_page.to_markdown(title.as_deref(), Some(&final_url));
                        let sd_ref = structured_for_gate.as_ref().cloned().unwrap_or_default();
                        if crate::structured::is_borderline_static_html(
                            &html,
                            &vis_text,
                            &sd_ref,
                            req.escalation_goal.as_deref(),
                        ) {
                            if let Ok(backend) = shared_daemon_decision_backend() {
                                let threshold = req.escalation_threshold.unwrap_or(0.55);
                                if let Ok(dec) = crate::decision::decide_browser_escalation(
                                    backend.as_ref(),
                                    &final_url,
                                    &html,
                                    &vis_text,
                                    &sd_ref,
                                    req.escalation_goal.as_deref(),
                                    threshold,
                                )
                                .await
                                {
                                    if dec.escalate {
                                        engine.record_http_first_outcome(&req.url, false);
                                        doc_etag = etag.clone();
                                        doc_last_modified = last_modified.clone();
                                        escalated_by_decision = true;
                                    }
                                    escalation_telemetry = Some(dec);
                                }
                            }
                        }
                    }
                    if !escalated_by_decision {
                        engine.record_http_first_outcome(&req.url, true);
                        let include_html = req
                            .extract_html
                            .as_ref()
                            .map(|o| o.include_html)
                            .unwrap_or(true);
                        let vis_md_str = (req.extract_markdown || req.reconcile_embedded)
                            .then(|| visible_page.to_markdown(title.as_deref(), Some(&final_url)));
                        let reconciliation = if req.reconcile_embedded {
                            structured_for_gate.as_ref().and_then(|sd| {
                                let rec = crate::structured::reconcile_embedded_with_visible(
                                    sd,
                                    &[],
                                    vis_md_str.as_deref().unwrap_or_default(),
                                    req.reconcile_goal.as_deref(),
                                    24,
                                );
                                (!rec.is_empty()).then_some(rec)
                            })
                        } else {
                            None
                        };
                        let structured_data = if req.extract_structured {
                            structured_for_gate
                        } else {
                            None
                        };
                        let content_hash = crate::http_first::compute_content_hash(
                            Some(&visible_page),
                            structured_data.as_ref(),
                            Some(&html),
                        );
                        let not_modified = req.previous_content_hash.is_some()
                            && req.previous_content_hash == content_hash;
                        let tel = SessionTelemetry {
                            worker_seq: 0,
                            worker_pid: 0,
                            paintless_ticks: 0,
                            painted_frames: 0,
                            main_status_code: Some(status),
                            final_url: Some(final_url),
                            network_requests: 1,
                            network_encoded_bytes: encoded_bytes,
                            cache_hits: 0,
                            cache_bytes_saved: 0,
                            stubbed_requests: 0,
                            bytes_by_type: std::collections::BTreeMap::from([(
                                "Document".to_string(),
                                encoded_bytes,
                            )]),
                            top_hosts_by_bytes: Vec::new(),
                            proxy_connect_ms: None,
                            proxy_errors: 0,
                            proxy_last_error: None,
                            context_reused: false,
                            context_key: None,
                            blocked_by: None,
                            proxy_escalated,
                            http_first_hit: true,
                        };
                        let markdown = if req.extract_markdown {
                            vis_md_str.clone()
                        } else {
                            None
                        };
                        #[cfg(feature = "decision")]
                        let extracted =
                            if req.extract_prompt.is_some() || req.extract_schema.is_some() {
                                let eff_url = tel.final_url.as_deref().unwrap_or(&req.url);
                                let md_for_ext = vis_md_str.unwrap_or_else(|| {
                                    visible_page.to_markdown(title.as_deref(), Some(eff_url))
                                });
                                run_one_shot_schema_extraction(
                                    &req,
                                    eff_url,
                                    title.as_deref(),
                                    &md_for_ext,
                                    reconciliation.clone(),
                                    None,
                                )
                                .await
                            } else {
                                None
                            };
                        #[cfg(not(feature = "decision"))]
                        let extracted: Option<serde_json::Value> = None;
                        return (
                            DaemonCrawlMeta {
                                title,
                                extracted,
                                html: if include_html { Some(html) } else { None },
                                visible_page: req.extract_visible.as_ref().map(|_| visible_page),
                                markdown,
                                structured_data,
                                reconciliation,
                                #[cfg(feature = "decision")]
                                escalation: escalation_telemetry,
                                not_modified,
                                content_hash,
                                etag,
                                last_modified,
                                telemetry: Some(tel),
                                ..DaemonCrawlMeta::ok_empty()
                            },
                            Vec::new(),
                        );
                    }
                }
                crate::http_first::HttpFirstOutcome::Blocked {
                    final_url,
                    status,
                    reason,
                } => {
                    if req.fail_fast_on_block {
                        let tel = SessionTelemetry {
                            worker_seq: 0,
                            worker_pid: 0,
                            paintless_ticks: 0,
                            painted_frames: 0,
                            main_status_code: Some(status),
                            final_url: Some(final_url.clone()),
                            network_requests: 1,
                            network_encoded_bytes: 0,
                            cache_hits: 0,
                            cache_bytes_saved: 0,
                            stubbed_requests: 0,
                            bytes_by_type: std::collections::BTreeMap::new(),
                            top_hosts_by_bytes: Vec::new(),
                            proxy_connect_ms: None,
                            proxy_errors: 0,
                            proxy_last_error: None,
                            context_reused: false,
                            context_key: None,
                            blocked_by: Some(reason.clone()),
                            proxy_escalated,
                            http_first_hit: false,
                        };
                        return (
                            DaemonCrawlMeta {
                                telemetry: Some(tel),
                                ..DaemonCrawlMeta::err(format!(
                                    "Blocked by {reason} (status=Some({status})) on {final_url}"
                                ))
                            },
                            Vec::new(),
                        );
                    }
                }
                crate::http_first::HttpFirstOutcome::NeedsBrowser {
                    final_url,
                    headers,
                    body_base64,
                    etag,
                    last_modified,
                    ..
                } => {
                    engine.record_http_first_outcome(&req.url, false);
                    doc_etag = etag;
                    doc_last_modified = last_modified;
                    prefetched_doc = Some((final_url, headers, body_base64));
                }
            }
        }
    }

    let has_captures = !sess_opts.capture_url_patterns.is_empty();
    let sess = match engine.new_session(sess_opts).await {
        Ok(s) => s,
        Err(e) => return (DaemonCrawlMeta::err(e.to_string()), Vec::new()),
    };

    let run = async {
        let (
            title,
            html,
            visible_html,
            extracted,
            visible_page,
            structured_data,
            action_snapshot,
            visibility,
            step_results,
            step_screenshots,
            img_bytes,
        ) = if req.steps.is_empty() {
            let nav_t0 = std::time::Instant::now();
            if let Some((final_url, headers, body_b64)) = prefetched_doc.take() {
                sess.goto_document(&final_url, &headers, &body_b64).await?;
            } else {
                sess.goto_ready(
                    &req.url,
                    req.ready_js.as_deref(),
                    req.ready_selector.as_deref(),
                )
                .await?;
            }
            engine.record_settle_ms(&req.url, nav_t0.elapsed().as_millis() as u64);

            if let Some(ref dl_opts) = req.force_dynamic {
                let mut opts = dl_opts.clone();
                if let Some(ms) = req.flush_deferred_timers_ms {
                    opts.flush_deferred_timers_ms = ms;
                }
                if let Some(dc) = req.dismiss_cookies {
                    opts.dismiss_cookies = dc;
                }
                if let Some(clicks) = req.expand_disclosures_clicks {
                    opts.max_expand_clicks = clicks;
                }
                sess.force_dynamic_load(&opts).await?;
            } else {
                if let Some(ms) = req.flush_deferred_timers_ms {
                    if ms > 0 {
                        sess.flush_deferred_timers(ms, 2_000).await?;
                    }
                }
                if req.dismiss_cookies == Some(true) {
                    let _ = sess.dismiss_cookie_banners().await?;
                }
                if let Some(clicks) = req.expand_disclosures_clicks {
                    if clicks > 0 {
                        let _ = sess.expand_dynamic_disclosures(clicks).await?;
                    }
                }
            }

            let html_fut = async {
                match req.extract_html {
                    Some(ref opts) if opts.include_html || opts.include_visible_html => {
                        Ok(Some(sess.extract_html(opts.clone()).await?))
                    }
                    _ => Ok::<_, anyhow::Error>(None),
                }
            };
            let extracted_fut = async {
                match req.extract_js {
                    Some(ref expr) => Ok(Some(sess.evaluate(expr).await?)),
                    None => Ok::<_, anyhow::Error>(None),
                }
            };
            let visible_fut = async {
                let eff = req.extract_visible.clone().or_else(|| {
                    (req.extract_markdown || req.reconcile_embedded)
                        .then(VisibleExtractOptions::default)
                });
                match eff {
                    Some(opts) => Ok(Some(sess.extract_visible(opts).await?)),
                    None => Ok::<_, anyhow::Error>(None),
                }
            };
            let action_fut = async {
                match req.probe_actions {
                    Some(ref opts) => Ok(Some(sess.probe_actions(opts).await?)),
                    None => Ok::<_, anyhow::Error>(None),
                }
            };
            let visibility_fut = async {
                if req.selectors.is_empty() {
                    Ok::<_, anyhow::Error>(Vec::new())
                } else {
                    let refs: Vec<&str> = req.selectors.iter().map(String::as_str).collect();
                    sess.query_visibility(&refs).await
                }
            };
            let title_fut = async {
                sess.evaluate("document.title")
                    .await
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
            };
            let structured_fut = async {
                if req.extract_structured || req.reconcile_embedded {
                    sess.extract_structured().await.ok()
                } else {
                    None
                }
            };

            let (
                html_res,
                extracted,
                visible_page,
                action_snapshot,
                visibility,
                title,
                structured_data,
            ) = tokio::join!(
                html_fut,
                extracted_fut,
                visible_fut,
                action_fut,
                visibility_fut,
                title_fut,
                structured_fut,
            );
            let html_res = html_res?;
            let extracted = extracted?;
            let visible_page = visible_page?;
            let action_snapshot = action_snapshot?;
            let visibility = visibility?;

            // Capture screenshot after read-only extractions so strip_overlays cannot alter them.
            let img_bytes = match req.screenshot {
                Some(ref spec) => sess.capture_screenshot(spec.to_options()).await?,
                None => Vec::new(),
            };

            (
                title,
                html_res.as_ref().and_then(|r| r.html.clone()),
                html_res.and_then(|r| r.visible_html),
                extracted,
                visible_page,
                structured_data,
                action_snapshot,
                visibility,
                Vec::new(),
                Vec::new(),
                img_bytes,
            )
        } else {
            let (steps_out, raw_shots) = sess
                .run_steps_with_options(&req.steps, req.strict_steps)
                .await?;
            let mut slices = Vec::with_capacity(raw_shots.len());
            let total_bytes: usize = raw_shots.iter().map(Vec::len).sum();
            let mut packed = Vec::with_capacity(total_bytes);

            for step in &steps_out {
                if let Some(shot_idx) = step.screenshot_index {
                    if let Some(bytes) = raw_shots.get(shot_idx) {
                        let offset = packed.len();
                        packed.extend_from_slice(bytes);
                        slices.push(DaemonScreenshotSlice {
                            step_index: step.step_index,
                            byte_offset: offset,
                            byte_len: bytes.len(),
                        });
                    }
                }
            }

            let action_fut = async {
                match req.probe_actions {
                    Some(ref opts) => Ok(Some(sess.probe_actions(opts).await?)),
                    None => Ok::<_, anyhow::Error>(None),
                }
            };
            let title_fut = async {
                sess.evaluate("document.title")
                    .await
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
            };
            let structured_fut = async {
                if req.extract_structured {
                    sess.extract_structured().await.ok()
                } else {
                    None
                }
            };

            let (action_snapshot, title, structured_data) =
                tokio::join!(action_fut, title_fut, structured_fut);
            let action_snapshot = action_snapshot?;

            (
                title,
                None,
                None,
                None,
                None,
                structured_data,
                action_snapshot,
                Vec::new(),
                steps_out,
                slices,
                packed,
            )
        };

        let captured_responses = if has_captures {
            sess.take_captured_responses().await?
        } else {
            Vec::new()
        };

        Ok::<_, anyhow::Error>((
            title,
            html,
            visible_html,
            extracted,
            visible_page,
            structured_data,
            action_snapshot,
            visibility,
            captured_responses,
            step_results,
            step_screenshots,
            img_bytes,
        ))
    };

    match run.await {
        Ok((
            title,
            html,
            visible_html,
            extracted,
            visible_page,
            structured_data,
            action_snapshot,
            visibility,
            captured_responses,
            step_results,
            step_screenshots,
            img_bytes,
        )) => {
            let mut telemetry = sess.telemetry();
            telemetry.proxy_escalated = proxy_escalated;
            let exported_handoff = if req.export_session || req.context_key.is_some() {
                sess.export_session_handoff(None).await.ok()
            } else {
                None
            };
            if let (Some(ref key), Some(ref handoff)) = (&req.context_key, &exported_handoff) {
                engine.store_session_handoff(key, handoff.clone());
            }
            let session_state = if req.export_session {
                exported_handoff
            } else {
                None
            };
            if let Err(e) = sess.close().await {
                return (
                    DaemonCrawlMeta {
                        telemetry: Some(telemetry),
                        ..DaemonCrawlMeta::err(e.to_string())
                    },
                    Vec::new(),
                );
            }
            let content_hash = crate::http_first::compute_content_hash(
                visible_page.as_ref(),
                structured_data.as_ref(),
                html.as_deref(),
            );
            let not_modified =
                req.previous_content_hash.is_some() && req.previous_content_hash == content_hash;
            let vis_md_str = (req.extract_markdown || req.reconcile_embedded).then(|| {
                visible_page
                    .as_ref()
                    .map(|vp| vp.to_markdown(title.as_deref(), Some(&req.url)))
                    .unwrap_or_default()
            });
            let reconciliation = if req.reconcile_embedded {
                let sd_ref = structured_data.as_ref().cloned().unwrap_or_default();
                let xhr_pairs: Vec<(String, String)> = captured_responses
                    .iter()
                    .filter_map(|r| {
                        r.body_text
                            .as_ref()
                            .map(|b| (r.url.clone(), b.clone()))
                            .or_else(|| r.json.as_ref().map(|j| (r.url.clone(), j.to_string())))
                    })
                    .collect();
                if !sd_ref.is_empty() || !xhr_pairs.is_empty() {
                    let rec = crate::structured::reconcile_embedded_with_visible(
                        &sd_ref,
                        &xhr_pairs,
                        vis_md_str.as_deref().unwrap_or_default(),
                        req.reconcile_goal.as_deref(),
                        24,
                    );
                    (!rec.is_empty()).then_some(rec)
                } else {
                    None
                }
            } else {
                None
            };
            let markdown = if req.extract_markdown {
                vis_md_str.filter(|s| !s.is_empty())
            } else {
                None
            };
            let structured_out = if req.extract_structured {
                structured_data
            } else {
                None
            };
            let visible_page_out = if req.extract_visible.is_some() {
                visible_page
            } else {
                None
            };
            (
                DaemonCrawlMeta {
                    title,
                    html,
                    visible_html,
                    extracted,
                    visible_page: visible_page_out,
                    markdown,
                    structured_data: structured_out,
                    reconciliation,
                    action_snapshot,
                    visibility,
                    captured_responses,
                    step_results,
                    step_screenshots,
                    not_modified,
                    content_hash,
                    etag: doc_etag,
                    last_modified: doc_last_modified,
                    session_state,
                    telemetry: Some(telemetry),
                    ..DaemonCrawlMeta::ok_empty()
                },
                img_bytes,
            )
        }
        Err(e) => {
            let mut telemetry = sess.telemetry();
            telemetry.proxy_escalated = proxy_escalated;
            let _ = sess.close().await;
            if telemetry.blocked_by.is_some() {
                if let Some(ref key) = telemetry.context_key {
                    engine.evict_context(key).await;
                }
            }
            (
                DaemonCrawlMeta {
                    telemetry: Some(telemetry),
                    ..DaemonCrawlMeta::err(e.to_string())
                },
                Vec::new(),
            )
        }
    }
}

pub struct DaemonClient {
    next_id: AtomicU32,
    tx: mpsc::UnboundedSender<Vec<u8>>,
    pending: Arc<Mutex<HashMap<u32, oneshot::Sender<Result<DaemonCrawlResult>>>>>,
}

impl DaemonClient {
    pub async fn connect_tcp(addr: SocketAddr) -> Result<Arc<Self>> {
        let stream = TcpStream::connect(addr).await?;
        stream.set_nodelay(true)?;
        Self::from_stream(stream)
    }

    #[cfg(unix)]
    pub async fn connect_unix(path: &std::path::Path) -> Result<Arc<Self>> {
        Self::from_stream(tokio::net::UnixStream::connect(path).await?)
    }

    fn from_stream<S>(stream: S) -> Result<Arc<Self>>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (mut reader, mut writer) = tokio::io::split(stream);
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let pending: Arc<Mutex<HashMap<u32, oneshot::Sender<Result<DaemonCrawlResult>>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        tokio::spawn(async move {
            while let Some(pkt) = rx.recv().await {
                if writer.write_all(&pkt).await.is_err() {
                    break;
                }
            }
        });

        let pending_reader = pending.clone();
        tokio::spawn(async move {
            loop {
                let mut hdr = [0u8; 12];
                if reader.read_exact(&mut hdr).await.is_err() {
                    break;
                }
                let req_id = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
                let meta_len = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
                let img_len = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;

                let mut meta_buf = vec![0u8; meta_len];
                if reader.read_exact(&mut meta_buf).await.is_err() {
                    break;
                }
                let mut img_buf = vec![0u8; img_len];
                if img_len > 0 && reader.read_exact(&mut img_buf).await.is_err() {
                    break;
                }

                let parsed = serde_json::from_slice::<DaemonCrawlMeta>(&meta_buf)
                    .context("Invalid DaemonCrawlMeta JSON")
                    .map(|meta| DaemonCrawlResult {
                        meta,
                        screenshot_bytes: img_buf,
                    });

                if let Some(waiter) = pending_reader
                    .lock()
                    .ok()
                    .and_then(|mut m| m.remove(&req_id))
                {
                    let _ = waiter.send(parsed);
                }
            }
        });

        Ok(Arc::new(Self {
            next_id: AtomicU32::new(1),
            tx,
            pending,
        }))
    }

    pub async fn crawl(&self, req: &DaemonCrawlRequest) -> Result<DaemonCrawlResult> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let body = serde_json::to_vec(req)?;
        let mut pkt = Vec::with_capacity(8 + body.len());
        pkt.extend_from_slice(&id.to_be_bytes());
        pkt.extend_from_slice(&(body.len() as u32).to_be_bytes());
        pkt.extend_from_slice(&body);

        let (otx, orx) = oneshot::channel();
        self.pending
            .lock()
            .map_err(|_| anyhow!("DaemonClient pending map poisoned"))?
            .insert(id, otx);
        self.tx
            .send(pkt)
            .map_err(|_| anyhow!("DaemonClient writer closed"))?;

        orx.await.context("DaemonClient response channel dropped")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_screenshot_defaults_to_jpeg() {
        let spec: DaemonScreenshotSpec =
            serde_json::from_str(r#"{"viewport_width":1280,"output_width":800}"#).unwrap();
        assert_eq!(spec.format, "jpeg");
        assert_eq!(spec.quality, 82);
        let shot_opts = spec.to_options();
        assert!(matches!(shot_opts.format, ImageFormat::Jpeg(82)));
        assert_eq!(shot_opts.viewport_width, Some(1280));
        assert_eq!(shot_opts.output_width, Some(800));

        let req: DaemonCrawlRequest = serde_json::from_str(
            r#"{"url":"https://example.com","viewport_width":1280,"context_key":"ip-1","clear_cookies_on_reuse":true,"context_ttl_secs":120}"#,
        )
        .unwrap();
        assert_eq!(req.viewport_width, Some(1280));
        assert_eq!(req.context_key.as_deref(), Some("ip-1"));
        assert!(req.clear_cookies_on_reuse);
        assert_eq!(req.context_ttl_secs, Some(120));
    }
}
