//! Native Firefox (and Camoufox) headless browser backend via W3C WebDriver BiDi.
//!
//! Connects directly to Firefox's built-in `--remote-debugging-port` WebSocket (`/session`)
//! without requiring `geckodriver`. Shares Anthobrowse's exact JS visibility, action-probe,
//! structured-data, screenshot-encoding, SSRF-validation, proxy-bridge, and session-handoff
//! layers so callers get an identical output schema across Chromium (CDP) and Firefox (BiDi).

use crate::action_probe::{build_action_probe_js, ActionProbeOptions, ActionSnapshot};
use crate::cdp::SessionNetworkTracker;
use crate::proxy::LocalProxyBridge;
use crate::screenshot::{crop_image_buffer, downscale_image_buffer};
use crate::session::{
    ImageFormat, ScreenshotOptions, SessionCookie, SessionHandoff, SessionOptions, SessionTelemetry,
};
use crate::structured::{StructuredPageData, EXTRACT_STRUCTURED_JS};
use crate::visibility::{
    build_html_extract_js, build_visibility_query_js, build_visible_extract_js, ElementVisibility,
    HtmlExtractOptions, HtmlExtractionResult, VisibleExtractOptions, VisiblePageExtraction,
    STRIP_TRANSIENT_OVERLAYS_JS,
};
use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio_tungstenite::tungstenite::{protocol::WebSocketConfig, Message};

/// Locates a local Firefox (or Camoufox) binary via `FIREFOX_BIN`, Playwright cache, or standard OS paths.
pub fn locate_firefox_binary() -> Result<PathBuf> {
    if let Ok(p) = env::var("FIREFOX_BIN") {
        let pb = PathBuf::from(p.trim());
        if pb.exists() {
            return Ok(pb);
        }
    }

    // Check Playwright's preinstalled Firefox directories (e.g. /opt/ms-playwright/firefox-*/firefox/firefox).
    for pw_root in [
        PathBuf::from("/opt/ms-playwright"),
        env::var("PLAYWRIGHT_BROWSERS_PATH")
            .map(PathBuf::from)
            .unwrap_or_default(),
        env::var("HOME")
            .map(|h| PathBuf::from(h).join(".cache/ms-playwright"))
            .unwrap_or_default(),
    ] {
        if pw_root.as_os_str().is_empty() || !pw_root.is_dir() {
            continue;
        }
        if let Ok(entries) = std::fs::read_dir(&pw_root) {
            let mut dirs: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("firefox-"))
                })
                .collect();
            dirs.sort();
            dirs.reverse();
            for d in dirs {
                for rel in [
                    "firefox/firefox",
                    "firefox/firefox.exe",
                    "firefox/Nightly.app/Contents/MacOS/firefox",
                ] {
                    let cand = d.join(rel);
                    if cand.exists() {
                        return Ok(cand);
                    }
                }
            }
        }
    }

    let candidates = [
        "/usr/bin/firefox",
        "/usr/bin/firefox-esr",
        "/snap/bin/firefox",
        "/Applications/Firefox.app/Contents/MacOS/firefox",
        r"C:\Program Files\Mozilla Firefox\firefox.exe",
        r"C:\Program Files (x86)\Mozilla Firefox\firefox.exe",
    ];
    for c in candidates {
        let p = PathBuf::from(c);
        if p.exists() {
            return Ok(p);
        }
    }

    bail!("Could not find a Firefox binary. Set FIREFOX_BIN or pass --firefox-bin <path>.")
}

fn pick_free_port() -> Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    Ok(listener.local_addr()?.port())
}

/// Multiplexed W3C WebDriver BiDi WebSocket client (`ws://127.0.0.1:<port>/session`).
pub struct BiDiConnection {
    next_id: AtomicU64,
    tx: mpsc::UnboundedSender<Message>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
    trackers: Arc<Mutex<HashMap<String, Arc<SessionNetworkTracker>>>>,
    disconnected: Arc<AtomicBool>,
    close_notify: Arc<Notify>,
}

impl BiDiConnection {
    pub async fn connect(ws_url: &str) -> Result<Arc<Self>> {
        let ws_cfg = WebSocketConfig {
            max_message_size: Some(64 * 1024 * 1024),
            max_frame_size: Some(64 * 1024 * 1024),
            ..Default::default()
        };
        let (ws_stream, _) =
            tokio_tungstenite::connect_async_with_config(ws_url, Some(ws_cfg), true)
                .await
                .with_context(|| {
                    format!("Failed connecting WebDriver BiDi WebSocket to {ws_url}")
                })?;

        let (mut write, mut read) = ws_stream.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let trackers: Arc<Mutex<HashMap<String, Arc<SessionNetworkTracker>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let disconnected = Arc::new(AtomicBool::new(false));
        let close_notify = Arc::new(Notify::new());

        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if write.send(msg).await.is_err() {
                    break;
                }
            }
        });

        let pending_r = pending.clone();
        let trackers_r = trackers.clone();
        let disc_r = disconnected.clone();
        let notify_r = close_notify.clone();
        tokio::spawn(async move {
            while let Some(Ok(msg)) = read.next().await {
                let Message::Text(txt) = msg else { continue };
                let Ok(val) = serde_json::from_str::<Value>(&txt) else {
                    continue;
                };
                if let Some(id) = val.get("id").and_then(|v| v.as_u64()) {
                    if let Some(waiter) = pending_r.lock().ok().and_then(|mut m| m.remove(&id)) {
                        let _ = waiter.send(val);
                    }
                } else if val.get("type").and_then(Value::as_str) == Some("event") {
                    dispatch_bidi_event(&trackers_r, &val);
                }
            }
            disc_r.store(true, Ordering::Release);
            if let Ok(mut m) = pending_r.lock() {
                m.clear();
            }
            notify_r.notify_waiters();
        });

        Ok(Arc::new(Self {
            next_id: AtomicU64::new(1),
            tx,
            pending,
            trackers,
            disconnected,
            close_notify,
        }))
    }

    pub fn is_disconnected(&self) -> bool {
        self.disconnected.load(Ordering::Acquire)
    }

    pub fn close_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.close_notify.notified()
    }

    pub fn register_tracker(&self, context_id: &str) -> Arc<SessionNetworkTracker> {
        let tracker = Arc::new(SessionNetworkTracker::new(Vec::new()));
        tracker.set_main_frame_id(context_id);
        if let Ok(mut map) = self.trackers.lock() {
            map.insert(context_id.to_string(), tracker.clone());
        }
        tracker
    }

    pub fn unregister_tracker(&self, context_id: &str) {
        if let Ok(mut map) = self.trackers.lock() {
            map.remove(context_id);
        }
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.call_timeout(method, params, Duration::from_secs(20))
            .await
    }

    pub async fn call_timeout(
        &self,
        method: &str,
        params: Value,
        timeout_dur: Duration,
    ) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        let (otx, orx) = oneshot::channel();
        self.pending
            .lock()
            .map_err(|_| anyhow!("BiDi pending map poisoned"))?
            .insert(id, otx);
        self.tx
            .send(Message::Text(payload.to_string()))
            .map_err(|_| anyhow!("BiDi WebSocket writer closed"))?;

        let mut resp = match tokio::time::timeout(timeout_dur, orx).await {
            Ok(Ok(v)) => v,
            Ok(Err(_)) => return Err(anyhow!("BiDi response channel dropped on {method}")),
            Err(_) => {
                if let Ok(mut m) = self.pending.lock() {
                    m.remove(&id);
                }
                return Err(anyhow!("BiDi timeout ({timeout_dur:?}) on {method}"));
            }
        };

        if resp.get("type").and_then(Value::as_str) == Some("error") {
            let err = resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let msg = resp
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default();
            return Err(anyhow!("BiDi error on {method}: {err}: {msg}"));
        }
        Ok(resp
            .as_object_mut()
            .and_then(|obj| obj.remove("result"))
            .unwrap_or(Value::Null))
    }
}

fn dispatch_bidi_event(
    trackers: &Arc<Mutex<HashMap<String, Arc<SessionNetworkTracker>>>>,
    val: &Value,
) {
    let Some(method) = val.get("method").and_then(Value::as_str) else {
        return;
    };
    let Some(params) = val.get("params") else {
        return;
    };
    let Some(ctx) = params.get("context").and_then(Value::as_str) else {
        return;
    };
    let Some(tracker) = trackers.lock().ok().and_then(|m| m.get(ctx).cloned()) else {
        return;
    };
    let req_id = params
        .pointer("/request/request")
        .and_then(Value::as_str)
        .unwrap_or("");
    if req_id.is_empty() {
        return;
    }
    let url = params
        .pointer("/request/url")
        .and_then(Value::as_str)
        .unwrap_or("");
    let is_nav = params.get("navigation").and_then(Value::as_str).is_some();

    match method {
        "network.beforeRequestSent" => {
            let rtype = if is_nav { "Document" } else { "Other" };
            tracker.record_bidi_request(req_id, true, is_nav, 0, Some((rtype, url)));
        }
        "network.responseCompleted" => {
            let status = params
                .pointer("/response/status")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u16;
            let bytes = params
                .pointer("/response/bytesReceived")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let mime = params
                .pointer("/response/mimeType")
                .and_then(Value::as_str)
                .unwrap_or("");
            if is_nav && status > 0 {
                tracker.record_bidi_main_response(ctx, url, status, mime);
            }
            tracker.record_bidi_request(req_id, false, is_nav, bytes, None);
        }
        "network.fetchError" => {
            tracker.record_bidi_request(req_id, false, is_nav, 0, None);
        }
        _ => {}
    }
}

/// Converts a W3C WebDriver BiDi `RemoteValue` into a standard `serde_json::Value`.
pub(crate) fn bidi_remote_value_to_json(val: &Value) -> Value {
    let Some(ty) = val.get("type").and_then(Value::as_str) else {
        return Value::Null;
    };
    match ty {
        "undefined" | "null" => Value::Null,
        "boolean" => val.get("value").cloned().unwrap_or(Value::Null),
        "number" => match val.get("value") {
            Some(Value::Number(n)) => Value::Number(n.clone()),
            _ => Value::Null,
        },
        "string" => val.get("value").cloned().unwrap_or(Value::Null),
        "array" => {
            let items = val
                .get("value")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(bidi_remote_value_to_json).collect())
                .unwrap_or_default();
            Value::Array(items)
        }
        "object" => {
            let mut map = serde_json::Map::new();
            if let Some(pairs) = val.get("value").and_then(Value::as_array) {
                for pair in pairs {
                    if let Some(kv) = pair.as_array() {
                        if kv.len() == 2 {
                            let key = kv[0]
                                .as_str()
                                .map(str::to_string)
                                .or_else(|| {
                                    kv[0]
                                        .get("value")
                                        .and_then(Value::as_str)
                                        .map(str::to_string)
                                })
                                .unwrap_or_default();
                            map.insert(key, bidi_remote_value_to_json(&kv[1]));
                        }
                    }
                }
            }
            Value::Object(map)
        }
        _ => Value::Null,
    }
}

/// Configuration for [`FirefoxEngine`].
#[derive(Clone, Debug, Default)]
pub struct FirefoxConfig {
    /// Optional explicit path to Firefox or Camoufox binary (auto-detected if `None`).
    pub binary_path: Option<PathBuf>,
}

/// Headless Firefox (or Camoufox) worker managed over native W3C WebDriver BiDi.
pub struct FirefoxEngine {
    pub bidi: Arc<BiDiConnection>,
    pub browser_version: String,
    pub user_agent: String,
    pid: u32,
    child: std::sync::Mutex<Option<Child>>,
    profile_dir: PathBuf,
}

impl FirefoxEngine {
    pub async fn launch(cfg: FirefoxConfig) -> Result<Arc<Self>> {
        let bin = match cfg.binary_path {
            Some(p) => p,
            None => locate_firefox_binary()?,
        };
        let port = pick_free_port()?;
        let profile_dir =
            env::temp_dir().join(format!("anthobrowse-ff-{}-{}", std::process::id(), port));
        std::fs::create_dir_all(&profile_dir)?;

        // Minimal headless profile prefs: disable telemetry, crash reporter, webdriver flag & disk cache bloat.
        let user_js = r#"
user_pref("dom.webdriver.enabled", false);
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("datareporting.healthreport.uploadEnabled", false);
user_pref("datareporting.policy.dataSubmissionEnabled", false);
user_pref("toolkit.telemetry.enabled", false);
user_pref("toolkit.telemetry.unified", false);
user_pref("browser.cache.disk.enable", false);
user_pref("media.autoplay.default", 5);
user_pref("dom.push.enabled", false);
user_pref("dom.webnotifications.enabled", false);
user_pref("geo.enabled", false);
user_pref("media.peerconnection.enabled", false);
"#;
        std::fs::write(profile_dir.join("user.js"), user_js)?;

        let stderr_file = std::fs::File::create(profile_dir.join("firefox-stderr.log"))?;
        let mut cmd = Command::new(&bin);
        cmd.args([
            "--headless",
            "--remote-debugging-port",
            &port.to_string(),
            "-profile",
            &profile_dir.to_string_lossy(),
            "-no-remote",
        ]);
        cmd.stdout(Stdio::null()).stderr(Stdio::from(stderr_file));

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed spawning Firefox binary {}", bin.display()))?;

        let mut ready = false;
        for _ in 0..80 {
            if let Some(status) = child.try_wait()? {
                bail!("Firefox exited prematurely with status {status}");
            }
            if tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_ok()
            {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        if !ready {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Firefox failed to open BiDi port {port} within 6.4s");
        }

        let ws_url = format!("ws://127.0.0.1:{port}/session");
        let bidi = BiDiConnection::connect(&ws_url).await?;
        let sess = bidi
            .call(
                "session.new",
                json!({
                    "capabilities": {
                        "alwaysMatch": {
                            "acceptInsecureCerts": false
                        }
                    }
                }),
            )
            .await?;

        let caps = sess.get("capabilities").unwrap_or(&Value::Null);
        let browser_version = caps
            .get("browserVersion")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let user_agent = caps
            .get("userAgent")
            .and_then(Value::as_str)
            .unwrap_or("Mozilla/5.0 (X11; Linux x86_64; rv:139.0) Gecko/20100101 Firefox/139.0")
            .to_string();

        // Install stealth preload script (masks webdriver, PluginArray, and software Mesa/llvmpipe WebGL).
        const FF_STEALTH_PRELOAD: &str = r#"() => {
  try {
    Object.defineProperty(Navigator.prototype, 'webdriver', {
      get: () => false,
      configurable: true
    });
  } catch (_) {}
  try {
    if (navigator.plugins && navigator.plugins.length === 0 && typeof PluginArray !== 'undefined') {
      const defs = [
        { name: 'PDF Viewer', filename: 'internal-pdf-viewer', description: 'Portable Document Format' },
        { name: 'Chrome PDF Viewer', filename: 'internal-pdf-viewer', description: 'Portable Document Format' },
        { name: 'Chromium PDF Viewer', filename: 'internal-pdf-viewer', description: 'Portable Document Format' },
        { name: 'Microsoft Edge PDF Viewer', filename: 'internal-pdf-viewer', description: 'Portable Document Format' },
        { name: 'WebKit built-in PDF', filename: 'internal-pdf-viewer', description: 'Portable Document Format' }
      ];
      const fakePlugins = Object.create(PluginArray.prototype);
      const items = defs.map((d) => {
        const p = typeof Plugin !== 'undefined' ? Object.create(Plugin.prototype) : {};
        Object.defineProperties(p, {
          name: { value: d.name, enumerable: true },
          filename: { value: d.filename, enumerable: true },
          description: { value: d.description, enumerable: true },
          length: { value: 0, enumerable: true }
        });
        return p;
      });
      items.forEach((p, idx) => {
        Object.defineProperty(fakePlugins, idx, { value: p, enumerable: true });
        Object.defineProperty(fakePlugins, p.name, { value: p, enumerable: false });
      });
      Object.defineProperties(fakePlugins, {
        length: { value: items.length, enumerable: true },
        item: { value: (i) => items[i] || null },
        namedItem: { value: (n) => items.find((p) => p.name === n) || null },
        refresh: { value: () => {} },
        [Symbol.iterator]: { value: function* () { yield* items; } }
      });
      Object.defineProperty(Navigator.prototype, 'plugins', {
        get: () => fakePlugins,
        configurable: true
      });
    }
  } catch (_) {}
  try {
    const patchWebGL = (proto) => {
      if (!proto || !proto.getParameter) return;
      const orig = proto.getParameter;
      proto.getParameter = function(param) {
        if (param === 37445) return 'Intel Inc.';
        if (param === 37446) return 'Intel(R) UHD Graphics 630';
        return orig.call(this, param);
      };
    };
    if (typeof WebGLRenderingContext !== 'undefined') patchWebGL(WebGLRenderingContext.prototype);
    if (typeof WebGL2RenderingContext !== 'undefined') patchWebGL(WebGL2RenderingContext.prototype);
  } catch (_) {}
}"#;
        let _ = bidi
            .call(
                "script.addPreloadScript",
                json!({ "functionDeclaration": FF_STEALTH_PRELOAD }),
            )
            .await;

        // Subscribe to network events once at the session level for settle tracking & telemetry.
        let _ = bidi
            .call(
                "session.subscribe",
                json!({
                    "events": [
                        "network.beforeRequestSent",
                        "network.responseCompleted",
                        "network.fetchError"
                    ]
                }),
            )
            .await;

        let pid = child.id();
        Ok(Arc::new(Self {
            bidi,
            browser_version,
            user_agent,
            pid,
            child: std::sync::Mutex::new(Some(child)),
            profile_dir,
        }))
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Opens an isolated Firefox `UserContext` + tab (with optional per-context HTTP/SOCKS5 proxy).
    pub async fn new_session(self: &Arc<Self>, opts: SessionOptions) -> Result<FirefoxSession> {
        let proxy_bridge = match opts.proxy {
            Some(ref upstream) => Some(Arc::new(
                LocalProxyBridge::start_with_timeout(
                    upstream.clone(),
                    Duration::from_millis(opts.proxy_connect_timeout_ms),
                )
                .await?,
            )),
            None => None,
        };

        let mut ctx_params = json!({});
        if let Some(ref bridge) = proxy_bridge {
            let proxy_url = bridge.browser_context_proxy_arg();
            let hp = proxy_url.trim_start_matches("http://");
            ctx_params["proxy"] = json!({
                "proxyType": "manual",
                "httpProxy": hp,
                "sslProxy": hp,
            });
        }
        let ctx_res = self
            .bidi
            .call("browser.createUserContext", ctx_params)
            .await?;
        let user_context = ctx_res
            .get("userContext")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("Missing userContext in BiDi response: {ctx_res}"))?
            .to_string();

        let tab_res = self
            .bidi
            .call(
                "browsingContext.create",
                json!({
                    "type": "tab",
                    "userContext": user_context,
                    "background": true,
                }),
            )
            .await?;
        let context_id = tab_res
            .get("context")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("Missing context in BiDi response: {tab_res}"))?
            .to_string();

        let mut profile = match (&opts.stealth, opts.profile.as_deref()) {
            (Some(s), _) => s.clone(),
            (None, Some(name)) => {
                crate::stealth::StealthProfile::from_preset(name, &self.browser_version)?
            }
            (None, None) => {
                crate::stealth::StealthProfile::default_for_version(&self.browser_version)
            }
        };
        if let Some(vw) = opts.viewport_width.filter(|&w| w > 0) {
            profile.viewport_width = vw;
        }
        let mut vp_params = json!({
            "context": context_id,
            "viewport": { "width": profile.viewport_width, "height": profile.viewport_height },
        });
        if profile.device_scale_factor > 1.0 {
            vp_params["devicePixelRatio"] = json!(profile.device_scale_factor);
        }
        let _ = self
            .bidi
            .call("browsingContext.setViewport", vp_params)
            .await;

        if let Some(loc) = opts
            .locale
            .as_deref()
            .map(str::trim)
            .filter(|l| !l.is_empty())
        {
            anyhow::ensure!(
                crate::stealth::is_valid_bcp47_locale(loc),
                "Invalid BCP-47 locale '{loc}' (expected e.g. en-GB, de-DE, ja-JP)"
            );
            let _ = self
                .bidi
                .call(
                    "emulation.setLocaleOverride",
                    json!({
                        "contexts": [context_id],
                        "locale": loc,
                    }),
                )
                .await;
        }

        if opts.profile.is_some() || opts.stealth.is_some() || opts.fingerprint_noise {
            let noise_js = if opts.fingerprint_noise {
                let seed = crate::stealth::deterministic_noise_seed(opts.context_key.as_deref());
                let s32 = ((seed ^ (seed >> 32)) as u32) | 1;
                format!(
                    r#"
  try {{
    const SEED = {s32} >>> 0;
    if (typeof CanvasRenderingContext2D !== 'undefined' && CanvasRenderingContext2D.prototype.getImageData) {{
      const origGet = CanvasRenderingContext2D.prototype.getImageData;
      CanvasRenderingContext2D.prototype.getImageData = function(...args) {{
        const img = origGet.apply(this, args);
        try {{
          if (img && img.data && img.data.length >= 16) {{
            const n = img.data.length >>> 2;
            const idx = (SEED % n) * 4;
            if (img.data[idx + 3] > 0) {{
              img.data[idx] = img.data[idx] === 255 ? 254 : img.data[idx] + 1;
            }}
          }}
        }} catch (_) {{}}
        return img;
      }};
    }}
    if (typeof AudioBuffer !== 'undefined' && AudioBuffer.prototype.getChannelData) {{
      const touched = new WeakSet();
      const origChan = AudioBuffer.prototype.getChannelData;
      AudioBuffer.prototype.getChannelData = function(ch) {{
        const arr = origChan.call(this, ch);
        try {{
          if (arr && arr.length > 8 && !touched.has(arr)) {{
            touched.add(arr);
            arr[SEED % arr.length] += 1e-7;
          }}
        }} catch (_) {{}}
        return arr;
      }};
    }}
  }} catch (_) {{}}
"#
                )
            } else {
                String::new()
            };
            let ctx_preload = format!(
                r#"() => {{
  const patchGL = (proto) => {{
    if (!proto || !proto.getParameter) return;
    const orig = proto.getParameter;
    proto.getParameter = function(p) {{
      if (p === 37445) return {vendor:?};
      if (p === 37446) return {renderer:?};
      return orig.call(this, p);
    }};
  }};
  if (typeof WebGLRenderingContext !== 'undefined') patchGL(WebGLRenderingContext.prototype);
  if (typeof WebGL2RenderingContext !== 'undefined') patchGL(WebGL2RenderingContext.prototype);
{noise_js}}}"#,
                vendor = profile.webgl_vendor,
                renderer = profile.webgl_renderer,
                noise_js = noise_js,
            );
            let _ = self
                .bidi
                .call(
                    "script.addPreloadScript",
                    json!({
                        "functionDeclaration": ctx_preload,
                        "contexts": [context_id],
                    }),
                )
                .await;
        }

        let local_proxy = proxy_bridge.as_ref().map(|b| b.browser_context_proxy_arg());
        let cache_key = opts
            .context_key
            .clone()
            .or_else(|| opts.proxy.as_ref().map(|p| format!("{p:?}")));
        if let Some(tz) = crate::stealth::resolve_timezone_opt(
            opts.timezone.as_deref(),
            local_proxy.as_deref(),
            cache_key.as_deref(),
        )
        .await
        {
            let _ = self
                .bidi
                .call(
                    "emulation.setTimezoneOverride",
                    json!({
                        "timezone": tz,
                        "contexts": [context_id],
                    }),
                )
                .await;
        }

        let net_tracker = self.bidi.register_tracker(&context_id);
        let sess = FirefoxSession {
            engine: self.clone(),
            user_context,
            context_id,
            navigation_timeout_ms: opts.navigation_timeout_ms,
            ready_timeout_ms: opts.ready_timeout_ms,
            dom_settle_ms: opts.dom_settle_ms,
            block_private_network: opts.block_private_network,
            net_tracker,
            _proxy_bridge: proxy_bridge,
            extra_headers: opts.extra_headers,
            closed: false,
        };

        if !opts.initial_cookies.is_empty() {
            let _ = sess.set_cookies(&opts.initial_cookies).await;
        }
        Ok(sess)
    }

    pub fn shutdown(&self) {
        if let Ok(mut guard) = self.child.lock() {
            if let Some(mut child) = guard.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        let _ = std::fs::remove_dir_all(&self.profile_dir);
    }
}

impl Drop for FirefoxEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// An isolated Firefox `UserContext` + browsing context (tab) controlled over WebDriver BiDi.
pub struct FirefoxSession {
    engine: Arc<FirefoxEngine>,
    user_context: String,
    context_id: String,
    navigation_timeout_ms: u64,
    ready_timeout_ms: u64,
    dom_settle_ms: u64,
    block_private_network: bool,
    net_tracker: Arc<SessionNetworkTracker>,
    _proxy_bridge: Option<Arc<LocalProxyBridge>>,
    extra_headers: BTreeMap<String, String>,
    closed: bool,
}

impl FirefoxSession {
    /// Evaluates a JavaScript expression in the tab and returns its exact JSON value.
    pub async fn evaluate(&self, js_expr: &str) -> Result<Value> {
        // Wrap in JSON.stringify so complex nested DOM extraction results transfer as a single
        // compact string instead of BiDi's deeply-nested RemoteValue tuples.
        let wrapped = format!(
            "Promise.resolve((() => {{ return ({js_expr}); }})()).then(v => v === undefined ? '__AB_UNDEF__' : JSON.stringify(v))"
        );
        let res = self
            .engine
            .bidi
            .call(
                "script.evaluate",
                json!({
                    "expression": wrapped,
                    "target": { "context": self.context_id },
                    "awaitPromise": true,
                    "resultOwnership": "none",
                }),
            )
            .await?;

        if res.get("type").and_then(Value::as_str) == Some("exception") {
            let text = res
                .pointer("/exceptionDetails/text")
                .and_then(Value::as_str)
                .unwrap_or("JS evaluation exception");
            return Err(anyhow!("Firefox BiDi JS exception: {text}"));
        }
        let rv = res.get("result").unwrap_or(&Value::Null);
        if rv.get("type").and_then(Value::as_str) == Some("string") {
            let s = rv.get("value").and_then(Value::as_str).unwrap_or("");
            if s == "__AB_UNDEF__" {
                return Ok(Value::Null);
            }
            if let Ok(parsed) = serde_json::from_str::<Value>(s) {
                return Ok(parsed);
            }
            return Ok(Value::String(s.to_string()));
        }
        Ok(bidi_remote_value_to_json(rv))
    }

    /// Navigates to `url` with SSRF validation and adaptive DOM settling.
    pub async fn goto_ready(
        &self,
        url: &str,
        ready_js_expr: Option<&str>,
        ready_selector: Option<&str>,
    ) -> Result<()> {
        let resolve_dns = self._proxy_bridge.is_none();
        crate::security::validate_navigation_url_async(
            url,
            !self.block_private_network,
            resolve_dns,
        )
        .await?;

        self.net_tracker.reset_navigation_metrics();
        let _ = self
            .engine
            .bidi
            .call_timeout(
                "browsingContext.navigate",
                json!({
                    "context": self.context_id,
                    "url": url,
                    "wait": "complete",
                }),
                Duration::from_millis(self.navigation_timeout_ms),
            )
            .await?;

        if let Some(ref final_u) = self.net_tracker.final_url() {
            crate::security::validate_navigation_url_async(
                final_u,
                !self.block_private_network,
                resolve_dns,
            )
            .await?;
        }

        let deadline = Instant::now() + Duration::from_millis(self.ready_timeout_ms);
        if let Some(sel) = ready_selector {
            let expr = format!("!!document.querySelector({sel:?})");
            while Instant::now() < deadline {
                if self.evaluate(&expr).await.ok() == Some(Value::Bool(true)) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
        } else if let Some(js) = ready_js_expr {
            let expr = format!("!!({js})");
            while Instant::now() < deadline {
                if self.evaluate(&expr).await.ok() == Some(Value::Bool(true)) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
        } else if self.dom_settle_ms > 0 {
            self.net_tracker
                .wait_quiescent(
                    0,
                    Duration::from_millis(self.dom_settle_ms.min(500)),
                    Duration::from_millis(self.ready_timeout_ms.min(5_000)),
                )
                .await;
        }
        Ok(())
    }

    pub async fn extract_visible(
        &self,
        opts: VisibleExtractOptions,
    ) -> Result<VisiblePageExtraction> {
        let js = build_visible_extract_js(&opts);
        let val = self.evaluate(&js).await?;
        serde_json::from_value(val).context("Failed decoding Firefox VisiblePageExtraction")
    }

    pub async fn extract_html(&self, opts: HtmlExtractOptions) -> Result<HtmlExtractionResult> {
        let js = build_html_extract_js(&opts);
        let val = self.evaluate(&js).await?;
        serde_json::from_value(val).context("Failed decoding Firefox HtmlExtractionResult")
    }

    pub async fn extract_structured(&self) -> Result<StructuredPageData> {
        let val = self.evaluate(EXTRACT_STRUCTURED_JS).await?;
        serde_json::from_value(val).context("Failed decoding Firefox StructuredPageData")
    }

    pub async fn probe_actions(&self, opts: &ActionProbeOptions) -> Result<ActionSnapshot> {
        let started = Instant::now();
        let js = build_action_probe_js(opts);
        let val = self.evaluate(&js).await?;
        let raw: crate::action_probe::RawProbePayload =
            serde_json::from_value(val).context("Failed decoding Firefox RawProbePayload")?;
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

    pub async fn query_visibility(&self, selectors: &[&str]) -> Result<Vec<ElementVisibility>> {
        let js = build_visibility_query_js(selectors);
        let val = self.evaluate(&js).await?;
        serde_json::from_value(val).context("Failed decoding Firefox ElementVisibility")
    }

    pub async fn dismiss_cookie_banners(&self) -> Result<bool> {
        let val = self.evaluate(STRIP_TRANSIENT_OVERLAYS_JS).await?;
        Ok(val.as_u64().unwrap_or(0) > 0)
    }

    /// Captures a viewport or full-page screenshot via BiDi `browsingContext.captureScreenshot`,
    /// reusing [`crate::screenshot`] for JPEG/PNG encoding, cropping, and downscaling.
    pub async fn capture_screenshot(&self, opts: ScreenshotOptions) -> Result<Vec<u8>> {
        if opts.strip_overlays {
            let _ = self.evaluate(STRIP_TRANSIENT_OVERLAYS_JS).await;
        }
        let origin = if opts.full_page {
            "document"
        } else {
            "viewport"
        };
        let res = self
            .engine
            .bidi
            .call(
                "browsingContext.captureScreenshot",
                json!({
                    "context": self.context_id,
                    "origin": origin,
                }),
            )
            .await?;
        let b64 = res
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("Missing screenshot data from Firefox BiDi"))?;
        let png_bytes = B64
            .decode(b64)
            .context("Failed decoding Firefox BiDi base64 screenshot")?;

        match (opts.format, opts.output_width) {
            (ImageFormat::Png, None) => Ok(png_bytes),
            (fmt, Some(ow)) => downscale_image_buffer(&png_bytes, ow, fmt),
            (ImageFormat::Jpeg(_), None) => {
                // Re-encode full PNG buffer to requested JPEG quality without resizing.
                crop_image_buffer(&png_bytes, 0, 0, u32::MAX, u32::MAX, opts.format, None)
            }
        }
    }

    /// Sets cookies into this Firefox `UserContext` via WebDriver BiDi `storage.setCookie`.
    pub async fn set_cookies(&self, cookies: &[SessionCookie]) -> Result<()> {
        for c in cookies {
            let mut cookie_obj = json!({
                "name": c.name,
                "value": { "type": "string", "value": c.value },
                "domain": c.domain,
                "path": c.path,
                "secure": c.secure,
                "httpOnly": c.http_only,
            });
            if let Some(exp) = c.expires {
                if exp > 0.0 {
                    cookie_obj["expiry"] = json!(exp as u64);
                }
            }
            let _ = self
                .engine
                .bidi
                .call(
                    "storage.setCookie",
                    json!({
                        "cookie": cookie_obj,
                        "partition": { "type": "storageKey", "userContext": self.user_context }
                    }),
                )
                .await;
        }
        Ok(())
    }

    /// Exports cookies + User-Agent + extra headers from this Firefox `UserContext` for
    /// Browser → HTTP session handoff.
    pub async fn export_session(&self) -> Result<SessionHandoff> {
        let res = self
            .engine
            .bidi
            .call(
                "storage.getCookies",
                json!({
                    "partition": { "type": "storageKey", "userContext": self.user_context }
                }),
            )
            .await?;
        let mut cookies = Vec::new();
        if let Some(arr) = res.get("cookies").and_then(Value::as_array) {
            for item in arr {
                let Some(name) = item.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let value = item
                    .pointer("/value/value")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let domain = item
                    .get("domain")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let path = item
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("/")
                    .to_string();
                cookies.push(SessionCookie {
                    name: name.to_string(),
                    value,
                    domain,
                    path,
                    secure: item.get("secure").and_then(Value::as_bool).unwrap_or(false),
                    http_only: item
                        .get("httpOnly")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    same_site: item
                        .get("sameSite")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    expires: item.get("expiry").and_then(Value::as_f64),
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
            user_agent: self.engine.user_agent.clone(),
            extra_headers: self.extra_headers.clone(),
        })
    }

    pub fn telemetry(&self) -> SessionTelemetry {
        let (network_requests, network_encoded_bytes, main_status_code, final_url) =
            self.net_tracker.summary();
        SessionTelemetry {
            worker_seq: 1,
            worker_pid: self.engine.pid(),
            paintless_ticks: 0,
            painted_frames: 0,
            main_status_code,
            final_url,
            network_requests,
            network_encoded_bytes,
            cache_hits: 0,
            cache_bytes_saved: 0,
            stubbed_requests: 0,
            bytes_by_type: BTreeMap::new(),
            top_hosts_by_bytes: Vec::new(),
            proxy_connect_ms: None,
            proxy_errors: 0,
            proxy_last_error: None,
            context_reused: false,
            context_key: None,
            blocked_by: None,
            proxy_escalated: false,
            http_first_hit: false,
        }
    }

    pub async fn close(mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.engine.bidi.unregister_tracker(&self.context_id);
        let _ = self
            .engine
            .bidi
            .call(
                "browsingContext.close",
                json!({ "context": self.context_id }),
            )
            .await;
        let _ = self
            .engine
            .bidi
            .call(
                "browser.removeUserContext",
                json!({ "userContext": self.user_context }),
            )
            .await;
        Ok(())
    }
}

impl Drop for FirefoxSession {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.engine.bidi.unregister_tracker(&self.context_id);
        if self.engine.bidi.is_disconnected() {
            return;
        }
        let bidi = self.engine.bidi.clone();
        let ctx = self.context_id.clone();
        let uctx = self.user_context.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = bidi
                    .call("browsingContext.close", json!({ "context": ctx }))
                    .await;
                let _ = bidi
                    .call("browser.removeUserContext", json!({ "userContext": uctx }))
                    .await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_bidi_remote_values_to_json() {
        let rv = json!({
            "type": "object",
            "value": [
                ["title", { "type": "string", "value": "Hello Firefox" }],
                ["count", { "type": "number", "value": 42 }],
                ["ok", { "type": "boolean", "value": true }],
                ["empty", { "type": "undefined" }],
                ["tags", { "type": "array", "value": [
                    { "type": "string", "value": "gecko" },
                    { "type": "string", "value": "bidi" }
                ]}]
            ]
        });
        let out = bidi_remote_value_to_json(&rv);
        assert_eq!(out["title"], "Hello Firefox");
        assert_eq!(out["count"], 42);
        assert_eq!(out["ok"], true);
        assert_eq!(out["empty"], Value::Null);
        assert_eq!(out["tags"], json!(["gecko", "bidi"]));
    }
}
