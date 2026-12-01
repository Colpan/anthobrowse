use crate::cdp::SessionNetworkTracker;
use crate::engine::ShellWorker;
use crate::proxy::{LocalProxyBridge, UpstreamProxy};
use crate::stealth::{apply_stealth_to_session, install_timer_accelerator, StealthProfile};
use crate::visibility::{
    build_visibility_query_js, build_visible_extract_js, ElementVisibility, VisibleExtractOptions,
    VisiblePageExtraction, STRIP_TRANSIENT_OVERLAYS_JS,
};
use anyhow::{anyhow, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

const BLOCKED_MEDIA_PATTERNS: &[&str] = &[
    // Binary images, fonts & media streams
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
    "*/favicon.ico",
    "*.bmp",
    "*.mp4",
    "*.mp4?*",
    "*.webm",
    "*.m3u8*",
    "*.mpd*",
    "*.mp3",
    "*.wav",
    "*.ogg",
    "*.woff",
    "*.woff2",
    "*.ttf",
    "*.otf",
    // Heavy third-party video embeds, 3D tours & ad/telemetry bloat
    "*googletagmanager.com*",
    "*google-analytics.com*",
    "*doubleclick.net*",
    "*connect.facebook.net*",
    "*analytics.tiktok.com*",
    "*clarity.ms*",
    "*hotjar.com*",
    "*player.vimeo.com*",
    "*youtube.com/embed*",
    "*wistia.com*",
    "*my.matterport.com*",
];

#[derive(Clone, Debug)]
pub struct SessionOptions {
    /// Optional per-session isolated proxy (`http://[user:pass@]host:port` or `socks5://...`).
    pub proxy: Option<UpstreamProxy>,
    /// Custom stealth profile (defaults to version-matched Chrome desktop profile).
    pub stealth: Option<StealthProfile>,
    /// Blocks heavy images, fonts, and media during paintless crawl; hydrated only inside the target viewport on screenshot.
    pub block_media_during_crawl: bool,
    /// Clamps delayed `setTimeout` triggers (`100ms..=10s` -> `<=35ms`) so timed promo banners/lazy hydrations mount immediately.
    pub accelerate_timers: bool,
    /// Proxy bypass list passed to Chromium (`""` routes internet traffic; `"<-loopback>"` also routes localhost).
    pub proxy_bypass_list: String,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            proxy: None,
            stealth: None,
            block_media_during_crawl: true,
            accelerate_timers: false,
            proxy_bypass_list: String::new(),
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
    /// Unblocks images and loads ONLY `<img>` elements currently intersecting the active viewport before painting, then re-blocks.
    pub hydrate_blocked_images: bool,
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
    accelerate_timers: bool,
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

        let target_res = worker
            .cdp
            .call(
                "Target.createTarget",
                json!({
                    "url": "about:blank",
                    "browserContextId": browser_context_id,
                    "width": profile.viewport_width,
                    "height": profile.viewport_height,
                    "enableBeginFrameControl": true
                }),
                None,
            )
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

        let net_tracker = worker.cdp.register_network_tracker(&session_id);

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
        worker
            .cdp
            .call("HeadlessExperimental.enable", json!({}), Some(&session_id))
            .await?;

        apply_stealth_to_session(&worker.cdp, &session_id, &profile).await?;
        if opts.accelerate_timers {
            install_timer_accelerator(&worker.cdp, &session_id).await?;
        }

        if opts.block_media_during_crawl {
            worker
                .cdp
                .call(
                    "Network.setBlockedURLs",
                    json!({ "urls": BLOCKED_MEDIA_PATTERNS }),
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
            accelerate_timers: opts.accelerate_timers,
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
    /// and CSS layout **without committing or painting pixels** (`noDisplayUpdates: true`).
    pub async fn tick_paintless(&self, frames: usize) -> Result<()> {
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
                        const el = document.querySelector({sel:?});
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
        // Two paintless ticks allow scroll events + IntersectionObserver callbacks + rAF mounts to settle
        self.tick_paintless(2).await?;
        Ok(())
    }

    pub async fn goto(&self, url: &str, ready_js_expr: Option<&str>) -> Result<()> {
        // Keep sending lightweight paintless BeginFrame ticks while Page.navigate is in flight
        // so surface commits / redirects never stall waiting on the paused 0-FPS frame clock!
        let nav_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let nav_done_bg = nav_done.clone();
        let worker_bg = self.worker.clone();
        let sid_bg = self.session_id.clone();
        let ticker = tokio::spawn(async move {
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
        });

        let nav_res = self
            .worker
            .cdp
            .call_timeout(
                "Page.navigate",
                json!({ "url": url }),
                Some(&self.session_id),
                Duration::from_secs(12),
            )
            .await;
        nav_done.store(true, Ordering::Relaxed);
        let _ = ticker.await;
        nav_res?;

        let check_expr = match ready_js_expr {
            Some(custom) => format!("document.readyState === 'complete' && !!({custom})"),
            None => "document.readyState === 'complete' && !!document.body && (document.body.children.length > 0)".to_string(),
        };

        let mut prev_dom_count = 0u64;
        let mut stable_checks = 0u32;
        for step in 0..75 {
            if step % 3 == 1 {
                let _ = self.tick_paintless(1).await;
            }
            if let Ok(val) = self.evaluate(&check_expr).await {
                if val == Value::Bool(true) {
                    break;
                }
            }
            // Fast DOM-stabilization exit when slow 3rd-party scripts hold `readyState` open
            // even though the page's visible DOM (>150 nodes) has already finished mounting!
            if ready_js_expr.is_none() && step >= 10 && step % 4 == 0 {
                if let Ok(cnt_val) = self.evaluate("document.querySelectorAll('*').length").await {
                    let cnt = cnt_val.as_u64().unwrap_or(0);
                    if cnt >= 150 && cnt == prev_dom_count {
                        stable_checks += 1;
                        if stable_checks >= 2 {
                            break;
                        }
                    } else {
                        stable_checks = 0;
                    }
                    prev_dom_count = cnt;
                }
            }
            tokio::time::sleep(Duration::from_millis(35)).await;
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

    /// **On-Demand Single-Frame Paint & Spot Screenshot:**
    /// 1. Scrolls to `scroll_to` (or auto-scrolls `selector_clip` into the viewport if offscreen!) using paintless ticks.
    /// 2. Optionally strips transient modals/sticky headers (`strip_overlays`).
    /// 3. Hydrates ONLY `<img>` elements intersecting the current viewport (`hydrate_blocked_images`).
    /// 4. Paints **one single frame** (`noDisplayUpdates: false`) and crops if `selector_clip` is set.
    /// 5. Re-locks media blocking and returns immediately to **0 FPS**.
    pub async fn capture_screenshot(&self, opts: ScreenshotOptions) -> Result<Vec<u8>> {
        // 1. Scroll-to-spot (explicit `scroll_to`, or auto-scroll offscreen `selector_clip`)
        if let Some(ref target) = opts.scroll_to {
            self.scroll_to_spot(target).await?;
        } else if let Some(ref sel) = opts.selector_clip {
            let needs_scroll = self
                .evaluate(&format!(
                    r#"(() => {{
                        const el = document.querySelector({sel:?});
                        if (!el) return false;
                        const r = el.getBoundingClientRect();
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

        // 2. Strip covering modals / sticky headers if requested (after scrolling so sticky bars are caught too)
        if opts.strip_overlays {
            let _ = self.strip_transient_overlays().await?;
        }

        // 3. Hydrate ONLY `<img>` elements intersecting the active viewport (avoids fetching offscreen page images!)
        if self.media_blocked && opts.hydrate_blocked_images {
            self.worker
                .cdp
                .call(
                    "Network.setBlockedURLs",
                    json!({ "urls": [] }),
                    Some(&self.session_id),
                )
                .await?;

            let reload_viewport_imgs_js = r#"Promise.race([
                Promise.all(Array.from(document.querySelectorAll('img')).map(img => {
                    const src = img.getAttribute('src');
                    if (!src) return Promise.resolve();
                    const r = img.getBoundingClientRect();
                    const vh = window.innerHeight || 1080;
                    const vw = window.innerWidth || 1920;
                    // Skip images outside the current viewport!
                    if (r.bottom < -64 || r.top > vh + 64 || r.right < -64 || r.left > vw + 64) {
                        return Promise.resolve();
                    }
                    if (img.complete && img.naturalWidth > 0) return Promise.resolve();
                    return new Promise(res => {
                        img.onload = () => res();
                        img.onerror = () => res();
                        img.src = src;
                    });
                })),
                new Promise(res => setTimeout(res, 1500))
            ])"#;
            let _ = self.evaluate(reload_viewport_imgs_js).await;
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
        let mut screenshot_spec = json!({ "format": effective_fmt });
        if opts.selector_clip.is_none() {
            if let Some(q) = quality_val {
                screenshot_spec["quality"] = json!(q);
            }
        }

        // 4. Execute ONE single painted frame (`noDisplayUpdates: false`)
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
                    Duration::from_secs(15),
                )
                .await?
        };
        self.painted_frames.fetch_add(1, Ordering::Relaxed);

        let b64 = frame_res
            .get("screenshotData")
            .and_then(|s| s.as_str())
            .ok_or_else(|| anyhow!("beginFrame returned no screenshotData (raw={frame_res})"))?;
        let full_bytes = B64.decode(b64)?;

        let bytes = if let Some(ref sel) = opts.selector_clip {
            let rect_val = self
                .evaluate(&format!(
                    r#"(() => {{
                        const el = document.querySelector({sel:?});
                        if (!el) return null;
                        const r = el.getBoundingClientRect();
                        return {{ x: Math.max(0, Math.floor(r.left)), y: Math.max(0, Math.floor(r.top)), w: Math.max(1, Math.ceil(r.width)), h: Math.max(1, Math.ceil(r.height)) }};
                    }})()"#
                ))
                .await?;
            if rect_val.is_null() {
                return Err(anyhow!("selector_clip element not found: {sel}"));
            }
            let cx = rect_val.get("x").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let cy = rect_val.get("y").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let cw = rect_val.get("w").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
            let ch = rect_val.get("h").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
            crop_png_buffer(&full_bytes, cx, cy, cw, ch)?
        } else {
            full_bytes
        };

        // 5. Re-lock media blocker immediately so subsequent navigation stays zero-decode & paintless
        if self.media_blocked && opts.hydrate_blocked_images {
            let _ = self
                .worker
                .cdp
                .call(
                    "Network.setBlockedURLs",
                    json!({ "urls": BLOCKED_MEDIA_PATTERNS }),
                    Some(&self.session_id),
                )
                .await;
        }

        Ok(bytes)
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
