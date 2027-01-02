use crate::cdp::CdpConnection;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StealthProfile {
    pub chrome_full_version: String,
    pub platform_os: PlatformOs,
    pub viewport_width: u32,
    pub viewport_height: u32,
    pub locale: String,
    pub accept_language: String,
    pub timezone_id: String,
    pub hardware_concurrency: u32,
    pub device_memory_gb: u32,
    pub webgl_vendor: String,
    pub webgl_renderer: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum PlatformOs {
    LinuxX64,
    WindowsX64,
    MacArm64,
}

impl StealthProfile {
    pub fn default_for_version(chrome_full_version: &str) -> Self {
        let platform_os = if cfg!(target_os = "linux") {
            PlatformOs::LinuxX64
        } else if cfg!(target_os = "macos") {
            PlatformOs::MacArm64
        } else {
            PlatformOs::WindowsX64
        };

        let (webgl_vendor, webgl_renderer) = match platform_os {
            PlatformOs::LinuxX64 => (
                "Google Inc. (Intel)".to_string(),
                "ANGLE (Intel, Mesa Intel(R) UHD Graphics 630 (CFL GT2), OpenGL 4.6)".to_string(),
            ),
            PlatformOs::MacArm64 => (
                "Google Inc. (Apple)".to_string(),
                "ANGLE (Apple, ANGLE Metal Renderer: Apple M3, Unspecified Version)".to_string(),
            ),
            PlatformOs::WindowsX64 => (
                "Google Inc. (Intel)".to_string(),
                "ANGLE (Intel, Intel(R) Iris(R) Xe Graphics (0x00009A49) Direct3D11 vs_5_0 ps_5_0, D3D11)".to_string(),
            ),
        };

        Self {
            chrome_full_version: chrome_full_version.to_string(),
            platform_os,
            viewport_width: 1920,
            viewport_height: 1080,
            locale: "en-US".to_string(),
            accept_language: "en-US,en;q=0.9".to_string(),
            timezone_id: "America/New_York".to_string(),
            hardware_concurrency: 8,
            device_memory_gb: 8,
            webgl_vendor,
            webgl_renderer,
        }
    }

    pub fn major_version(&self) -> &str {
        self.chrome_full_version.split('.').next().unwrap_or("158")
    }

    pub fn user_agent(&self) -> String {
        let major = self.major_version();
        match self.platform_os {
            PlatformOs::LinuxX64 => format!(
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36"
            ),
            PlatformOs::WindowsX64 => format!(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36"
            ),
            PlatformOs::MacArm64 => format!(
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36"
            ),
        }
    }
}

/// Aligns viewport and screen dimensions via `Emulation.setDeviceMetricsOverride` (`width x height`).
pub async fn set_device_viewport(
    cdp: &CdpConnection,
    session_id: &str,
    width: u32,
    height: u32,
) -> Result<()> {
    cdp.call(
        "Emulation.setDeviceMetricsOverride",
        json!({
            "width": width,
            "height": height,
            "deviceScaleFactor": 1,
            "mobile": false,
            "screenWidth": width,
            "screenHeight": height,
            "positionX": 0,
            "positionY": 0
        }),
        Some(session_id),
    )
    .await?;
    Ok(())
}

pub async fn apply_stealth_to_session(
    cdp: &CdpConnection,
    session_id: &str,
    profile: &StealthProfile,
) -> Result<()> {
    let major = profile.major_version();
    let full = &profile.chrome_full_version;
    let (ch_platform, ch_plat_ver, nav_platform, arch, bitness) = match profile.platform_os {
        PlatformOs::LinuxX64 => ("Linux", "6.8.0", "Linux x86_64", "x86", "64"),
        PlatformOs::WindowsX64 => ("Windows", "15.0.0", "Win32", "x86", "64"),
        PlatformOs::MacArm64 => ("macOS", "14.5.0", "MacIntel", "arm", "64"),
    };

    // 1–3. Pipeline User-Agent/Client Hints, viewport metrics, timezone/locale, and pre-document JS shims concurrently.
    let ua_fut = cdp.call(
        "Emulation.setUserAgentOverride",
        json!({
            "userAgent": profile.user_agent(),
            "acceptLanguage": profile.accept_language,
            "platform": nav_platform,
            "userAgentMetadata": {
                "brands": [
                    { "brand": "Not-A.Brand", "version": "99" },
                    { "brand": "Google Chrome", "version": major },
                    { "brand": "Chromium", "version": major }
                ],
                "fullVersionList": [
                    { "brand": "Not-A.Brand", "version": "99.0.0.0" },
                    { "brand": "Google Chrome", "version": full },
                    { "brand": "Chromium", "version": full }
                ],
                "fullVersion": full,
                "platform": ch_platform,
                "platformVersion": ch_plat_ver,
                "architecture": arch,
                "model": "",
                "mobile": false,
                "bitness": bitness,
                "wow64": false
            }
        }),
        Some(session_id),
    );
    let vp_fut = set_device_viewport(
        cdp,
        session_id,
        profile.viewport_width,
        profile.viewport_height,
    );
    let tz_fut = cdp.call(
        "Emulation.setTimezoneOverride",
        json!({ "timezoneId": profile.timezone_id }),
        Some(session_id),
    );
    let loc_fut = cdp.call(
        "Emulation.setLocaleOverride",
        json!({ "locale": profile.locale }),
        Some(session_id),
    );

    let init_script = format!(
        r#"(() => {{
  // Clean webdriver getter on Navigator.prototype
  try {{
    Object.defineProperty(Navigator.prototype, 'webdriver', {{
      get: () => false,
      configurable: true
    }});
  }} catch (_) {{}}

  // Hardware & memory alignment (preserve realistic host values so WebWorkers stay consistent)
  try {{
    if (!navigator.hardwareConcurrency || navigator.hardwareConcurrency < 2) {{
      Object.defineProperty(Navigator.prototype, 'hardwareConcurrency', {{ get: () => {hc}, configurable: true }});
    }}
    if (!navigator.deviceMemory || navigator.deviceMemory < 2) {{
      Object.defineProperty(Navigator.prototype, 'deviceMemory', {{ get: () => {mem}, configurable: true }});
    }}
    if (!navigator.languages || navigator.languages.length === 0) {{
      Object.defineProperty(Navigator.prototype, 'languages', {{ get: () => ['en-US', 'en'], configurable: true }});
    }}
  }} catch (_) {{}}

  // Window outer dimensions matching realistic browser chrome
  try {{
    Object.defineProperty(window, 'outerWidth', {{ get: () => {vw}, configurable: true }});
    Object.defineProperty(window, 'outerHeight', {{ get: () => {vh} + 85, configurable: true }});
    Object.defineProperty(screen, 'availWidth', {{ get: () => {vw}, configurable: true }});
    Object.defineProperty(screen, 'availHeight', {{ get: () => {vh} - 40, configurable: true }});
  }} catch (_) {{}}

  // Standard window.chrome object expected by desktop Chrome checks
  if (!window.chrome) {{
    Object.defineProperty(window, 'chrome', {{
      value: {{
        app: {{ isInstalled: false }},
        runtime: {{ OnInstalledReason: {{ INSTALL: 'install', UPDATE: 'update' }} }},
        csi: () => ({{}}),
        loadTimes: () => ({{}})
      }},
      writable: true,
      configurable: true
    }});
  }}

  // Realistic PDF plugin entries (headless shell defaults to empty PluginArray on some platforms)
  try {{
    if (navigator.plugins && navigator.plugins.length === 0 && typeof PluginArray !== 'undefined') {{
      const defs = [
        {{ name: 'PDF Viewer', filename: 'internal-pdf-viewer', description: 'Portable Document Format' }},
        {{ name: 'Chrome PDF Viewer', filename: 'internal-pdf-viewer', description: 'Portable Document Format' }},
        {{ name: 'Chromium PDF Viewer', filename: 'internal-pdf-viewer', description: 'Portable Document Format' }}
      ];
      const fakePlugins = Object.create(PluginArray.prototype);
      const items = defs.map((d) => {{
        const p = typeof Plugin !== 'undefined' ? Object.create(Plugin.prototype) : {{}};
        Object.defineProperties(p, {{
          name: {{ value: d.name, enumerable: true }},
          filename: {{ value: d.filename, enumerable: true }},
          description: {{ value: d.description, enumerable: true }},
          length: {{ value: 0, enumerable: true }}
        }});
        return p;
      }});
      items.forEach((p, idx) => {{
        Object.defineProperty(fakePlugins, idx, {{ value: p, enumerable: true }});
        Object.defineProperty(fakePlugins, p.name, {{ value: p, enumerable: false }});
      }});
      Object.defineProperties(fakePlugins, {{
        length: {{ value: items.length, enumerable: true }},
        item: {{ value: (i) => items[i] || null }},
        namedItem: {{ value: (n) => items.find((p) => p.name === n) || null }},
        refresh: {{ value: () => {{}} }},
        [Symbol.iterator]: {{ value: function* () {{ yield* items; }} }}
      }});
      Object.defineProperty(Navigator.prototype, 'plugins', {{
        get: () => fakePlugins,
        configurable: true
      }});
    }}
  }} catch (_) {{}}

  // Consistent WebGL unmasked vendor/renderer (masks SwiftShader / Basic Render Driver when --disable-gpu is active)
  const patchWebGL = (proto) => {{
    if (!proto || !proto.getParameter) return;
    const orig = proto.getParameter;
    proto.getParameter = function(param) {{
      if (param === 37445) return {vendor:?};
      if (param === 37446) return {renderer:?};
      return orig.call(this, param);
    }};
  }};
  if (typeof WebGLRenderingContext !== 'undefined') patchWebGL(WebGLRenderingContext.prototype);
  if (typeof WebGL2RenderingContext !== 'undefined') patchWebGL(WebGL2RenderingContext.prototype);
}})();"#,
        hc = profile.hardware_concurrency,
        mem = profile.device_memory_gb,
        vw = profile.viewport_width,
        vh = profile.viewport_height,
        vendor = profile.webgl_vendor,
        renderer = profile.webgl_renderer,
    );

    let script_fut = cdp.call(
        "Page.addScriptToEvaluateOnNewDocument",
        json!({ "source": init_script }),
        Some(session_id),
    );

    let (ua_res, vp_res, _tz_res, _loc_res, script_res) =
        tokio::join!(ua_fut, vp_fut, tz_fut, loc_fut, script_fut);
    ua_res?;
    vp_res?;
    script_res?;
    Ok(())
}

/// Installs lightweight runtime DOM mutation & timer observers (plus optional boot-time timer
/// delay clamping when `accelerate_timers` is true) so `goto_ready`, `flush_deferred_timers`,
/// and post-interaction settling can detect DOM/visibility changes and flush delayed popover
/// timers without waiting 10+ real-world seconds.
pub async fn install_runtime_observers(
    cdp: &CdpConnection,
    session_id: &str,
    observe_dom: bool,
    accelerate_timers: bool,
) -> Result<()> {
    let accel_flag = if accelerate_timers { "true" } else { "false" };
    let observe_flag = if observe_dom { "true" } else { "false" };
    let shim = format!(
        r#"(() => {{
  const ACCELERATE = {accel_flag};
  const OBSERVE = {observe_flag};
  const now = () => (typeof performance !== 'undefined' && performance.now) ? performance.now() : Date.now();
  const pageBootAt = now();
  window.__abLastMutationAt = pageBootAt;
  window.__abLastAttrMutationAt = pageBootAt;
  window.__abMutationCount = 0;
  const pendingTimers = new Set();
  const deferredTimers = new Map();

  const origSetTimeout = window.setTimeout;
  const origClearTimeout = window.clearTimeout;
  const wrappedSetTimeout = function(fn, delay, ...args) {{
    const num = Number(delay);
    let effective = delay;
    if (ACCELERATE && Number.isFinite(num) && num >= 100 && num <= 10000) {{
      effective = Math.min(num, 35);
    }}
    const nowMs = now();
    const isFn = typeof fn === 'function';
    // Track short hydration/boot timers (<= 750ms) early in load for settle readiness.
    const trackShort = OBSERVE
      && isFn
      && Number.isFinite(num)
      && num > 0
      && num <= 750
      && (document.readyState !== 'complete' || (nowMs - pageBootAt) < 1500)
      && pendingTimers.size < 32;
    // Record deferred timers (<= 30s) so post-load `flush_deferred_timers` can fire delayed
    // popovers/concession modals in chronological order without sleeping 10+ seconds.
    const trackDeferred = isFn
      && Number.isFinite(num)
      && num > 0
      && num <= 30000
      && deferredTimers.size < 64;

    if (!trackShort && !trackDeferred) {{
      return origSetTimeout.call(this, fn, effective, ...args);
    }}

    const id = origSetTimeout.call(this, function(...cbArgs) {{
      pendingTimers.delete(id);
      deferredTimers.delete(id);
      if (trackShort) window.__abLastMutationAt = now();
      if (num <= 1000) window.__abLastAttrMutationAt = now();
      return fn.apply(this, cbArgs);
    }}, effective, ...args);

    if (trackShort) pendingTimers.add(id);
    if (trackDeferred) {{
      deferredTimers.set(id, {{
        id,
        fn,
        args,
        delay: num,
        dueAt: nowMs + num
      }});
    }}
    return id;
  }};
  const wrappedClearTimeout = function(id) {{
    pendingTimers.delete(id);
    deferredTimers.delete(id);
    return origClearTimeout.call(this, id);
  }};
  try {{
    Object.defineProperty(wrappedSetTimeout, 'name', {{ value: 'setTimeout' }});
    wrappedSetTimeout.toString = () => origSetTimeout.toString();
    Object.defineProperty(wrappedClearTimeout, 'name', {{ value: 'clearTimeout' }});
    wrappedClearTimeout.toString = () => origClearTimeout.toString();
  }} catch (_) {{}}
  window.setTimeout = wrappedSetTimeout;
  window.clearTimeout = wrappedClearTimeout;

  try {{
    const NOISY_SEL = 'svg,canvas,[role="marquee"],.swiper,.slick-slider,.owl-carousel,.splide,#intercom-container,#hubspot-messages-iframe-container,.drift-frame-controller,#launcher,[data-intercom-target],[aria-live="off"]';
    const isNoisyTarget = (node) => {{
      const el = node && node.nodeType === 1 ? node : (node && node.parentElement);
      if (!el || typeof el.closest !== 'function') return false;
      try {{ return !!el.closest(NOISY_SEL); }} catch (_) {{ return false; }}
    }};
    const mo = new MutationObserver((records) => {{
      const t = now();
      let sawAttr = false;
      let sawChild = false;
      for (let i = 0; i < records.length; i++) {{
        const rec = records[i];
        if (isNoisyTarget(rec.target)) continue;
        sawAttr = true;
        if (rec.type === 'childList') {{
          sawChild = true;
          break;
        }}
      }}
      if (sawAttr) {{
        window.__abLastAttrMutationAt = t;
        window.__abMutationCount = (window.__abMutationCount || 0) + 1;
      }}
      if (sawChild) {{
        window.__abLastMutationAt = t;
      }}
    }});
    mo.observe(document, {{
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ['style', 'class', 'hidden', 'aria-hidden', 'open', 'data-state']
    }});
  }} catch (_) {{}}

  window.__abFlushDeferredTimers = (maxDelayMs = 15000, maxRun = 32, depth = 0) => {{
    const limit = Number(maxDelayMs) || 0;
    let fired = 0;
    if (limit > 0 && deferredTimers.size > 0) {{
      const ready = Array.from(deferredTimers.values())
        .filter(entry => entry.delay <= limit)
        .sort((a, b) => a.dueAt - b.dueAt)
        .slice(0, Math.max(1, Number(maxRun) || 32));
      for (const entry of ready) {{
        if (!deferredTimers.has(entry.id)) continue;
        deferredTimers.delete(entry.id);
        pendingTimers.delete(entry.id);
        try {{ origClearTimeout.call(window, entry.id); }} catch (_) {{}}
        window.__abLastAttrMutationAt = now();
        fired += 1;
        try {{
          entry.fn.apply(window, entry.args || []);
        }} catch (_) {{}}
      }}
    }}
    let remaining = deferredTimers.size;
    if (limit > 0 && depth < 3) {{
      try {{
        const frames = document.querySelectorAll('iframe');
        for (const f of frames) {{
          try {{
            const cw = f.contentWindow;
            if (cw && cw !== window && typeof cw.__abFlushDeferredTimers === 'function') {{
              const sub = cw.__abFlushDeferredTimers(limit, maxRun, depth + 1);
              if (sub) {{
                fired += Number(sub.fired) || 0;
                remaining += Number(sub.remaining) || 0;
              }}
            }}
          }} catch (_) {{}}
        }}
      }} catch (_) {{}}
    }}
    return {{ fired, remaining }};
  }};

  window.__abSettleState = () => {{
    const nowMs = now();
    let shortPendingTimers = 0;
    for (const entry of deferredTimers.values()) {{
      if (entry.delay <= 1000 && entry.dueAt >= nowMs - 50) {{
        shortPendingTimers += 1;
      }}
    }}
    return {{
      readyComplete: document.readyState === 'complete' && !!document.body && document.body.children.length > 0,
      domNodes: document.getElementsByTagName('*').length,
      domQuietMs: Math.round(nowMs - (window.__abLastMutationAt || 0)),
      attrQuietMs: Math.round(nowMs - (window.__abLastAttrMutationAt || 0)),
      pendingTimers: pendingTimers.size,
      shortPendingTimers,
      deferredTimers: deferredTimers.size,
      mutationCount: window.__abMutationCount || 0
    }};
  }};
}})()"#
    );

    cdp.call(
        "Page.addScriptToEvaluateOnNewDocument",
        json!({ "source": shim }),
        Some(session_id),
    )
    .await?;
    Ok(())
}

pub async fn install_timer_accelerator(cdp: &CdpConnection, session_id: &str) -> Result<()> {
    install_runtime_observers(cdp, session_id, false, true).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stealth_profile_formats_clean_ua() {
        let mut p = StealthProfile::default_for_version("158.0.8127.88");
        p.platform_os = PlatformOs::LinuxX64;
        let ua = p.user_agent();
        assert!(ua.contains("Chrome/158.0.0.0"));
        assert!(!ua.contains("HeadlessChrome"));
    }
}
