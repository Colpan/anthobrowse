use crate::cdp::SessionNetworkTracker;
use crate::engine::ShellWorker;
use crate::proxy::{LocalProxyBridge, UpstreamProxy};
use crate::stealth::{apply_stealth_to_session, install_timer_accelerator, StealthProfile};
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
use std::sync::Arc;
use std::time::{Duration, Instant};

const BLOCKED_MEDIA_PATTERNS: &[&str] = &[
    // Binary images & media streams (fonts & tag managers are intentionally NOT blocked by default)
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
    /// Block images and audio/video media during crawl (default `true`; hydrated on demand for screenshots).
    pub block_media_during_crawl: bool,
    /// Block webfonts (`*.woff*`, `*.ttf`, `*.otf`). Default `false` so layout metrics stay intact.
    pub block_fonts: bool,
    /// Block common analytics/tag-manager scripts (`googletagmanager.com`, etc.). Default `false` so
    /// tag-manager-injected popups/widgets are preserved unless explicitly blocked.
    pub block_trackers: bool,
    pub accelerate_timers: bool,
    pub proxy_bypass_list: String,
    /// Navigation CDP timeout in milliseconds (default `45_000` for slow residential proxies).
    pub navigation_timeout_ms: u64,
    /// DOM/selector readiness loop timeout in milliseconds (default `15_000`).
    pub ready_timeout_ms: u64,
    /// Additional URL patterns to block via `Network.setBlockedURLs`.
    pub extra_blocked_urls: Vec<String>,
    /// URL substring or `*` wildcard patterns for XHR/Fetch JSON capture via `take_captured_responses`.
    pub capture_url_patterns: Vec<String>,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            proxy: None,
            stealth: None,
            block_media_during_crawl: true,
            block_fonts: false,
            block_trackers: false,
            accelerate_timers: false,
            proxy_bypass_list: String::new(),
            navigation_timeout_ms: 45_000,
            ready_timeout_ms: 15_000,
            extra_blocked_urls: Vec::new(),
            capture_url_patterns: Vec::new(),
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
        #[serde(default = "default_png_str")]
        format: String,
        #[serde(default = "default_q82")]
        quality: u8,
        #[serde(default)]
        strip_overlays: bool,
        #[serde(default = "default_true_step")]
        hydrate_blocked_images: bool,
        #[serde(default)]
        full_page: bool,
        #[serde(default)]
        scroll_to: Option<ScrollTarget>,
        #[serde(default)]
        selector_clip: Option<String>,
    },
}

fn default_wait_ms() -> u64 {
    5000
}
fn default_png_str() -> String {
    "png".to_string()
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
            extracted: None,
            visible_page: None,
            html_result: None,
            visibility: Vec::new(),
            screenshot_index: None,
        }
    }
}

/// Controls how `force_dynamic_load` triggers scroll-gated, CSS-animated, and network-deferred content at 0 FPS.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DynamicLoadOptions {
    /// Forces CSS `transition-duration` and `animation-duration` to `0.001s` so fade-ins snap immediately to `opacity: 1`.
    #[serde(default = "default_true_dl")]
    pub snap_css_transitions: bool,
    /// Steps down `document.documentElement.scrollHeight` with paintless ticks to trigger `IntersectionObserver` & `scroll` listeners.
    #[serde(default = "default_true_dl")]
    pub scroll_sweep: bool,
    /// Maximum viewport-sized scroll steps during `scroll_sweep` (caps work on ultra-long pages).
    #[serde(default = "default_scroll_steps")]
    pub max_scroll_steps: usize,
    /// Maximum milliseconds to wait for newly triggered XHR/Fetch requests to settle after scroll/timer forcing.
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
    650
}

impl Default for DynamicLoadOptions {
    fn default() -> Self {
        Self {
            snap_css_transitions: true,
            scroll_sweep: true,
            max_scroll_steps: 14,
            network_settle_ms: 650,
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
    /// Unblocks images and loads intersecting `<img>` elements (or all `<img>` when `full_page` is true) before painting, then re-blocks.
    pub hydrate_blocked_images: bool,
    /// Capture full document (`scrollWidth x scrollHeight`, capped at `16384px`) instead of a single `1920x1080` viewport.
    pub full_page: bool,
    /// Optional spot to scroll into view (paintlessly!) before painting the frame.
    /// Note: If `selector_clip` is set and `scroll_to` is `None`, `capture_screenshot` automatically scrolls `selector_clip` into view if offscreen!
    pub scroll_to: Option<ScrollTarget>,
    /// Optional CSS selector to crop the screenshot around a specific element on the page.
    pub selector_clip: Option<String>,
}

impl Default for ScreenshotOptions {
    fn default() -> Self {
        Self {
            format: ImageFormat::Png,
            strip_overlays: false,
            hydrate_blocked_images: true,
            full_page: false,
            scroll_to: None,
            selector_clip: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionTelemetry {
    pub worker_seq: u64,
    pub worker_pid: u32,
    pub paintless_ticks: u64,
    pub painted_frames: u64,
}

/// An isolated `BrowserContext` + tab running at **0 FPS (zero pixel painting)**
/// until `capture_screenshot` explicitly triggers a single painted frame.
pub struct CrawlSession {
    worker: Arc<ShellWorker>,
    browser_context_id: String,
    target_id: String,
    session_id: String,
    media_blocked: bool,
    block_fonts: bool,
    block_trackers: bool,
    extra_blocked_urls: Vec<String>,
    accelerate_timers: bool,
    navigation_timeout_ms: u64,
    ready_timeout_ms: u64,
    net_tracker: Arc<SessionNetworkTracker>,
    _proxy_bridge: Option<LocalProxyBridge>,
    paintless_ticks: AtomicU64,
    painted_frames: AtomicU64,
    closed: bool,
}

impl CrawlSession {
    pub(crate) async fn create(worker: Arc<ShellWorker>, opts: SessionOptions) -> Result<Self> {
        let profile = opts
            .stealth
            .unwrap_or_else(|| StealthProfile::default_for_version(&worker.chrome_version));

        let proxy_bridge = match opts.proxy {
            Some(up) => Some(LocalProxyBridge::start(up).await?),
            None => None,
        };

        let mut ctx_params = json!({ "disposeOnDetach": true });
        if let Some(ref bridge) = proxy_bridge {
            ctx_params["proxyServer"] = Value::String(bridge.browser_context_proxy_arg());
            if !opts.proxy_bypass_list.is_empty() {
                ctx_params["proxyBypassList"] = Value::String(opts.proxy_bypass_list);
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
        if worker.is_begin_frame_controlled {
            worker
                .cdp
                .call("HeadlessExperimental.enable", json!({}), Some(&session_id))
                .await?;
        }

        apply_stealth_to_session(&worker.cdp, &session_id, &profile).await?;
        if opts.accelerate_timers {
            install_timer_accelerator(&worker.cdp, &session_id).await?;
        }

        let initial_blocked = build_blocked_urls(
            opts.block_media_during_crawl,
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

        Ok(Self {
            worker,
            browser_context_id,
            target_id,
            session_id,
            media_blocked: opts.block_media_during_crawl,
            block_fonts: opts.block_fonts,
            block_trackers: opts.block_trackers,
            extra_blocked_urls: opts.extra_blocked_urls,
            accelerate_timers: opts.accelerate_timers,
            navigation_timeout_ms: opts.navigation_timeout_ms.max(1000),
            ready_timeout_ms: opts.ready_timeout_ms.max(500),
            net_tracker,
            _proxy_bridge: proxy_bridge,
            paintless_ticks: AtomicU64::new(0),
            painted_frames: AtomicU64::new(0),
            closed: false,
        })
    }

    pub fn telemetry(&self) -> SessionTelemetry {
        SessionTelemetry {
            worker_seq: self.worker.worker_seq,
            worker_pid: self.worker.pid(),
            paintless_ticks: self.paintless_ticks.load(Ordering::Relaxed),
            painted_frames: self.painted_frames.load(Ordering::Relaxed),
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
        nav_res?;

        let check_expr = if let Some(sel) = ready_selector {
            let custom_clause = ready_js_expr
                .map(|c| format!("&& !!({c})"))
                .unwrap_or_default();
            format!(
                r#"(() => {{
                    {DEEP_QUERY_HELPERS_JS}
                    const el = deepQuerySelector({sel:?});
                    return !!el {custom_clause};
                }})()"#
            )
        } else if let Some(custom) = ready_js_expr {
            format!("document.readyState === 'complete' && !!({custom})")
        } else {
            "document.readyState === 'complete' && !!document.body && (document.body.children.length > 0)".to_string()
        };

        let deadline = Instant::now() + Duration::from_millis(self.ready_timeout_ms);
        let mut prev_dom_count = 0u64;
        let mut stable_checks = 0u32;
        let mut step = 0usize;
        while Instant::now() < deadline {
            if step % 3 == 1 {
                let _ = self.tick_paintless(1).await;
            }
            if let Ok(val) = self.evaluate(&check_expr).await {
                if val == Value::Bool(true) {
                    break;
                }
            }
            if ready_js_expr.is_none()
                && ready_selector.is_none()
                && step >= 12
                && step.is_multiple_of(5)
            {
                if let Ok(cnt_val) = self.evaluate("document.querySelectorAll('*').length").await {
                    let cnt = cnt_val.as_u64().unwrap_or(0);
                    if cnt >= 150 && cnt == prev_dom_count {
                        stable_checks += 1;
                        if stable_checks >= 3 {
                            break;
                        }
                    } else {
                        stable_checks = 0;
                    }
                    prev_dom_count = cnt;
                }
            }
            step += 1;
            tokio::time::sleep(Duration::from_millis(40)).await;
        }

        let _ = self.tick_paintless(1).await;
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
                .evaluate(
                    r#"(() => {
                        if (!document.getElementById('__anthobrowse_instant_css')) {
                            const st = document.createElement('style');
                            st.id = '__anthobrowse_instant_css';
                            st.textContent = '*, *::before, *::after { transition-duration: 0.001s !important; transition-delay: 0s !important; animation-duration: 0.001s !important; animation-delay: 0s !important; scroll-behavior: auto !important; }';
                            (document.head || document.documentElement).appendChild(st);
                        }
                    })()"#,
                )
                .await;
        }

        if opts.scroll_sweep {
            let geom = self
                .evaluate(
                    r#"(() => {
                        const sh = Math.max(
                            document.documentElement ? document.documentElement.scrollHeight : 0,
                            document.body ? document.body.scrollHeight : 0
                        );
                        const vh = window.innerHeight || 1080;
                        return { sh, vh };
                    })()"#,
                )
                .await?;
            let sh = geom.get("sh").and_then(|v| v.as_f64()).unwrap_or(1080.0);
            let vh = geom
                .get("vh")
                .and_then(|v| v.as_f64())
                .unwrap_or(1080.0)
                .max(200.0);

            if sh > vh {
                let max_steps = opts.max_scroll_steps.max(1);
                let step_px = ((sh - vh) / (max_steps as f64)).max(vh * 0.85);
                let mut y = step_px;
                let mut steps = 0usize;
                while y <= sh + 1.0 && steps < max_steps {
                    let target_y = y.min(sh);
                    let _ = self
                        .evaluate(&format!(
                            "window.scrollTo({{ left: 0, top: {target_y}, behavior: 'instant' }}); window.dispatchEvent(new Event('scroll'));"
                        ))
                        .await;
                    let _ = self.tick_paintless(1).await;
                    y += step_px;
                    steps += 1;
                }
                let _ = self
                    .evaluate("window.scrollTo({ left: 0, top: 0, behavior: 'instant' }); window.dispatchEvent(new Event('scroll'));")
                    .await;
                let _ = self.tick_paintless(1).await;
            }
        }

        if opts.network_settle_ms > 0 {
            self.net_tracker
                .wait_quiescent(
                    1,
                    Duration::from_millis(150),
                    Duration::from_millis(opts.network_settle_ms),
                )
                .await;
            let _ = self.tick_paintless(1).await;
        }

        Ok(())
    }

    /// **On-Demand Single-Frame Paint (Viewport or Full Page):**
    /// 1. Scrolls to `scroll_to` (or auto-scrolls `selector_clip` into view; resets to top when `full_page` is set).
    /// 2. Optionally strips transient modals/sticky headers (`strip_overlays`).
    /// 3. Hydrates blocked `<img>` elements (only intersecting viewport unless `full_page` is true).
    /// 4. Paints **one single frame** (`HeadlessExperimental.beginFrame` or `Page.captureScreenshot` in `HeadedChrome`),
    ///    using temporary full-document device metrics when `full_page` is set under `HeadlessShell0Fps`.
    /// 5. Restores viewport metrics + blocked URL rules and returns to **0 FPS**.
    pub async fn capture_screenshot(&self, opts: ScreenshotOptions) -> Result<Vec<u8>> {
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

        if opts.strip_overlays {
            let _ = self.strip_transient_overlays().await?;
        }

        if self.media_blocked && opts.hydrate_blocked_images {
            let unblocked_media = build_blocked_urls(
                false,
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

            let hydrate_all = opts.full_page;
            let wait_ms = if hydrate_all { 2200 } else { 1500 };
            let reload_imgs_js = format!(
                r#"(() => {{
                    const HYDRATE_ALL = {hydrate_all};
                    {DEEP_QUERY_HELPERS_JS}
                    const imgs = deepQuerySelectorAll('img', document, 0);
                    return Promise.race([
                        Promise.all(imgs.map(img => {{
                            const src = img.getAttribute('src');
                            if (!src) return Promise.resolve();
                            if (!HYDRATE_ALL) {{
                                const r = getViewportRect(img);
                                const vh = window.innerHeight || 1080;
                                const vw = window.innerWidth || 1920;
                                if (r.bottom < -64 || r.top > vh + 64 || r.right < -64 || r.left > vw + 64) {{
                                    return Promise.resolve();
                                }}
                            }}
                            if (img.complete && img.naturalWidth > 0) return Promise.resolve();
                            return new Promise(res => {{
                                img.onload = () => res();
                                img.onerror = () => res();
                                img.src = src;
                            }});
                        }})),
                        new Promise(res => setTimeout(res, {wait_ms}))
                    ]);
                }})()"#
            );
            let _ = self.evaluate(&reload_imgs_js).await;
            let _ = self.tick_paintless(1).await;
        }

        let (fmt_str, quality_val) = match opts.format {
            ImageFormat::Png => ("png", None),
            ImageFormat::Jpeg(q) => ("jpeg", Some(q.clamp(1, 100))),
        };
        let effective_fmt = if opts.selector_clip.is_some() {
            "png"
        } else {
            fmt_str
        };

        let mut resized_for_full_page = false;
        let capture_result: Result<Vec<u8>> = async {
            if self.worker.is_begin_frame_controlled {
                if opts.full_page {
                    let dims = self
                        .evaluate(
                            r#"(() => ({
                                w: Math.max(1920, Math.min(16384, Math.ceil(document.documentElement.scrollWidth || 1920))),
                                h: Math.max(1080, Math.min(16384, Math.ceil(Math.max(
                                    document.body ? document.body.scrollHeight : 0,
                                    document.documentElement ? document.documentElement.scrollHeight : 0
                                ))))
                            }))()"#,
                        )
                        .await?;
                    let fw = dims.get("w").and_then(|v| v.as_u64()).unwrap_or(1920);
                    let fh = dims.get("h").and_then(|v| v.as_u64()).unwrap_or(1080);
                    self.worker
                        .cdp
                        .call(
                            "Emulation.setDeviceMetricsOverride",
                            json!({
                                "width": fw,
                                "height": fh,
                                "deviceScaleFactor": 1,
                                "mobile": false
                            }),
                            Some(&self.session_id),
                        )
                        .await?;
                    resized_for_full_page = true;
                    let _ = self.tick_paintless(1).await;
                }

                let mut screenshot_spec = json!({ "format": effective_fmt });
                if opts.selector_clip.is_none() {
                    if let Some(q) = quality_val {
                        screenshot_spec["quality"] = json!(q);
                    }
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
                let b64 = frame_res
                    .get("screenshotData")
                    .and_then(|s| s.as_str())
                    .ok_or_else(|| {
                        anyhow!("beginFrame returned no screenshotData (raw={frame_res})")
                    })?;
                Ok(B64.decode(b64)?)
            } else {
                let mut params = json!({
                    "format": effective_fmt,
                    "fromSurface": true,
                    "captureBeyondViewport": opts.full_page
                });
                if opts.selector_clip.is_none() {
                    if let Some(q) = quality_val {
                        params["quality"] = json!(q);
                    }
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
                    .ok_or_else(|| {
                        anyhow!("Page.captureScreenshot returned no data (raw={cap_res})")
                    })?;
                Ok(B64.decode(b64)?)
            }
        }
        .await;

        let final_bytes = match capture_result {
            Ok(full_bytes) => {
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
                        crop_png_buffer(&full_bytes, cx, cy, cw, ch)
                    }
                } else {
                    Ok(full_bytes)
                }
            }
            Err(e) => Err(e),
        };

        if resized_for_full_page {
            let _ = self
                .worker
                .cdp
                .call(
                    "Emulation.clearDeviceMetricsOverride",
                    json!({}),
                    Some(&self.session_id),
                )
                .await;
        }

        if self.media_blocked && opts.hydrate_blocked_images {
            let restored = build_blocked_urls(
                true,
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
    /// screenshots inside this single isolated `CrawlSession` at 0 FPS.
    pub async fn run_steps(&self, steps: &[CrawlStep]) -> Result<(Vec<StepOutput>, Vec<Vec<u8>>)> {
        let mut outputs = Vec::with_capacity(steps.len());
        let mut screenshots = Vec::new();

        for (step_index, step) in steps.iter().enumerate() {
            let mut out = StepOutput::new(step_index, "");
            match step {
                CrawlStep::Goto {
                    url,
                    ready_js,
                    ready_selector,
                } => {
                    self.goto_ready(url, ready_js.as_deref(), ready_selector.as_deref())
                        .await?;
                    out.action = "goto".to_string();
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
                    self.net_tracker
                        .wait_quiescent(1, Duration::from_millis(80), Duration::from_millis(500))
                        .await;
                    let _ = self.tick_paintless(1).await;
                    out.action = "click".to_string();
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
                    out.action = "fill".to_string();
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
                    out.action = "select".to_string();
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
                    out.action = "wait_for_selector".to_string();
                }
                CrawlStep::Sleep { ms } => {
                    tokio::time::sleep(Duration::from_millis(*ms)).await;
                    let _ = self.tick_paintless(1).await;
                    out.action = "sleep".to_string();
                }
                CrawlStep::ScrollTo { target } => {
                    self.scroll_to_spot(target).await?;
                    out.action = "scroll_to".to_string();
                }
                CrawlStep::ForceDynamic { options } => {
                    self.force_dynamic_load(options).await?;
                    out.action = "force_dynamic".to_string();
                }
                CrawlStep::ExtractVisible { options } => {
                    out.visible_page = Some(self.extract_visible(options.clone()).await?);
                    out.action = "extract_visible".to_string();
                }
                CrawlStep::ExtractHtml { options } => {
                    out.html_result = Some(self.extract_html(options.clone()).await?);
                    out.action = "extract_html".to_string();
                }
                CrawlStep::QueryVisibility { selectors } => {
                    let refs: Vec<&str> = selectors.iter().map(String::as_str).collect();
                    out.visibility = self.query_visibility(&refs).await?;
                    out.action = "query_visibility".to_string();
                }
                CrawlStep::Evaluate { expression } => {
                    out.extracted = Some(self.evaluate(expression).await?);
                    out.action = "evaluate".to_string();
                }
                CrawlStep::CaptureScreenshot {
                    format,
                    quality,
                    strip_overlays,
                    hydrate_blocked_images,
                    full_page,
                    scroll_to,
                    selector_clip,
                } => {
                    let fmt = if format.eq_ignore_ascii_case("jpeg")
                        || format.eq_ignore_ascii_case("jpg")
                    {
                        ImageFormat::Jpeg(*quality)
                    } else {
                        ImageFormat::Png
                    };
                    let bytes = self
                        .capture_screenshot(ScreenshotOptions {
                            format: fmt,
                            strip_overlays: *strip_overlays,
                            hydrate_blocked_images: *hydrate_blocked_images,
                            full_page: *full_page,
                            scroll_to: scroll_to.clone(),
                            selector_clip: selector_clip.clone(),
                        })
                        .await?;
                    let idx = screenshots.len();
                    screenshots.push(bytes);
                    out.screenshot_index = Some(idx);
                    out.action = "capture_screenshot".to_string();
                }
            }
            outputs.push(out);
        }

        Ok((outputs, screenshots))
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
        )
        .await;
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
            tokio::spawn(async move {
                dispose_cdp_session(&worker, &sid, &tid, &cid).await;
            });
        }
    }
}

async fn dispose_cdp_session(
    worker: &ShellWorker,
    session_id: &str,
    target_id: &str,
    browser_context_id: &str,
) {
    worker.cdp.unregister_network_tracker(session_id);
    let _ = worker
        .cdp
        .call("Target.closeTarget", json!({ "targetId": target_id }), None)
        .await;
    let _ = worker
        .cdp
        .call(
            "Target.disposeBrowserContext",
            json!({ "browserContextId": browser_context_id }),
            None,
        )
        .await;
    if worker.active_sessions.fetch_sub(1, Ordering::AcqRel) == 1 {
        worker.session_drained.notify_waiters();
    }
}

fn crop_png_buffer(png_bytes: &[u8], x: u32, y: u32, w: u32, h: u32) -> Result<Vec<u8>> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = decoder.read_info()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf)?;
    let bpp = match info.color_type {
        png::ColorType::Rgba => 4usize,
        png::ColorType::Rgb => 3usize,
        png::ColorType::GrayscaleAlpha => 2usize,
        png::ColorType::Grayscale => 1usize,
        _ => 4usize,
    };
    let src_w = info.width;
    let src_h = info.height;
    let cx = x.min(src_w.saturating_sub(1));
    let cy = y.min(src_h.saturating_sub(1));
    let cw = w.min(src_w - cx).max(1);
    let ch = h.min(src_h - cy).max(1);

    let mut cropped = Vec::with_capacity((cw * ch) as usize * bpp);
    let row_stride = src_w as usize * bpp;
    for row in cy..(cy + ch) {
        let start = (row as usize * row_stride) + (cx as usize * bpp);
        let end = start + (cw as usize * bpp);
        cropped.extend_from_slice(&buf[start..end]);
    }

    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, cw, ch);
        encoder.set_color(info.color_type);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&cropped)?;
    }
    Ok(out)
}

fn build_blocked_urls(
    block_media: bool,
    block_fonts: bool,
    block_trackers: bool,
    extra: &[String],
) -> Vec<String> {
    let mut urls = Vec::new();
    if block_media {
        urls.extend(BLOCKED_MEDIA_PATTERNS.iter().map(|s| (*s).to_string()));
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
