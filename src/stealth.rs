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
            // Chrome's Emulation.setUserAgentOverride splits `acceptLanguage` on `,` without
            // stripping `;q=` weights when populating `navigator.languages`, which also diverges
            // from WebWorkers (`--lang=en-US` -> `["en-US"]`). Keep it a clean BCP-47 tag.
            accept_language: "en-US".to_string(),
            // Empty = inherit host OS / TZ environment so direct crawls match egress IP & WebWorkers.
            timezone_id: String::new(),
            hardware_concurrency: 8,
            device_memory_gb: 8,
            webgl_vendor,
            webgl_renderer,
        }
    }

    /// Canonical names of the 18 built-in realistic desktop/laptop browser stealth presets
    /// (4 Windows, 4 macOS, 10 Linux).
    pub const PRESET_NAMES: &'static [&'static str] = &[
        // Windows (0..4)
        "win11_desktop_1080",
        "win11_desktop_1440",
        "win11_laptop_1366",
        "win11_laptop_1536",
        // macOS (4..8)
        "mac_m3_air",
        "mac_m3_pro",
        "mac_m2_mini",
        "mac_m4_studio",
        // Linux (8..18)
        "linux_intel_1080",
        "linux_amd_1440",
        "linux_nvidia_1080",
        "linux_laptop_1366",
        "linux_intel_1440",
        "linux_nvidia_1440",
        "linux_amd_1080",
        "linux_laptop_1536",
        "linux_workstation_1920x1200",
        "linux_laptop_1600",
    ];

    /// Builds a realistic, internally coherent [`StealthProfile`] from a preset name:
    /// - **Windows:** `win11_desktop_1080`, `win11_desktop_1440`, `win11_laptop_1366`, `win11_laptop_1536`.
    /// - **macOS:** `mac_m3_air`, `mac_m3_pro`, `mac_m2_mini`, `mac_m4_studio`.
    /// - **Linux:** `linux_intel_1080`, `linux_amd_1440`, `linux_nvidia_1080`, `linux_laptop_1366`,
    ///   `linux_intel_1440`, `linux_nvidia_1440`, `linux_amd_1080`, `linux_laptop_1536`,
    ///   `linux_workstation_1920x1200`, `linux_laptop_1600`.
    /// - **Dynamic selectors:** `auto`/`default` (host default), `random` / `random_host` (random
    ///   preset matching host OS so WebWorker `navigator.platform` stays 100% consistent),
    ///   `random_all` (any of the 18 across OSes), `random_win`, `random_mac`, `random_linux`.
    pub fn from_preset(name: &str, chrome_full_version: &str) -> Result<Self> {
        let key = name.trim().to_ascii_lowercase().replace('-', "_");
        let resolved: &str = match key.as_str() {
            "" | "auto" | "default" => return Ok(Self::default_for_version(chrome_full_version)),
            "random" | "random_host" => {
                let pool: &[&str] = if cfg!(target_os = "macos") {
                    &Self::PRESET_NAMES[4..8]
                } else if cfg!(target_os = "windows") {
                    &Self::PRESET_NAMES[0..4]
                } else {
                    &Self::PRESET_NAMES[8..18]
                };
                pool[pick_pseudo_random_index(pool.len())]
            }
            "random_all" => Self::PRESET_NAMES[pick_pseudo_random_index(Self::PRESET_NAMES.len())],
            "random_win" | "random_windows" => {
                let pool = &Self::PRESET_NAMES[0..4];
                pool[pick_pseudo_random_index(pool.len())]
            }
            "random_mac" | "random_macos" => {
                let pool = &Self::PRESET_NAMES[4..8];
                pool[pick_pseudo_random_index(pool.len())]
            }
            "random_linux" => {
                let pool = &Self::PRESET_NAMES[8..18];
                pool[pick_pseudo_random_index(pool.len())]
            }
            other => other,
        };

        let (platform_os, vw, vh, hc, mem, vendor, renderer) = match resolved {
            "win11_desktop_1080" => (
                PlatformOs::WindowsX64,
                1920,
                1080,
                8,
                8,
                "Google Inc. (Intel)",
                "ANGLE (Intel, Intel(R) Iris(R) Xe Graphics (0x00009A49) Direct3D11 vs_5_0 ps_5_0, D3D11)",
            ),
            "win11_desktop_1440" => (
                PlatformOs::WindowsX64,
                2560,
                1440,
                12,
                16,
                "Google Inc. (NVIDIA)",
                "ANGLE (NVIDIA, NVIDIA GeForce RTX 3060 (0x00002504) Direct3D11 vs_5_0 ps_5_0, D3D11)",
            ),
            "win11_laptop_1366" => (
                PlatformOs::WindowsX64,
                1366,
                768,
                4,
                8,
                "Google Inc. (Intel)",
                "ANGLE (Intel, Intel(R) UHD Graphics 620 (0x00005917) Direct3D11 vs_5_0 ps_5_0, D3D11)",
            ),
            "win11_laptop_1536" => (
                PlatformOs::WindowsX64,
                1536,
                864,
                8,
                16,
                "Google Inc. (AMD)",
                "ANGLE (AMD, AMD Radeon(TM) Graphics (0x00001638) Direct3D11 vs_5_0 ps_5_0, D3D11)",
            ),
            "mac_m3_air" => (
                PlatformOs::MacArm64,
                1440,
                900,
                8,
                8,
                "Google Inc. (Apple)",
                "ANGLE (Apple, ANGLE Metal Renderer: Apple M3, Unspecified Version)",
            ),
            "mac_m3_pro" => (
                PlatformOs::MacArm64,
                1728,
                1117,
                12,
                16,
                "Google Inc. (Apple)",
                "ANGLE (Apple, ANGLE Metal Renderer: Apple M3 Pro, Unspecified Version)",
            ),
            "mac_m2_mini" => (
                PlatformOs::MacArm64,
                1920,
                1080,
                8,
                8,
                "Google Inc. (Apple)",
                "ANGLE (Apple, ANGLE Metal Renderer: Apple M2, Unspecified Version)",
            ),
            "mac_m4_studio" => (
                PlatformOs::MacArm64,
                2560,
                1440,
                16,
                16,
                "Google Inc. (Apple)",
                "ANGLE (Apple, ANGLE Metal Renderer: Apple M4 Max, Unspecified Version)",
            ),
            "linux_intel_1080" => (
                PlatformOs::LinuxX64,
                1920,
                1080,
                8,
                8,
                "Google Inc. (Intel)",
                "ANGLE (Intel, Mesa Intel(R) UHD Graphics 630 (CFL GT2), OpenGL 4.6)",
            ),
            "linux_amd_1440" => (
                PlatformOs::LinuxX64,
                2560,
                1440,
                12,
                16,
                "Google Inc. (AMD)",
                "ANGLE (AMD, AMD Radeon RX 6700 XT (radeonsi, navi22, LLVM 18.1.3, DRM 3.57, 6.8.0), OpenGL 4.6)",
            ),
            "linux_nvidia_1080" => (
                PlatformOs::LinuxX64,
                1920,
                1080,
                8,
                8,
                "Google Inc. (NVIDIA)",
                "ANGLE (NVIDIA, NVIDIA GeForce GTX 1660 Ti/PCIe/SSE2, OpenGL 4.6)",
            ),
            "linux_laptop_1366" => (
                PlatformOs::LinuxX64,
                1366,
                768,
                4,
                8,
                "Google Inc. (Intel)",
                "ANGLE (Intel, Mesa Intel(R) Iris(R) Plus Graphics (ICL GT2), OpenGL 4.6)",
            ),
            "linux_intel_1440" => (
                PlatformOs::LinuxX64,
                2560,
                1440,
                8,
                16,
                "Google Inc. (Intel)",
                "ANGLE (Intel, Mesa Intel(R) Xe Graphics (TGL GT2), OpenGL 4.6)",
            ),
            "linux_nvidia_1440" => (
                PlatformOs::LinuxX64,
                2560,
                1440,
                16,
                16,
                "Google Inc. (NVIDIA)",
                "ANGLE (NVIDIA, NVIDIA GeForce RTX 4070/PCIe/SSE2, OpenGL 4.6)",
            ),
            "linux_amd_1080" => (
                PlatformOs::LinuxX64,
                1920,
                1080,
                8,
                8,
                "Google Inc. (AMD)",
                "ANGLE (AMD, AMD Radeon Vega 8 Graphics (radeonsi, raven, LLVM 18.1.3, DRM 3.57, 6.8.0), OpenGL 4.6)",
            ),
            "linux_laptop_1536" => (
                PlatformOs::LinuxX64,
                1536,
                864,
                8,
                16,
                "Google Inc. (Intel)",
                "ANGLE (Intel, Mesa Intel(R) Graphics (ADL GT2), OpenGL 4.6)",
            ),
            "linux_workstation_1920x1200" => (
                PlatformOs::LinuxX64,
                1920,
                1200,
                12,
                16,
                "Google Inc. (AMD)",
                "ANGLE (AMD, AMD Radeon RX 7800 XT (radeonsi, navi32, LLVM 18.1.3, DRM 3.57, 6.8.0), OpenGL 4.6)",
            ),
            "linux_laptop_1600" => (
                PlatformOs::LinuxX64,
                1600,
                900,
                4,
                8,
                "Google Inc. (Intel)",
                "ANGLE (Intel, Mesa Intel(R) UHD Graphics 620 (KBL GT2), OpenGL 4.6)",
            ),
            other => {
                anyhow::bail!(
                    "Unknown browser profile '{other}' (expected one of: {}, random, random_host, random_all, random_win, random_mac, random_linux)",
                    Self::PRESET_NAMES.join(", ")
                );
            }
        };

        Ok(Self {
            chrome_full_version: chrome_full_version.to_string(),
            platform_os,
            viewport_width: vw,
            viewport_height: vh,
            locale: "en-US".to_string(),
            accept_language: "en-US".to_string(),
            timezone_id: String::new(),
            hardware_concurrency: hc,
            device_memory_gb: mem,
            webgl_vendor: vendor.to_string(),
            webgl_renderer: renderer.to_string(),
        })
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

pub(crate) fn pick_pseudo_random_index(len: usize) -> usize {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    if len <= 1 {
        return 0;
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let n = COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    let mut x = n ^ nanos.rotate_left(17);
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    (x as usize) % len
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
    let tz_id = profile.timezone_id.trim().to_string();
    let tz_fut = async {
        if !tz_id.is_empty() {
            let _ = cdp
                .call(
                    "Emulation.setTimezoneOverride",
                    json!({ "timezoneId": tz_id }),
                    Some(session_id),
                )
                .await;
        }
    };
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

/// Validates that `tz` looks like a safe IANA timezone identifier (e.g. `America/Los_Angeles`,
/// `Europe/London`, `UTC`, `Etc/GMT+5`).
pub fn is_valid_iana_timezone(tz: &str) -> bool {
    let t = tz.trim();
    if t.is_empty() || t.len() > 64 {
        return false;
    }
    t.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+'))
}

/// Resolves an optional timezone setting:
/// - `None` or empty → `None` (inherit host OS / `TZ` timezone with zero network calls).
/// - Explicit IANA ID (e.g. `"Europe/London"`) → `Some("Europe/London")` (zero network calls).
/// - `"auto"` (opt-in) → performs a cached (1h TTL) GeoIP timezone probe through `proxy_url`
///   (if set) or direct, returning `None` gracefully on failure.
pub async fn resolve_timezone_opt(
    requested: Option<&str>,
    proxy_url: Option<&str>,
    cache_key: Option<&str>,
) -> Option<String> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    let raw = requested?.trim();
    if raw.is_empty() {
        return None;
    }
    if !raw.eq_ignore_ascii_case("auto") {
        return is_valid_iana_timezone(raw).then(|| raw.to_string());
    }

    static TZ_CACHE: OnceLock<Mutex<HashMap<String, (String, Instant)>>> = OnceLock::new();
    let cache = TZ_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = match (cache_key, proxy_url) {
        (Some(k), Some(p)) if !k.is_empty() => format!("ctx:{k}|proxy:{p}"),
        (_, Some(p)) => format!("proxy:{p}"),
        (Some(k), None) if !k.is_empty() => format!("ctx:{k}|direct"),
        _ => "direct".to_string(),
    };
    const TTL: Duration = Duration::from_secs(3_600);
    if let Ok(guard) = cache.lock() {
        if let Some((tz, ts)) = guard.get(&key) {
            if ts.elapsed() < TTL {
                return Some(tz.clone());
            }
        }
    }

    let proxy_owned = proxy_url.map(str::to_string);
    let probed = tokio::task::spawn_blocking(move || -> Option<String> {
        let mut builder = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(3)))
            .http_status_as_error(false)
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .provider(ureq::tls::TlsProvider::Rustls)
                    .root_certs(ureq::tls::RootCerts::WebPki)
                    .build(),
            );
        if let Some(ref p) = proxy_owned {
            let proxy = ureq::Proxy::new(p).ok()?;
            builder = builder.proxy(Some(proxy));
        }
        let agent: ureq::Agent = builder.build().into();
        let mut resp = agent
            .get("https://ipwho.is/")
            .header("Accept", "application/json")
            .call()
            .ok()?;
        if resp.status().as_u16() != 200 {
            return None;
        }
        let body = resp.body_mut().read_to_string().ok()?;
        let v: serde_json::Value = serde_json::from_str(&body).ok()?;
        if v.get("success").and_then(|b| b.as_bool()) == Some(false) {
            return None;
        }
        let tz = v
            .pointer("/timezone/id")
            .and_then(|s| s.as_str())?
            .trim()
            .to_string();
        is_valid_iana_timezone(&tz).then_some(tz)
    })
    .await
    .ok()
    .flatten()?;

    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 1024 {
            guard.retain(|_, (_, ts)| ts.elapsed() < TTL);
        }
        guard.insert(key, (probed.clone(), Instant::now()));
    }
    Some(probed)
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
        assert!(p.timezone_id.is_empty());
    }

    #[test]
    fn validates_iana_timezone_strings() {
        assert!(is_valid_iana_timezone("America/Los_Angeles"));
        assert!(is_valid_iana_timezone("Europe/London"));
        assert!(is_valid_iana_timezone("Etc/GMT+5"));
        assert!(is_valid_iana_timezone("UTC"));
        assert!(!is_valid_iana_timezone(""));
        assert!(!is_valid_iana_timezone("America/New York; drop"));
    }

    #[test]
    fn resolves_all_stealth_presets_and_random_selectors() {
        assert_eq!(StealthProfile::PRESET_NAMES.len(), 18);
        for name in StealthProfile::PRESET_NAMES {
            let p = StealthProfile::from_preset(name, "159.0.8154.6").unwrap();
            assert!(p.viewport_width >= 1366);
            assert!(p.viewport_height >= 768);
            assert!(!p.webgl_renderer.is_empty());
            assert!(!p.user_agent().contains("HeadlessChrome"));
        }
        for sel in [
            "auto",
            "default",
            "random",
            "random_host",
            "random_all",
            "random_win",
            "random_mac",
            "random_linux",
        ] {
            let p = StealthProfile::from_preset(sel, "159.0.8154.6").unwrap();
            assert!(p.viewport_width >= 1366);
        }
        assert!(StealthProfile::from_preset("nonexistent_profile", "159.0.8154.6").is_err());
    }
}
