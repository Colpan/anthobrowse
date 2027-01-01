use crate::cache::{
    match_synthetic_stub, CacheLookup, InFlightGuard, SharedAssetCache, StubPolicy,
};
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
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Notify, OwnedSemaphorePermit};
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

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
    /// Block/stub pure analytics & session-replay beacons (GA `/collect`, Hotjar, FullStory,
    /// Clarity, Segment, Sentry, Datadog, DoubleClick, etc.) while keeping `googletagmanager.com/gtm.js`
    /// allowed so GTM-injected promos/modals continue to render. Default `false`.
    pub block_analytics_keep_gtm: bool,
    /// Block/stub social media pixels/embeds (Facebook, TikTok, Instagram, Twitter, LinkedIn,
    /// YouTube/Vimeo) and heavy chat/3D-tour/map SDKs (Intercom, Drift, Zendesk, Matterport, Mapbox). Default `false`.
    pub block_social_and_widgets: bool,
    /// Fulfill blocked/unwanted requests (including extensionless CDN `Image` requests when
    /// `block_media_during_crawl` is `true`) with instant synthetic `200 OK` stubs (1x1 GIF / empty JS / `{}`)
    /// via CDP `Fetch` instead of hard-failing with `ERR_BLOCKED_BY_CLIENT`. Default `false`.
    pub stub_blocked_resources: bool,
    /// Serve & populate the engine's gzip-compressed cross-session [`SharedAssetCache`] for static
    /// `Script`, `Stylesheet`, and `Font` GET responses (bypassing Chrome's per-context HTTP cache
    /// partitioning across domains and worker recycles). Default `false`.
    pub use_shared_cache: bool,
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
    /// Block navigations, redirects, and browser subresource requests to loopback (`localhost`, `127.0.0.0/8`),
    /// RFC1918 private LANs, link-local / cloud metadata (`169.254.169.254`), and internal hostnames.
    /// Enabled automatically by [`crate::decision::InvestigationOptions`] unless `allow_private_network` is set.
    pub block_private_network: bool,
    /// Optional initial viewport width in CSS pixels (`None` uses `StealthProfile::viewport_width`, default `1920`).
    pub viewport_width: Option<u32>,
    /// Optional extra HTTP headers (`Authorization`, `X-Api-Key`, etc.) injected via CDP
    /// `Network.setExtraHTTPHeaders` on browser sessions.
    pub extra_headers: std::collections::BTreeMap<String, String>,
    /// Optional cookies injected via CDP `Network.setCookies` before navigation (HTTP → Browser handoff).
    pub initial_cookies: Vec<SessionCookie>,
}

/// Serializable browser/HTTP cookie for two-way Browser ↔ HTTP session handoff.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SessionCookie {
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub domain: String,
    #[serde(default = "default_cookie_path")]
    pub path: String,
    #[serde(default)]
    pub secure: bool,
    #[serde(default)]
    pub http_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same_site: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<f64>,
}

fn default_cookie_path() -> String {
    "/".to_string()
}

/// Exported browser session state (full cookies including `HttpOnly`, matching `User-Agent`,
/// and any extra headers) ready for handoff to plain HTTP (`--http-first` or external clients).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SessionHandoff {
    #[serde(default)]
    pub cookies: Vec<SessionCookie>,
    /// Convenience `Cookie` header string (`name=value; ...`) for the exported cookies.
    #[serde(default)]
    pub cookie_header: String,
    #[serde(default)]
    pub user_agent: String,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub extra_headers: std::collections::BTreeMap<String, String>,
}

impl SessionHandoff {
    /// Builds a domain- and path-matched `Cookie` header value for `url`, respecting the `Secure` flag.
    pub fn cookie_header_for_url(&self, url: &str) -> Option<String> {
        let is_https = url.starts_with("https://");
        let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
        let (authority, raw_path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, "/"),
        };
        let path = raw_path.split(['?', '#']).next().unwrap_or("/");
        let host_port = authority.rsplit('@').next().unwrap_or(authority);
        let host = host_port
            .split(':')
            .next()
            .unwrap_or(host_port)
            .to_ascii_lowercase();

        let mut pairs: Vec<String> = Vec::new();
        for c in &self.cookies {
            if c.name.is_empty() {
                continue;
            }
            if c.secure && !is_https {
                continue;
            }
            let cdom = c.domain.trim_start_matches('.').to_ascii_lowercase();
            let domain_ok = cdom.is_empty()
                || host == cdom
                || (host.len() > cdom.len()
                    && host.ends_with(&cdom)
                    && host.as_bytes()[host.len() - cdom.len() - 1] == b'.');
            if !domain_ok {
                continue;
            }
            let cpath = if c.path.is_empty() {
                "/"
            } else {
                c.path.as_str()
            };
            if !path.starts_with(cpath) {
                continue;
            }
            pairs.push(format!("{}={}", c.name, c.value));
        }
        (!pairs.is_empty()).then(|| pairs.join("; "))
    }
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
            block_analytics_keep_gtm: false,
            block_social_and_widgets: false,
            stub_blocked_resources: false,
            use_shared_cache: false,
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
            block_private_network: false,
            viewport_width: None,
            extra_headers: std::collections::BTreeMap::new(),
            initial_cookies: Vec::new(),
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
    /// Render a successful HTTP GET already fetched by the trusted caller.
    GotoDocument {
        url: String,
        headers: Vec<(String, String)>,
        body_base64: String,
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
    /// Flush pending deferred `setTimeout` callbacks up to `max_delay_ms` (e.g. 5–30s promo
    /// popovers) in chronological order and wait for any resulting DOM/network activity to settle.
    FlushTimers {
        #[serde(default = "default_flush_deferred_timers_ms")]
        max_delay_ms: u64,
        #[serde(default = "default_flush_settle_ms")]
        settle_ms: u64,
    },
    /// Safely click up to `max_clicks` unbacked collapsed disclosures (tabs/accordions whose panel
    /// is missing or empty in the DOM) and in-page reveal/load-more buttons, settling after each.
    ExpandDisclosures {
        #[serde(default = "default_expand_clicks")]
        max_clicks: usize,
    },
    /// Detect and dismiss/accept cookie-consent banners (OneTrust, Cookiebot, CookieYes, Didomi,
    /// Osano, Usercentrics, or generic consent dialogs) without opening preferences/settings panels.
    DismissCookies,
}

fn default_wait_ms() -> u64 {
    5000
}
fn default_flush_deferred_timers_ms() -> u64 {
    30_000
}
fn default_flush_settle_ms() -> u64 {
    2_000
}
fn default_expand_clicks() -> usize {
    5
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
        }
    }
}

/// Controls how `force_dynamic_load` triggers scroll-gated, CSS-animated, deferred-timer, and network-deferred content at 0 FPS.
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
    /// Flush pending deferred `setTimeout` callbacks up to this delay (default `30_000` ms) after
    /// initial load & scroll sweep so 5–30s promo popovers/modals render without sleeping. Set `0` to disable.
    #[serde(default = "default_flush_deferred_timers_ms")]
    pub flush_deferred_timers_ms: u64,
    /// Detect and dismiss/accept cookie-consent banners before expanding disclosures (default `true`).
    #[serde(default = "default_true_dl")]
    pub dismiss_cookies: bool,
    /// Opt-in: safely click up to `N` unbacked collapsed disclosures (tabs/accordions whose panel
    /// is missing or empty) and non-navigating in-page reveal/load-more buttons (default `0` = disabled).
    #[serde(default)]
    pub max_expand_clicks: usize,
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
            flush_deferred_timers_ms: default_flush_deferred_timers_ms(),
            dismiss_cookies: true,
            max_expand_clicks: 0,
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
    #[serde(default)]
    pub cache_hits: u64,
    #[serde(default)]
    pub cache_bytes_saved: u64,
    #[serde(default)]
    pub stubbed_requests: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bytes_by_type: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub top_hosts_by_bytes: Vec<(String, u64)>,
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
    /// True when this crawl automatically escalated to the configured fallback proxy (either via
    /// retry after a 403/429/WAF block or via per-domain escalation memory).
    #[serde(default)]
    pub proxy_escalated: bool,
    /// True when `--http-first` / `http_first: true` satisfied this request from plain HTTP static
    /// HTML without launching a browser tab.
    #[serde(default)]
    pub http_first_hit: bool,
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
    block_private_network: bool,
    viewport_width: u32,
    viewport_height: u32,
    net_tracker: Arc<SessionNetworkTracker>,
    asset_cache: Option<Arc<SharedAssetCache>>,
    use_shared_cache: bool,
    use_fetch_stub: bool,
    stub_policy: Arc<Mutex<StubPolicy>>,
    fetch_task: Option<tokio::task::JoinHandle<()>>,
    _proxy_bridge: Option<Arc<LocalProxyBridge>>,
    proxy_stats_baseline: Option<ProxyStatsSnapshot>,
    _context_guard: Option<Arc<CachedContextGuard>>,
    _worker_permit: Option<OwnedSemaphorePermit>,
    slot_available: Option<Arc<Notify>>,
    context_key: Option<String>,
    context_reused: bool,
    dispose_context_on_close: bool,
    user_agent: String,
    extra_headers: std::collections::BTreeMap<String, String>,
    blocked_by: Mutex<Option<String>>,
    visible_snapshots: Mutex<Vec<VisiblePageExtraction>>,
    paintless_ticks: AtomicU64,
    painted_frames: AtomicU64,
    closed: bool,
}

/// A pre-created, isolated `BrowserContext` + `about:blank` tab with CDP domains enabled and
/// default stealth shims already injected, ready for instant checkout.
pub(crate) struct WarmTab {
    pub(crate) browser_context_id: String,
    pub(crate) target_id: String,
    pub(crate) session_id: String,
    pub(crate) viewport_width: u32,
    pub(crate) viewport_height: u32,
    pub(crate) user_agent: String,
}

impl CrawlSession {
    /// Pre-warms an isolated `BrowserContext` + `about:blank` tab (CDP domains enabled + stealth
    /// injected) in the background so the next default crawl skips tab creation & stealth setup.
    pub(crate) async fn prewarm_tab(worker: &Arc<ShellWorker>) -> Result<WarmTab> {
        let profile = StealthProfile::default_for_version(&worker.chrome_version);
        let ctx_res = worker
            .cdp
            .call(
                "Target.createBrowserContext",
                json!({ "disposeOnDetach": true }),
                None,
            )
            .await?;
        let browser_context_id = ctx_res
            .get("browserContextId")
            .and_then(|s| s.as_str())
            .ok_or_else(|| anyhow!("Missing browserContextId: {ctx_res}"))?
            .to_string();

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

        let dl_params = json!({
            "behavior": "deny",
            "browserContextId": browser_context_id,
        });
        let page_fut = worker.cdp.call("Page.enable", json!({}), Some(&session_id));
        let runtime_fut = worker
            .cdp
            .call("Runtime.enable", json!({}), Some(&session_id));
        let net_fut = worker
            .cdp
            .call("Network.enable", json!({}), Some(&session_id));
        let dl_fut = async {
            if worker
                .cdp
                .call("Browser.setDownloadBehavior", dl_params, None)
                .await
                .is_err()
            {
                let _ = worker
                    .cdp
                    .call(
                        "Page.setDownloadBehavior",
                        json!({ "behavior": "deny" }),
                        Some(&session_id),
                    )
                    .await;
            }
        };
        let headless_fut = async {
            if worker.is_begin_frame_controlled {
                worker
                    .cdp
                    .call("HeadlessExperimental.enable", json!({}), Some(&session_id))
                    .await
                    .map(|_| ())
            } else {
                Ok(())
            }
        };
        let (page_res, runtime_res, net_res, (), headless_res) =
            tokio::join!(page_fut, runtime_fut, net_fut, dl_fut, headless_fut);
        page_res?;
        runtime_res?;
        net_res?;
        headless_res?;

        apply_stealth_to_session(&worker.cdp, &session_id, &profile).await?;

        Ok(WarmTab {
            browser_context_id,
            target_id,
            session_id,
            viewport_width: profile.viewport_width,
            viewport_height: profile.viewport_height,
            user_agent: profile.user_agent(),
        })
    }

    /// Checks out a pre-warmed tab and installs only request-specific observers, URL blocks, and
    /// Fetch interception in a single parallel wave.
    pub(crate) async fn attach_warm_tab(
        worker: Arc<ShellWorker>,
        warm: WarmTab,
        opts: SessionOptions,
        worker_permit: Option<OwnedSemaphorePermit>,
        slot_available: Option<Arc<Notify>>,
        asset_cache: Option<Arc<SharedAssetCache>>,
    ) -> Result<Self> {
        let net_tracker = worker
            .cdp
            .register_network_tracker(&warm.session_id, opts.capture_url_patterns);
        net_tracker.set_main_frame_id(&warm.target_id);

        let use_fetch_stub = opts.stub_blocked_resources
            || opts.block_analytics_keep_gtm
            || opts.block_social_and_widgets;
        let stub_policy = Arc::new(Mutex::new(StubPolicy {
            stub_images: use_fetch_stub && opts.block_media_during_crawl,
            stub_video: use_fetch_stub && opts.block_video,
            stub_fonts: use_fetch_stub && opts.block_fonts,
            block_analytics_keep_gtm: opts.block_analytics_keep_gtm,
            block_social_and_widgets: opts.block_social_and_widgets,
            block_trackers: use_fetch_stub && opts.block_trackers,
            extra_blocked_urls: if use_fetch_stub {
                opts.extra_blocked_urls.clone()
            } else {
                Vec::new()
            },
        }));

        let initial_blocked = if use_fetch_stub {
            build_blocked_urls(false, false, false, false, opts.block_private_network, &[])
        } else {
            build_blocked_urls(
                opts.block_media_during_crawl,
                opts.block_video,
                opts.block_fonts,
                opts.block_trackers,
                opts.block_private_network,
                &opts.extra_blocked_urls,
            )
        };

        let observers_fut = install_runtime_observers(
            &worker.cdp,
            &warm.session_id,
            opts.dom_settle_ms > 0,
            opts.accelerate_timers,
        );
        let block_fut = async {
            if !initial_blocked.is_empty() {
                worker
                    .cdp
                    .call(
                        "Network.setBlockedURLs",
                        json!({ "urls": initial_blocked }),
                        Some(&warm.session_id),
                    )
                    .await
                    .map(|_| ())
            } else {
                Ok(())
            }
        };
        let (observers_res, block_res) = tokio::join!(observers_fut, block_fut);
        observers_res?;
        block_res?;

        let cache_active = opts.use_shared_cache && asset_cache.is_some();
        let fetch_task = if cache_active || use_fetch_stub {
            let (tx, rx) = mpsc::unbounded_channel();
            net_tracker.set_fetch_pause_sender(tx);
            Some(spawn_fetch_interceptor(
                worker.cdp.clone(),
                warm.session_id.clone(),
                net_tracker.clone(),
                if cache_active {
                    asset_cache.clone()
                } else {
                    None
                },
                stub_policy.clone(),
                rx,
            ))
        } else {
            None
        };

        let sess = Self {
            worker,
            browser_context_id: warm.browser_context_id,
            target_id: warm.target_id,
            session_id: warm.session_id,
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
            block_private_network: opts.block_private_network,
            viewport_width: warm.viewport_width,
            viewport_height: warm.viewport_height,
            net_tracker,
            asset_cache,
            use_shared_cache: opts.use_shared_cache,
            use_fetch_stub,
            stub_policy,
            fetch_task,
            _proxy_bridge: None,
            proxy_stats_baseline: None,
            _context_guard: None,
            _worker_permit: worker_permit,
            slot_available,
            context_key: opts.context_key,
            context_reused: false,
            dispose_context_on_close: true,
            user_agent: warm.user_agent,
            extra_headers: opts.extra_headers.clone(),
            blocked_by: Mutex::new(None),
            visible_snapshots: Mutex::new(Vec::new()),
            paintless_ticks: AtomicU64::new(0),
            painted_frames: AtomicU64::new(0),
            closed: false,
        };
        apply_session_headers_and_cookies(
            &sess.worker.cdp,
            &sess.session_id,
            &opts.extra_headers,
            &opts.initial_cookies,
        )
        .await?;
        if cache_active || use_fetch_stub {
            sess.sync_fetch_interception(false, true).await?;
        }
        Ok(sess)
    }

    pub(crate) async fn create_context_and_tab(
        worker: Arc<ShellWorker>,
        opts: SessionOptions,
        dispose_context_on_close: bool,
        worker_permit: Option<OwnedSemaphorePermit>,
        slot_available: Option<Arc<Notify>>,
        asset_cache: Option<Arc<SharedAssetCache>>,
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
            asset_cache,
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
        asset_cache: Option<Arc<SharedAssetCache>>,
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
        // In Chromium CDP, the top-level page's main frameId equals its targetId; seeding it
        // immediately guarantees subframe Document stubbing never races `Page.navigate`.
        net_tracker.set_main_frame_id(&target_id);

        // Wave 1: enable CDP domains, deny downloads, and clear cookies (if reused) concurrently.
        let mut dl_params = json!({ "behavior": "deny" });
        if !browser_context_id.is_empty() {
            dl_params["browserContextId"] = Value::String(browser_context_id.clone());
        }
        let page_fut = worker.cdp.call("Page.enable", json!({}), Some(&session_id));
        let runtime_fut = worker
            .cdp
            .call("Runtime.enable", json!({}), Some(&session_id));
        let net_fut = worker
            .cdp
            .call("Network.enable", json!({}), Some(&session_id));
        let dl_fut = async {
            if worker
                .cdp
                .call("Browser.setDownloadBehavior", dl_params, None)
                .await
                .is_err()
            {
                let _ = worker
                    .cdp
                    .call(
                        "Page.setDownloadBehavior",
                        json!({ "behavior": "deny" }),
                        Some(&session_id),
                    )
                    .await;
            }
        };
        let cookie_fut = async {
            if context_reused && opts.clear_cookies_on_reuse {
                let _ = worker
                    .cdp
                    .call("Network.clearBrowserCookies", json!({}), Some(&session_id))
                    .await;
            }
        };
        let headless_fut = async {
            if worker.is_begin_frame_controlled {
                worker
                    .cdp
                    .call("HeadlessExperimental.enable", json!({}), Some(&session_id))
                    .await
                    .map(|_| ())
            } else {
                Ok(())
            }
        };
        let (page_res, runtime_res, net_res, (), (), headless_res) = tokio::join!(
            page_fut,
            runtime_fut,
            net_fut,
            dl_fut,
            cookie_fut,
            headless_fut
        );
        page_res?;
        runtime_res?;
        net_res?;
        headless_res?;

        let use_fetch_stub = opts.stub_blocked_resources
            || opts.block_analytics_keep_gtm
            || opts.block_social_and_widgets;
        let stub_policy = Arc::new(Mutex::new(StubPolicy {
            stub_images: use_fetch_stub && opts.block_media_during_crawl,
            stub_video: use_fetch_stub && opts.block_video,
            stub_fonts: use_fetch_stub && opts.block_fonts,
            block_analytics_keep_gtm: opts.block_analytics_keep_gtm,
            block_social_and_widgets: opts.block_social_and_widgets,
            block_trackers: use_fetch_stub && opts.block_trackers,
            extra_blocked_urls: if use_fetch_stub {
                opts.extra_blocked_urls.clone()
            } else {
                Vec::new()
            },
        }));

        // When synthetic stubbing is active, keep only security/SSRF blocks in
        // `Network.setBlockedURLs` so Chrome delivers blocked subresources to `Fetch.requestPaused`
        // where we can answer with instant `200 OK` stubs instead of `ERR_BLOCKED_BY_CLIENT`.
        let initial_blocked = if use_fetch_stub {
            build_blocked_urls(false, false, false, false, opts.block_private_network, &[])
        } else {
            build_blocked_urls(
                opts.block_media_during_crawl,
                opts.block_video,
                opts.block_fonts,
                opts.block_trackers,
                opts.block_private_network,
                &opts.extra_blocked_urls,
            )
        };

        // Wave 2: apply stealth shims, runtime observers, and URL blocks concurrently.
        let stealth_fut = apply_stealth_to_session(&worker.cdp, &session_id, &profile);
        let observers_fut = install_runtime_observers(
            &worker.cdp,
            &session_id,
            opts.dom_settle_ms > 0,
            opts.accelerate_timers,
        );
        let block_fut = async {
            if !initial_blocked.is_empty() {
                worker
                    .cdp
                    .call(
                        "Network.setBlockedURLs",
                        json!({ "urls": initial_blocked }),
                        Some(&session_id),
                    )
                    .await
                    .map(|_| ())
            } else {
                Ok(())
            }
        };
        let (stealth_res, observers_res, block_res) =
            tokio::join!(stealth_fut, observers_fut, block_fut);
        stealth_res?;
        observers_res?;
        block_res?;

        let cache_active = opts.use_shared_cache && asset_cache.is_some();
        let fetch_task = if cache_active || use_fetch_stub {
            let (tx, rx) = mpsc::unbounded_channel();
            net_tracker.set_fetch_pause_sender(tx);
            Some(spawn_fetch_interceptor(
                worker.cdp.clone(),
                session_id.clone(),
                net_tracker.clone(),
                if cache_active {
                    asset_cache.clone()
                } else {
                    None
                },
                stub_policy.clone(),
                rx,
            ))
        } else {
            None
        };

        let proxy_stats_baseline = proxy_bridge.as_ref().map(|b| b.stats());

        let sess = Self {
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
            block_private_network: opts.block_private_network,
            viewport_width: profile.viewport_width,
            viewport_height: profile.viewport_height,
            net_tracker,
            asset_cache,
            use_shared_cache: opts.use_shared_cache,
            use_fetch_stub,
            stub_policy,
            fetch_task,
            _proxy_bridge: proxy_bridge,
            proxy_stats_baseline,
            _context_guard: None,
            _worker_permit: worker_permit,
            slot_available,
            context_key: opts.context_key,
            context_reused,
            dispose_context_on_close,
            user_agent: profile.user_agent(),
            extra_headers: opts.extra_headers.clone(),
            blocked_by: Mutex::new(None),
            visible_snapshots: Mutex::new(Vec::new()),
            paintless_ticks: AtomicU64::new(0),
            painted_frames: AtomicU64::new(0),
            closed: false,
        };
        apply_session_headers_and_cookies(
            &sess.worker.cdp,
            &sess.session_id,
            &opts.extra_headers,
            &opts.initial_cookies,
        )
        .await?;
        if cache_active || use_fetch_stub {
            sess.sync_fetch_interception(false, true).await?;
        }
        Ok(sess)
    }

    /// Exports all cookies in this session's `BrowserContext` (including `HttpOnly` and `Secure`
    /// cookies via CDP `Network.getCookies`), plus the matching stealth `User-Agent` and any
    /// configured extra headers, ready for handoff to `--http-first` or external HTTP clients.
    pub async fn export_session_handoff(&self, url: Option<&str>) -> Result<SessionHandoff> {
        let params = match url {
            Some(u) if !u.is_empty() => json!({ "urls": [u] }),
            _ => json!({}),
        };
        let res = self
            .worker
            .cdp
            .call("Network.getCookies", params, Some(&self.session_id))
            .await?;
        let mut cookies = Vec::new();
        if let Some(arr) = res.get("cookies").and_then(Value::as_array) {
            for item in arr {
                let Some(name) = item.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let value = item.get("value").and_then(Value::as_str).unwrap_or("");
                let domain = item.get("domain").and_then(Value::as_str).unwrap_or("");
                let path = item.get("path").and_then(Value::as_str).unwrap_or("/");
                let secure = item.get("secure").and_then(Value::as_bool).unwrap_or(false);
                let http_only = item
                    .get("httpOnly")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let same_site = item
                    .get("sameSite")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let expires = item
                    .get("expires")
                    .and_then(Value::as_f64)
                    .filter(|&e| e > 0.0);
                cookies.push(SessionCookie {
                    name: name.to_string(),
                    value: value.to_string(),
                    domain: domain.to_string(),
                    path: path.to_string(),
                    secure,
                    http_only,
                    same_site,
                    expires,
                });
            }
        }
        let cookie_header = cookies
            .iter()
            .map(|c| format!("{}={}", c.name, c.value))
            .collect::<Vec<_>>()
            .join("; ");
        Ok(SessionHandoff {
            cookies,
            cookie_header,
            user_agent: self.user_agent.clone(),
            extra_headers: self.extra_headers.clone(),
        })
    }

    async fn sync_fetch_interception(
        &self,
        include_document: bool,
        allow_image_stub: bool,
    ) -> Result<()> {
        let (stub_any, has_url_rules, stub_images, stub_video, stub_fonts) = {
            let mut g = self
                .stub_policy
                .lock()
                .map_err(|_| anyhow!("StubPolicy lock poisoned"))?;
            g.stub_images = allow_image_stub && self.use_fetch_stub && self.media_blocked;
            let has_url_rules = g.block_analytics_keep_gtm
                || g.block_social_and_widgets
                || g.block_trackers
                || !g.extra_blocked_urls.is_empty();
            (
                g.any_active(),
                has_url_rules,
                g.stub_images,
                g.stub_video,
                g.stub_fonts,
            )
        };
        let cache_active = self.use_shared_cache && self.asset_cache.is_some();

        let mut patterns: Vec<Value> = Vec::new();
        if include_document || (stub_any && has_url_rules) {
            patterns.push(json!({
                "resourceType": "Document",
                "requestStage": "Request"
            }));
        }

        if cache_active {
            for rtype in ["Script", "Stylesheet", "Font"] {
                patterns.push(json!({ "resourceType": rtype, "requestStage": "Request" }));
            }
        }

        if stub_any {
            let req_types: Vec<&str> = if has_url_rules {
                vec![
                    "Script",
                    "Stylesheet",
                    "Font",
                    "Image",
                    "Media",
                    "XHR",
                    "Fetch",
                    "Ping",
                    "Other",
                ]
            } else {
                let mut v = Vec::new();
                if stub_images {
                    v.push("Image");
                }
                if stub_video {
                    v.push("Media");
                }
                if stub_fonts {
                    v.push("Font");
                }
                v
            };
            for rtype in req_types {
                if cache_active && matches!(rtype, "Script" | "Stylesheet" | "Font") {
                    continue;
                }
                patterns.push(json!({ "resourceType": rtype, "requestStage": "Request" }));
            }
        }

        let sid = Some(self.session_id.as_str());
        if patterns.is_empty() {
            self.worker
                .cdp
                .call("Fetch.disable", json!({}), sid)
                .await?;
        } else {
            self.worker
                .cdp
                .call("Fetch.enable", json!({ "patterns": patterns }), sid)
                .await?;
        }
        Ok(())
    }

    pub(crate) fn attach_context_guard(&mut self, guard: Arc<CachedContextGuard>) {
        self._context_guard = Some(guard);
    }

    /// Local HTTP CONNECT bridge URL (`http://127.0.0.1:<port>`) when an upstream HTTP or SOCKS5
    /// proxy is attached to this session.
    pub fn local_proxy_url(&self) -> Option<String> {
        self._proxy_bridge
            .as_ref()
            .map(|b| b.browser_context_proxy_arg())
    }

    /// MIME type reported on the latest main-frame `Document` HTTP response (e.g. `"application/pdf"`).
    pub fn main_mime_type(&self) -> Option<String> {
        self.net_tracker.main_mime_type()
    }

    /// True when the latest main-frame HTTP response had `Content-Type: application/pdf`.
    pub fn is_current_document_pdf(&self) -> bool {
        self.net_tracker.main_mime_type().is_some_and(|m| {
            m.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("application/pdf")
        })
    }

    pub fn telemetry(&self) -> SessionTelemetry {
        let (network_requests, network_encoded_bytes, main_status_code, final_url) =
            self.net_tracker.summary();
        let (bytes_by_type, top_hosts_by_bytes, cache_hits, cache_bytes_saved, stubbed_requests) =
            self.net_tracker.bandwidth_breakdown();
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
            cache_hits,
            cache_bytes_saved,
            stubbed_requests,
            bytes_by_type,
            top_hosts_by_bytes,
            proxy_connect_ms,
            proxy_errors,
            proxy_last_error,
            context_reused: self.context_reused,
            context_key: self.context_key.clone(),
            blocked_by,
            proxy_escalated: false,
            http_first_hit: false,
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

    /// Render a successful HTTP GET already fetched by the trusted caller without requesting
    /// the main document a second time. Subresources, iframes, cookies, and CSP still run through Chrome.
    pub async fn goto_document(
        &self,
        url: &str,
        headers: &[(String, String)],
        body_base64: &str,
    ) -> Result<()> {
        self.navigate_ready(url, None, None, Some((headers, body_base64)))
            .await
    }

    async fn fulfill_document(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &str,
        navigation: impl std::future::Future<Output = Result<Value>>,
    ) -> Result<Value> {
        anyhow::ensure!(
            url.starts_with("https://") || url.starts_with("http://"),
            "Expected HTTP(S) document"
        );
        let cdp = &self.worker.cdp;
        let sid = Some(self.session_id.as_str());
        let tree = cdp.call("Page.getFrameTree", json!({}), sid).await?;
        let frame = tree
            .pointer("/frameTree/frame/id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("Missing top-level frame id"))?;
        let paused = self.net_tracker.expect_document()?;
        let result = async {
            self.sync_fetch_interception(true, true).await?;
            tokio::pin!(navigation);
            let event = tokio::select! {
                event = paused => event.map_err(|_| anyhow!("Document listener closed"))?,
                result = &mut navigation => {
                    result?;
                    anyhow::bail!("Navigation completed without intercepting document")
                }
                _ = tokio::time::sleep(Duration::from_millis(self.navigation_timeout_ms)) => {
                    anyhow::bail!("Timed out waiting for document request")
                }
            };
            let network_url = url.split('#').next().unwrap_or(url);
            let req_url = event["request"]["url"].as_str().unwrap_or("");
            let bare_origin = network_url
                .find("://")
                .map(|i| !network_url[i + 3..].contains('/'))
                .unwrap_or(false);
            let url_matches = req_url == network_url
                || (bare_origin && req_url.strip_suffix('/') == Some(network_url));
            anyhow::ensure!(
                event["frameId"] == frame
                    && event["resourceType"] == "Document"
                    && url_matches
                    && event["request"]["method"] == "GET",
                "Prefetched document did not match main-frame GET"
            );
            let response_headers: Vec<_> = headers
                .iter()
                .map(|(name, value)| json!({ "name": name, "value": value }))
                .collect();
            let response = json!({
                "requestId": event["requestId"],
                "responseCode": 200,
                "responseHeaders": response_headers,
                "body": body,
            });
            cdp.call("Fetch.fulfillRequest", response, sid).await?;
            navigation.await
        }
        .await;
        self.net_tracker.clear_document_listener();
        // Releases any subsequent document requests (e.g. iframes) normally while preserving
        // any active shared-cache or synthetic-stubbing Fetch patterns.
        let disabled = self.sync_fetch_interception(false, true).await;
        let nav = result?;
        disabled?;
        Ok(nav)
    }

    /// Navigates to `url` at 0 FPS (or `HeadedChrome`). Respects configured `navigation_timeout_ms`
    /// and `ready_timeout_ms`, returning early as soon as `ready_selector`, `ready_js_expr`, or DOM stabilization succeeds.
    pub async fn goto_ready(
        &self,
        url: &str,
        ready_js_expr: Option<&str>,
        ready_selector: Option<&str>,
    ) -> Result<()> {
        self.navigate_ready(url, ready_js_expr, ready_selector, None)
            .await
    }

    async fn navigate_ready(
        &self,
        url: &str,
        ready_js_expr: Option<&str>,
        ready_selector: Option<&str>,
        document: Option<(&[(String, String)], &str)>,
    ) -> Result<()> {
        let resolve_dns = self._proxy_bridge.is_none();
        crate::security::validate_navigation_url_async(
            url,
            !self.block_private_network,
            resolve_dns,
        )
        .await?;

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
        if let Ok(mut snaps) = self.visible_snapshots.lock() {
            snaps.clear();
        }
        let navigation = self.worker.cdp.call_timeout(
            "Page.navigate",
            json!({ "url": url }),
            Some(&self.session_id),
            Duration::from_millis(self.navigation_timeout_ms),
        );
        let nav_res = match document {
            Some((headers, body)) => self.fulfill_document(url, headers, body, navigation).await,
            None => navigation.await,
        };
        nav_done.store(true, Ordering::Relaxed);
        if let Some(t) = ticker {
            let _ = t.await;
        }
        let nav_val = nav_res?;
        if let Some(fid) = nav_val.get("frameId").and_then(|s| s.as_str()) {
            self.net_tracker.set_main_frame_id(fid);
        }
        if let Some(ref final_u) = self.net_tracker.final_url() {
            if let Err(err) = crate::security::validate_navigation_url_async(
                final_u,
                !self.block_private_network,
                resolve_dns,
            )
            .await
            {
                let _ = self
                    .worker
                    .cdp
                    .call_timeout(
                        "Page.navigate",
                        json!({ "url": "about:blank" }),
                        Some(&self.session_id),
                        Duration::from_secs(2),
                    )
                    .await;
                return Err(anyhow!("Navigation redirected to blocked URL: {err:#}"));
            }
        }
        if let Some(err_text) = nav_val.get("errorText").and_then(|s| s.as_str()) {
            if err_text != "net::ERR_ABORTED" && !self.is_current_document_pdf() {
                return Err(anyhow!("Navigation failed for {url}: {err_text}"));
            }
        }

        // Check HTTP status immediately (zero CDP JS eval unless status is suspicious)
        self.check_fast_fail_block(url, false).await?;

        // Direct PDF responses have no HTML DOM to stabilize; return immediately so callers can score raw PDF bytes.
        if self.is_current_document_pdf() && ready_selector.is_none() && ready_js_expr.is_none() {
            return Ok(());
        }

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
        let mut last_text_sig: Option<String> = None;
        let mut text_stable_since: Option<Instant> = None;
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
                        // A long-poll, a stream or a hung request never drains. Stop waiting on
                        // requests in flight once the page has been loaded for `fallback_after`
                        // and in that time no node was added or removed and no critical request
                        // started or finished.
                        if crit_inflight > 0
                            && dom_nodes >= 100
                            && since.elapsed() >= fallback_after
                            && crit_quiet >= fallback_after
                            && u128::from(dom_quiet_ms) >= fallback_after.as_millis()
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

                            // Cosmetic DOM churn (tickers, live chat, carousels) can keep
                            // `dom_quiet_ms` near 0 even when readable text is completely stable.
                            // Once loaded past `fallback_after` with >= 2s of critical network
                            // quiet, exit early if the visible text signature is unchanged for 1.5s.
                            if dom_nodes >= 100 && crit_quiet >= Duration::from_secs(2) {
                                if let Ok(sig_val) = self
                                    .evaluate(
                                        r#"(() => {
                                            const s = (document.body && document.body.innerText) ? document.body.innerText.trim() : '';
                                            let h = 2166136261 >>> 0;
                                            const step = Math.max(1, Math.floor(s.length / 2048));
                                            for (let i = 0; i < s.length; i += step) {
                                                h ^= s.charCodeAt(i);
                                                h = Math.imul(h, 16777619) >>> 0;
                                            }
                                            return s.length + ':' + h;
                                        })()"#,
                                    )
                                    .await
                                {
                                    if let Some(sig) = sig_val.as_str() {
                                        if last_text_sig.as_deref() == Some(sig) {
                                            if text_stable_since
                                                .is_some_and(|t| t.elapsed() >= Duration::from_millis(1500))
                                            {
                                                break;
                                            }
                                        } else {
                                            last_text_sig = Some(sig.to_string());
                                            text_stable_since = Some(Instant::now());
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        // A script moved the tab to another document: time its load afresh.
                        ready_complete_since = None;
                        last_text_sig = None;
                        text_stable_since = None;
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

    async fn extract_visible_raw(
        &self,
        opts: &VisibleExtractOptions,
    ) -> Result<VisiblePageExtraction> {
        let expr = build_visible_extract_js(opts);
        let raw = self.evaluate(&expr).await?;
        let mut parsed: VisiblePageExtraction =
            serde_json::from_value(raw).context("Failed parsing visible extraction output")?;
        if opts.include_cross_origin_iframes {
            let max_blocks = opts.max_blocks.max(1);
            let mut remaining = max_blocks.saturating_sub(parsed.main_blocks.len());
            if remaining > 0 {
                let xframes = self.extract_cross_origin_iframes(&expr, opts).await;
                for (frame_url, mut ext) in xframes {
                    parsed.stats.total_dom_elements = parsed
                        .stats
                        .total_dom_elements
                        .saturating_add(ext.stats.total_dom_elements);
                    parsed.stats.hidden_elements_skipped = parsed
                        .stats
                        .hidden_elements_skipped
                        .saturating_add(ext.stats.hidden_elements_skipped);
                    parsed.stats.occluded_elements_skipped = parsed
                        .stats
                        .occluded_elements_skipped
                        .saturating_add(ext.stats.occluded_elements_skipped);
                    for mut blk in ext.main_blocks.drain(..) {
                        if remaining == 0 {
                            break;
                        }
                        if blk.frame_url.is_none() {
                            blk.frame_url = Some(frame_url.clone());
                        }
                        parsed.main_blocks.push(blk);
                        remaining -= 1;
                    }
                    for ov in ext.overlays.drain(..) {
                        if parsed.overlays.len() >= 32 {
                            break;
                        }
                        parsed.overlays.push(ov);
                    }
                    if remaining == 0 {
                        break;
                    }
                }
                parsed.stats.main_blocks_count = parsed.main_blocks.len();
                parsed.stats.overlays_count = parsed.overlays.len();
            }
        }
        Ok(parsed)
    }

    async fn extract_cross_origin_iframes(
        &self,
        extract_js: &str,
        _opts: &VisibleExtractOptions,
    ) -> Vec<(String, VisiblePageExtraction)> {
        let Ok(tree) = self
            .worker
            .cdp
            .call_timeout(
                "Page.getFrameTree",
                json!({}),
                Some(&self.session_id),
                Duration::from_secs(3),
            )
            .await
        else {
            return Vec::new();
        };
        let Some(root) = tree.get("frameTree") else {
            return Vec::new();
        };
        let main_url = root
            .pointer("/frame/url")
            .and_then(Value::as_str)
            .unwrap_or("");
        let main_origin = url_origin(main_url);

        let mut frames: Vec<(String, String)> = Vec::new();
        collect_cross_origin_child_frames(root, &main_origin, &mut frames);
        if frames.is_empty() {
            return Vec::new();
        }
        frames.truncate(8);

        let oopif_targets: tokio::sync::OnceCell<Vec<(String, String)>> =
            tokio::sync::OnceCell::new();

        let futs = frames.into_iter().map(|(frame_id, frame_url)| {
            let oopif_targets = &oopif_targets;
            async move {
                // Fast path: same-process cross-origin iframe via Page.createIsolatedWorld.
                let isolated_res = self
                    .worker
                    .cdp
                    .call_timeout(
                        "Page.createIsolatedWorld",
                        json!({
                            "frameId": frame_id,
                            "worldName": "anthobrowse_xframe",
                            "grantUniveralAccess": false
                        }),
                        Some(&self.session_id),
                        Duration::from_secs(3),
                    )
                    .await;

                let evaluated = if let Ok(world) = isolated_res {
                    if let Some(ctx_id) = world.get("executionContextId").and_then(Value::as_i64) {
                        self.worker
                            .cdp
                            .call_timeout(
                                "Runtime.evaluate",
                                json!({
                                    "expression": extract_js,
                                    "contextId": ctx_id,
                                    "returnByValue": true,
                                    "awaitPromise": true
                                }),
                                Some(&self.session_id),
                                Duration::from_secs(5),
                            )
                            .await
                            .ok()
                            .and_then(|r| {
                                if r.get("exceptionDetails").is_some() {
                                    None
                                } else {
                                    r.pointer("/result/value").cloned()
                                }
                            })
                    } else {
                        None
                    }
                } else {
                    // OOPIF fallback (e.g. under `--strict-isolation`): attach to iframe target directly.
                    let targets = oopif_targets
                        .get_or_init(|| async {
                            self.worker
                                .cdp
                                .call_timeout(
                                    "Target.getTargets",
                                    json!({}),
                                    None,
                                    Duration::from_secs(3),
                                )
                                .await
                                .ok()
                                .and_then(|v| {
                                    v.get("targetInfos").and_then(Value::as_array).map(|arr| {
                                        arr.iter()
                                            .filter(|t| {
                                                t.get("type").and_then(Value::as_str)
                                                    == Some("iframe")
                                            })
                                            .filter_map(|t| {
                                                let tid = t.get("targetId")?.as_str()?.to_string();
                                                let turl = t.get("url")?.as_str()?.to_string();
                                                Some((tid, turl))
                                            })
                                            .collect::<Vec<_>>()
                                    })
                                })
                                .unwrap_or_default()
                        })
                        .await;
                    let matched_tid = targets
                        .iter()
                        .find(|(tid, turl)| *tid == frame_id || *turl == frame_url)
                        .map(|(tid, _)| tid.clone());
                    if let Some(tid) = matched_tid {
                        if let Ok(att) = self
                            .worker
                            .cdp
                            .call_timeout(
                                "Target.attachToTarget",
                                json!({ "targetId": tid, "flatten": true }),
                                None,
                                Duration::from_secs(3),
                            )
                            .await
                        {
                            let child_sid = att
                                .get("sessionId")
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            let val = if let Some(ref csid) = child_sid {
                                self.worker
                                    .cdp
                                    .call_timeout(
                                        "Runtime.evaluate",
                                        json!({
                                            "expression": extract_js,
                                            "returnByValue": true,
                                            "awaitPromise": true
                                        }),
                                        Some(csid),
                                        Duration::from_secs(5),
                                    )
                                    .await
                                    .ok()
                                    .and_then(|r| {
                                        if r.get("exceptionDetails").is_some() {
                                            None
                                        } else {
                                            r.pointer("/result/value").cloned()
                                        }
                                    })
                            } else {
                                None
                            };
                            if let Some(csid) = child_sid {
                                let _ = self
                                    .worker
                                    .cdp
                                    .call_timeout(
                                        "Target.detachFromTarget",
                                        json!({ "sessionId": csid }),
                                        None,
                                        Duration::from_secs(2),
                                    )
                                    .await;
                            }
                            val
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };

                let val = evaluated?;
                let ext = serde_json::from_value::<VisiblePageExtraction>(val).ok()?;
                if !ext.main_blocks.is_empty() || !ext.overlays.is_empty() {
                    Some((frame_url, ext))
                } else {
                    None
                }
            }
        });

        futures_util::future::join_all(futs)
            .await
            .into_iter()
            .flatten()
            .collect()
    }

    /// Extracts ONLY visibly rendered text blocks and separated modal/banner overlay text at 0 FPS,
    /// pruning `display: none`, `visibility: hidden`, `opacity: 0`, `0x0`, `sr-only`/`clip`,
    /// offscreen traps, ancestor `overflow: hidden` clips, and occluded honeypots.
    ///
    /// When [`Self::expand_dynamic_disclosures`] ran on the current page, merges all pre-click and
    /// post-click snapshots monotonically with the current view so content that was visible at any
    /// point (before or after a click) is preserved without duplicates.
    pub async fn extract_visible(
        &self,
        opts: VisibleExtractOptions,
    ) -> Result<VisiblePageExtraction> {
        let current = self.extract_visible_raw(&opts).await?;
        let prior = self
            .visible_snapshots
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_default();
        if prior.is_empty() {
            return Ok(current);
        }
        let mut all = prior;
        all.push(current);
        Ok(merge_visible_pages(&all, opts.max_blocks))
    }

    /// Extracts structured page metadata (`JSON-LD`, OpenGraph/Twitter meta, canonical URL,
    /// `__NEXT_DATA__`, and small hydration globals) at 0 FPS with zero extra network requests.
    pub async fn extract_structured(&self) -> Result<crate::structured::StructuredPageData> {
        let val = self
            .evaluate(crate::structured::EXTRACT_STRUCTURED_JS)
            .await?;
        let parsed: crate::structured::StructuredPageData = serde_json::from_value(val)
            .context("Failed to deserialize StructuredPageData from browser")?;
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

    /// Flushes pending deferred `setTimeout` callbacks up to `max_delay_ms` (e.g. 5–12s promo
    /// popovers and concession modals) in chronological order without sleeping, then waits up to
    /// `settle_ms` for any triggered XHR/Fetch requests and DOM/visibility mutations to settle.
    /// Runs up to 2 passes so timers chained after an XHR response also resolve.
    pub async fn flush_deferred_timers(&self, max_delay_ms: u64, settle_ms: u64) -> Result<u64> {
        if max_delay_ms == 0 {
            return Ok(0);
        }
        let mut total_fired = 0u64;
        for pass in 0..2 {
            let cap_delay = if pass == 0 {
                max_delay_ms
            } else {
                max_delay_ms.min(2_500)
            };
            let res = self
                .evaluate(&format!(
                    "typeof window.__abFlushDeferredTimers === 'function' ? window.__abFlushDeferredTimers({cap_delay}, 32) : {{ fired: 0, remaining: 0 }}"
                ))
                .await
                .unwrap_or_else(|_| json!({ "fired": 0 }));
            let fired = res.get("fired").and_then(Value::as_u64).unwrap_or(0);
            if fired == 0 {
                break;
            }
            total_fired += fired;
            let _ = self.tick_paintless(1).await;
            self.wait_for_interaction_settle(settle_ms.max(1_200), true)
                .await;
        }
        Ok(total_fired)
    }

    /// Adaptive post-interaction settle for clicks, fills, selects, and flushed timers:
    /// exits quickly (~100ms) when nothing happened, or waits up to `max_wait_ms` when critical
    /// network requests (`XHR`/`Fetch`/`Script`), DOM/visibility mutations, or short timers fired.
    pub async fn wait_for_interaction_settle(&self, max_wait_ms: u64, force_wait: bool) {
        let max_wait = Duration::from_millis(max_wait_ms.max(150));
        let start = Instant::now();
        let deadline = start + max_wait;
        let quiet_target = Duration::from_millis(250);

        let before_muts = self
            .evaluate("window.__abMutationCount || 0")
            .await
            .ok()
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let mut saw_activity = force_wait;

        let mut step = 0usize;
        while Instant::now() < deadline {
            if step % 3 == 1 {
                let _ = self.tick_paintless(1).await;
            }
            let (crit_inflight, crit_quiet) = self.net_tracker.critical_inflight_and_quiet();
            let st = self
                .evaluate("typeof window.__abSettleState === 'function' ? window.__abSettleState() : { domQuietMs: 9999, attrQuietMs: 9999, pendingTimers: 0, shortPendingTimers: 0, mutationCount: 0 }")
                .await
                .ok();
            let dom_quiet_ms = st
                .as_ref()
                .and_then(|v| v.get("domQuietMs"))
                .and_then(Value::as_u64)
                .unwrap_or(9_999);
            let attr_quiet_ms = st
                .as_ref()
                .and_then(|v| v.get("attrQuietMs"))
                .and_then(Value::as_u64)
                .unwrap_or(dom_quiet_ms);
            let pending_timers = st
                .as_ref()
                .and_then(|v| {
                    v.get("shortPendingTimers")
                        .and_then(Value::as_u64)
                        .or_else(|| v.get("pendingTimers").and_then(Value::as_u64))
                })
                .unwrap_or(0);
            let mut_count = st
                .as_ref()
                .and_then(|v| v.get("mutationCount"))
                .and_then(Value::as_u64)
                .unwrap_or(before_muts);

            // Only treat in-flight network requests as *new* interaction activity when a critical
            // request actually started or finished recently; ignore pre-existing hung/long-poll
            // requests carried over from initial page load.
            let recent_net = crit_inflight > 0 && crit_quiet < Duration::from_millis(300);
            if recent_net || pending_timers > 0 || mut_count > before_muts {
                saw_activity = true;
            }

            if !saw_activity && start.elapsed() >= Duration::from_millis(120) {
                break;
            }
            // Network is settled either when all critical requests drained and stayed quiet,
            // or when only a hung/long-poll request remains with no request starts/completions
            // for >= 900ms (bounded overall by `max_wait`).
            let net_settled = (crit_inflight == 0 && crit_quiet >= quiet_target)
                || (crit_inflight > 0 && crit_quiet >= Duration::from_millis(900));
            let attr_settled = attr_quiet_ms >= quiet_target.as_millis() as u64
                || start.elapsed() >= Duration::from_millis(750);
            if saw_activity
                && net_settled
                && dom_quiet_ms >= quiet_target.as_millis() as u64
                && attr_settled
                && (pending_timers == 0 || start.elapsed() >= Duration::from_millis(1200))
            {
                break;
            }
            step += 1;
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let _ = self.tick_paintless(1).await;
    }

    /// Forces scroll-triggered `IntersectionObserver` sections, delayed timers, CSS scroll-reveal
    /// fade-ins (`opacity: 0 -> 1`), and post-scroll `fetch()` calls to mount immediately at **0 FPS**:
    /// 1. Snaps CSS `transition-duration` / `animation-duration` to `0.001s` (if `snap_css_transitions`).
    /// 2. Sweeps viewport scroll from top to bottom in `~0.85 * vh` increments with paintless ticks (if `scroll_sweep`), then restores `(0, 0)`.
    /// 3. Flushes pending deferred `setTimeout` callbacks up to `flush_deferred_timers_ms` (e.g. 5–12s promo popovers) and settles any triggered XHR/DOM updates.
    /// 4. Waits up to `network_settle_ms` for any remaining XHR/Fetch calls to complete + final paintless tick.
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

        if opts.flush_deferred_timers_ms > 0 {
            let _ = self
                .flush_deferred_timers(
                    opts.flush_deferred_timers_ms,
                    opts.network_settle_ms.max(2_000),
                )
                .await;
        }

        if opts.dismiss_cookies {
            let _ = self.dismiss_cookie_banners().await;
        }

        if opts.max_expand_clicks > 0 {
            let _ = self
                .expand_dynamic_disclosures(opts.max_expand_clicks)
                .await;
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

    /// Detects and dismisses/accepts visible cookie-consent banners (OneTrust, Cookiebot, CookieYes,
    /// Didomi, Quantcast, Osano, Usercentrics, Complianz, TrustArc, Termly, or generic fixed/dialog
    /// consent notices across light DOM, open Shadow DOM, and same-origin iframes) without clicking
    /// preferences/settings/learn-more links. Returns `true` if a banner button was clicked.
    pub async fn dismiss_cookie_banners(&self) -> Result<bool> {
        const DISMISS_COOKIES_JS: &str = r##"(() => {
            const CMP_BTN_SELECTORS = [
                '#onetrust-accept-btn-handler',
                '#onetrust-reject-all-handler',
                '.onetrust-close-btn-handler',
                '#CybotCookiebotDialogBodyLevelButtonLevelOptinAllowAll',
                '#CybotCookiebotDialogBodyButtonAccept',
                '#CybotCookiebotDialogBodyButtonDecline',
                '.cky-btn-accept',
                '.cky-btn-reject',
                '.cky-banner-element .cky-close-btn',
                '#didomi-notice-agree-button',
                '.didomi-continue-without-agreeing',
                '.qc-cmp2-summary-buttons button[mode="primary"]',
                '.osano-cm-accept-all',
                '.osano-cm-accept',
                '.osano-cm-dialog__close',
                '.cmplz-accept',
                '.cmplz-deny',
                '.cmplz-close',
                '#cn-accept-cookie',
                '.cli_action_button',
                '[data-tid="banner-accept"]',
                'button[data-testid="uc-accept-all-button"]',
                '#truste-consent-button'
            ];
            const CMP_CONTAINER_RE = /(?:cookie|consent|gdpr|ccpa|onetrust|cookiebot|cookieyes|usercentrics|osano|trustarc|termly|didomi|quantcast|privacy[-_ ]?(?:banner|notice|bar|modal|popup|dialog))/i;
            const ACCEPT_CLOSE_RE = /^(?:accept(?:\s+all(?:\s+cookies)?)?|allow(?:\s+all(?:\s+cookies)?)?|agree(?:\s*(?:&|and)\s*close)?|i\s+agree|i\s+accept|i\s+understand|got\s+it|ok(?:ay)?|continue|reject(?:\s+all)?|decline(?:\s+all)?|deny|dismiss|close|×|✕|x)$/i;
            const AVOID_RE = /\b(?:manage|settings|preferences|customize|customise|options|choices|learn\s+more|more\s+info|policy|details|vendor|partners?)\b/i;

            const isVisible = (el) => {
                if (!el || el.nodeType !== 1) return false;
                const win = (el.ownerDocument && el.ownerDocument.defaultView) || window;
                const s = win.getComputedStyle(el);
                if (s.display === 'none' || s.visibility === 'hidden' || s.visibility === 'collapse') return false;
                if (parseFloat(s.opacity || '1') <= 0.02) return false;
                const r = el.getBoundingClientRect();
                return r.width > 4 && r.height > 4;
            };
            const collectRoots = (root, out, depth) => {
                if (!root || depth > 3) return;
                out.push(root);
                try {
                    const all = root.querySelectorAll('*');
                    for (const el of all) {
                        if (el.shadowRoot) collectRoots(el.shadowRoot, out, depth + 1);
                        if (el.tagName === 'IFRAME') {
                            try {
                                if (el.contentDocument) collectRoots(el.contentDocument, out, depth + 1);
                            } catch (_) {}
                        }
                    }
                } catch (_) {}
            };
            const roots = [];
            collectRoots(document, roots, 0);

            // 1) Fast path: known CMP accept/close buttons.
            for (const root of roots) {
                for (const sel of CMP_BTN_SELECTORS) {
                    let el = null;
                    try { el = root.querySelector(sel); } catch (_) {}
                    if (el && isVisible(el) && !el.disabled) {
                        try { el.click(); return true; } catch (_) {}
                    }
                }
            }

            // 2) Generic cookie/consent container scan.
            for (const root of roots) {
                let candidates = [];
                try { candidates = root.querySelectorAll('div, section, aside, footer, form, [role="dialog"], [role="alertdialog"], [role="region"]'); } catch (_) {}
                for (const box of candidates) {
                    if (!isVisible(box)) continue;
                    const idCls = ((box.id || '') + ' ' + (typeof box.className === 'string' ? box.className : '') + ' ' + (box.getAttribute('aria-label') || '')).trim();
                    const txt = (box.innerText || '').replace(/\s+/g, ' ').trim();
                    if (!txt || txt.length > 2200) continue;
                    const win = (box.ownerDocument && box.ownerDocument.defaultView) || window;
                    const pos = win.getComputedStyle(box).position;
                    const role = (box.getAttribute('role') || '').toLowerCase();
                    const looksLikeConsentBox = CMP_CONTAINER_RE.test(idCls)
                        || ((pos === 'fixed' || pos === 'sticky' || role === 'dialog' || role === 'alertdialog') && /\bcookies?\b/i.test(txt) && /\b(?:accept|agree|consent|privacy|use\s+cookies|personalize|experience)\b/i.test(txt));
                    if (!looksLikeConsentBox) continue;

                    const btns = box.querySelectorAll('button, [role="button"], input[type="button"], input[type="submit"], a');
                    for (const btn of btns) {
                        if (!isVisible(btn) || btn.disabled) continue;
                        if (btn.tagName === 'A') {
                            const href = (btn.getAttribute('href') || '').trim();
                            if (href && !href.startsWith('#') && !href.toLowerCase().startsWith('javascript:')) continue;
                        }
                        const label = ((btn.innerText || btn.textContent || btn.value || '') + ' ' + (btn.getAttribute('aria-label') || '')).replace(/\s+/g, ' ').trim();
                        if (!label || label.length > 48) continue;
                        if (AVOID_RE.test(label)) continue;
                        if (ACCEPT_CLOSE_RE.test(label)) {
                            try { btn.click(); return true; } catch (_) {}
                        }
                    }
                }
            }
            return false;
        })()"##;

        let clicked = self
            .evaluate(DISMISS_COOKIES_JS)
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if clicked {
            self.wait_for_interaction_settle(900, false).await;
        }
        Ok(clicked)
    }

    /// Opt-in, monotonic click-to-reveal pass ("capture anything visible at any point"):
    /// 1. Dismisses any visible cookie-consent banner first so consent dialogs and settings buttons
    ///    are cleared out of the way.
    /// 2. Before clicking the first candidate, snapshots the baseline visible page (`Snapshot 0`)
    ///    so clicking can **never** drop text that was visible on load.
    /// 3. Clicks up to `max_clicks` domain-agnostic, non-navigating in-page disclosure triggers:
    ///    - **Priority 1:** Collapsed disclosures (`aria-expanded="false"`, `[role="tab"][aria-selected="false"]`)
    ///      with an **explicit** `aria-controls` / `data-bs-target` pointing to an existing, currently
    ///      empty DOM panel (skipping carousels, cookie/consent containers, `aria-haspopup="menu|listbox"`
    ///      dropdowns, and already-open toggles).
    ///    - **Priority 2:** Generic in-page expansion/disclosure triggers (`Show More`, `Load More`,
    ///      `Read More`, `View Details`, `Expand`, `See Full Breakdown`, `Terms`, `FAQ`, `aria-haspopup="dialog"`,
    ///      or generic drawer/accordion toggle controls) that do not navigate, submit forms, or match
    ///      non-content UI categories (auth, checkout, media galleries, maps, sort/filter/date/cookie controls).
    /// 4. Settles after each click via [`Self::wait_for_interaction_settle`], snapshots the updated
    ///    visible page, and re-scans for newly revealed nested triggers on the next round.
    ///
    /// Subsequent [`Self::extract_visible`] calls on this page automatically merge all snapshots
    /// monotonically (union of `main_blocks` and `overlays`, deduplicated by normalized text).
    pub async fn expand_dynamic_disclosures(&self, max_clicks: usize) -> Result<usize> {
        if max_clicks == 0 {
            return Ok(0);
        }
        let _ = self.dismiss_cookie_banners().await;
        let capped = max_clicks.min(12);
        let initial_loc = self
            .evaluate("(window.location.origin || '') + (window.location.pathname || '')")
            .await
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();

        const PICK_CANDIDATE_JS: &str = r##"((doClick) => {
            const BLOCK_RE = /\b(?:apply|login|log\s*in|sign\s*in|sign\s*up|register|submit|schedule|book|tour|call|contact|chat|buy|checkout|pay|cart|delete|remove|close|dismiss|accept|reject|cookie|cookies|consent|gdpr|ccpa|privacy|preferences|settings|customize|customise|unsubscribe|download|share|print|facebook|instagram|twitter|youtube|linkedin|tiktok|sorted\s+by|sort\s+by|filter|date|calendar|map|photos?|gallery|menu|hide|less|collapse|videos?|virtual\s+tour|3d\s+tour|directions)\b/i;
            const COOKIE_ANCESTOR_RE = /(?:cookie|consent|gdpr|ccpa|onetrust|cookiebot|cookieyes|usercentrics|osano|trustarc|termly|didomi|quantcast|privacy[-_ ]?(?:banner|notice|bar|modal|popup|dialog|settings|preferences|choices))/i;
            const REVEAL_RE = /^(?:show|load|read|see|view|expand|reveal|open)\s+(?:more|all|full|details|info|information|breakdown|summary|terms|conditions|restrictions?|disclosures?|policies?|faq|specs?|specifications?)\b/i;
            const DRAWER_ID_CLS_RE = /(?:^|[\s_-])(?:drawer|slide[-_]?out|flyout|accordion|disclosure)[-_]?(?:tab|toggle|trigger|btn|button)(?:$|[\s_-])/i;
            const CAROUSEL_SEL = '.carousel, .swiper, .slick-slider, .slick-dots, .splide, .glide, .owl-carousel, .flickity-enabled, [aria-roledescription="carousel"]';
            const isVisible = (el) => {
                const s = getComputedStyle(el);
                if (s.display === 'none' || s.visibility === 'hidden' || s.visibility === 'collapse') return false;
                if (parseFloat(s.opacity || '1') <= 0.02) return false;
                const r = el.getBoundingClientRect();
                return r.width > 4 && r.height > 4;
            };
            const getLabel = (el) => ((el.innerText || el.textContent || '') + ' ' + (el.getAttribute('aria-label') || '')).replace(/\s+/g, ' ').trim();
            const inCookieContainer = (el) => {
                let cur = el;
                let hops = 0;
                while (cur && cur.nodeType === 1 && cur !== document.body && hops < 8) {
                    const idCls = ((cur.id || '') + ' ' + (typeof cur.className === 'string' ? cur.className : '') + ' ' + (cur.getAttribute('aria-label') || '')).trim();
                    if (idCls && COOKIE_ANCESTOR_RE.test(idCls)) return true;
                    cur = cur.parentElement;
                    hops++;
                }
                return false;
            };
            const isSafeCandidate = (el, allowUnlabeled) => {
                if (!el || el.nodeType !== 1) return false;
                if (el.getAttribute('data-ab-expanded') === '1') return false;
                if (el.disabled || el.getAttribute('aria-disabled') === 'true') return false;
                if (el.getAttribute('aria-expanded') === 'true') return false;
                const haspopup = (el.getAttribute('aria-haspopup') || '').toLowerCase();
                if (haspopup === 'menu' || haspopup === 'listbox' || haspopup === 'grid') return false;
                if (el.closest('header, nav, footer')) return false;
                if (el.closest(CAROUSEL_SEL)) return false;
                if (inCookieContainer(el)) return false;
                if (!isVisible(el)) return false;
                const tag = el.tagName;
                if (tag === 'BUTTON' || tag === 'INPUT') {
                    const tp = (el.getAttribute('type') || '').toLowerCase();
                    if (tp === 'submit' || tp === 'reset') return false;
                }
                if (tag === 'A') {
                    if ((el.getAttribute('target') || '').toLowerCase() === '_blank') return false;
                    const rawHref = (el.getAttribute('href') || '').trim();
                    if (rawHref && !rawHref.startsWith('#') && !rawHref.toLowerCase().startsWith('javascript:')) {
                        return false;
                    }
                }
                const label = getLabel(el);
                if (!allowUnlabeled && (!label || label.length < 2 || label.length > 80)) return false;
                if (label && BLOCK_RE.test(label)) return false;
                return true;
            };
            const hasExplicitEmptyPanel = (el) => {
                const ctrl = el.getAttribute('aria-controls');
                if (ctrl) {
                    const p = document.getElementById(ctrl.trim().split(/\s+/)[0]);
                    return !!p && (p.innerText || p.textContent || '').trim().length === 0;
                }
                const targetSel = el.getAttribute('data-bs-target') || el.getAttribute('data-target') || '';
                if (targetSel && targetSel.startsWith('#')) {
                    try {
                        const p = document.querySelector(targetSel);
                        return !!p && (p.innerText || p.textContent || '').trim().length === 0;
                    } catch (_) { return false; }
                }
                return false;
            };

            let chosen = null;
            // Priority 1: Collapsed disclosures / inactive tabs with an EXPLICIT empty DOM panel.
            const p1 = document.querySelectorAll('[aria-expanded="false"], [role="tab"][aria-selected="false"], [data-bs-toggle="collapse"][aria-expanded="false"], [data-bs-toggle="tab"], [data-toggle="collapse"][aria-expanded="false"], [data-toggle="tab"]');
            for (const el of p1) {
                if (isSafeCandidate(el, false) && hasExplicitEmptyPanel(el)) {
                    chosen = el;
                    break;
                }
            }
            // Priority 2: Generic in-page expansion, disclosure, dialog, or drawer triggers.
            if (!chosen) {
                const p2 = document.querySelectorAll('button, [role="button"], a[href="#"], a[href^="javascript:"], [aria-haspopup="dialog"]');
                for (const el of p2) {
                    const idCls = ((el.id || '') + ' ' + (typeof el.className === 'string' ? el.className : '')).trim();
                    const isDrawerTrigger = DRAWER_ID_CLS_RE.test(idCls);
                    const isDialogTrigger = (el.getAttribute('aria-haspopup') || '').toLowerCase() === 'dialog';
                    if (!isSafeCandidate(el, isDrawerTrigger)) continue;
                    const label = getLabel(el);
                    if (isDrawerTrigger || isDialogTrigger || REVEAL_RE.test(label)) {
                        chosen = el;
                        break;
                    }
                }
            }
            if (!chosen) return { found: false, clicked: false };
            if (!doClick) return { found: true, clicked: false };
            chosen.setAttribute('data-ab-expanded', '1');
            try { chosen.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' }); } catch (_) {}
            try { chosen.click(); } catch (_) { return { found: true, clicked: false }; }
            return { found: true, clicked: true };
        })"##;

        // Zero-cost check: if no safe candidates exist on the page, skip taking any extra snapshots.
        let probe = self
            .evaluate(&format!("{PICK_CANDIDATE_JS}(false)"))
            .await
            .unwrap_or_else(|_| json!({ "found": false }));
        if !probe.get("found").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(0);
        }

        // Snapshot 0: capture everything visible BEFORE any click so nothing on load can ever be lost.
        if let Ok(base_snap) = self
            .extract_visible_raw(&VisibleExtractOptions::default())
            .await
        {
            if let Ok(mut snaps) = self.visible_snapshots.lock() {
                snaps.push(base_snap);
            }
        }

        let mut clicked_count = 0usize;
        for _ in 0..capped {
            let res = self
                .evaluate(&format!("{PICK_CANDIDATE_JS}(true)"))
                .await
                .unwrap_or_else(|_| json!({ "clicked": false }));
            if !res.get("clicked").and_then(Value::as_bool).unwrap_or(false) {
                break;
            }
            clicked_count += 1;
            self.wait_for_interaction_settle(1_800, false).await;

            // Stop immediately if a JS click handler unexpectedly navigated away from this page.
            if !initial_loc.is_empty() {
                let now_loc = self
                    .evaluate("(window.location.origin || '') + (window.location.pathname || '')")
                    .await
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                if !now_loc.is_empty() && now_loc != initial_loc {
                    break;
                }
            }

            if let Ok(post_snap) = self
                .extract_visible_raw(&VisibleExtractOptions::default())
                .await
            {
                if let Ok(mut snaps) = self.visible_snapshots.lock() {
                    snaps.push(post_snap);
                }
            }
        }
        Ok(clicked_count)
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
                if self.use_fetch_stub {
                    self.sync_fetch_interception(false, false).await?;
                } else {
                    let unblocked_media = build_blocked_urls(
                        false,
                        self.block_video,
                        self.block_fonts,
                        self.block_trackers,
                        self.block_private_network,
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
                }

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
            if self.use_fetch_stub {
                let _ = self.sync_fetch_interception(false, true).await;
            } else {
                let restored = build_blocked_urls(
                    true,
                    self.block_video,
                    self.block_fonts,
                    self.block_trackers,
                    self.block_private_network,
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
                    if (img.complete && img.naturalWidth > 1) {{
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
        let mut has_navigated = false;

        for (step_index, step) in steps.iter().enumerate() {
            match self
                .execute_single_step(step_index, step, &mut screenshots)
                .await
            {
                Ok(out) => {
                    if matches!(
                        step,
                        CrawlStep::Goto { .. } | CrawlStep::GotoDocument { .. }
                    ) {
                        has_navigated = true;
                    }
                    outputs.push(out);
                }
                Err(e) => {
                    if strict
                        || matches!(
                            step,
                            CrawlStep::Goto { .. } | CrawlStep::GotoDocument { .. }
                        )
                        || !has_navigated
                    {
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
            CrawlStep::GotoDocument {
                url,
                headers,
                body_base64,
            } => {
                self.goto_document(url, headers, body_base64).await?;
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
                let _ = self.tick_paintless(2).await;
                self.wait_for_interaction_settle(2_500, false).await;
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
            CrawlStep::FlushTimers {
                max_delay_ms,
                settle_ms,
            } => {
                let fired = self
                    .flush_deferred_timers(*max_delay_ms, *settle_ms)
                    .await?;
                out.extracted = Some(json!({ "fired": fired }));
            }
            CrawlStep::ExpandDisclosures { max_clicks } => {
                let expanded = self.expand_dynamic_disclosures(*max_clicks).await?;
                out.extracted = Some(json!({ "expanded": expanded }));
            }
            CrawlStep::DismissCookies => {
                let dismissed = self.dismiss_cookie_banners().await?;
                out.extracted = Some(json!({ "dismissed": dismissed }));
            }
        }
        Ok(out)
    }

    /// Fast zero-ONNX single-pass DOM probe returning compact inline text, `@a_NNN` action handles,
    /// embed URLs (`<iframe>`/`<embed>`/`<object>`/`<canvas>`), and collapsed disclosure hints.
    pub async fn probe_actions(
        &self,
        opts: &crate::action_probe::ActionProbeOptions,
    ) -> Result<crate::action_probe::ActionSnapshot> {
        let started = Instant::now();
        let probe_js = crate::action_probe::build_action_probe_js(opts);
        let raw_val = self.evaluate(&probe_js).await?;
        let raw: crate::action_probe::RawProbePayload =
            serde_json::from_value(raw_val).context("failed to parse action probe JSON")?;

        let disc_selectors: Vec<String> = raw
            .items
            .iter()
            .filter(|i| {
                !i.selector.is_empty()
                    && !matches!(i.item_type.as_str(), "text" | "embed" | "canvas")
            })
            .map(|i| i.selector.clone())
            .take(180)
            .collect();

        let disclosures: Vec<crate::action_probe::RawDisclosureEntry> =
            if !disc_selectors.is_empty() {
                let disc_js = crate::action_probe::build_probe_disclosures_js(
                    &disc_selectors,
                    opts.include_disclosures,
                    opts.max_disclosure_text,
                );
                let disc_val = self.evaluate(&disc_js).await.unwrap_or_default();
                serde_json::from_value(disc_val).unwrap_or_default()
            } else {
                Vec::new()
            };

        let probe_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(crate::action_probe::assemble_action_snapshot(
            raw,
            disclosures,
            opts,
            probe_ms,
        ))
    }

    /// Install an in-tab `window.open` / `target="_blank"` trap on both future navigations and
    /// the current document so popup links and JS `window.open('/fees.pdf')` handlers never
    /// escape into detached background tabs during autonomous investigations.
    pub async fn install_popup_trap(&self) -> Result<()> {
        const TRAP_JS: &str = r#"(() => {
            if (window.__anthobrowse_popup_trap_installed) return;
            window.__anthobrowse_popup_trap_installed = true;
            window.__anthobrowse_last_popup_url = null;
            window.open = function(url) {
                if (url && typeof url === 'string') {
                    try {
                        window.__anthobrowse_last_popup_url = new URL(url, location.href).href;
                    } catch (_) {
                        window.__anthobrowse_last_popup_url = url;
                    }
                }
                return window;
            };
        })()"#;
        let _ = self
            .worker
            .cdp
            .call(
                "Page.addScriptToEvaluateOnNewDocument",
                json!({ "source": TRAP_JS }),
                Some(&self.session_id),
            )
            .await;
        let _ = self.evaluate(TRAP_JS).await;
        Ok(())
    }

    /// Click an element matched by CSS selector (crossing open Shadow DOM and same-origin iframes)
    /// while staying at 0 FPS, then settle briefly for DOM/network updates.
    pub async fn click_selector(&self, selector: &str) -> Result<bool> {
        let (clicked, _) = self.click_selector_capture_popup(selector).await?;
        Ok(clicked)
    }

    /// Click an element by CSS selector, rewrite any `target="_blank"` on the element or enclosing
    /// link/form so navigation stays in-tab, and return any URL intercepted from `window.open(...)`.
    pub async fn click_selector_capture_popup(
        &self,
        selector: &str,
    ) -> Result<(bool, Option<String>)> {
        let sel_json = serde_json::to_string(selector)?;
        let deep = crate::visibility::DEEP_QUERY_HELPERS_JS;
        let js = format!(
            r#"(() => {{
                {deep}
                window.__anthobrowse_last_popup_url = null;
                const matches = deepQuerySelectorAll({sel_json}, document, 1);
                const el = matches[0];
                if (!el) return {{ clicked: false, popupUrl: null }};
                let cur = el;
                for (let i = 0; cur && i < 5; i++) {{
                    if ((cur.tagName === 'A' || cur.tagName === 'FORM') && cur.getAttribute('target') === '_blank') {{
                        cur.setAttribute('target', '_self');
                    }}
                    cur = cur.parentElement;
                }}
                try {{ el.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }}); }} catch (_) {{}}
                let ok = false;
                try {{
                    el.dispatchEvent(new PointerEvent('pointerdown', {{ bubbles: true, cancelable: true }}));
                    el.dispatchEvent(new MouseEvent('mousedown', {{ bubbles: true, cancelable: true }}));
                    el.click();
                    el.dispatchEvent(new MouseEvent('mouseup', {{ bubbles: true, cancelable: true }}));
                    ok = true;
                }} catch (_) {{
                    try {{ el.click(); ok = true; }} catch (__) {{ ok = false; }}
                }}
                return {{ clicked: ok, popupUrl: window.__anthobrowse_last_popup_url || null }};
            }})()"#
        );
        let res = self.evaluate(&js).await?;
        let clicked = res
            .get("clicked")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let mut popup_url = res
            .get("popupUrl")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        if clicked {
            self.wait_for_interaction_settle(2_000, false).await;
            if popup_url.is_none() {
                popup_url = self
                    .evaluate("window.__anthobrowse_last_popup_url || null")
                    .await
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string));
            }
        }
        Ok((clicked, popup_url))
    }

    /// Select an `<option>` value on a `<select>` element (across light DOM, open Shadow DOM, or
    /// same-origin iframes) at 0 FPS and wait briefly for triggered XHR/DOM updates.
    pub async fn select_option(&self, selector: &str, value: &str) -> Result<bool> {
        let sel_json = serde_json::to_string(selector)?;
        let val_json = serde_json::to_string(value)?;
        let deep = crate::visibility::DEEP_QUERY_HELPERS_JS;
        let js = format!(
            r#"(() => {{
                {deep}
                const matches = deepQuerySelectorAll({sel_json}, document, 1);
                const el = matches[0];
                if (!el) return false;
                el.value = {val_json};
                el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                el.dispatchEvent(new Event('change', {{ bubbles: true }}));
                return true;
            }})()"#
        );
        let selected = self.evaluate(&js).await?.as_bool().unwrap_or(false);
        if selected {
            self.wait_for_interaction_settle(2_000, false).await;
        }
        Ok(selected)
    }

    /// Fill an `<input>` or `<textarea>` element matched by CSS selector (crossing open Shadow DOM
    /// and same-origin iframes) using the native prototype setter so React/Vue controlled inputs
    /// update, optionally dispatching `Enter` / submitting single-box search forms at 0 FPS.
    pub async fn fill_input(
        &self,
        selector: &str,
        value: &str,
        submit_enter: bool,
    ) -> Result<bool> {
        let sel_json = serde_json::to_string(selector)?;
        let val_json = serde_json::to_string(value)?;
        let deep = crate::visibility::DEEP_QUERY_HELPERS_JS;
        let js = format!(
            r#"(() => {{
                {deep}
                const matches = deepQuerySelectorAll({sel_json}, document, 1);
                const el = matches[0];
                if (!el) return false;
                try {{ el.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }}); }} catch (_) {{}}
                try {{ el.focus(); }} catch (_) {{}}
                const proto = el.tagName === 'TEXTAREA'
                    ? HTMLTextAreaElement.prototype
                    : HTMLInputElement.prototype;
                const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
                if (setter) setter.call(el, {val_json});
                else el.value = {val_json};
                el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                el.dispatchEvent(new Event('change', {{ bubbles: true }}));
                if ({submit_enter}) {{
                    const kd = new KeyboardEvent('keydown', {{
                        key: 'Enter', code: 'Enter', keyCode: 13, which: 13, bubbles: true, cancelable: true
                    }});
                    const notPrevented = el.dispatchEvent(kd);
                    el.dispatchEvent(new KeyboardEvent('keyup', {{
                        key: 'Enter', code: 'Enter', keyCode: 13, which: 13, bubbles: true, cancelable: true
                    }}));
                    const form = el.form;
                    if (notPrevented && form) {{
                        if (form.getAttribute('target') === '_blank') form.setAttribute('target', '_self');
                        const textBoxes = form.querySelectorAll(
                            'input:not([type="hidden"]):not([type="submit"]):not([type="button"]):not([type="reset"]):not([type="checkbox"]):not([type="radio"])'
                        );
                        if (String(el.type || '').toLowerCase() === 'search' || textBoxes.length <= 1) {{
                            try {{
                                if (typeof form.requestSubmit === 'function') form.requestSubmit();
                                else form.submit();
                            }} catch (_) {{}}
                        }}
                    }}
                }}
                return true;
            }})()"#
        );
        let filled = self.evaluate(&js).await?.as_bool().unwrap_or(false);
        if filled {
            self.wait_for_interaction_settle(2_000, false).await;
        }
        Ok(filled)
    }

    /// Reset either the dominant inner scroll container or `window` back to `top: 0` at 0 FPS.
    pub async fn scroll_to_top(&self) -> Result<()> {
        let scroller_helper = crate::visibility::DOMINANT_SCROLLER_HELPER_JS;
        let js = format!(
            r#"(() => {{
                {scroller_helper}
                const sc = findDominantScroller();
                if (sc) {{
                    sc.scrollTo({{ left: 0, top: 0, behavior: 'instant' }});
                    sc.dispatchEvent(new Event('scroll'));
                }} else {{
                    window.scrollTo({{ left: 0, top: 0, behavior: 'instant' }});
                    window.dispatchEvent(new Event('scroll'));
                }}
            }})()"#
        );
        let _ = self.evaluate(&js).await;
        let _ = self.tick_paintless(1).await;
        Ok(())
    }

    /// Sweep a tall or virtualized scroll container across up to `max_bands` viewport steps,
    /// probing each band as rows mount and merging unique lines in order, then restoring scroll.
    pub async fn harvest_full_scroll_view(
        &self,
        opts: &crate::action_probe::ActionProbeOptions,
        max_bands: usize,
    ) -> Result<String> {
        let bands = max_bands.clamp(1, 12);
        let _ = self.scroll_to_top().await;
        let first = self.probe_actions(opts).await?;
        if bands <= 1 || first.scroll_height <= first.viewport_height * 1.25 {
            return Ok(first.view);
        }
        let mut views = vec![first.view];
        for _ in 1..bands {
            if !self.scroll_next(0.82).await.unwrap_or(false) {
                break;
            }
            if let Ok(next_snap) = self.probe_actions(opts).await {
                let at_bottom = next_snap.at_bottom;
                views.push(next_snap.view);
                if at_bottom {
                    break;
                }
            } else {
                break;
            }
        }
        let _ = self.scroll_to_top().await;
        Ok(crate::action_probe::merge_scrolled_views(
            &views,
            opts.max_view_chars.max(24_000),
        ))
    }

    /// Scroll either the dominant inner scroll container or `window` down by `fraction * vh`.
    /// Returns `true` if the scroll position moved.
    pub async fn scroll_next(&self, fraction: f64) -> Result<bool> {
        let scroller_helper = crate::visibility::DOMINANT_SCROLLER_HELPER_JS;
        let frac = fraction.clamp(0.2, 1.5);
        let js = format!(
            r#"(() => {{
                {scroller_helper}
                const vh = Math.max(1, window.innerHeight || document.documentElement.clientHeight || 1080);
                const delta = Math.round(vh * {frac});
                const sc = findDominantScroller();
                if (sc) {{
                    const before = sc.scrollTop || 0;
                    const maxY = Math.max(0, sc.scrollHeight - sc.clientHeight);
                    const next = Math.min(maxY, before + delta);
                    sc.scrollTo({{ left: 0, top: next, behavior: 'instant' }});
                    sc.dispatchEvent(new Event('scroll'));
                    return next > before + 2;
                }}
                const before = window.scrollY || 0;
                const sh = Math.max(
                    document.documentElement ? document.documentElement.scrollHeight : vh,
                    document.body ? document.body.scrollHeight : vh
                );
                const maxY = Math.max(0, sh - vh);
                const next = Math.min(maxY, before + delta);
                window.scrollTo({{ left: 0, top: next, behavior: 'instant' }});
                window.dispatchEvent(new Event('scroll'));
                return next > before + 2;
            }})()"#
        );
        let moved = self.evaluate(&js).await?.as_bool().unwrap_or(false);
        if moved {
            let _ = self.tick_paintless(1).await;
            self.net_tracker
                .wait_quiescent(1, Duration::from_millis(150), Duration::from_millis(800))
                .await;
            let _ = self.tick_paintless(1).await;
        }
        Ok(moved)
    }

    /// Resolve a relative URL against the current document location using the browser's URL parser.
    pub async fn resolve_href(&self, href: &str) -> Result<String> {
        let href_json = serde_json::to_string(href)?;
        let js = format!(
            r#"(() => {{
                try {{ return new URL({href_json}, location.href).href; }} catch (_) {{ return {href_json}; }}
            }})()"#
        );
        Ok(self
            .evaluate(&js)
            .await?
            .as_str()
            .unwrap_or(href)
            .to_string())
    }

    pub async fn close(mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.net_tracker.clear_fetch_pause_sender();
        if let Some(handle) = self.fetch_task.take() {
            handle.abort();
        }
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
            self.net_tracker.clear_fetch_pause_sender();
            if let Some(handle) = self.fetch_task.take() {
                handle.abort();
            }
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

fn spawn_fetch_interceptor(
    cdp: Arc<crate::cdp::CdpConnection>,
    session_id: String,
    net_tracker: Arc<SessionNetworkTracker>,
    cache: Option<Arc<SharedAssetCache>>,
    stub_policy: Arc<Mutex<StubPolicy>>,
    mut rx: mpsc::UnboundedReceiver<Value>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let inflight_guards: Arc<Mutex<HashMap<String, InFlightGuard>>> =
            Arc::new(Mutex::new(HashMap::new()));
        while let Some(params) = rx.recv().await {
            let cdp = cdp.clone();
            let sid = session_id.clone();
            let net_tracker = net_tracker.clone();
            let cache = cache.clone();
            let stub_policy = stub_policy.clone();
            let inflight_guards = inflight_guards.clone();
            tokio::spawn(async move {
                let Some(request_id) = params.get("requestId").and_then(Value::as_str) else {
                    return;
                };
                let url = params
                    .pointer("/request/url")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let method = params
                    .pointer("/request/method")
                    .and_then(Value::as_str)
                    .unwrap_or("GET");
                let resource_type = params
                    .get("resourceType")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let network_id = params.get("networkId").and_then(Value::as_str);
                let guard_key = network_id.unwrap_or(url).to_string();
                let is_response_stage = params.get("responseStatusCode").is_some()
                    || params.get("responseErrorReason").is_some();

                if is_response_stage {
                    if let Some(ref shared) = cache {
                        if method.eq_ignore_ascii_case("GET")
                            && params.get("responseErrorReason").is_none()
                        {
                            let status = params
                                .get("responseStatusCode")
                                .and_then(Value::as_u64)
                                .unwrap_or(0) as u16;
                            let headers: Vec<(String, String)> = params
                                .get("responseHeaders")
                                .and_then(Value::as_array)
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|h| {
                                            let k = h.get("name")?.as_str()?;
                                            let v = h.get("value")?.as_str()?;
                                            Some((k.to_string(), v.to_string()))
                                        })
                                        .collect()
                                })
                                .unwrap_or_default();
                            if SharedAssetCache::is_cacheable(resource_type, status, &headers, 1) {
                                if let Ok(body_res) = cdp
                                    .call_timeout(
                                        "Fetch.getResponseBody",
                                        json!({ "requestId": request_id }),
                                        Some(&sid),
                                        Duration::from_secs(4),
                                    )
                                    .await
                                {
                                    let raw_str =
                                        body_res.get("body").and_then(Value::as_str).unwrap_or("");
                                    let is_b64 = body_res
                                        .get("base64Encoded")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false);
                                    let decoded: Option<Vec<u8>> = if is_b64 {
                                        B64.decode(raw_str).ok()
                                    } else {
                                        Some(raw_str.as_bytes().to_vec())
                                    };
                                    if let Some(raw_bytes) = decoded {
                                        if raw_bytes.len() > 64 * 1024 {
                                            let shared_bg = shared.clone();
                                            let url_bg = url.to_string();
                                            let rtype_bg = resource_type.to_string();
                                            let headers_bg = headers;
                                            let _ = tokio::task::spawn_blocking(move || {
                                                shared_bg.put(
                                                    &url_bg,
                                                    &rtype_bg,
                                                    status,
                                                    &headers_bg,
                                                    &raw_bytes,
                                                );
                                            })
                                            .await;
                                        } else {
                                            shared.put(
                                                url,
                                                resource_type,
                                                status,
                                                &headers,
                                                &raw_bytes,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // Release any single-flight guard after populating the cache so concurrent
                    // tabs waiting on this URL immediately read the freshly cached entry.
                    if let Ok(mut m) = inflight_guards.lock() {
                        m.remove(&guard_key);
                    }
                    let _ = cdp
                        .call_timeout(
                            "Fetch.continueResponse",
                            json!({ "requestId": request_id }),
                            Some(&sid),
                            Duration::from_secs(5),
                        )
                        .await;
                    return;
                }

                // Request stage: 1) Check synthetic 200 OK stubbing first.
                // Never stub top-level main-frame Document navigations — only nested 3rd-party iframes.
                let allow_stub = if resource_type.eq_ignore_ascii_case("Document") {
                    let frame_id = params.get("frameId").and_then(Value::as_str).unwrap_or("");
                    net_tracker
                        .main_frame_id()
                        .as_deref()
                        .is_some_and(|mf| !mf.is_empty() && mf != frame_id)
                } else {
                    true
                };
                let stub = if allow_stub {
                    stub_policy
                        .lock()
                        .ok()
                        .and_then(|p| match_synthetic_stub(&p, resource_type, url))
                } else {
                    None
                };
                if let Some(stub) = stub {
                    net_tracker.record_stubbed(network_id);
                    let resp = json!({
                        "requestId": request_id,
                        "responseCode": stub.status,
                        "responseHeaders": [
                            { "name": "content-type", "value": stub.content_type },
                            { "name": "access-control-allow-origin", "value": "*" },
                            { "name": "cache-control", "value": "public, max-age=3600" }
                        ],
                        "body": stub.body_base64,
                    });
                    let _ = cdp
                        .call_timeout(
                            "Fetch.fulfillRequest",
                            resp,
                            Some(&sid),
                            Duration::from_secs(5),
                        )
                        .await;
                    return;
                }

                // Request stage: 2) Check compressed cross-session SharedAssetCache with
                // single-flight coalescing across concurrent sessions.
                let mut claimed_fetch = false;
                if method.eq_ignore_ascii_case("GET")
                    && matches!(resource_type, "Script" | "Stylesheet" | "Font")
                {
                    if let Some(ref shared) = cache {
                        let resolved_hit = match shared.lookup_or_claim(url) {
                            CacheLookup::Hit(hit) => Some(hit),
                            CacheLookup::Wait(notify) => {
                                let _ =
                                    tokio::time::timeout(Duration::from_secs(5), notify.notified())
                                        .await;
                                shared.get(url)
                            }
                            CacheLookup::Fetch(guard) => {
                                if let Ok(mut m) = inflight_guards.lock() {
                                    m.insert(guard_key.clone(), guard);
                                }
                                claimed_fetch = true;
                                None
                            }
                        };
                        if let Some(hit) = resolved_hit {
                            net_tracker.record_cache_hit(network_id, hit.uncompressed_len as u64);
                            let response_headers: Vec<Value> = hit
                                .headers
                                .iter()
                                .map(|(name, value)| json!({ "name": name, "value": value }))
                                .collect();
                            let resp = json!({
                                "requestId": request_id,
                                "responseCode": hit.status,
                                "responseHeaders": response_headers,
                                "body": hit.body_base64.as_str(),
                            });
                            let _ = cdp
                                .call_timeout(
                                    "Fetch.fulfillRequest",
                                    resp,
                                    Some(&sid),
                                    Duration::from_secs(5),
                                )
                                .await;
                            return;
                        }
                    }
                }

                // Request stage: 3) Pass through to network (requesting a Response-stage pause
                // only on cacheable static-asset misses so we can compress & cache the body).
                let want_response_capture = cache.is_some()
                    && method.eq_ignore_ascii_case("GET")
                    && matches!(resource_type, "Script" | "Stylesheet" | "Font");
                let mut cont_params = json!({ "requestId": request_id });
                if want_response_capture {
                    cont_params["interceptResponse"] = Value::Bool(true);
                }
                if cdp
                    .call_timeout(
                        "Fetch.continueRequest",
                        cont_params,
                        Some(&sid),
                        Duration::from_secs(5),
                    )
                    .await
                    .is_err()
                    && claimed_fetch
                {
                    if let Ok(mut m) = inflight_guards.lock() {
                        m.remove(&guard_key);
                    }
                }
            });
        }
    })
}

fn url_origin(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return String::new();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    format!(
        "{}://{}",
        scheme.to_ascii_lowercase(),
        authority.to_ascii_lowercase()
    )
}

fn collect_cross_origin_child_frames(
    node: &Value,
    main_origin: &str,
    out: &mut Vec<(String, String)>,
) {
    let Some(children) = node.get("childFrames").and_then(Value::as_array) else {
        return;
    };
    for child in children {
        if let Some(frame) = child.get("frame") {
            let id = frame.get("id").and_then(Value::as_str).unwrap_or("");
            let url = frame.get("url").and_then(Value::as_str).unwrap_or("");
            if !id.is_empty()
                && (url.starts_with("http://") || url.starts_with("https://"))
                && url_origin(url) != main_origin
                && !crate::action_probe::is_junk_embed_url(url)
            {
                out.push((id.to_string(), url.to_string()));
            }
        }
        collect_cross_origin_child_frames(child, main_origin, out);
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

/// Monotonically merges a chronological sequence of [`VisiblePageExtraction`] snapshots into a
/// single deduplicated view ("anything visible at any point"), preserving Snapshot 0's ordering
/// and appending newly revealed `main_blocks` and `overlays` without losing prior content.
pub fn merge_visible_pages(
    snapshots: &[VisiblePageExtraction],
    max_blocks: usize,
) -> VisiblePageExtraction {
    use std::collections::HashSet;

    let norm = |s: &str| -> String {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase()
    };

    let mut main_blocks = Vec::new();
    let mut overlays = Vec::new();
    let mut seen_main: HashSet<String> = HashSet::new();
    let mut seen_ov: HashSet<String> = HashSet::new();
    let mut stats = snapshots.last().map(|s| s.stats.clone()).unwrap_or(
        crate::visibility::VisibleExtractionStats {
            total_dom_elements: 0,
            hidden_elements_skipped: 0,
            occluded_elements_skipped: 0,
            main_blocks_count: 0,
            overlays_count: 0,
        },
    );

    for snap in snapshots {
        stats.total_dom_elements = stats.total_dom_elements.max(snap.stats.total_dom_elements);
        for b in &snap.main_blocks {
            if max_blocks > 0 && main_blocks.len() >= max_blocks {
                break;
            }
            let key = norm(&b.text);
            if !key.is_empty() && seen_main.insert(key) {
                main_blocks.push(b.clone());
            }
        }
        for o in &snap.overlays {
            let key = norm(&o.text);
            if !key.is_empty() && seen_ov.insert(key) {
                overlays.push(o.clone());
            }
        }
    }

    stats.main_blocks_count = main_blocks.len();
    stats.overlays_count = overlays.len();
    VisiblePageExtraction {
        main_blocks,
        overlays,
        stats,
    }
}

fn step_action_name(step: &CrawlStep) -> &'static str {
    match step {
        CrawlStep::Goto { .. } => "goto",
        CrawlStep::GotoDocument { .. } => "goto_document",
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
        CrawlStep::FlushTimers { .. } => "flush_timers",
        CrawlStep::ExpandDisclosures { .. } => "expand_disclosures",
        CrawlStep::DismissCookies => "dismiss_cookies",
    }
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
    block_private_network: bool,
    extra: &[String],
) -> Vec<String> {
    let mut urls: Vec<String> = crate::security::UNSAFE_SCHEME_CDP_BLOCK_PATTERNS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    if block_private_network {
        urls.extend(
            crate::security::PRIVATE_NETWORK_CDP_BLOCK_PATTERNS
                .iter()
                .map(|s| (*s).to_string()),
        );
    }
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

async fn apply_session_headers_and_cookies(
    cdp: &crate::cdp::CdpConnection,
    session_id: &str,
    extra_headers: &std::collections::BTreeMap<String, String>,
    initial_cookies: &[SessionCookie],
) -> Result<()> {
    if !extra_headers.is_empty() {
        let mut hdr_obj = serde_json::Map::new();
        for (k, v) in extra_headers {
            if !k.trim().is_empty() {
                hdr_obj.insert(k.clone(), Value::String(v.clone()));
            }
        }
        if !hdr_obj.is_empty() {
            cdp.call(
                "Network.setExtraHTTPHeaders",
                json!({ "headers": Value::Object(hdr_obj) }),
                Some(session_id),
            )
            .await?;
        }
    }
    if !initial_cookies.is_empty() {
        let cdp_cookies: Vec<Value> = initial_cookies
            .iter()
            .filter(|c| !c.name.is_empty() && !c.domain.is_empty())
            .map(|c| {
                let mut obj = json!({
                    "name": c.name,
                    "value": c.value,
                    "domain": c.domain,
                    "path": if c.path.is_empty() { "/" } else { c.path.as_str() },
                    "secure": c.secure,
                    "httpOnly": c.http_only,
                });
                if let Some(ref ss) = c.same_site {
                    obj["sameSite"] = Value::String(ss.clone());
                }
                if let Some(exp) = c.expires {
                    obj["expires"] = json!(exp);
                }
                obj
            })
            .collect();
        if !cdp_cookies.is_empty() {
            cdp.call(
                "Network.setCookies",
                json!({ "cookies": cdp_cookies }),
                Some(session_id),
            )
            .await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_handoff_matches_cookie_domain_path_and_secure_flag() {
        let handoff = SessionHandoff {
            cookies: vec![
                SessionCookie {
                    name: "sid".into(),
                    value: "abc".into(),
                    domain: ".example.com".into(),
                    path: "/".into(),
                    secure: true,
                    http_only: true,
                    ..Default::default()
                },
                SessionCookie {
                    name: "pub".into(),
                    value: "123".into(),
                    domain: "app.example.com".into(),
                    path: "/api".into(),
                    secure: false,
                    http_only: false,
                    ..Default::default()
                },
                SessionCookie {
                    name: "other".into(),
                    value: "zzz".into(),
                    domain: "evil.com".into(),
                    path: "/".into(),
                    secure: false,
                    http_only: false,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            handoff
                .cookie_header_for_url("https://app.example.com/api/v1")
                .as_deref(),
            Some("sid=abc; pub=123")
        );
        // Secure cookie omitted on plain HTTP; path /home skips /api cookie
        assert_eq!(
            handoff.cookie_header_for_url("http://app.example.com/home"),
            None
        );
        assert_eq!(handoff.cookie_header_for_url("https://other.org/api"), None);
    }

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
