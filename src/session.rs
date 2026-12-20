use crate::cdp::SessionNetworkTracker;
use crate::engine::{CachedContextGuard, ShellWorker};
use crate::proxy::{LocalProxyBridge, ProxyStatsSnapshot, UpstreamProxy};
use crate::stealth::{
    apply_stealth_to_session, install_runtime_observers, set_device_viewport, StealthProfile,
};
use crate::visibility::{
    build_html_extract_js, build_visibility_query_js, build_visible_extract_js, ElementVisibility,
    HtmlExtractOptions, HtmlExtractionResult, VisibleExtractOptions, VisiblePageExtraction,
    DEEP_QUERY_HELPERS_JS, STRIP_TRANSIENT_OVERLAYS_JS,
};
use anyhow::{anyhow, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, OwnedSemaphorePermit};
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

#[cfg(feature = "perception")]
struct ResolvedAnchor {
    selector: String,
    handle_id: Option<String>,
    requires_confirmation: bool,
    via: String,
    score: Option<f32>,
}

const BLOCKED_IMAGE_PATTERNS: &[&str] = &[
    "*.png",
    "*.png?*",
    "*.jpg",
    "*.jpg?*",
    "*.jpeg",
    "*.jpeg?*",
    "*.webp",
    "*.webp?*",
    "*.avif",
    "*.gif",
    "*.bmp",
    "*/favicon.ico",
];

const BLOCKED_VIDEO_PATTERNS: &[&str] = &[
    "*.mp4",
    "*.mp4?*",
    "*.webm",
    "*.m3u8*",
    "*.mpd*",
    "*.mp3",
    "*.wav",
    "*.ogg",
    "*player.vimeo.com*",
    "*youtube.com/embed*",
    "*wistia.com*",
    "*my.matterport.com*",
];

const BLOCKED_FONT_PATTERNS: &[&str] = &["*.woff", "*.woff2", "*.ttf", "*.otf", "*.eot"];

const BLOCKED_TRACKER_PATTERNS: &[&str] = &[
    "*googletagmanager.com*",
    "*google-analytics.com*",
    "*doubleclick.net*",
    "*connect.facebook.net*",
    "*analytics.tiktok.com*",
    "*clarity.ms*",
    "*hotjar.com*",
];

#[derive(Clone, Debug)]
pub struct SessionOptions {
    pub proxy: Option<UpstreamProxy>,
    pub stealth: Option<StealthProfile>,
    /// Block raster images during crawl (default `true`; hydrated on demand for screenshots).
    /// Set to `false` to load all hero & CSS background images upfront while still blocking heavy videos via `block_video`.
    pub block_media_during_crawl: bool,
    /// Block video/audio streams & heavy 3D/video embeds (`.mp4`, `.webm`, `.m3u8`, YouTube/Vimeo/Matterport). Default `true`.
    pub block_video: bool,
    /// Block webfonts (`*.woff*`, `*.ttf`, `*.otf`). Default `false` so layout metrics stay intact.
    pub block_fonts: bool,
    /// Block common analytics/tag-manager scripts (`googletagmanager.com`, etc.). Default `false` so
    /// tag-manager-injected popups/widgets are preserved unless explicitly blocked.
    pub block_trackers: bool,
    pub accelerate_timers: bool,
    pub proxy_bypass_list: String,
    /// Upstream proxy CONNECT/handshake timeout in milliseconds (default `20_000`).
    pub proxy_connect_timeout_ms: u64,
    /// Navigation CDP timeout in milliseconds (default `45_000` for slow residential proxies).
    pub navigation_timeout_ms: u64,
    /// DOM/selector readiness loop timeout in milliseconds (default `15_000`).
    pub ready_timeout_ms: u64,
    /// Additional URL patterns to block via `Network.setBlockedURLs`.
    pub extra_blocked_urls: Vec<String>,
    /// URL substring or `*` wildcard patterns for XHR/Fetch JSON capture via `take_captured_responses`.
    pub capture_url_patterns: Vec<String>,
    /// Optional stable key to reuse an existing `BrowserContext` + `LocalProxyBridge` (TLS/H2 sockets,
    /// HTTP asset cache, cookies) across crawls instead of tearing down after each tab.
    pub context_key: Option<String>,
    /// Idle TTL in seconds before an unused cached `BrowserContext` is evicted (default `600`).
    pub context_ttl_secs: u64,
    /// When reusing a cached `context_key`, clears cookies (`Network.clearBrowserCookies`) before opening
    /// the new tab while keeping Blink's HTTP script/asset cache and warm proxy sockets intact.
    pub clear_cookies_on_reuse: bool,
    /// Forces disposal and fresh creation of any cached context for `context_key` (e.g. after IP block).
    pub reset_context: bool,
    /// Opt-in deep runtime settle window in milliseconds using `MutationObserver`, short hydration
    /// timer tracking, and critical-asset quiescence (default `0` = fast `fa336cb` `readyState` +
    /// bounded `1.2s` `wait_quiescent` with zero JS observer overhead).
    pub dom_settle_ms: u64,
    /// Fail immediately in `goto_ready` when an anti-bot challenge or HTTP `401`/`403`/`429` block is detected (default `true`).
    pub fail_fast_on_block: bool,
    /// Fail immediately in `goto_ready` on HTTP `404`/`410` responses instead of running extraction/screenshots (default `false`).
    pub fail_fast_on_not_found: bool,
    /// Optional initial viewport width in CSS pixels (`None` uses `StealthProfile::viewport_width`, default `1920`).
    pub viewport_width: Option<u32>,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            proxy: None,
            stealth: None,
            block_media_during_crawl: true,
            block_video: true,
            block_fonts: false,
            block_trackers: false,
            accelerate_timers: false,
            proxy_bypass_list: String::new(),
            proxy_connect_timeout_ms: 20_000,
            navigation_timeout_ms: 45_000,
            ready_timeout_ms: 15_000,
            extra_blocked_urls: Vec::new(),
            capture_url_patterns: Vec::new(),
            context_key: None,
            context_ttl_secs: 600,
            clear_cookies_on_reuse: false,
            reset_context: false,
            dom_settle_ms: 0,
            fail_fast_on_block: true,
            fail_fast_on_not_found: false,
            viewport_width: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CapturedNetworkResponse {
    pub url: String,
    pub status: u16,
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub json: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_text: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum CrawlStep {
    Goto {
        url: String,
        #[serde(default)]
        ready_js: Option<String>,
        #[serde(default)]
        ready_selector: Option<String>,
    },
    Click {
        selector: String,
    },
    Fill {
        selector: String,
        value: String,
    },
    Select {
        selector: String,
        value: String,
    },
    WaitForSelector {
        selector: String,
        #[serde(default = "default_wait_ms")]
        timeout_ms: u64,
    },
    Sleep {
        ms: u64,
    },
    ScrollTo {
        target: ScrollTarget,
    },
    ForceDynamic {
        #[serde(default)]
        options: DynamicLoadOptions,
    },
    ExtractVisible {
        #[serde(default)]
        options: VisibleExtractOptions,
    },
    ExtractHtml {
        #[serde(default)]
        options: HtmlExtractOptions,
    },
    QueryVisibility {
        selectors: Vec<String>,
    },
    Evaluate {
        expression: String,
    },
    CaptureScreenshot {
        #[serde(default = "default_jpeg_str")]
        format: String,
        #[serde(default = "default_q82")]
        quality: u8,
        #[serde(default)]
        strip_overlays: bool,
        /// When `true` alongside `strip_overlays: true`, skips rendering this screenshot if no
        /// transient overlays/modals were stripped on the page (avoiding duplicate work).
        #[serde(default)]
        only_if_overlays: bool,
        #[serde(default = "default_true_step")]
        hydrate_blocked_images: bool,
        #[serde(default)]
        full_page: bool,
        #[serde(default)]
        scroll_to: Option<ScrollTarget>,
        #[serde(default)]
        selector_clip: Option<String>,
        #[serde(default)]
        viewport_width: Option<u32>,
        #[serde(default)]
        output_width: Option<u32>,
    },
    #[cfg(feature = "perception")]
    ObservePage {
        #[serde(default)]
        options: crate::perception::ObserveOptions,
    },
    #[cfg(feature = "perception")]
    ObserveFullPage {
        #[serde(default)]
        options: crate::perception::FullPageObserveOptions,
    },
    #[cfg(feature = "perception")]
    ClickNode {
        target: crate::perception::NodeTarget,
        #[serde(default)]
        allow_commit: bool,
    },
    #[cfg(feature = "perception")]
    FillNode {
        target: crate::perception::NodeTarget,
        value: String,
    },
    #[cfg(feature = "perception")]
    SelectNode {
        target: crate::perception::NodeTarget,
        value: String,
    },
}

fn default_wait_ms() -> u64 {
    5000
}
fn default_jpeg_str() -> String {
    "jpeg".to_string()
}
fn default_q82() -> u8 {
    82
}
fn default_true_step() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StepOutput {
    pub step_index: usize,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extracted: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_page: Option<VisiblePageExtraction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html_result: Option<HtmlExtractionResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visibility: Vec<ElementVisibility>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot_index: Option<usize>,
    #[cfg(feature = "perception")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perception: Option<crate::perception::PagePerception>,
    #[cfg(feature = "perception")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_page_perception: Option<crate::perception::FullPagePerception>,
}

impl StepOutput {
    fn new(step_index: usize, action: &str) -> Self {
        Self {
            step_index,
            action: action.to_string(),
            error: None,
            extracted: None,
            visible_page: None,
            html_result: None,
            visibility: Vec::new(),
            screenshot_index: None,
            #[cfg(feature = "perception")]
            perception: None,
            #[cfg(feature = "perception")]
            full_page_perception: None,
        }
    }
}

/// Controls how `force_dynamic_load` triggers scroll-gated, CSS-animated, and network-deferred content at 0 FPS.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DynamicLoadOptions {
    /// Snaps CSS `transition-duration` to `0.001s` so scroll-reveal fades finish immediately without breaking animations.
    #[serde(default = "default_true_dl")]
    pub snap_css_transitions: bool,
    /// Steps down `document.documentElement.scrollHeight` with paintless ticks to trigger `IntersectionObserver` & `scroll` listeners.
    #[serde(default = "default_true_dl")]
    pub scroll_sweep: bool,
    /// Maximum viewport-sized scroll steps during `scroll_sweep` (caps work on ultra-long pages).
    #[serde(default = "default_scroll_steps")]
    pub max_scroll_steps: usize,
    /// Maximum milliseconds to wait for newly triggered XHR/Fetch requests to settle after scroll forcing.
    #[serde(default = "default_settle_ms")]
    pub network_settle_ms: u64,
}

fn default_true_dl() -> bool {
    true
}
fn default_scroll_steps() -> usize {
    14
}
fn default_settle_ms() -> u64 {
    900
}

impl Default for DynamicLoadOptions {
    fn default() -> Self {
        Self {
            snap_css_transitions: true,
            scroll_sweep: true,
            max_scroll_steps: 14,
            network_settle_ms: 900,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageFormat {
    Png,
    Jpeg(u8),
}

impl ImageFormat {
    pub fn from_path(path: &str) -> Self {
        let lower = path.to_ascii_lowercase();
        if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
            Self::Jpeg(82)
        } else {
            Self::Png
        }
    }
}

/// Optional scroll target to position the viewport at a specific spot (e.g. `3,000px` down a page)
/// using a paintless layout tick right before firing the single painted screenshot frame.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollTarget {
    /// Centers a CSS selector in the viewport (`behavior: 'instant'`), triggering lazy IntersectionObservers at 0 FPS.
    Selector(String),
    /// Scrolls the window to exact `(x, y)` coordinates (`behavior: 'instant'`) at 0 FPS.
    Coordinates { x: f64, y: f64 },
}

#[derive(Clone, Debug)]
pub struct ScreenshotOptions {
    pub format: ImageFormat,
    /// Virtually hides transient fixed/sticky cookie walls & modal dialogs before painting the frame.
    pub strip_overlays: bool,
    /// When `true` alongside `strip_overlays: true`, skips capture if 0 transient overlays were found.
    pub only_if_overlays: bool,
    /// Unblocks images and loads intersecting `<img>` elements (or all `<img>` when `full_page` is true) before painting, then re-blocks.
    pub hydrate_blocked_images: bool,
    /// Capture full document (`scrollWidth x scrollHeight`, capped at `16384px`) instead of a single `1920x1080` viewport.
    pub full_page: bool,
    /// Optional spot to scroll into view (paintlessly!) before painting the frame.
    /// Note: If `selector_clip` is set and `scroll_to` is `None`, `capture_screenshot` automatically scrolls `selector_clip` into view if offscreen!
    pub scroll_to: Option<ScrollTarget>,
    /// Optional CSS selector to crop the screenshot around a specific element on the page.
    pub selector_clip: Option<String>,
    /// Optional viewport width in CSS pixels for layout reflow during capture (`None` keeps the session viewport, default `1920`).
    pub viewport_width: Option<u32>,
    /// Optional output image width in pixels (`None` uses the captured viewport/crop width; when smaller than captured width, downscales proportionally).
    pub output_width: Option<u32>,
}

impl Default for ScreenshotOptions {
    fn default() -> Self {
        Self {
            format: ImageFormat::Jpeg(82),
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

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionTelemetry {
    pub worker_seq: u64,
    pub worker_pid: u32,
    pub paintless_ticks: u64,
    pub painted_frames: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_status_code: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_url: Option<String>,
    #[serde(default)]
    pub network_requests: u64,
    #[serde(default)]
    pub network_encoded_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_connect_ms: Option<u64>,
    #[serde(default)]
    pub proxy_errors: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_last_error: Option<String>,
    #[serde(default)]
    pub context_reused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_by: Option<String>,
}

/// An isolated `BrowserContext` + tab running at **0 FPS (zero pixel painting)**
/// until `capture_screenshot` explicitly triggers a single painted frame.
pub struct CrawlSession {
    worker: Arc<ShellWorker>,
    browser_context_id: String,
    target_id: String,
    session_id: String,
    media_blocked: bool,
    block_video: bool,
    block_fonts: bool,
    block_trackers: bool,
    extra_blocked_urls: Vec<String>,
    accelerate_timers: bool,
    navigation_timeout_ms: u64,
    ready_timeout_ms: u64,
    dom_settle_ms: u64,
    fail_fast_on_block: bool,
    fail_fast_on_not_found: bool,
    viewport_width: u32,
    viewport_height: u32,
    net_tracker: Arc<SessionNetworkTracker>,
    _proxy_bridge: Option<Arc<LocalProxyBridge>>,
    proxy_stats_baseline: Option<ProxyStatsSnapshot>,
    _context_guard: Option<Arc<CachedContextGuard>>,
    _worker_permit: Option<OwnedSemaphorePermit>,
    slot_available: Option<Arc<Notify>>,
    context_key: Option<String>,
    context_reused: bool,
    dispose_context_on_close: bool,
    blocked_by: Mutex<Option<String>>,
    paintless_ticks: AtomicU64,
    painted_frames: AtomicU64,
    #[cfg(feature = "perception")]
    perception_memory: Mutex<crate::perception::TemporalMemory>,
    closed: bool,
}

impl CrawlSession {
    pub(crate) async fn create_context_and_tab(
        worker: Arc<ShellWorker>,
        opts: SessionOptions,
        dispose_context_on_close: bool,
        worker_permit: Option<OwnedSemaphorePermit>,
        slot_available: Option<Arc<Notify>>,
    ) -> Result<(Self, String, Option<Arc<LocalProxyBridge>>)> {
        let proxy_bridge = match opts.proxy.clone() {
            Some(up) => Some(Arc::new(
                LocalProxyBridge::start_with_timeout(
                    up,
                    Duration::from_millis(opts.proxy_connect_timeout_ms.max(1000)),
                )
                .await?,
            )),
            None => None,
        };

        let mut ctx_params = json!({ "disposeOnDetach": true });
        if let Some(ref bridge) = proxy_bridge {
            ctx_params["proxyServer"] = Value::String(bridge.browser_context_proxy_arg());
            if !opts.proxy_bypass_list.is_empty() {
                ctx_params["proxyBypassList"] = Value::String(opts.proxy_bypass_list.clone());
            }
        }

        let ctx_res = worker
            .cdp
            .call("Target.createBrowserContext", ctx_params, None)
            .await?;
        let browser_context_id = ctx_res
            .get("browserContextId")
            .and_then(|s| s.as_str())
            .ok_or_else(|| anyhow!("Missing browserContextId: {ctx_res}"))?
            .to_string();

        let sess = Self::open_in_existing_context(
            worker,
            browser_context_id.clone(),
            proxy_bridge.clone(),
            opts,
            false,
            dispose_context_on_close,
            worker_permit,
            slot_available,
        )
        .await?;

        Ok((sess, browser_context_id, proxy_bridge))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn open_in_existing_context(
        worker: Arc<ShellWorker>,
        browser_context_id: String,
        proxy_bridge: Option<Arc<LocalProxyBridge>>,
        opts: SessionOptions,
        context_reused: bool,
        dispose_context_on_close: bool,
        worker_permit: Option<OwnedSemaphorePermit>,
        slot_available: Option<Arc<Notify>>,
    ) -> Result<Self> {
        let mut profile = opts
            .stealth
            .unwrap_or_else(|| StealthProfile::default_for_version(&worker.chrome_version));
        if let Some(vw) = opts.viewport_width.filter(|&w| w > 0) {
            profile.viewport_width = vw;
        }

        let mut create_params = json!({
            "url": "about:blank",
            "browserContextId": browser_context_id,
            "width": profile.viewport_width,
            "height": profile.viewport_height,
        });
        if worker.is_begin_frame_controlled {
            create_params["enableBeginFrameControl"] = Value::Bool(true);
        }
        let target_res = worker
            .cdp
            .call("Target.createTarget", create_params, None)
            .await?;
        let target_id = target_res
            .get("targetId")
            .and_then(|s| s.as_str())
            .ok_or_else(|| anyhow!("Missing targetId: {target_res}"))?
            .to_string();

        let attach_res = worker
            .cdp
            .call(
                "Target.attachToTarget",
                json!({ "targetId": target_id, "flatten": true }),
                None,
            )
            .await?;
        let session_id = attach_res
            .get("sessionId")
            .and_then(|s| s.as_str())
            .ok_or_else(|| anyhow!("Missing sessionId: {attach_res}"))?
            .to_string();

        let net_tracker = worker
            .cdp
            .register_network_tracker(&session_id, opts.capture_url_patterns);

        worker
            .cdp
            .call("Page.enable", json!({}), Some(&session_id))
            .await?;
        worker
            .cdp
            .call("Runtime.enable", json!({}), Some(&session_id))
            .await?;
        worker
            .cdp
            .call("Network.enable", json!({}), Some(&session_id))
            .await?;
        if context_reused && opts.clear_cookies_on_reuse {
            let _ = worker
                .cdp
                .call("Network.clearBrowserCookies", json!({}), Some(&session_id))
                .await;
        }
        if worker.is_begin_frame_controlled {
            worker
                .cdp
                .call("HeadlessExperimental.enable", json!({}), Some(&session_id))
                .await?;
        }

        apply_stealth_to_session(&worker.cdp, &session_id, &profile).await?;
        install_runtime_observers(
            &worker.cdp,
            &session_id,
            opts.dom_settle_ms > 0,
            opts.accelerate_timers,
        )
        .await?;

        let initial_blocked = build_blocked_urls(
            opts.block_media_during_crawl,
            opts.block_video,
            opts.block_fonts,
            opts.block_trackers,
            &opts.extra_blocked_urls,
        );
        if !initial_blocked.is_empty() {
            worker
                .cdp
                .call(
                    "Network.setBlockedURLs",
                    json!({ "urls": initial_blocked }),
                    Some(&session_id),
                )
                .await?;
        }

        let proxy_stats_baseline = proxy_bridge.as_ref().map(|b| b.stats());

        Ok(Self {
            worker,
            browser_context_id,
            target_id,
            session_id,
            media_blocked: opts.block_media_during_crawl,
            block_video: opts.block_video,
            block_fonts: opts.block_fonts,
            block_trackers: opts.block_trackers,
            extra_blocked_urls: opts.extra_blocked_urls,
            accelerate_timers: opts.accelerate_timers,
            navigation_timeout_ms: opts.navigation_timeout_ms.max(1000),
            ready_timeout_ms: opts.ready_timeout_ms.max(500),
            dom_settle_ms: opts.dom_settle_ms,
            fail_fast_on_block: opts.fail_fast_on_block,
            fail_fast_on_not_found: opts.fail_fast_on_not_found,
            viewport_width: profile.viewport_width,
            viewport_height: profile.viewport_height,
            net_tracker,
            _proxy_bridge: proxy_bridge,
            proxy_stats_baseline,
            _context_guard: None,
            _worker_permit: worker_permit,
            slot_available,
            context_key: opts.context_key,
            context_reused,
            dispose_context_on_close,
            blocked_by: Mutex::new(None),
            paintless_ticks: AtomicU64::new(0),
            painted_frames: AtomicU64::new(0),
            #[cfg(feature = "perception")]
            perception_memory: Mutex::new(crate::perception::TemporalMemory::default()),
            closed: false,
        })
    }

    pub(crate) fn attach_context_guard(&mut self, guard: Arc<CachedContextGuard>) {
        self._context_guard = Some(guard);
    }

    pub fn telemetry(&self) -> SessionTelemetry {
        let (network_requests, network_encoded_bytes, main_status_code, final_url) =
            self.net_tracker.summary();
        let proxy_stats = self._proxy_bridge.as_ref().map(|b| b.stats());
        let proxy_errors = match (&proxy_stats, &self.proxy_stats_baseline) {
            (Some(cur), Some(base)) => cur.tunnel_failures.saturating_sub(base.tunnel_failures),
            (Some(cur), None) => cur.tunnel_failures,
            _ => 0,
        };
        let new_tunnels = match (&proxy_stats, &self.proxy_stats_baseline) {
            (Some(cur), Some(base)) => cur.tunnel_attempts > base.tunnel_attempts,
            (Some(cur), None) => cur.tunnel_attempts > 0,
            _ => false,
        };
        let proxy_connect_ms = if new_tunnels {
            proxy_stats.as_ref().and_then(|s| s.last_connect_ms)
        } else {
            None
        };
        let proxy_last_error = if proxy_errors > 0 {
            proxy_stats.and_then(|s| s.last_error)
        } else {
            None
        };
        let blocked_by = self.blocked_by.lock().ok().and_then(|g| g.clone());
        SessionTelemetry {
            worker_seq: self.worker.worker_seq,
            worker_pid: self.worker.pid(),
            paintless_ticks: self.paintless_ticks.load(Ordering::Relaxed),
            painted_frames: self.painted_frames.load(Ordering::Relaxed),
            main_status_code,
            final_url,
            network_requests,
            network_encoded_bytes,
            proxy_connect_ms,
            proxy_errors,
            proxy_last_error,
            context_reused: self.context_reused,
            context_key: self.context_key.clone(),
            blocked_by,
        }
    }

    /// Advances JS `requestAnimationFrame` callbacks, IntersectionObservers, ResizeObservers,
    /// and CSS layout **without committing or painting pixels** (`noDisplayUpdates: true`) in
    /// `HeadlessShell0Fps` mode, or yields across rAF ticks under `HeadedChrome`.
    pub async fn tick_paintless(&self, frames: usize) -> Result<()> {
        if !self.worker.is_begin_frame_controlled {
            for _ in 0..frames {
                let _ = self
                    .evaluate("new Promise(r => requestAnimationFrame(() => r(true)))")
                    .await;
                self.paintless_ticks.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(());
        }
        for _ in 0..frames {
            let _guard = self.worker.frame_lock.lock().await;
            self.worker
                .cdp
                .call(
                    "HeadlessExperimental.beginFrame",
                    json!({ "noDisplayUpdates": true }),
                    Some(&self.session_id),
                )
                .await?;
            self.paintless_ticks.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Scrolls to a selector or `(x, y)` coordinate instantaneously (`behavior: 'instant'`, overriding
    /// CSS `scroll-behavior: smooth`) and runs paintless `beginFrame` ticks so lazy `IntersectionObserver`
    /// sections settle—while keeping `painted_frames == 0`.
    pub async fn scroll_to_spot(&self, target: &ScrollTarget) -> Result<()> {
        match target {
            ScrollTarget::Selector(sel) => {
                let js = format!(
                    r#"(() => {{
                        {DEEP_QUERY_HELPERS_JS}
                        const el = deepQuerySelector({sel:?});
                        if (!el) return false;
                        el.scrollIntoView({{ behavior: 'instant', block: 'center', inline: 'nearest' }});
                        return true;
                    }})()"#
                );
                let found = self.evaluate(&js).await?;
                if found != Value::Bool(true) {
                    return Err(anyhow!("scroll_to selector not found: {sel}"));
                }
            }
            ScrollTarget::Coordinates { x, y } => {
                let js = format!("window.scrollTo({{ left: {x}, top: {y}, behavior: 'instant' }})");
                let _ = self.evaluate(&js).await?;
            }
        }
        self.tick_paintless(2).await?;
        Ok(())
    }

    pub async fn goto(&self, url: &str, ready_js_expr: Option<&str>) -> Result<()> {
        self.goto_ready(url, ready_js_expr, None).await
    }

    /// Navigates to `url` at 0 FPS (or `HeadedChrome`). Respects configured `navigation_timeout_ms`
    /// and `ready_timeout_ms`, returning early as soon as `ready_selector`, `ready_js_expr`, or DOM stabilization succeeds.
    pub async fn goto_ready(
        &self,
        url: &str,
        ready_js_expr: Option<&str>,
        ready_selector: Option<&str>,
    ) -> Result<()> {
        let nav_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ticker = if self.worker.is_begin_frame_controlled {
            let nav_done_bg = nav_done.clone();
            let worker_bg = self.worker.clone();
            let sid_bg = self.session_id.clone();
            Some(tokio::spawn(async move {
                while !nav_done_bg.load(Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    if nav_done_bg.load(Ordering::Relaxed) {
                        break;
                    }
                    let _g = worker_bg.frame_lock.lock().await;
                    let _ = worker_bg
                        .cdp
                        .call_timeout(
                            "HeadlessExperimental.beginFrame",
                            json!({ "noDisplayUpdates": true }),
                            Some(&sid_bg),
                            Duration::from_secs(2),
                        )
                        .await;
                }
            }))
        } else {
            None
        };

        self.net_tracker.reset_navigation_metrics();
        let nav_res = self
            .worker
            .cdp
            .call_timeout(
                "Page.navigate",
                json!({ "url": url }),
                Some(&self.session_id),
                Duration::from_millis(self.navigation_timeout_ms),
            )
            .await;
        nav_done.store(true, Ordering::Relaxed);
        if let Some(t) = ticker {
            let _ = t.await;
        }
        let nav_val = nav_res?;
        if let Some(fid) = nav_val.get("frameId").and_then(|s| s.as_str()) {
            self.net_tracker.set_main_frame_id(fid);
        }
        if let Some(err_text) = nav_val.get("errorText").and_then(|s| s.as_str()) {
            if err_text != "net::ERR_ABORTED" {
                return Err(anyhow!("Navigation failed for {url}: {err_text}"));
            }
        }

        // Check HTTP status immediately (zero CDP JS eval unless status is suspicious)
        self.check_fast_fail_block(url, false).await?;

        let custom_check_expr = if let Some(sel) = ready_selector {
            let custom_clause = ready_js_expr
                .map(|c| format!("&& !!({c})"))
                .unwrap_or_default();
            Some(format!(
                r#"(() => {{
                    {DEEP_QUERY_HELPERS_JS}
                    const el = deepQuerySelector({sel:?});
                    return !!el {custom_clause};
                }})()"#
            ))
        } else {
            ready_js_expr
                .map(|custom| format!("document.readyState === 'complete' && !!({custom})"))
        };

        let start = Instant::now();
        let deadline = start + Duration::from_millis(self.ready_timeout_ms);
        let fallback_after = if self.dom_settle_ms == 0 {
            Duration::from_millis((self.ready_timeout_ms / 2).max(4000))
        } else {
            Duration::from_millis((self.ready_timeout_ms / 2).clamp(2500, 6000))
        };
        let quiet_target_ms = self.dom_settle_ms;
        let quiet_net_target = Duration::from_millis(quiet_target_ms);
        let max_timer_wait = Duration::from_millis(quiet_target_ms.clamp(450, 900));
        let mut ready_complete_since: Option<Instant> = None;
        let mut prev_dom_nodes = 0u64;
        let mut last_dom_nodes = 0u64;
        let mut dom_confirmed_safe = false;
        let mut stable_checks = 0u32;
        let mut step = 0usize;

        while Instant::now() < deadline {
            if step % 3 == 1 {
                let _ = self.tick_paintless(1).await;
            }
            self.check_fast_fail_block(url, step > 0 && step.is_multiple_of(8))
                .await?;

            if let Some(ref expr) = custom_check_expr {
                if let Ok(val) = self.evaluate(expr).await {
                    if val == Value::Bool(true) {
                        break;
                    }
                }
            } else if quiet_target_ms == 0 {
                let code = self
                    .evaluate(
                        r#"(() => {
                            if (document.readyState !== 'complete' || !document.body || document.body.children.length === 0) return 0;
                            const t = (document.title || '').trim();
                            if (
                                document.body.children.length <= 6
                                || t === 'Just a moment...'
                                || t === 'Attention Required! | Cloudflare'
                                || t.includes('Access Denied')
                                || t.includes('Access to this page has been denied')
                                || t.includes('Human Verification')
                                || t.includes('Verify you are human')
                                || !!document.getElementById('challenge-running')
                                || !!document.getElementById('cf-challenge-running')
                                || !!document.getElementById('challenge-stage')
                                || !!document.getElementById('px-captcha')
                                || !!document.getElementById('dd_captcha')
                                || !!document.getElementById('challenge-container')
                            ) return 2;
                            return 1;
                        })()"#,
                    )
                    .await
                    .ok()
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                if code == 1 {
                    dom_confirmed_safe = true;
                    break;
                } else if code == 2 {
                    break;
                }
                if start.elapsed() >= fallback_after && step.is_multiple_of(5) {
                    if let Ok(cnt_val) =
                        self.evaluate("document.querySelectorAll('*').length").await
                    {
                        let cnt = cnt_val.as_u64().unwrap_or(0);
                        last_dom_nodes = cnt;
                        if cnt >= 150 && cnt == prev_dom_nodes {
                            stable_checks += 1;
                            if stable_checks >= 3 {
                                break;
                            }
                        } else {
                            stable_checks = 0;
                        }
                        prev_dom_nodes = cnt;
                    }
                }
            } else {
                let state = self
                    .evaluate("typeof window.__abSettleState === 'function' ? window.__abSettleState() : { readyComplete: document.readyState === 'complete' && !!document.body && document.body.children.length > 0, domNodes: document.getElementsByTagName('*').length, domQuietMs: 9999, pendingTimers: 0 }")
                    .await
                    .ok();
                if let Some(st) = state {
                    let ready_complete = st
                        .get("readyComplete")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let dom_nodes = st.get("domNodes").and_then(Value::as_u64).unwrap_or(0);
                    last_dom_nodes = dom_nodes;
                    let dom_quiet_ms = st.get("domQuietMs").and_then(Value::as_u64).unwrap_or(0);
                    let pending_timers =
                        st.get("pendingTimers").and_then(Value::as_u64).unwrap_or(0);

                    if ready_complete {
                        let since = *ready_complete_since.get_or_insert_with(Instant::now);
                        let (crit_inflight, crit_quiet) =
                            self.net_tracker.critical_inflight_and_quiet();
                        let timers_settled =
                            pending_timers == 0 || since.elapsed() >= max_timer_wait;
                        if crit_inflight == 0
                            && crit_quiet >= quiet_net_target
                            && dom_quiet_ms >= quiet_target_ms
                            && timers_settled
                        {
                            break;
                        }
                        if since.elapsed() >= fallback_after && step.is_multiple_of(5) {
                            if dom_nodes >= 100 && dom_nodes == prev_dom_nodes && crit_inflight == 0
                            {
                                stable_checks += 1;
                                if stable_checks >= 3 {
                                    break;
                                }
                            } else {
                                stable_checks = 0;
                            }
                            prev_dom_nodes = dom_nodes;
                        }
                    }
                }
            }
            step += 1;
            tokio::time::sleep(Duration::from_millis(40)).await;
        }

        if custom_check_expr.is_none() && quiet_target_ms == 0 {
            self.net_tracker
                .wait_quiescent(1, Duration::from_millis(250), Duration::from_millis(1200))
                .await;
        } else if custom_check_expr.is_some() && quiet_target_ms > 0 {
            self.net_tracker
                .wait_quiescent(
                    1,
                    Duration::from_millis(quiet_target_ms.min(200)),
                    Duration::from_millis(quiet_target_ms.clamp(250, 500)),
                )
                .await;
        }
        let check_end_dom = if custom_check_expr.is_none() && quiet_target_ms == 0 {
            !dom_confirmed_safe
        } else if quiet_target_ms > 0 {
            last_dom_nodes < 200
        } else {
            true
        };
        self.check_fast_fail_block(url, check_end_dom).await?;
        let _ = self.tick_paintless(1).await;
        Ok(())
    }

    async fn check_fast_fail_block(&self, url: &str, check_dom: bool) -> Result<()> {
        let status = self.net_tracker.main_status_code();
        if self.fail_fast_on_not_found && matches!(status, Some(404 | 410)) {
            return Err(anyhow!(
                "HTTP {} Not Found for {url}",
                status.unwrap_or(404)
            ));
        }
        let need_dom = check_dom || matches!(status, Some(401 | 403 | 429 | 503));
        let dom_vendor = if need_dom {
            self.evaluate(DETECT_BLOCK_JS)
                .await
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
        } else {
            None
        };
        let detected = match (status, dom_vendor) {
            (_, Some(v)) => Some(v),
            (Some(403), None) => Some("http_403".to_string()),
            (Some(429), None) => Some("http_429".to_string()),
            (Some(401), None) => Some("http_401".to_string()),
            _ => None,
        };
        if let Some(reason) = detected {
            if let Ok(mut g) = self.blocked_by.lock() {
                *g = Some(reason.clone());
            }
            if self.fail_fast_on_block {
                return Err(anyhow!("Blocked by {reason} (status={status:?}) on {url}"));
            }
        }
        Ok(())
    }

    pub async fn evaluate(&self, js_expr: &str) -> Result<Value> {
        let res = self
            .worker
            .cdp
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": js_expr,
                    "returnByValue": true,
                    "awaitPromise": true
                }),
                Some(&self.session_id),
            )
            .await?;

        if let Some(exc) = res.get("exceptionDetails") {
            return Err(anyhow!("JS evaluation exception: {exc}"));
        }
        Ok(res.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }

    pub async fn query_visibility(&self, selectors: &[&str]) -> Result<Vec<ElementVisibility>> {
        let expr = build_visibility_query_js(selectors);
        let raw = self.evaluate(&expr).await?;
        let parsed: Vec<ElementVisibility> =
            serde_json::from_value(raw).context("Failed parsing visibility query output")?;
        Ok(parsed)
    }

    /// Extracts ONLY visibly rendered text blocks and separated modal/banner overlay text at 0 FPS,
    /// pruning `display: none`, `visibility: hidden`, `opacity: 0`, `0x0`, `sr-only`/`clip`,
    /// offscreen traps, ancestor `overflow: hidden` clips, and occluded honeypots.
    pub async fn extract_visible(
        &self,
        opts: VisibleExtractOptions,
    ) -> Result<VisiblePageExtraction> {
        let expr = build_visible_extract_js(&opts);
        let raw = self.evaluate(&expr).await?;
        let parsed: VisiblePageExtraction =
            serde_json::from_value(raw).context("Failed parsing visible extraction output")?;
        Ok(parsed)
    }

    /// Serializes full DOM HTML and/or visible-only structural HTML (including open Shadow DOM
    /// and accessible same-origin `<iframe>` trees) at 0 FPS.
    pub async fn extract_html(&self, opts: HtmlExtractOptions) -> Result<HtmlExtractionResult> {
        let expr = build_html_extract_js(&opts);
        let raw = self.evaluate(&expr).await?;
        let parsed: HtmlExtractionResult =
            serde_json::from_value(raw).context("Failed parsing HTML extraction output")?;
        Ok(parsed)
    }

    pub async fn strip_transient_overlays(&self) -> Result<u64> {
        let v = self.evaluate(STRIP_TRANSIENT_OVERLAYS_JS).await?;
        self.tick_paintless(1).await?;
        Ok(v.as_u64().unwrap_or(0))
    }

    /// Forces scroll-triggered `IntersectionObserver` sections, delayed timers, CSS scroll-reveal
    /// fade-ins (`opacity: 0 -> 1`), and post-scroll `fetch()` calls to mount immediately at **0 FPS**:
    /// 1. Snaps CSS `transition-duration` / `animation-duration` to `0.001s` (if `snap_css_transitions`).
    /// 2. Sweeps viewport scroll from top to bottom in `~0.85 * vh` increments with paintless ticks (if `scroll_sweep`), then restores `(0, 0)`.
    /// 3. Waits up to `network_settle_ms` for any newly fired XHR/Fetch calls to complete + final paintless tick.
    pub async fn force_dynamic_load(&self, opts: &DynamicLoadOptions) -> Result<()> {
        if self.accelerate_timers {
            tokio::time::sleep(Duration::from_millis(45)).await;
            let _ = self.tick_paintless(1).await;
        }

        if opts.snap_css_transitions {
            let _ = self
                .evaluate(crate::visibility::INSTANT_CSS_TRANSITIONS_JS)
                .await;
        }

        if opts.scroll_sweep {
            let scroller_helper = crate::visibility::DOMINANT_SCROLLER_HELPER_JS;
            let geom = self
                .evaluate(&format!(
                    r#"(() => {{
                        {scroller_helper}
                        const sc = findDominantScroller();
                        const vh = Math.max(1, window.innerHeight || document.documentElement.clientHeight || 1080);
                        const sh = sc
                            ? sc.scrollHeight
                            : Math.max(
                                document.documentElement ? document.documentElement.scrollHeight : 0,
                                document.body ? document.body.scrollHeight : 0
                            );
                        return {{ sh, vh, useInner: Boolean(sc) }};
                    }})()"#
                ))
                .await?;
            let sh = geom.get("sh").and_then(|v| v.as_f64()).unwrap_or(1080.0);
            let vh = geom
                .get("vh")
                .and_then(|v| v.as_f64())
                .unwrap_or(1080.0)
                .max(200.0);
            let use_inner = geom
                .get("useInner")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let scroll_js = |top: f64| {
                if use_inner {
                    format!(
                        r#"(() => {{
                            {scroller_helper}
                            const sc = findDominantScroller();
                            if (sc) {{
                                sc.scrollTo({{ left: 0, top: {top}, behavior: 'instant' }});
                                sc.dispatchEvent(new Event('scroll'));
                            }}
                        }})()"#
                    )
                } else {
                    format!(
                        "window.scrollTo({{ left: 0, top: {top}, behavior: 'instant' }}); window.dispatchEvent(new Event('scroll'));"
                    )
                }
            };

            if sh > vh {
                let max_steps = opts.max_scroll_steps.max(1);
                let step_px = ((sh - vh) / (max_steps as f64)).max(vh * 0.85);
                let mut y = step_px;
                let mut steps = 0usize;
                while y <= sh + 1.0 && steps < max_steps {
                    let target_y = y.min(sh);
                    let _ = self.evaluate(&scroll_js(target_y)).await;
                    let _ = self.tick_paintless(1).await;
                    y += step_px;
                    steps += 1;
                }
                let _ = self.evaluate(&scroll_js(0.0)).await;
                let _ = self.tick_paintless(1).await;
            }
        }

        if opts.network_settle_ms > 0 {
            self.net_tracker
                .wait_quiescent(
                    1,
                    Duration::from_millis(250),
                    Duration::from_millis(opts.network_settle_ms),
                )
                .await;
            let _ = self.tick_paintless(1).await;
        }

        Ok(())
    }

    /// **On-Demand Viewport or Distortion-Free Full-Page Capture:**
    /// 1. Optionally strips transient modals/sticky headers (`strip_overlays`), returning empty if
    ///    `only_if_overlays` is set and 0 transient overlays were present.
    /// 2. Positions viewport (resets to `(0, 0)` when `full_page` is set).
    /// 3. Hydrates blocked `<img>` (`decode()`) AND visible CSS `background-image` URLs (`hydrate_blocked_images`).
    /// 4. Under `HeadlessShell0Fps`: captures a `1920x1080` single frame (with damage-bump retry if empty),
    ///    or stitches `1920x1080` tiles for `full_page: true` without resizing `100vh` / displacing modals.
    ///    Under `HeadedChrome`: captures via `Page.captureScreenshot` with `captureBeyondViewport`.
    /// 5. Restores scroll/fixed elements/URL blocks and returns to **0 FPS**.
    pub async fn capture_screenshot(&self, opts: ScreenshotOptions) -> Result<Vec<u8>> {
        let req_vw = opts.viewport_width.filter(|&w| w > 0);
        let active_vw = req_vw.unwrap_or(self.viewport_width);
        let viewport_overridden = req_vw.is_some_and(|w| w != self.viewport_width);
        if viewport_overridden {
            set_device_viewport(
                &self.worker.cdp,
                &self.session_id,
                active_vw,
                self.viewport_height,
            )
            .await?;
            let _ = self.tick_paintless(1).await;
        }

        let target_ow = opts.output_width.filter(|&w| w > 0);
        let final_bytes: Result<Vec<u8>> = async {
            if opts.strip_overlays {
                let stripped = self.strip_transient_overlays().await?;
                if opts.only_if_overlays && stripped == 0 {
                    return Ok(Vec::new());
                }
            }

            if let Some(ref target) = opts.scroll_to {
                self.scroll_to_spot(target).await?;
            } else if opts.full_page {
                let _ = self
                    .evaluate("window.scrollTo({ left: 0, top: 0, behavior: 'instant' })")
                    .await;
                let _ = self.tick_paintless(1).await;
            } else if let Some(ref sel) = opts.selector_clip {
                let needs_scroll = self
                    .evaluate(&format!(
                        r#"(() => {{
                            {DEEP_QUERY_HELPERS_JS}
                            const el = deepQuerySelector({sel:?});
                            if (!el) return false;
                            const r = getViewportRect(el);
                            const vh = window.innerHeight || 1080;
                            const vw = window.innerWidth || 1920;
                            return (r.top < 0 || r.bottom > vh || r.left < 0 || r.right > vw);
                        }})()"#
                    ))
                    .await?;
                if needs_scroll == Value::Bool(true) {
                    self.scroll_to_spot(&ScrollTarget::Selector(sel.clone()))
                        .await?;
                }
            }

            if self.media_blocked && opts.hydrate_blocked_images {
                let unblocked_media = build_blocked_urls(
                    false,
                    self.block_video,
                    self.block_fonts,
                    self.block_trackers,
                    &self.extra_blocked_urls,
                );
                self.worker
                    .cdp
                    .call(
                        "Network.setBlockedURLs",
                        json!({ "urls": unblocked_media }),
                        Some(&self.session_id),
                    )
                    .await?;

                self.hydrate_images_and_css_bg(opts.full_page).await;
            }

            let (fmt_str, quality_val) = match opts.format {
                ImageFormat::Png => ("png", None),
                ImageFormat::Jpeg(q) => ("jpeg", Some(q.clamp(1, 100))),
            };
            let needs_downscale = target_ow.is_some_and(|ow| {
                ow < active_vw || opts.full_page || opts.selector_clip.is_some()
            });
            let needs_intermediate = opts.selector_clip.is_some()
                || needs_downscale
                || (opts.full_page && self.worker.is_begin_frame_controlled);
            let (capture_fmt, capture_quality) = if needs_intermediate {
                intermediate_tile_params(opts.format)
            } else {
                (fmt_str, quality_val)
            };

            let capture_result: Result<Vec<u8>> = if self.worker.is_begin_frame_controlled {
                if opts.full_page {
                    let target_format = if opts.selector_clip.is_some() {
                        match opts.format {
                            ImageFormat::Png => ImageFormat::Png,
                            ImageFormat::Jpeg(q) => ImageFormat::Jpeg(q.max(92).clamp(1, 100)),
                        }
                    } else {
                        opts.format
                    };
                    let stitch_ow = if opts.selector_clip.is_none() {
                        target_ow
                    } else {
                        None
                    };
                    self.capture_stitched_full_page(target_format, stitch_ow)
                        .await
                } else {
                    self.capture_single_viewport_frame(capture_fmt, capture_quality)
                        .await
                }
            } else {
                self.capture_chrome_page_screenshot(capture_fmt, capture_quality, opts.full_page)
                    .await
            };

            let full_bytes = capture_result?;
            if let Some(ref sel) = opts.selector_clip {
                let rect_val = self
                    .evaluate(&format!(
                        r#"(() => {{
                            {DEEP_QUERY_HELPERS_JS}
                            const el = deepQuerySelector({sel:?});
                            if (!el) return null;
                            const r = getViewportRect(el);
                            return {{ x: Math.max(0, Math.floor(r.left)), y: Math.max(0, Math.floor(r.top)), w: Math.max(1, Math.ceil(r.width)), h: Math.max(1, Math.ceil(r.height)) }};
                        }})()"#
                    ))
                    .await?;
                if rect_val.is_null() {
                    Err(anyhow!("selector_clip element not found: {sel}"))
                } else {
                    let cx = rect_val.get("x").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                    let cy = rect_val.get("y").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                    let cw = rect_val.get("w").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
                    let ch = rect_val.get("h").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
                    let target_fmt = opts.format;
                    tokio::task::spawn_blocking(move || {
                        crop_image_buffer(&full_bytes, cx, cy, cw, ch, target_fmt, target_ow)
                    })
                    .await
                    .map_err(|e| anyhow!("crop join error: {e}"))?
                }
            } else if let Some(ow) = target_ow.filter(|&w| {
                w < active_vw || (opts.full_page && !self.worker.is_begin_frame_controlled)
            }) {
                if opts.full_page && self.worker.is_begin_frame_controlled {
                    Ok(full_bytes)
                } else {
                    let target_fmt = opts.format;
                    tokio::task::spawn_blocking(move || {
                        downscale_image_buffer(&full_bytes, ow, target_fmt)
                    })
                    .await
                    .map_err(|e| anyhow!("downscale join error: {e}"))?
                }
            } else {
                Ok(full_bytes)
            }
        }
        .await;

        if viewport_overridden {
            let _ = set_device_viewport(
                &self.worker.cdp,
                &self.session_id,
                self.viewport_width,
                self.viewport_height,
            )
            .await;
            let _ = self.tick_paintless(1).await;
        }

        if self.media_blocked && opts.hydrate_blocked_images {
            let restored = build_blocked_urls(
                true,
                self.block_video,
                self.block_fonts,
                self.block_trackers,
                &self.extra_blocked_urls,
            );
            let _ = self
                .worker
                .cdp
                .call(
                    "Network.setBlockedURLs",
                    json!({ "urls": restored }),
                    Some(&self.session_id),
                )
                .await;
        }

        final_bytes
    }

    async fn hydrate_images_and_css_bg(&self, hydrate_all: bool) {
        let wait_ms = if hydrate_all { 2400 } else { 1600 };
        let reload_js = format!(
            r#"(() => {{
                const HYDRATE_ALL = {hydrate_all};
                {DEEP_QUERY_HELPERS_JS}
                const vh = window.innerHeight || 1080;
                const vw = window.innerWidth || 1920;
                const inBand = (el) => {{
                    if (HYDRATE_ALL) return true;
                    const r = getViewportRect(el);
                    return !(r.bottom < -64 || r.top > vh + 64 || r.right < -64 || r.left > vw + 64);
                }};

                const tasks = [];
                for (const img of deepQuerySelectorAll('img', document, 0)) {{
                    const src = img.getAttribute('src') || img.currentSrc;
                    if (!src || !inBand(img)) continue;
                    if (img.complete && img.naturalWidth > 0) {{
                        if (typeof img.decode === 'function') tasks.push(img.decode().catch(() => {{}}));
                        continue;
                    }}
                    tasks.push(new Promise(res => {{
                        img.onload = () => (typeof img.decode === 'function' ? img.decode().catch(() => {{}}).finally(res) : res());
                        img.onerror = () => res();
                        if (img.getAttribute('src')) img.src = img.getAttribute('src');
                        else if (img.getAttribute('srcset')) img.srcset = img.getAttribute('srcset');
                    }}));
                }}

                const bgTargets = [];
                const bgUrls = new Set();
                for (const el of deepQuerySelectorAll('*', document, 0)) {{
                    if (el.tagName === 'SCRIPT' || el.tagName === 'STYLE' || !inBand(el)) continue;
                    const win = (el.ownerDocument && el.ownerDocument.defaultView) || window;
                    const bg = win.getComputedStyle(el).backgroundImage;
                    if (!bg || bg === 'none' || !bg.includes('url(')) continue;
                    let matched = false;
                    const re = /url\(\s*["']?([^"')]+)["']?\s*\)/g;
                    let m;
                    while ((m = re.exec(bg)) !== null) {{
                        const u = m[1];
                        if (u && !u.startsWith('data:')) {{
                            bgUrls.add(u);
                            matched = true;
                        }}
                    }}
                    if (matched) bgTargets.push(el);
                }}

                for (const u of bgUrls) {{
                    tasks.push(new Promise(res => {{
                        const probe = new Image();
                        probe.onload = () => res();
                        probe.onerror = () => res();
                        probe.src = u;
                    }}));
                }}

                return Promise.race([
                    Promise.all(tasks),
                    new Promise(res => setTimeout(res, {wait_ms}))
                ]).then(() => {{
                    for (const el of bgTargets) {{
                        const prev = el.style.backgroundImage;
                        el.style.backgroundImage = 'none';
                        void el.offsetHeight;
                        el.style.backgroundImage = prev;
                    }}
                }});
            }})()"#
        );
        let _ = self.evaluate(&reload_js).await;
        let _ = self.tick_paintless(1).await;
    }

    async fn capture_single_viewport_frame(
        &self,
        format: &str,
        quality: Option<u8>,
    ) -> Result<Vec<u8>> {
        let mut screenshot_spec = json!({ "format": format });
        if let Some(q) = quality {
            screenshot_spec["quality"] = json!(q);
        }

        for attempt in 0..2 {
            if attempt > 0 {
                let _ = self
                    .evaluate(
                        "document.documentElement.setAttribute('data-ab-frame', String((window.__abFrameNonce = (window.__abFrameNonce || 0) + 1)))",
                    )
                    .await;
                let _ = self.tick_paintless(1).await;
            }
            let frame_res = {
                let _guard = self.worker.frame_lock.lock().await;
                self.worker
                    .cdp
                    .call_timeout(
                        "HeadlessExperimental.beginFrame",
                        json!({
                            "noDisplayUpdates": false,
                            "screenshot": screenshot_spec
                        }),
                        Some(&self.session_id),
                        Duration::from_secs(20),
                    )
                    .await?
            };
            self.painted_frames.fetch_add(1, Ordering::Relaxed);
            if let Some(b64) = frame_res.get("screenshotData").and_then(|s| s.as_str()) {
                return Ok(B64.decode(b64)?);
            }
        }

        // Fallback if compositor declined `screenshotData` twice on a static frame
        self.capture_chrome_page_screenshot(format, quality, false)
            .await
    }

    async fn capture_chrome_page_screenshot(
        &self,
        format: &str,
        quality: Option<u8>,
        full_page: bool,
    ) -> Result<Vec<u8>> {
        let mut params = json!({
            "format": format,
            "fromSurface": true,
            "captureBeyondViewport": full_page
        });
        if let Some(q) = quality {
            params["quality"] = json!(q);
        }
        let cap_res = self
            .worker
            .cdp
            .call_timeout(
                "Page.captureScreenshot",
                params,
                Some(&self.session_id),
                Duration::from_secs(20),
            )
            .await?;
        self.painted_frames.fetch_add(1, Ordering::Relaxed);
        let b64 = cap_res
            .get("data")
            .and_then(|s| s.as_str())
            .ok_or_else(|| anyhow!("Page.captureScreenshot returned no data (raw={cap_res})"))?;
        Ok(B64.decode(b64)?)
    }

    /// Captures a full-page image by stitching viewport frames instead of resizing device metrics
    /// height—keeping `100vh` heroes and `position: fixed` overlays undistorted.
    async fn capture_stitched_full_page(
        &self,
        format: ImageFormat,
        output_width: Option<u32>,
    ) -> Result<Vec<u8>> {
        let geom = self
            .evaluate(
                r#"(() => ({
                    vh: Math.max(200, Math.round(window.innerHeight || 1080)),
                    sh: Math.min(16384, Math.max(
                        window.innerHeight || 1080,
                        document.body ? document.body.scrollHeight : 0,
                        document.documentElement ? document.documentElement.scrollHeight : 0
                    ))
                }))()"#,
            )
            .await?;
        let vh = geom.get("vh").and_then(|v| v.as_u64()).unwrap_or(1080) as u32;
        let total_h = (geom.get("sh").and_then(|v| v.as_u64()).unwrap_or(1080) as u32).max(vh);

        if total_h <= vh {
            let (fmt, q) = if output_width.is_some() {
                intermediate_tile_params(format)
            } else {
                match format {
                    ImageFormat::Png => ("png", None),
                    ImageFormat::Jpeg(q) => ("jpeg", Some(q.clamp(1, 100))),
                }
            };
            let raw = self.capture_single_viewport_frame(fmt, q).await?;
            return match output_width.filter(|&w| w > 0) {
                Some(ow) => {
                    tokio::task::spawn_blocking(move || downscale_image_buffer(&raw, ow, format))
                        .await
                        .map_err(|e| anyhow!("downscale join error: {e}"))?
                }
                None => Ok(raw),
            };
        }

        let (tile_fmt, tile_q) = intermediate_tile_params(format);
        let tile0 = self.capture_single_viewport_frame(tile_fmt, tile_q).await?;
        let mut tiles: Vec<(Vec<u8>, u32)> = vec![(tile0, 0)];

        let hide_fixed_js = format!(
            r#"(() => {{
                {DEEP_QUERY_HELPERS_JS}
                const css = '[data-ab-tile-hide="1"], [data-ab-tile-hide="1"] * {{ transition: none !important; animation-play-state: paused !important; opacity: 0 !important; visibility: hidden !important; pointer-events: none !important; }} [data-ab-tile-restoring="1"], [data-ab-tile-restoring="1"] * {{ transition: none !important; }}';
                const ensureStyle = (el) => {{
                    const root = el.getRootNode && el.getRootNode();
                    if (!root || typeof root.querySelector !== 'function') return;
                    if (root.querySelector('style[data-ab-tile-style="1"]')) return;
                    const doc = el.ownerDocument || document;
                    const target = root.head || (root.nodeType === 9 ? root.documentElement : root);
                    if (!target) return;
                    const st = doc.createElement('style');
                    st.setAttribute('data-ab-tile-style', '1');
                    st.textContent = css;
                    target.appendChild(st);
                }};
                let hidden_props = [
                    ['data-ab-tile-tr', 'transition', 'none'],
                    ['data-ab-tile-an', 'animation-play-state', 'paused'],
                    ['data-ab-tile-vis', 'visibility', 'hidden'],
                    ['data-ab-tile-op', 'opacity', '0'],
                    ['data-ab-tile-pe', 'pointer-events', 'none'],
                ];
                let hidden = 0;
                const evh = window.innerHeight || 1080;
                for (const el of deepQuerySelectorAll('*', document, 0)) {{
                    if (el.hasAttribute('data-ab-tile-hide')) continue;
                    const win = (el.ownerDocument && el.ownerDocument.defaultView) || window;
                    const s = win.getComputedStyle(el);
                    const pos = s.position;
                    let shouldHide = pos === 'fixed';
                    if (!shouldHide && pos === 'sticky') {{
                        const r = getViewportRect(el);
                        const topPin = s.top !== 'auto' ? (parseFloat(s.top) || 0) : null;
                        const botPin = s.bottom !== 'auto' ? (parseFloat(s.bottom) || 0) : null;
                        const stuckTop = topPin !== null && r.top <= Math.max(24, topPin + 4) && r.bottom >= 0;
                        const stuckBottom = botPin !== null && r.bottom >= evh - Math.max(24, botPin + 4) && r.top <= evh;
                        shouldHide = stuckTop || stuckBottom;
                    }}
                    if (shouldHide) {{
                        try {{ ensureStyle(el); }} catch (_) {{}}
                        el.setAttribute('data-ab-tile-hide', '1');
                        for (const [attr, prop, val] of hidden_props) {{
                            el.setAttribute(attr, el.style.getPropertyValue(prop) || '__none__');
                            el.style.setProperty(prop, val, 'important');
                        }}
                        hidden++;
                    }}
                }}
                return hidden;
            }})()"#
        );

        let scroll_res: Result<()> = async {
            let mut covered = vh;
            let mut prev_actual_y = 0u32;
            while covered < total_h && tiles.len() < 16 {
                let target_y = covered.min(total_h.saturating_sub(vh));
                let actual_y = self
                    .evaluate(&format!(
                        "(() => {{ window.scrollTo({{ left: 0, top: {target_y}, behavior: 'instant' }}); return Math.round(window.scrollY || 0); }})()"
                    ))
                    .await?
                    .as_u64()
                    .unwrap_or(target_y as u64) as u32;
                if actual_y <= prev_actual_y || actual_y.saturating_add(vh) <= covered {
                    break;
                }
                prev_actual_y = actual_y;
                let _ = self.tick_paintless(1).await;
                for _ in 0..2 {
                    if self
                        .evaluate(&hide_fixed_js)
                        .await
                        .ok()
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0)
                        > 0
                    {
                        let _ = self.tick_paintless(1).await;
                    } else {
                        break;
                    }
                }

                let tile = self
                    .capture_single_viewport_frame(tile_fmt, tile_q)
                    .await?;
                let crop_top = covered.saturating_sub(actual_y);
                let added = vh.saturating_sub(crop_top);
                if added == 0 {
                    break;
                }
                tiles.push((tile, crop_top));
                covered = actual_y.saturating_add(vh);
            }
            Ok(())
        }
        .await;

        let restore_fixed_js = format!(
            r#"(() => {{
                {DEEP_QUERY_HELPERS_JS}
                const restoreProp = (el, attr, prop) => {{
                    const orig = el.getAttribute(attr);
                    el.removeAttribute(attr);
                    if (orig && orig !== '__none__') el.style.setProperty(prop, orig);
                    else el.style.removeProperty(prop);
                }};
                const els = deepQuerySelectorAll('[data-ab-tile-hide]', document, 0);
                for (const el of els) {{
                    el.removeAttribute('data-ab-tile-hide');
                    el.setAttribute('data-ab-tile-restoring', '1');
                    restoreProp(el, 'data-ab-tile-an', 'animation-play-state');
                    restoreProp(el, 'data-ab-tile-vis', 'visibility');
                    restoreProp(el, 'data-ab-tile-op', 'opacity');
                    restoreProp(el, 'data-ab-tile-pe', 'pointer-events');
                }}
                for (const el of els) {{
                    const win = (el.ownerDocument && el.ownerDocument.defaultView) || window;
                    void win.getComputedStyle(el).visibility;
                }}
                for (const el of els) {{
                    el.removeAttribute('data-ab-tile-restoring');
                    restoreProp(el, 'data-ab-tile-tr', 'transition');
                }}
                for (const st of deepQuerySelectorAll('style[data-ab-tile-style="1"]', document, 0)) {{
                    st.remove();
                }}
                window.scrollTo({{ left: 0, top: 0, behavior: 'instant' }});
            }})()"#
        );
        let _ = self.evaluate(&restore_fixed_js).await;
        let _ = self.tick_paintless(1).await;

        scroll_res?;
        tokio::task::spawn_blocking(move || stitch_image_tiles(&tiles, format, output_width))
            .await
            .map_err(|e| anyhow!("stitch join error: {e}"))?
    }

    /// Fetches and clears captured XHR/Fetch response bodies matching `SessionOptions::capture_url_patterns`.
    pub async fn take_captured_responses(&self) -> Result<Vec<CapturedNetworkResponse>> {
        let metas = self.net_tracker.drain_finished_captures();
        let mut out = Vec::with_capacity(metas.len());
        for m in metas {
            let Ok(res) = self
                .worker
                .cdp
                .call_timeout(
                    "Network.getResponseBody",
                    json!({ "requestId": m.request_id }),
                    Some(&self.session_id),
                    Duration::from_secs(3),
                )
                .await
            else {
                continue;
            };
            let raw_body = res.get("body").and_then(|v| v.as_str()).unwrap_or("");
            let is_b64 = res
                .get("base64Encoded")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let text = if is_b64 {
                B64.decode(raw_body)
                    .ok()
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
                    .unwrap_or_default()
            } else {
                raw_body.to_string()
            };
            let capped: String = text.chars().take(512 * 1024).collect();
            let parsed_json = serde_json::from_str::<Value>(&capped).ok();
            let body_text = if parsed_json.is_some() {
                None
            } else {
                Some(capped)
            };
            out.push(CapturedNetworkResponse {
                url: m.url,
                status: m.status,
                mime_type: m.mime_type,
                json: parsed_json,
                body_text,
            });
        }
        Ok(out)
    }

    /// Executes an ordered sequence of stateful interactions, waits, extractions, and on-demand
    /// screenshots inside this single isolated `CrawlSession` at 0 FPS. Post-navigation step
    /// failures record `StepOutput::error` without discarding earlier HTML or screenshots.
    pub async fn run_steps(&self, steps: &[CrawlStep]) -> Result<(Vec<StepOutput>, Vec<Vec<u8>>)> {
        self.run_steps_with_options(steps, false).await
    }

    pub async fn run_steps_with_options(
        &self,
        steps: &[CrawlStep],
        strict: bool,
    ) -> Result<(Vec<StepOutput>, Vec<Vec<u8>>)> {
        let mut outputs = Vec::with_capacity(steps.len());
        let mut screenshots = Vec::new();
        let mut has_navigated = self.net_tracker.summary().3.is_some();

        for (step_index, step) in steps.iter().enumerate() {
            match self
                .execute_single_step(step_index, step, &mut screenshots)
                .await
            {
                Ok(out) => {
                    if matches!(step, CrawlStep::Goto { .. }) {
                        has_navigated = true;
                    }
                    outputs.push(out);
                }
                Err(e) => {
                    if strict || matches!(step, CrawlStep::Goto { .. }) || !has_navigated {
                        return Err(e);
                    }
                    let mut out = StepOutput::new(step_index, step_action_name(step));
                    out.error = Some(e.to_string());
                    outputs.push(out);
                }
            }
        }

        Ok((outputs, screenshots))
    }

    async fn execute_single_step(
        &self,
        step_index: usize,
        step: &CrawlStep,
        screenshots: &mut Vec<Vec<u8>>,
    ) -> Result<StepOutput> {
        let mut out = StepOutput::new(step_index, step_action_name(step));
        match step {
            CrawlStep::Goto {
                url,
                ready_js,
                ready_selector,
            } => {
                self.goto_ready(url, ready_js.as_deref(), ready_selector.as_deref())
                    .await?;
            }
            CrawlStep::Click { selector } => {
                let clicked = self
                    .evaluate(&format!(
                        r#"(() => {{
                            {DEEP_QUERY_HELPERS_JS}
                            const el = deepQuerySelector({selector:?});
                            if (!el) return false;
                            el.scrollIntoView({{ behavior: 'instant', block: 'center' }});
                            el.click();
                            return true;
                        }})()"#
                    ))
                    .await?;
                if clicked != Value::Bool(true) {
                    return Err(anyhow!("Click target not found: {selector}"));
                }
                #[cfg(feature = "perception")]
                if let Ok(mut mem) = self.perception_memory.lock() {
                    mem.record_action(crate::perception::ActionKind::Click, selector);
                }
                let _ = self.tick_paintless(2).await;
                self.net_tracker
                    .wait_quiescent(1, Duration::from_millis(80), Duration::from_millis(500))
                    .await;
                let _ = self.tick_paintless(1).await;
            }
            CrawlStep::Fill { selector, value } => {
                let filled = self
                    .evaluate(&format!(
                        r#"(() => {{
                            {DEEP_QUERY_HELPERS_JS}
                            const el = deepQuerySelector({selector:?});
                            if (!el) return false;
                            const proto = el.tagName === 'TEXTAREA'
                                ? HTMLTextAreaElement.prototype
                                : HTMLInputElement.prototype;
                            const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
                            if (setter) setter.call(el, {value:?});
                            else el.value = {value:?};
                            el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                            el.dispatchEvent(new Event('change', {{ bubbles: true }}));
                            return true;
                        }})()"#
                    ))
                    .await?;
                if filled != Value::Bool(true) {
                    return Err(anyhow!("Fill target not found: {selector}"));
                }
                #[cfg(feature = "perception")]
                if let Ok(mut mem) = self.perception_memory.lock() {
                    mem.record_action(crate::perception::ActionKind::Fill, selector);
                }
                let _ = self.tick_paintless(1).await;
            }
            CrawlStep::Select { selector, value } => {
                let selected = self
                    .evaluate(&format!(
                        r#"(() => {{
                            {DEEP_QUERY_HELPERS_JS}
                            const el = deepQuerySelector({selector:?});
                            if (!el) return false;
                            el.value = {value:?};
                            el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                            el.dispatchEvent(new Event('change', {{ bubbles: true }}));
                            return true;
                        }})()"#
                    ))
                    .await?;
                if selected != Value::Bool(true) {
                    return Err(anyhow!("Select target not found: {selector}"));
                }
                #[cfg(feature = "perception")]
                if let Ok(mut mem) = self.perception_memory.lock() {
                    mem.record_action(crate::perception::ActionKind::Select, selector);
                }
                let _ = self.tick_paintless(1).await;
            }
            CrawlStep::WaitForSelector {
                selector,
                timeout_ms,
            } => {
                let deadline = Instant::now() + Duration::from_millis(*timeout_ms);
                let mut found = false;
                let expr = format!(
                    r#"(() => {{ {DEEP_QUERY_HELPERS_JS} return !!deepQuerySelector({selector:?}); }})()"#
                );
                while Instant::now() < deadline {
                    if self.evaluate(&expr).await.ok() == Some(Value::Bool(true)) {
                        found = true;
                        break;
                    }
                    let _ = self.tick_paintless(1).await;
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
                if !found {
                    return Err(anyhow!(
                        "WaitForSelector timed out after {timeout_ms}ms: {selector}"
                    ));
                }
            }
            CrawlStep::Sleep { ms } => {
                tokio::time::sleep(Duration::from_millis(*ms)).await;
                let _ = self.tick_paintless(1).await;
            }
            CrawlStep::ScrollTo { target } => {
                self.scroll_to_spot(target).await?;
            }
            CrawlStep::ForceDynamic { options } => {
                self.force_dynamic_load(options).await?;
            }
            CrawlStep::ExtractVisible { options } => {
                out.visible_page = Some(self.extract_visible(options.clone()).await?);
            }
            CrawlStep::ExtractHtml { options } => {
                out.html_result = Some(self.extract_html(options.clone()).await?);
            }
            CrawlStep::QueryVisibility { selectors } => {
                let refs: Vec<&str> = selectors.iter().map(String::as_str).collect();
                out.visibility = self.query_visibility(&refs).await?;
            }
            CrawlStep::Evaluate { expression } => {
                out.extracted = Some(self.evaluate(expression).await?);
            }
            CrawlStep::CaptureScreenshot {
                format,
                quality,
                strip_overlays,
                only_if_overlays,
                hydrate_blocked_images,
                full_page,
                scroll_to,
                selector_clip,
                viewport_width,
                output_width,
            } => {
                let fmt =
                    if format.eq_ignore_ascii_case("jpeg") || format.eq_ignore_ascii_case("jpg") {
                        ImageFormat::Jpeg(*quality)
                    } else {
                        ImageFormat::Png
                    };
                let bytes = self
                    .capture_screenshot(ScreenshotOptions {
                        format: fmt,
                        strip_overlays: *strip_overlays,
                        only_if_overlays: *only_if_overlays,
                        hydrate_blocked_images: *hydrate_blocked_images,
                        full_page: *full_page,
                        scroll_to: scroll_to.clone(),
                        selector_clip: selector_clip.clone(),
                        viewport_width: *viewport_width,
                        output_width: *output_width,
                    })
                    .await?;
                if bytes.is_empty() && *only_if_overlays {
                    out.extracted = Some(json!({ "skipped": "no_transient_overlays" }));
                } else {
                    let idx = screenshots.len();
                    screenshots.push(bytes);
                    out.screenshot_index = Some(idx);
                }
            }
            #[cfg(feature = "perception")]
            CrawlStep::ObservePage { options } => {
                let engine = shared_perception_engine(options.model_dir.as_deref())?;
                let perception = self.observe_page(&engine, options).await?;
                out.perception = Some(perception);
            }
            #[cfg(feature = "perception")]
            CrawlStep::ObserveFullPage { options } => {
                let engine = shared_perception_engine(options.observe.model_dir.as_deref())?;
                let full_page = self.observe_full_page(&engine, options).await?;
                out.full_page_perception = Some(full_page);
            }
            #[cfg(feature = "perception")]
            CrawlStep::ClickNode {
                target,
                allow_commit,
            } => {
                let (selector, handle_id, requires_confirmation) =
                    self.resolve_node_target(target)?;
                if requires_confirmation && !allow_commit {
                    return Err(anyhow!(
                        "Commit gate blocked click on {selector} (pass allow_commit: true to authorize)"
                    ));
                }
                let clicked = self
                    .evaluate(&format!(
                        r#"(() => {{
                            {DEEP_QUERY_HELPERS_JS}
                            const el = deepQuerySelector({selector:?});
                            if (!el) return false;
                            el.scrollIntoView({{ behavior: 'instant', block: 'center' }});
                            el.focus?.();
                            el.click();
                            return true;
                        }})()"#
                    ))
                    .await?;
                if clicked != Value::Bool(true) {
                    return Err(anyhow!("ClickNode target not found: {selector}"));
                }
                if let Ok(mut mem) = self.perception_memory.lock() {
                    mem.record_action(
                        crate::perception::ActionKind::Click,
                        handle_id.as_deref().unwrap_or(&selector),
                    );
                }
                let _ = self.tick_paintless(2).await;
                self.net_tracker
                    .wait_quiescent(1, Duration::from_millis(80), Duration::from_millis(500))
                    .await;
                let _ = self.tick_paintless(1).await;
                out.extracted = Some(json!({
                    "resolved_selector": selector,
                    "handle": handle_id,
                    "requires_confirmation": requires_confirmation,
                }));
            }
            #[cfg(feature = "perception")]
            CrawlStep::FillNode { target, value } => {
                let (selector, handle_id, _) = self.resolve_node_target(target)?;
                let filled = self
                    .evaluate(&format!(
                        r#"(() => {{
                            {DEEP_QUERY_HELPERS_JS}
                            const el = deepQuerySelector({selector:?});
                            if (!el) return false;
                            el.focus?.();
                            const proto = el.tagName === 'TEXTAREA'
                                ? HTMLTextAreaElement.prototype
                                : HTMLInputElement.prototype;
                            const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
                            if (setter) setter.call(el, {value:?});
                            else el.value = {value:?};
                            el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                            el.dispatchEvent(new Event('change', {{ bubbles: true }}));
                            return true;
                        }})()"#
                    ))
                    .await?;
                if filled != Value::Bool(true) {
                    return Err(anyhow!("FillNode target not found: {selector}"));
                }
                if let Ok(mut mem) = self.perception_memory.lock() {
                    mem.record_action(
                        crate::perception::ActionKind::Fill,
                        handle_id.as_deref().unwrap_or(&selector),
                    );
                }
                let _ = self.tick_paintless(1).await;
                out.extracted = Some(json!({
                    "resolved_selector": selector,
                    "handle": handle_id,
                }));
            }
            #[cfg(feature = "perception")]
            CrawlStep::SelectNode { target, value } => {
                let (selector, handle_id, _) = self.resolve_node_target(target)?;
                let selected = self
                    .evaluate(&format!(
                        r#"(() => {{
                            {DEEP_QUERY_HELPERS_JS}
                            const el = deepQuerySelector({selector:?});
                            if (!el) return false;
                            el.value = {value:?};
                            el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                            el.dispatchEvent(new Event('change', {{ bubbles: true }}));
                            return true;
                        }})()"#
                    ))
                    .await?;
                if selected != Value::Bool(true) {
                    return Err(anyhow!("SelectNode target not found: {selector}"));
                }
                if let Ok(mut mem) = self.perception_memory.lock() {
                    mem.record_action(
                        crate::perception::ActionKind::Select,
                        handle_id.as_deref().unwrap_or(&selector),
                    );
                }
                let _ = self.tick_paintless(1).await;
                out.extracted = Some(json!({
                    "resolved_selector": selector,
                    "handle": handle_id,
                }));
            }
        }
        Ok(out)
    }

    /// Run native local CPU page perception on the current viewport.
    ///
    /// In `FovealCropMode::Auto` (default), stays at true **0 FPS** unless the viewport
    /// contains icon-only or visually-disabled controls where pixel crops add real signal.
    #[cfg(feature = "perception")]
    async fn observe_page_raw(
        &self,
        backend: &Arc<dyn crate::perception::PerceptionBackend>,
        opts: &crate::perception::ObserveOptions,
        use_temporal: bool,
    ) -> Result<(
        crate::perception::PagePerception,
        crate::perception::RawPerception,
        crate::perception::ProbeSnapshot,
    )> {
        let probe_t0 = Instant::now();
        let probe_js = crate::perception::build_probe_js(opts.max_nodes.max(1));
        let raw_val = self.evaluate(&probe_js).await?;
        let snap: crate::perception::ProbeSnapshot = serde_json::from_value(raw_val)
            .context("failed to deserialize perception probe snapshot")?;
        let probe_ms = probe_t0.elapsed().as_secs_f64() * 1000.0;

        let capture_crops = match opts.foveal_crops {
            crate::perception::FovealCropMode::Always => !snap.atoms.is_empty(),
            crate::perception::FovealCropMode::Never => false,
            crate::perception::FovealCropMode::Auto => crate::perception::needs_foveal_crops(&snap),
        };

        let rgb_frame: Option<(Vec<u8>, u32, u32)> = if capture_crops {
            match self
                .capture_screenshot(ScreenshotOptions {
                    format: ImageFormat::Jpeg(92),
                    strip_overlays: false,
                    only_if_overlays: false,
                    hydrate_blocked_images: true,
                    full_page: false,
                    scroll_to: None,
                    selector_clip: None,
                    viewport_width: None,
                    output_width: None,
                })
                .await
            {
                Ok(jpeg_bytes) if !jpeg_bytes.is_empty() => {
                    tokio::task::spawn_blocking(move || {
                        let dec_opts =
                            DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
                        let mut decoder =
                            JpegDecoder::new_with_options(ZCursor::new(&jpeg_bytes), dec_opts);
                        let rgb = decoder.decode().ok()?;
                        let (w, h) = decoder.dimensions()?;
                        Some((rgb, w as u32, h as u32))
                    })
                    .await
                    .ok()
                    .flatten()
                }
                _ => None,
            }
        } else {
            None
        };

        let tel = self.telemetry();
        let (prev_h, prev_num_nodes, prev_action_kind, prev_target_idx) = if use_temporal {
            self.perception_memory
                .lock()
                .map(|m| {
                    (
                        m.prev_h.clone(),
                        m.prev_num_nodes,
                        m.prev_action_kind,
                        m.prev_target_idx,
                    )
                })
                .unwrap_or((None, 0, crate::perception::ActionKind::None, -1))
        } else {
            (None, 0, crate::perception::ActionKind::None, -1)
        };

        let mut snap = snap;
        let backend_cl = Arc::clone(backend);
        let opts_cl = opts.clone();
        let res = tokio::task::spawn_blocking(move || {
            // Layer 1A: strip invisible Unicode & redact DOM-hidden text nodes before inference.
            let (stripped_chars, redacted_dom) =
                crate::perception::sanitize_atoms_unicode_and_dom(&mut snap.atoms);

            // Layer 1B: verify rendered pixel contrast when a viewport RGB frame was captured.
            let redacted_optical = if opts_cl.optical_anti_ipi {
                if let Some((ref rgb, w, h)) = rgb_frame {
                    crate::perception::audit_optical_contrast_rgb(
                        rgb.as_slice(),
                        w,
                        h,
                        &mut snap.atoms,
                        snap.vw,
                        snap.vh,
                        1.8,
                    )
                } else {
                    0
                }
            } else {
                0
            };

            let frame_ref = rgb_frame.as_ref().map(|(b, w, h)| (b.as_slice(), *w, *h));
            let infer_in = crate::perception::build_infer_input(
                &snap,
                frame_ref,
                prev_h,
                prev_num_nodes,
                prev_action_kind,
                prev_target_idx,
            );
            let num_crops = infer_in.num_crops;
            let raw_out = backend_cl.infer(&infer_in)?;
            let mut perception = crate::perception::assemble_perception(
                backend_cl.as_ref(),
                &snap,
                &raw_out,
                crate::perception::PerceptionMeta {
                    num_crops,
                    probe_ms,
                    main_status_code: tel.main_status_code,
                    blocked_by: tel.blocked_by,
                },
                &opts_cl,
            );
            perception.stripped_invisible_chars = stripped_chars;
            perception.redacted_hidden_nodes = redacted_dom + redacted_optical;
            Ok::<_, anyhow::Error>((perception, raw_out, snap))
        })
        .await?;
        let (mut perception, raw_out, snap) = res?;

        let trigger_sels: Vec<String> = perception
            .nodes
            .iter()
            .filter(|n| {
                !n.selector_hint.is_empty()
                    && (matches!(n.tag.as_str(), "SUMMARY" | "BUTTON" | "A" | "LI")
                        || matches!(
                            n.role.as_str(),
                            "TAB" | "DISCLOSURE_TOGGLE" | "ACTION_BUTTON" | "PRIMARY_CTA"
                        ))
            })
            .map(|n| n.selector_hint.clone())
            .collect();

        if !trigger_sels.is_empty() {
            let js = crate::visibility::build_disclosure_hints_js(
                &trigger_sels,
                opts.include_disclosures,
                800,
            );
            if let Ok(val) = self.evaluate(&js).await {
                if let Ok(hints) =
                    serde_json::from_value::<Vec<crate::perception::DisclosureHint>>(val)
                {
                    let (annotated, stripped_disc) =
                        crate::perception::apply_disclosure_hints(&mut perception.nodes, hints);
                    if annotated > 0 {
                        perception.stripped_invisible_chars += stripped_disc;
                        perception.view_1d = crate::perception::render_view_1d(
                            &perception.url,
                            &perception.scene,
                            perception.temporal_mode,
                            perception.main_status_code,
                            &perception.blocked_by,
                            &perception.nodes,
                        );
                    }
                }
            }
        }

        Ok((perception, raw_out, snap))
    }

    /// Run native local CPU page perception on the current viewport.
    ///
    /// In `FovealCropMode::Auto` (default), stays at true **0 FPS** unless the viewport
    /// contains icon-only or visually-disabled controls where pixel crops add real signal.
    #[cfg(feature = "perception")]
    pub async fn observe_page(
        &self,
        backend: &Arc<dyn crate::perception::PerceptionBackend>,
        opts: &crate::perception::ObserveOptions,
    ) -> Result<crate::perception::PagePerception> {
        let (perception, raw_out, snap) = self.observe_page_raw(backend, opts, true).await?;
        if let Ok(mut mem) = self.perception_memory.lock() {
            mem.record_observation(&raw_out, &snap.atoms, &perception.nodes);
        }
        Ok(perception)
    }

    /// Convenience wrapper using a process-cached `PerceptionEngine` for the configured or default model dir.
    #[cfg(feature = "perception")]
    pub async fn observe_page_default(
        &self,
        opts: &crate::perception::ObserveOptions,
    ) -> Result<crate::perception::PagePerception> {
        let engine = shared_perception_engine(opts.model_dir.as_deref())?;
        self.observe_page(&engine, opts).await
    }

    /// Sweep the full document in overlapping paintless viewport bands (`0 FPS` in `Auto` mode
    /// when no pixel crops are needed), deduplicate sticky/overlapping nodes, and store merged
    /// global `@n<idx>` handles and `anchor128` embeddings in session memory.
    #[cfg(feature = "perception")]
    pub async fn observe_full_page(
        &self,
        backend: &Arc<dyn crate::perception::PerceptionBackend>,
        opts: &crate::perception::FullPageObserveOptions,
    ) -> Result<crate::perception::FullPagePerception> {
        let scroller_helper = crate::visibility::DOMINANT_SCROLLER_HELPER_JS;
        let reveal_sel = crate::visibility::SCROLL_REVEAL_SELECTOR;
        let metrics = self
            .evaluate(&format!(
                r#"(() => {{
                    {scroller_helper}
                    const vh = Math.max(1, window.innerHeight || document.documentElement.clientHeight || 1080);
                    const sc = findDominantScroller();
                    const sx = sc ? (sc.scrollLeft || 0) : (window.scrollX || 0);
                    const sy = sc ? (sc.scrollTop || 0) : (window.scrollY || 0);
                    const dh = sc
                        ? Math.max(vh, sc.scrollHeight)
                        : Math.max(vh, document.documentElement ? document.documentElement.scrollHeight : vh);
                    const hasScrollReveal = Boolean(document.querySelector({reveal_sel:?}));
                    return {{ sx, sy, vh, dh, useInner: Boolean(sc), hasScrollReveal }};
                }})()"#
            ))
            .await?;

        let init_sx = metrics["sx"].as_f64().unwrap_or(0.0);
        let init_sy = metrics["sy"].as_f64().unwrap_or(0.0);
        let vh = metrics["vh"].as_f64().unwrap_or(1080.0).max(1.0);
        let mut doc_h = metrics["dh"].as_f64().unwrap_or(vh).max(vh);
        let use_inner = metrics["useInner"].as_bool().unwrap_or(false);
        let has_scroll_reveal = metrics["hasScrollReveal"].as_bool().unwrap_or(false);
        if has_scroll_reveal {
            let _ = self
                .evaluate(crate::visibility::INSTANT_CSS_TRANSITIONS_JS)
                .await;
        }
        let max_bands = opts.max_bands.max(1);
        let step = (vh - opts.overlap_px.max(0.0)).max(120.0);

        let scroll_js = |left: f64, top: f64| {
            if use_inner {
                format!(
                    r#"(() => {{
                        {scroller_helper}
                        const sc = findDominantScroller();
                        if (sc) {{
                            sc.scrollTo({{ left: {left}, top: {top}, behavior: 'instant' }});
                            sc.dispatchEvent(new Event('scroll'));
                        }}
                    }})()"#
                )
            } else {
                format!(
                    "window.scrollTo({{ left: {left}, top: {top}, behavior: 'instant' }}); window.dispatchEvent(new Event('scroll'));"
                )
            }
        };

        let mut bands = Vec::new();
        let mut y = 0.0f64;

        for band_idx in 0..max_bands {
            let max_y = (doc_h - vh).max(0.0);
            let target_y = y.min(max_y);

            if band_idx > 0 || (init_sy - target_y).abs() > 1.0 || has_scroll_reveal {
                let _ = self.evaluate(&scroll_js(0.0, target_y)).await;
                if has_scroll_reveal {
                    tokio::time::sleep(Duration::from_millis(90)).await;
                }
                let _ = self
                    .tick_paintless(if has_scroll_reveal { 3 } else { 2 })
                    .await;
                let _ = self
                    .net_tracker
                    .wait_quiescent(1, Duration::from_millis(60), Duration::from_millis(300))
                    .await;
            }

            let (perception, raw_out, snap) =
                self.observe_page_raw(backend, &opts.observe, false).await?;
            let live_dh = (snap.doc_height as f64).max(vh);
            if live_dh > doc_h {
                doc_h = live_dh;
            }
            let anchors = (0..raw_out.num_nodes)
                .map(|i| {
                    raw_out.anchor128
                        [i * crate::perception::ANCHOR_DIM..(i + 1) * crate::perception::ANCHOR_DIM]
                        .to_vec()
                })
                .collect();
            let is_submit_flags = snap.atoms.iter().map(|a| a.is_submit).collect();

            bands.push(crate::perception::BandCapture {
                scroll_y: snap.scroll_y,
                viewport_height: snap.vh,
                doc_height: snap.doc_height,
                perception,
                anchors,
                is_submit_flags,
            });

            if target_y + vh >= doc_h - 2.0 {
                break;
            }
            y = target_y + step;
        }

        if opts.restore_scroll {
            let _ = self.evaluate(&scroll_js(init_sx, init_sy)).await;
            let _ = self.tick_paintless(1).await;
        }

        let (full, remembered) =
            crate::perception::merge_band_perceptions(bands, opts.dedup_anchor_score);
        if let Ok(mut mem) = self.perception_memory.lock() {
            mem.record_full_page(&remembered);
        }
        Ok(full)
    }

    /// Convenience wrapper using a process-cached `PerceptionEngine` for full-page sweeps.
    #[cfg(feature = "perception")]
    pub async fn observe_full_page_default(
        &self,
        opts: &crate::perception::FullPageObserveOptions,
    ) -> Result<crate::perception::FullPagePerception> {
        let engine = shared_perception_engine(opts.observe.model_dir.as_deref())?;
        self.observe_full_page(&engine, opts).await
    }

    /// Execute a parameterized `anthobrowse-workflow-v1` replay at 0 LLM tokens using
    /// `anchor128` self-healing matching with optional CSS selector fallback and commit gating.
    #[cfg(feature = "perception")]
    pub async fn run_workflow(
        &self,
        backend: &Arc<dyn crate::perception::PerceptionBackend>,
        spec: &crate::perception::WorkflowSpec,
        inputs: &std::collections::HashMap<String, String>,
    ) -> Result<crate::perception::WorkflowRunResult> {
        spec.validate()?;
        let t0 = Instant::now();
        let mut results = Vec::with_capacity(spec.steps.len());
        let mut all_ok = true;

        for (step_index, step) in spec.steps.iter().enumerate() {
            let mut sr = crate::perception::WorkflowStepResult {
                step_index,
                action: String::new(),
                ok: false,
                resolved_via: None,
                anchor_score: None,
                resolved_selector: None,
                error: None,
                view_1d: None,
                visible_blocks: None,
            };

            let step_res: Result<()> = match step {
                crate::perception::WorkflowStep::Goto {
                    url,
                    ready_selector,
                } => {
                    sr.action = "goto".into();
                    let rendered_url = crate::perception::render_template(url, inputs);
                    self.goto_ready(&rendered_url, None, ready_selector.as_deref())
                        .await
                }
                crate::perception::WorkflowStep::Observe { options } => {
                    sr.action = "observe".into();
                    let p = self.observe_page(backend, options).await?;
                    sr.view_1d = Some(p.view_1d);
                    Ok(())
                }
                crate::perception::WorkflowStep::ObserveFullPage { options } => {
                    sr.action = "observe_full_page".into();
                    let fp = self.observe_full_page(backend, options).await?;
                    sr.view_1d = Some(fp.view_1d);
                    Ok(())
                }
                crate::perception::WorkflowStep::ExtractVisible { options } => {
                    sr.action = "extract_visible".into();
                    let vp = self.extract_visible(options.clone()).await?;
                    sr.visible_blocks = Some(vp.main_blocks.len());
                    Ok(())
                }
                crate::perception::WorkflowStep::ClickAnchor {
                    anchor128,
                    min_score,
                    min_margin,
                    fallback_selector,
                    allow_commit,
                    ..
                } => {
                    sr.action = "click_anchor".into();
                    let resolved = self.resolve_anchor_or_fallback(
                        anchor128,
                        *min_score,
                        *min_margin,
                        fallback_selector.as_deref(),
                    )?;
                    let sel = resolved.selector;
                    let handle_id = resolved.handle_id;
                    let requires_confirm = resolved.requires_confirmation;
                    sr.resolved_via = Some(resolved.via);
                    sr.anchor_score = resolved.score;
                    sr.resolved_selector = Some(sel.clone());
                    if requires_confirm && !allow_commit {
                        Err(anyhow!(
                            "Commit gate blocked workflow click on {sel} (set allow_commit: true to authorize)"
                        ))
                    } else {
                        let clicked = self
                            .evaluate(&format!(
                                r#"(() => {{
                                    {DEEP_QUERY_HELPERS_JS}
                                    const el = deepQuerySelector({sel:?});
                                    if (!el) return false;
                                    el.scrollIntoView({{ behavior: 'instant', block: 'center' }});
                                    el.focus?.();
                                    el.click();
                                    return true;
                                }})()"#
                            ))
                            .await?;
                        if clicked != Value::Bool(true) {
                            Err(anyhow!("workflow click target not found: {sel}"))
                        } else {
                            if let Ok(mut mem) = self.perception_memory.lock() {
                                mem.record_action(
                                    crate::perception::ActionKind::Click,
                                    handle_id.as_deref().unwrap_or(&sel),
                                );
                            }
                            let _ = self.tick_paintless(2).await;
                            Ok(())
                        }
                    }
                }
                crate::perception::WorkflowStep::FillAnchor {
                    anchor128,
                    value_template,
                    min_score,
                    min_margin,
                    fallback_selector,
                    ..
                } => {
                    sr.action = "fill_anchor".into();
                    let value = crate::perception::render_template(value_template, inputs);
                    let resolved = self.resolve_anchor_or_fallback(
                        anchor128,
                        *min_score,
                        *min_margin,
                        fallback_selector.as_deref(),
                    )?;
                    let sel = resolved.selector;
                    let handle_id = resolved.handle_id;
                    sr.resolved_via = Some(resolved.via);
                    sr.anchor_score = resolved.score;
                    sr.resolved_selector = Some(sel.clone());
                    let filled = self
                        .evaluate(&format!(
                            r#"(() => {{
                                {DEEP_QUERY_HELPERS_JS}
                                const el = deepQuerySelector({sel:?});
                                if (!el) return false;
                                el.focus?.();
                                const proto = el.tagName === 'TEXTAREA'
                                    ? HTMLTextAreaElement.prototype
                                    : HTMLInputElement.prototype;
                                const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
                                if (setter) setter.call(el, {value:?});
                                else el.value = {value:?};
                                el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                                el.dispatchEvent(new Event('change', {{ bubbles: true }}));
                                return true;
                            }})()"#
                        ))
                        .await?;
                    if filled != Value::Bool(true) {
                        Err(anyhow!("workflow fill target not found: {sel}"))
                    } else {
                        if let Ok(mut mem) = self.perception_memory.lock() {
                            mem.record_action(
                                crate::perception::ActionKind::Fill,
                                handle_id.as_deref().unwrap_or(&sel),
                            );
                        }
                        let _ = self.tick_paintless(1).await;
                        Ok(())
                    }
                }
                crate::perception::WorkflowStep::SelectAnchor {
                    anchor128,
                    value_template,
                    min_score,
                    min_margin,
                    fallback_selector,
                    ..
                } => {
                    sr.action = "select_anchor".into();
                    let value = crate::perception::render_template(value_template, inputs);
                    let resolved = self.resolve_anchor_or_fallback(
                        anchor128,
                        *min_score,
                        *min_margin,
                        fallback_selector.as_deref(),
                    )?;
                    let sel = resolved.selector;
                    let handle_id = resolved.handle_id;
                    sr.resolved_via = Some(resolved.via);
                    sr.anchor_score = resolved.score;
                    sr.resolved_selector = Some(sel.clone());
                    let selected = self
                        .evaluate(&format!(
                            r#"(() => {{
                                {DEEP_QUERY_HELPERS_JS}
                                const el = deepQuerySelector({sel:?});
                                if (!el) return false;
                                el.value = {value:?};
                                el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                                el.dispatchEvent(new Event('change', {{ bubbles: true }}));
                                return true;
                            }})()"#
                        ))
                        .await?;
                    if selected != Value::Bool(true) {
                        Err(anyhow!("workflow select target not found: {sel}"))
                    } else {
                        if let Ok(mut mem) = self.perception_memory.lock() {
                            mem.record_action(
                                crate::perception::ActionKind::Select,
                                handle_id.as_deref().unwrap_or(&sel),
                            );
                        }
                        let _ = self.tick_paintless(1).await;
                        Ok(())
                    }
                }
            };

            match step_res {
                Ok(()) => sr.ok = true,
                Err(e) => {
                    sr.ok = false;
                    sr.error = Some(e.to_string());
                    all_ok = false;
                    results.push(sr);
                    break;
                }
            }
            results.push(sr);
        }

        let steps_executed = results.len();
        Ok(crate::perception::WorkflowRunResult {
            name: spec.name.clone(),
            ok: all_ok,
            steps_executed,
            total_ms: (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0,
            steps: results,
        })
    }

    #[cfg(feature = "perception")]
    pub async fn run_workflow_default(
        &self,
        spec: &crate::perception::WorkflowSpec,
        inputs: &std::collections::HashMap<String, String>,
        model_dir: Option<&std::path::Path>,
    ) -> Result<crate::perception::WorkflowRunResult> {
        let engine = shared_perception_engine(model_dir)?;
        self.run_workflow(&engine, spec, inputs).await
    }

    #[cfg(feature = "perception")]
    fn resolve_anchor_or_fallback(
        &self,
        anchor128: &[f32],
        min_score: f32,
        min_margin: f32,
        fallback_selector: Option<&str>,
    ) -> Result<ResolvedAnchor> {
        if let Ok(mem) = self.perception_memory.lock() {
            if let Some((idx, score)) = mem.find_anchor_match(anchor128, min_score, min_margin) {
                let node = &mem.last_nodes[idx];
                return Ok(ResolvedAnchor {
                    selector: node.selector_hint.clone(),
                    handle_id: Some(format!("@n{idx}")),
                    requires_confirmation: node.requires_confirmation,
                    via: "anchor128".to_string(),
                    score: Some((score * 1000.0).round() / 1000.0),
                });
            }
            if let Some(sel) = fallback_selector {
                let req_confirm = mem
                    .last_nodes
                    .iter()
                    .find(|n| n.selector_hint == sel)
                    .map(|n| n.requires_confirmation)
                    .unwrap_or(false);
                return Ok(ResolvedAnchor {
                    selector: sel.to_string(),
                    handle_id: None,
                    requires_confirmation: req_confirm,
                    via: "fallback_selector".to_string(),
                    score: None,
                });
            }
        }
        Err(anyhow!(
            "no unambiguous anchor128 match and no fallback_selector provided"
        ))
    }

    /// Resolve a `NodeTarget` (`@n<idx>`, CSS selector, or `anchor128`) against session memory.
    #[cfg(feature = "perception")]
    pub fn resolve_node_target(
        &self,
        target: &crate::perception::NodeTarget,
    ) -> Result<(String, Option<String>, bool)> {
        let mem = self
            .perception_memory
            .lock()
            .map_err(|_| anyhow!("perception_memory mutex poisoned"))?;
        match target {
            crate::perception::NodeTarget::Handle { id } => {
                let idx: usize = id
                    .strip_prefix("@n")
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| anyhow!("invalid perception handle: {id}"))?;
                let node = mem
                    .last_nodes
                    .get(idx)
                    .ok_or_else(|| anyhow!("perception handle out of range: {id}"))?;
                Ok((
                    node.selector_hint.clone(),
                    Some(id.clone()),
                    node.requires_confirmation,
                ))
            }
            crate::perception::NodeTarget::Selector { selector } => {
                let req_confirm = mem
                    .last_nodes
                    .iter()
                    .find(|n| n.selector_hint == *selector)
                    .map(|n| n.requires_confirmation)
                    .unwrap_or(false);
                Ok((selector.clone(), None, req_confirm))
            }
            crate::perception::NodeTarget::Anchor {
                embedding,
                min_score,
                min_margin,
            } => {
                let (idx, _score) = mem
                    .find_anchor_match(embedding, *min_score, *min_margin)
                    .ok_or_else(|| {
                        anyhow!(
                            "no unambiguous anchor128 match (min_score={min_score}, min_margin={min_margin})"
                        )
                    })?;
                let node = &mem.last_nodes[idx];
                Ok((
                    node.selector_hint.clone(),
                    Some(format!("@n{idx}")),
                    node.requires_confirmation,
                ))
            }
        }
    }

    /// Look up the CSS selector hint of the most recent `@n<idx>` handle.
    #[cfg(feature = "perception")]
    pub fn selector_for_handle(&self, handle: &str) -> Option<String> {
        let idx: usize = handle.strip_prefix("@n")?.parse().ok()?;
        let mem = self.perception_memory.lock().ok()?;
        mem.last_nodes.get(idx).map(|n| n.selector_hint.clone())
    }

    /// Self-healing lookup: find the closest live node to a saved 128-D `anchor128` embedding.
    #[cfg(feature = "perception")]
    pub fn find_anchor(
        &self,
        target_anchor: &[f32],
        min_score: f32,
        min_margin: f32,
    ) -> Option<(String, String, f32)> {
        let mem = self.perception_memory.lock().ok()?;
        let (idx, score) = mem.find_anchor_match(target_anchor, min_score, min_margin)?;
        let selector = mem.last_nodes.get(idx)?.selector_hint.clone();
        Some((format!("@n{idx}"), selector, score))
    }

    pub async fn close(mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        dispose_cdp_session(
            &self.worker,
            &self.session_id,
            &self.target_id,
            &self.browser_context_id,
            self.dispose_context_on_close,
            self._worker_permit.take(),
            self.slot_available.as_deref(),
        )
        .await;
        drop(self._context_guard.take());
        Ok(())
    }
}

impl Drop for CrawlSession {
    fn drop(&mut self) {
        if !self.closed {
            self.closed = true;
            let worker = self.worker.clone();
            let sid = self.session_id.clone();
            let tid = self.target_id.clone();
            let cid = self.browser_context_id.clone();
            let dispose_ctx = self.dispose_context_on_close;
            let permit = self._worker_permit.take();
            let slot_avail = self.slot_available.take();
            let ctx_guard = self._context_guard.take();
            tokio::spawn(async move {
                dispose_cdp_session(
                    &worker,
                    &sid,
                    &tid,
                    &cid,
                    dispose_ctx,
                    permit,
                    slot_avail.as_deref(),
                )
                .await;
                drop(ctx_guard);
            });
        }
    }
}

async fn dispose_cdp_session(
    worker: &ShellWorker,
    session_id: &str,
    target_id: &str,
    browser_context_id: &str,
    dispose_context: bool,
    permit: Option<OwnedSemaphorePermit>,
    slot_available: Option<&Notify>,
) {
    worker.cdp.unregister_network_tracker(session_id);
    let _ = worker
        .cdp
        .call("Target.closeTarget", json!({ "targetId": target_id }), None)
        .await;
    if dispose_context {
        let _ = worker
            .cdp
            .call(
                "Target.disposeBrowserContext",
                json!({ "browserContextId": browser_context_id }),
                None,
            )
            .await;
    }
    if worker.active_sessions.fetch_sub(1, Ordering::AcqRel) == 1 {
        worker.session_drained.notify_waiters();
    }
    drop(permit);
    if let Some(n) = slot_available {
        n.notify_waiters();
    }
}

pub(crate) async fn dispose_cached_context(worker: &ShellWorker, browser_context_id: &str) {
    let _ = worker
        .cdp
        .call(
            "Target.disposeBrowserContext",
            json!({ "browserContextId": browser_context_id }),
            None,
        )
        .await;
}

#[inline]
fn blend_white(c: u8, alpha: u8) -> u8 {
    if alpha == 255 {
        c
    } else {
        let a = alpha as u16;
        let inv = 255 - a;
        ((c as u16 * a + 255 * inv) / 255) as u8
    }
}

fn append_pixel_band(
    out_rows: &mut Vec<u8>,
    buf: &[u8],
    info: &png::OutputInfo,
    rect: (u32, u32, u32, u32),
    target_w: u32,
    channels: usize,
) -> Result<()> {
    let (x, y, w, h) = rect;
    let src_w = info.width as usize;
    let cx = x as usize;
    let cw = w as usize;
    let tw = target_w as usize;
    let pad_bytes = tw.saturating_sub(cw) * channels;
    let pad_byte = if channels == 3 { 255u8 } else { 0u8 };

    match (info.color_type, channels) {
        (png::ColorType::Rgba, 4) => {
            let src_stride = src_w * 4;
            let copy_bytes = cw * 4;
            for row in y..(y + h) {
                let s = (row as usize * src_stride) + (cx * 4);
                out_rows.extend_from_slice(&buf[s..s + copy_bytes]);
                if pad_bytes > 0 {
                    out_rows.extend(std::iter::repeat_n(pad_byte, pad_bytes));
                }
            }
        }
        (png::ColorType::Rgba, 3) => {
            let src_stride = src_w * 4;
            for row in y..(y + h) {
                let s = (row as usize * src_stride) + (cx * 4);
                for px in buf[s..s + cw * 4].as_chunks::<4>().0 {
                    let a = px[3];
                    if a == 255 {
                        out_rows.extend_from_slice(&px[..3]);
                    } else {
                        out_rows.push(blend_white(px[0], a));
                        out_rows.push(blend_white(px[1], a));
                        out_rows.push(blend_white(px[2], a));
                    }
                }
                if pad_bytes > 0 {
                    out_rows.extend(std::iter::repeat_n(pad_byte, pad_bytes));
                }
            }
        }
        (png::ColorType::Rgb, 3) => {
            let src_stride = src_w * 3;
            let copy_bytes = cw * 3;
            for row in y..(y + h) {
                let s = (row as usize * src_stride) + (cx * 3);
                out_rows.extend_from_slice(&buf[s..s + copy_bytes]);
                if pad_bytes > 0 {
                    out_rows.extend(std::iter::repeat_n(pad_byte, pad_bytes));
                }
            }
        }
        (png::ColorType::Rgb, 4) => {
            let src_stride = src_w * 3;
            for row in y..(y + h) {
                let s = (row as usize * src_stride) + (cx * 3);
                for px in buf[s..s + cw * 3].as_chunks::<3>().0 {
                    out_rows.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
                if pad_bytes > 0 {
                    out_rows.extend(std::iter::repeat_n(pad_byte, pad_bytes));
                }
            }
        }
        (png::ColorType::GrayscaleAlpha, ch) => {
            let src_stride = src_w * 2;
            for row in y..(y + h) {
                let s = (row as usize * src_stride) + (cx * 2);
                for px in buf[s..s + cw * 2].as_chunks::<2>().0 {
                    if ch == 4 {
                        out_rows.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
                    } else {
                        let v = blend_white(px[0], px[1]);
                        out_rows.extend_from_slice(&[v, v, v]);
                    }
                }
                if pad_bytes > 0 {
                    out_rows.extend(std::iter::repeat_n(pad_byte, pad_bytes));
                }
            }
        }
        (png::ColorType::Grayscale, ch) => {
            for row in y..(y + h) {
                let s = (row as usize * src_w) + cx;
                for &v in &buf[s..s + cw] {
                    if ch == 4 {
                        out_rows.extend_from_slice(&[v, v, v, 255]);
                    } else {
                        out_rows.extend_from_slice(&[v, v, v]);
                    }
                }
                if pad_bytes > 0 {
                    out_rows.extend(std::iter::repeat_n(pad_byte, pad_bytes));
                }
            }
        }
        (other, _) => {
            return Err(anyhow!("Unsupported PNG color type: {other:?}"));
        }
    }
    Ok(())
}

fn encode_image_bytes(
    pixels: &[u8],
    width: u32,
    height: u32,
    format: ImageFormat,
) -> Result<Vec<u8>> {
    let w = width.max(1);
    let h = height.max(1);
    let mut out = Vec::new();
    match format {
        ImageFormat::Png => {
            let mut encoder = png::Encoder::new(&mut out, w, h);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_compression(png::Compression::Fast);
            encoder.set_filter(png::FilterType::Sub);
            let mut writer = encoder.write_header()?;
            writer.write_image_data(pixels)?;
        }
        ImageFormat::Jpeg(quality) => {
            let w16 = u16::try_from(w)
                .map_err(|_| anyhow!("JPEG width {w} exceeds encoder u16 limit"))?;
            let h16 = u16::try_from(h)
                .map_err(|_| anyhow!("JPEG height {h} exceeds encoder u16 limit"))?;
            let encoder = jpeg_encoder::Encoder::new(&mut out, quality.clamp(1, 100));
            encoder.encode(pixels, w16, h16, jpeg_encoder::ColorType::Rgb)?;
        }
    }
    Ok(out)
}

#[inline]
fn intermediate_tile_params(target: ImageFormat) -> (&'static str, Option<u8>) {
    match target {
        ImageFormat::Png => ("png", None),
        // Capture high-quality JPEG tiles from Chrome so stitched JPEGs avoid PNG deflate CPU & large WS frames
        ImageFormat::Jpeg(q) => ("jpeg", Some(q.max(92).clamp(1, 100))),
    }
}

fn append_decoded_tile_band(
    out_rows: &mut Vec<u8>,
    tile_bytes: &[u8],
    target_w: u32,
    channels: usize,
    rect_fn: impl FnOnce(u32, u32, u32) -> (u32, u32, u32, u32, u32),
) -> Result<(u32, u32, u32)> {
    if tile_bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        let out_cs = if channels == 4 {
            ColorSpace::RGBA
        } else {
            ColorSpace::RGB
        };
        let opts = DecoderOptions::default().jpeg_set_out_colorspace(out_cs);
        let mut decoder = JpegDecoder::new_with_options(ZCursor::new(tile_bytes), opts);
        let buf = decoder
            .decode()
            .map_err(|e| anyhow!("Failed decoding intermediate JPEG tile: {e:?}"))?;
        let (src_w_u, src_h_u) = decoder
            .dimensions()
            .ok_or_else(|| anyhow!("Decoded JPEG tile missing dimensions"))?;
        let src_w = src_w_u as u32;
        let src_h = src_h_u as u32;
        let (x, y, w, h, next_target_w) = rect_fn(src_w, src_h, target_w);
        let out_info = png::OutputInfo {
            width: src_w,
            height: src_h,
            color_type: if channels == 4 {
                png::ColorType::Rgba
            } else {
                png::ColorType::Rgb
            },
            bit_depth: png::BitDepth::Eight,
            line_size: (src_w as usize) * channels,
        };
        append_pixel_band(
            out_rows,
            &buf,
            &out_info,
            (x, y, w, h),
            next_target_w,
            channels,
        )?;
        Ok((w, h, next_target_w))
    } else {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(tile_bytes));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
        let mut reader = decoder.read_info()?;
        let mut buf = vec![0u8; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf)?;
        let (x, y, w, h, next_target_w) = rect_fn(info.width, info.height, target_w);
        append_pixel_band(out_rows, &buf, &info, (x, y, w, h), next_target_w, channels)?;
        Ok((w, h, next_target_w))
    }
}

fn downscale_pixel_buffer(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    channels: usize,
) -> (Vec<u8>, u32, u32) {
    if dst_w == 0 || dst_w >= src_w || src_w == 0 || src_h == 0 {
        return (src.to_vec(), src_w, src_h);
    }
    let dst_h =
        (((src_h as u64) * (dst_w as u64) + (src_w as u64 / 2)) / (src_w as u64)).max(1) as u32;
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;

    let scale_x = sw as f32 / dw as f32;
    let scale_y = sh as f32 / dh as f32;
    let mut x_spans = Vec::with_capacity(dw);
    for dx in 0..dw {
        let fx0 = dx as f32 * scale_x;
        let fx1 = (dx + 1) as f32 * scale_x;
        x_spans.push((
            fx0.floor() as usize,
            (fx1.ceil() as usize).min(sw),
            fx0,
            fx1,
        ));
    }

    let mut horiz = vec![0.0f32; sh * dw * channels];
    for sy in 0..sh {
        let row_src = &src[sy * sw * channels..];
        let row_dst = &mut horiz[sy * dw * channels..];
        for (dx, &(ix0, ix1, fx0, fx1)) in x_spans.iter().enumerate() {
            let mut acc = [0.0f32; 4];
            let mut wsum = 0.0f32;
            for sx in ix0..ix1 {
                let w = ((sx + 1) as f32).min(fx1) - (sx as f32).max(fx0);
                if w <= 0.0 {
                    continue;
                }
                let base = sx * channels;
                for (c, av) in acc.iter_mut().take(channels).enumerate() {
                    *av += row_src[base + c] as f32 * w;
                }
                wsum += w;
            }
            let inv = if wsum > 0.0 { 1.0 / wsum } else { 1.0 };
            let out_base = dx * channels;
            for (c, &av) in acc.iter().take(channels).enumerate() {
                row_dst[out_base + c] = av * inv;
            }
        }
    }

    let mut out = vec![0u8; dw * dh * channels];
    let mut row_acc = vec![0.0f32; dw * channels];
    for dy in 0..dh {
        let fy0 = dy as f32 * scale_y;
        let fy1 = (dy + 1) as f32 * scale_y;
        let iy0 = fy0.floor() as usize;
        let iy1 = (fy1.ceil() as usize).min(sh);
        row_acc.fill(0.0);
        let mut wsum = 0.0f32;
        for sy in iy0..iy1 {
            let w = ((sy + 1) as f32).min(fy1) - (sy as f32).max(fy0);
            if w <= 0.0 {
                continue;
            }
            let hrow = &horiz[sy * dw * channels..(sy + 1) * dw * channels];
            for (av, &hv) in row_acc.iter_mut().zip(hrow.iter()) {
                *av += hv * w;
            }
            wsum += w;
        }
        let inv = if wsum > 0.0 { 1.0 / wsum } else { 1.0 };
        let out_row = &mut out[dy * dw * channels..(dy + 1) * dw * channels];
        for (dst_b, &av) in out_row.iter_mut().zip(row_acc.iter()) {
            *dst_b = (av * inv + 0.5).clamp(0.0, 255.0) as u8;
        }
    }

    (out, dst_w, dst_h)
}

fn encode_resized_image_bytes(
    pixels: &[u8],
    width: u32,
    height: u32,
    format: ImageFormat,
    output_width: Option<u32>,
) -> Result<Vec<u8>> {
    if let Some(ow) = output_width.filter(|&w| w > 0 && w < width) {
        let channels = match format {
            ImageFormat::Png => 4,
            ImageFormat::Jpeg(_) => 3,
        };
        let (scaled, dw, dh) = downscale_pixel_buffer(pixels, width, height, ow, channels);
        encode_image_bytes(&scaled, dw, dh, format)
    } else {
        encode_image_bytes(pixels, width, height, format)
    }
}

fn downscale_image_buffer(
    image_bytes: &[u8],
    output_width: u32,
    format: ImageFormat,
) -> Result<Vec<u8>> {
    let channels = match format {
        ImageFormat::Png => 4,
        ImageFormat::Jpeg(_) => 3,
    };
    let mut out_rows = Vec::new();
    let (src_w, src_h, _) =
        append_decoded_tile_band(&mut out_rows, image_bytes, 0, channels, |w, h, _| {
            (0, 0, w, h, w)
        })?;
    encode_resized_image_bytes(&out_rows, src_w, src_h, format, Some(output_width))
}

fn crop_image_buffer(
    image_bytes: &[u8],
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    format: ImageFormat,
    output_width: Option<u32>,
) -> Result<Vec<u8>> {
    let channels = match format {
        ImageFormat::Png => 4,
        ImageFormat::Jpeg(_) => 3,
    };
    let mut out_rows = Vec::new();
    let (cw, ch, _) = append_decoded_tile_band(
        &mut out_rows,
        image_bytes,
        0,
        channels,
        |src_w, src_h, _| {
            let cx = x.min(src_w.saturating_sub(1));
            let cy = y.min(src_h.saturating_sub(1));
            let cw = w.min(src_w - cx).max(1);
            let ch = h.min(src_h - cy).max(1);
            (cx, cy, cw, ch, cw)
        },
    )?;
    encode_resized_image_bytes(&out_rows, cw, ch, format, output_width)
}

fn stitch_image_tiles(
    tiles: &[(Vec<u8>, u32)],
    format: ImageFormat,
    output_width: Option<u32>,
) -> Result<Vec<u8>> {
    let mut width = 0u32;
    let mut total_height = 0u32;
    let channels = match format {
        ImageFormat::Png => 4,
        ImageFormat::Jpeg(_) => 3,
    };
    let mut out_rows = Vec::new();

    for (tile_bytes, crop_top) in tiles {
        let (_tile_w, keep_rows, next_w) = append_decoded_tile_band(
            &mut out_rows,
            tile_bytes,
            width,
            channels,
            |src_w, src_h, cur_w| {
                let tw = if cur_w == 0 { src_w } else { cur_w };
                let tile_w = src_w.min(tw);
                let start_row = (*crop_top).min(src_h);
                let keep_rows = src_h.saturating_sub(start_row);
                (0, start_row, tile_w, keep_rows, tw)
            },
        )?;
        width = next_w;
        total_height = total_height.saturating_add(keep_rows);
    }

    encode_resized_image_bytes(&out_rows, width, total_height, format, output_width)
}

fn step_action_name(step: &CrawlStep) -> &'static str {
    match step {
        CrawlStep::Goto { .. } => "goto",
        CrawlStep::Click { .. } => "click",
        CrawlStep::Fill { .. } => "fill",
        CrawlStep::Select { .. } => "select",
        CrawlStep::WaitForSelector { .. } => "wait_for_selector",
        CrawlStep::Sleep { .. } => "sleep",
        CrawlStep::ScrollTo { .. } => "scroll_to",
        CrawlStep::ForceDynamic { .. } => "force_dynamic",
        CrawlStep::ExtractVisible { .. } => "extract_visible",
        CrawlStep::ExtractHtml { .. } => "extract_html",
        CrawlStep::QueryVisibility { .. } => "query_visibility",
        CrawlStep::Evaluate { .. } => "evaluate",
        CrawlStep::CaptureScreenshot { .. } => "capture_screenshot",
        #[cfg(feature = "perception")]
        CrawlStep::ObservePage { .. } => "observe_page",
        #[cfg(feature = "perception")]
        CrawlStep::ObserveFullPage { .. } => "observe_full_page",
        #[cfg(feature = "perception")]
        CrawlStep::ClickNode { .. } => "click_node",
        #[cfg(feature = "perception")]
        CrawlStep::FillNode { .. } => "fill_node",
        #[cfg(feature = "perception")]
        CrawlStep::SelectNode { .. } => "select_node",
    }
}

#[cfg(feature = "perception")]
fn shared_perception_engine(
    model_dir: Option<&std::path::Path>,
) -> Result<Arc<dyn crate::perception::PerceptionBackend>> {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::OnceLock;

    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Arc<dyn crate::perception::PerceptionBackend>>>> =
        OnceLock::new();

    let resolved_dir = match model_dir {
        Some(p) => p.to_path_buf(),
        None => crate::perception::default_model_dir().ok_or_else(|| {
            anyhow!(
                "Perception model directory not found. Set ANTHOBROWSE_MODEL_DIR or pass model_dir (or place files in ~/.anthobrowse/models)."
            )
        })?,
    };

    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(existing) = guard.get(&resolved_dir) {
            return Ok(Arc::clone(existing));
        }
    }

    let cfg = crate::perception::PerceptionConfig {
        model_dir: resolved_dir.clone(),
        ..Default::default()
    };
    let loaded: Arc<dyn crate::perception::PerceptionBackend> =
        Arc::new(crate::perception::PerceptionEngine::load(&cfg)?);
    if let Ok(mut guard) = cache.lock() {
        guard.insert(resolved_dir, Arc::clone(&loaded));
    }
    Ok(loaded)
}

const DETECT_BLOCK_JS: &str = r#"(() => {
  const title = (document.title || '').trim();
  const hasBlockTitle = title === 'Just a moment...'
    || title === 'Attention Required! | Cloudflare'
    || title.includes('Cloudflare')
    || title.includes('Access Denied')
    || title.includes('Access to this page has been denied')
    || title.includes('Human Verification')
    || title.includes('Verify you are human');
  // Fast exit without reading body text on populated normal pages
  if (!hasBlockTitle && document.getElementsByTagName('*').length >= 250) {
    return null;
  }
  const bodyHead = document.body ? (document.body.textContent || '').slice(0, 1500) : '';
  if (
    title === 'Just a moment...'
    || title === 'Attention Required! | Cloudflare'
    || !!document.querySelector('#challenge-running, #cf-challenge-running, #challenge-stage, .cf-turnstile, iframe[src*="challenges.cloudflare.com"], form#challenge-form')
    || (title.includes('Cloudflare') && !!document.querySelector('script[src*="/cdn-cgi/challenge-platform"]'))
  ) return 'cloudflare';
  if (
    !!document.querySelector('iframe[src*="captcha-delivery.com"], iframe[src*="geo.captcha-delivery.com"], #dd_captcha')
    || (typeof window.ddjskey !== 'undefined' && bodyHead.length < 1500 && !!document.querySelector('iframe[src*="datadome"]'))
  ) return 'datadome';
  if (
    !!document.querySelector('#px-captcha, iframe[src*="perimeterx"], script[src*="px-cloud.net"]')
    && (title.includes('Access to this page has been denied') || bodyHead.includes('before we continue') || bodyHead.length < 1500)
  ) return 'perimeterx';
  if (
    !!document.querySelector('iframe[src*="_Incapsula_Resource"]')
    || bodyHead.includes('Incapsula incident ID')
  ) return 'imperva';
  if (
    title.includes('Access Denied')
    && (bodyHead.includes("don't have permission to access") || bodyHead.includes('errors.edgesuite.net') || bodyHead.includes('Reference #'))
  ) return 'akamai';
  if (
    !!document.querySelector('#challenge-container, script[src*="awswaf.com"]')
    && (title.includes('Human Verification') || bodyHead.includes('verify that you are human') || bodyHead.length < 1200)
  ) return 'aws_waf';
  if (
    (title.includes('Access Denied') || title.includes('Verify you are human') || bodyHead.includes('Verify you are human'))
    && bodyHead.length < 1200
  ) return 'waf_block';
  return null;
})()"#;

fn build_blocked_urls(
    block_images: bool,
    block_video: bool,
    block_fonts: bool,
    block_trackers: bool,
    extra: &[String],
) -> Vec<String> {
    let mut urls = Vec::new();
    if block_images {
        urls.extend(BLOCKED_IMAGE_PATTERNS.iter().map(|s| (*s).to_string()));
    }
    if block_video {
        urls.extend(BLOCKED_VIDEO_PATTERNS.iter().map(|s| (*s).to_string()));
    }
    if block_fonts {
        urls.extend(BLOCKED_FONT_PATTERNS.iter().map(|s| (*s).to_string()));
    }
    if block_trackers {
        urls.extend(BLOCKED_TRACKER_PATTERNS.iter().map(|s| (*s).to_string()));
    }
    urls.extend(extra.iter().cloned());
    urls
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshot_defaults_to_jpeg_82() {
        let opts = ScreenshotOptions::default();
        assert!(matches!(opts.format, ImageFormat::Jpeg(82)));

        let step: CrawlStep = serde_json::from_str(r#"{"action":"capture_screenshot"}"#).unwrap();
        match step {
            CrawlStep::CaptureScreenshot {
                format, quality, ..
            } => {
                assert_eq!(format, "jpeg");
                assert_eq!(quality, 82);
            }
            other => panic!("unexpected step: {other:?}"),
        }
    }

    #[test]
    fn encode_crop_and_stitch_support_jpeg_and_png() {
        let mut rgba = Vec::with_capacity(8 * 6 * 4);
        for y in 0..6u8 {
            for x in 0..8u8 {
                rgba.extend_from_slice(&[x * 30, y * 40, 128, 255]);
            }
        }
        let tile_png = encode_image_bytes(&rgba, 8, 6, ImageFormat::Png).unwrap();
        assert_eq!(&tile_png[0..8], b"\x89PNG\r\n\x1a\n");

        let cropped_jpeg =
            crop_image_buffer(&tile_png, 2, 1, 4, 3, ImageFormat::Jpeg(85), None).unwrap();
        assert_eq!(&cropped_jpeg[0..3], &[0xFF, 0xD8, 0xFF]);

        let stitched_jpeg = stitch_image_tiles(
            &[(tile_png.clone(), 0), (tile_png.clone(), 2)],
            ImageFormat::Jpeg(82),
            None,
        )
        .unwrap();
        assert_eq!(&stitched_jpeg[0..3], &[0xFF, 0xD8, 0xFF]);

        // Also test stitching & cropping from JPEG intermediate tiles (no PNG step)
        let mut rgb = Vec::with_capacity(8 * 6 * 3);
        for y in 0..6u8 {
            for x in 0..8u8 {
                rgb.extend_from_slice(&[x * 30, y * 40, 128]);
            }
        }
        let tile_jpg = encode_image_bytes(&rgb, 8, 6, ImageFormat::Jpeg(92)).unwrap();
        let cropped_from_jpg =
            crop_image_buffer(&tile_jpg, 2, 1, 4, 3, ImageFormat::Jpeg(82), None).unwrap();
        assert_eq!(&cropped_from_jpg[0..3], &[0xFF, 0xD8, 0xFF]);

        let stitched_from_jpg = stitch_image_tiles(
            &[(tile_jpg.clone(), 0), (tile_jpg, 2)],
            ImageFormat::Jpeg(82),
            Some(4),
        )
        .unwrap();
        assert_eq!(&stitched_from_jpg[0..3], &[0xFF, 0xD8, 0xFF]);

        let scaled_png = downscale_image_buffer(&tile_png, 4, ImageFormat::Png).unwrap();
        let dec = png::Decoder::new(std::io::Cursor::new(&scaled_png));
        let reader = dec.read_info().unwrap();
        assert_eq!((reader.info().width, reader.info().height), (4, 3));

        // Non-smaller output_width keeps native width (does not upscale)
        let unscaled_png = downscale_image_buffer(&tile_png, 16, ImageFormat::Png).unwrap();
        let dec2 = png::Decoder::new(std::io::Cursor::new(&unscaled_png));
        let reader2 = dec2.read_info().unwrap();
        assert_eq!((reader2.info().width, reader2.info().height), (8, 6));
    }
}
