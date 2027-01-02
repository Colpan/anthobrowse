# Anthobrowse

> *Named after **anthotype** photographs—capturing minimal, light-touch exposures of the web only on demand.*

A high-throughput, memory-efficient headless browser wrapper & multiplexed binary daemon written in **Rust**, powered by standalone **`chrome-headless-shell`** with **0-FPS Deterministic `BeginFrame` Control**.

Anthobrowse eliminates Chromium's continuous 60 Hz pixel-rendering loop during normal crawling while keeping **100% real Blink + V8 fidelity**—and lets you paint **one single on-demand frame** at any spot on a page (then immediately drop back to 0 FPS).

---

## Key Features

* **0-FPS Paintless Crawling (`--enable-begin-frame-control`) + Optional Headed Xvfb Mode (`--headed`):**
  * Default `HeadlessShell0Fps` disables autonomous VSync painting so JS hydration, `requestAnimationFrame`, `IntersectionObserver`, and CSS layout execute via `HeadlessExperimental.beginFrame({ noDisplayUpdates: true })` with zero pixel rasterization.
  * Pass `--headed [--display :99] [--chrome-bin /path/to/chrome]` (`BrowserMode::HeadedChrome`) to drive full Chrome under Xvfb with the exact same proxy bridge, visibility/HTML walker, and daemon pool.
* **On-Demand Viewport & Full-Page Screenshots (`capture_screenshot`):**
  * Independently controls raster image blocking (`block_media_during_crawl`, `block_video: true`, `block_fonts: false`, `block_trackers: false`), keeping heavy video/3D streams blocked even when `block_media_during_crawl=False` for full hero backgrounds, and leaving webfonts + GTM-injected popups intact by default.
  * Supports viewport captures, stitched `full_page: true` captures (preserving `100vh` heroes and modal alignment), `only_if_overlays: true` skip-when-clean logic, `strip_overlays`, `selector_clip`, and on-demand `<img>` / CSS `background-image` hydration.
* **CSS Visibility, Shadow DOM / Same-Origin Iframe Piercing & Virtual Overlay Piercing (`query_visibility`):**
  * Descends into open `shadowRoot` trees (`<slot>` + `shadowRoot.elementFromPoint`) and same-origin `<iframe>` documents automatically with unified viewport coordinates.
  * Classifies selectors as `visible`, `visible_if_overlay_closed` (detects content underneath modals/banners without clicking close), `occluded` (covered by local opaque elements), `hidden` (`display: none`, `visibility: hidden`, `opacity: 0`, `0x0`, off-screen, overflow-clipped), or `missing`.
* **Dual HTML & Visible-Only Extractors (`extract_html` / `extract_visible`):**
  * Return **all HTML** (`--html` / `include_html`), **visible-only structural HTML** (`--visible-html` / `include_visible_html`), or both alongside separated `main_blocks` and `overlays` (`--visible-only`).
  * Expands open Shadow DOM (`<template shadowrootmode="open">`) and accessible same-origin `<iframe>` trees inline with fast default readiness (`dom_settle_ms` = `0`: `readyState === 'complete'` + bounded `1.2s` network quiescence) or opt-in adaptive runtime settle (`dom_settle_ms > 0`: structural `MutationObserver`, critical `Document`/`Script`/`XHR`/`Fetch` quiescence, and early `setTimeout` hydration), configurable timeouts (`navigation_timeout_ms` = `45_000`, `ready_timeout_ms` = `15_000`), and fast-fail WAF/anti-bot detection (`fail_fast_on_block` = `true`, optional `fail_fast_on_not_found`).
* **Ready Selectors, Custom URL Blocking & XHR JSON Interception (`ready_selector`, `extra_blocked_urls`, `capture_url_patterns`):**
  * Wait for a hydrated selector (`--ready-selector`), block unwanted trackers/scripts at the network layer (`--block-url`), and capture raw XHR/`fetch()` JSON API payloads directly off the CDP wire (`--capture-url` / `take_captured_responses`) with zero overhead when unused.
* **Multi-Step Stateful Pipelines (`CrawlSession::run_steps` / `steps`):**
  * Chain `Goto`, `GotoDocument`, `Click`, `Fill`, `Select`, `WaitForSelector`, `Sleep`, `ScrollTo`, `ForceDynamic`, `FlushTimers`, `DismissCookies`, `ExpandDisclosures`, `ExtractVisible`, `QueryVisibility`, `Evaluate`, and `CaptureScreenshot` inside a single warm session—keeping form state, React/Vue controlled inputs, cookies, and API captures intact across steps, with adaptive post-interaction settling and zero-Base64 sliced PNG/JPEG output in daemon responses (`step_screenshots`).
* **Force Dynamic Content & Deferred Timer Flushing (`force_dynamic_load` / `--force-dynamic` / `--flush-timers-ms` / `--dismiss-cookies` / `--expand-clicks`):**
  * Snaps CSS transitions to `0.001s` (without clamping JS timers unless `--accelerate-timers` is explicitly set), sweeps viewport scroll to trigger `IntersectionObserver` sections, flushes pending deferred `setTimeout` callbacks up to `30s` (including same-origin `<iframe>` widgets, configurable via `--flush-timers-ms <ms>`, daemon `flush_deferred_timers_ms`, or `{"action": "flush_timers"}`), automatically dismisses/accepts cookie-consent banners (`dismiss_cookies: true` by default, or `{"action": "dismiss_cookies"}`), optionally expands unbacked collapsed tabs/accordions and safe in-page disclosure triggers with monotonic zero-loss snapshot merging (`--expand-clicks <N>`, `max_expand_clicks`, daemon `expand_disclosures_clicks`, or `{"action": "expand_disclosures"}`), and settles any newly triggered XHR/Fetch requests and DOM visibility mutations—all at **0 FPS** without real-time sleeping.
* **Per-Session Proxy Tunnel & Optional Keyed Context Reuse (`proxy.rs` / `engine.rs`):**
  * By default each concurrent session uses an isolated `Target.createBrowserContext` (separate cookie jar, `localStorage`, `IndexedDB`, and cache) paired with an ephemeral pure-Rust TCP `CONNECT` / `SOCKS5` bridge supporting `http://[user:pass@]host:port` and `socks5://[user:pass@]host:port`.
  * Pass `context_key` (with optional `context_ttl_secs`, `clear_cookies_on_reuse`, and `reset_context`) to pin and reuse a warm `BrowserContext` + `LocalProxyBridge` across crawls on a stable proxy IP—preserving TLS/HTTP2 sockets, Blink's JS/font/asset cache, and cookies (or wiping cookies between domains while keeping the warm cache), auto-evicting burned keys on anti-bot block, and returning `proxy_connect_ms`, `main_status_code`, `blocked_by`, and `context_reused` telemetry in `meta["telemetry"]` (even on failed crawls).
  - Preserves native Chrome BoringSSL TLS (JA3/JA4) + HTTP/2 fingerprints end-to-end, enforces remote proxy DNS resolution, bounds proxy handshakes with fast timeouts + `TCP_NODELAY`, and disables non-proxied WebRTC UDP (`--force-webrtc-ip-handling-policy=disable_non_proxied_udp`).
* **Stealth Alignment, Multi-Engine Profiles & TLS Impersonation (`stealth.rs`, `bidi.rs`, `http_first.rs`):**
  * Passes **22/22 (`isBot: false`)** on `deviceandbrowserinfo.com/are_you_a_bot` on stock `chrome-headless-shell` (omitting `Runtime.enable`, clean BCP-47 `acceptLanguage`, WebRTC proxy-leak guards, realistic `PluginArray.prototype`, and humanized `isTrusted: true` CDP `Click`/`Fill`).
  * Ships with **21 desktop/laptop/Android mobile browser presets** (`--profile <name|random>`), **15 modern `--http-first` TLS/HTTP2 profiles + family randomizers** (`--http-profile`, `--features tls-impersonate`), **native zero-`geckodriver` Firefox/Camoufox WebDriver BiDi** (`--engine firefox` / daemon `"engine": "firefox"`), **3-tier timezone handling** (`--timezone <IANA|auto>`), **`--locale <BCP-47>`**, and deterministic **`--fingerprint-noise`**.
* **Zero-Base64 Multiplexed Binary Daemon (`daemon.rs`), Least-Loaded Pool & Crash Recovery (`engine.rs`):**
  * Persistent **Unix Domain Socket** (`--unix /tmp/anthobrowse.sock` on Linux/macOS) and **`TCP_NODELAY`** server (`--tcp 127.0.0.1:9876`) with zero Base64 image bloat (`[u32 req_id][u32 meta_len][u32 img_len][json_meta][raw_image_bytes]`) and `spawn_blocking` offloaded RGB JPEG stitching.
  * Routes new sessions to the least-loaded healthy worker capped at `--max-contexts-per-worker` (default `4`, queuing excess requests cleanly before starting navigation timers), automatically detects and replaces crashed CDP workers, and recycles workers cleanly after `--recycle-every` crawls with configurable V8 heap (`--js-max-heap-mb`, default `256` MiB). Includes [`clients/anthobrowse_client.py`](clients/anthobrowse_client.py).

---

## Quick Start

### 0. Run with Docker (Zero Local Setup)
Run the pre-bundled non-root image (`anthobrowse` with `--features decision` + `chrome-headless-shell` for `linux/amd64` and `linux/arm64`):

```bash
# Start the persistent multiplexed daemon sidecar on 127.0.0.1:9876
docker compose up -d --build

# One-shot 0-FPS crawl with compact @a_NNN actions
docker run --rm --shm-size=1g --cap-add=SYS_ADMIN \
  ghcr.io/colpan/anthobrowse:latest \
  crawl "https://example.com" --force-dynamic --actions

# One-shot autonomous Decision 2 investigation (saves JSON/JSONL under ./data)
docker run --rm --shm-size=1g --cap-add=SYS_ADMIN \
  -e GEMINI_API_KEY \
  -v "$PWD/data:/data" \
  ghcr.io/colpan/anthobrowse:latest \
  investigate "https://example.com" --goal "Find pricing and fee disclosures" --out /data/report.json
```

> **Container sandbox, Chrome pinning & permissions note:** The image pins a reproducible `chrome-headless-shell` build (`ARG CHROME_VERSION=159.0.8154.112`, overridable with `--build-arg CHROME_VERSION=<ver>` or `--build-arg CHROME_VERSION=latest`), bundles `/usr/bin/tini` as its `ENTRYPOINT` (so `--init` / `init: true` is not needed, ensuring compatibility with Finch / `nerdctl` hosts), exposes `--metrics-http` on `:9877` (`/healthz`, `/metrics`, `/metrics.json`), and runs as non-root `uid 10001` (`anthobrowse`)—make host bind mounts writable via `mkdir -p data && sudo chown 10001:10001 data`. `--cap-add=SYS_ADMIN` keeps Chromium's OS sandbox **enabled** inside Docker; on platforms that disallow `SYS_ADMIN` (e.g. Cloud Run, Fargate, locked-down Kubernetes), omit `--cap-add=SYS_ADMIN` and pass `-e CHROME_NO_SANDBOX=1` instead. To build a slim image without the `decision` feature, pass `--build-arg CARGO_FEATURES=""`.

### 0b. Install Standalone Executable
Install the standalone CLI (with `--features decision` included) and bootstrap `chrome-headless-shell` automatically into your user cache directory:

* **macOS (Homebrew):**
  ```bash
  brew tap colpan/anthobrowse https://github.com/Colpan/anthobrowse
  brew install anthobrowse
  anthobrowse setup
  ```
* **Linux (`x86_64` / `arm64`, prebuilt binary):**
  ```bash
  curl -fsSL https://raw.githubusercontent.com/Colpan/anthobrowse/main/scripts/install.sh | sh
  ```
* **Windows PowerShell (`x86_64`, prebuilt binary):**
  ```powershell
  irm https://raw.githubusercontent.com/Colpan/anthobrowse/main/scripts/install.ps1 | iex
  ```

You can also run `anthobrowse setup` (or `anthobrowse setup --check` / `anthobrowse --version`; set `ANTHOBROWSE_CHROME_VERSION=159.0.8154.112` to pin a specific Chrome for Testing release) at any time—`anthobrowse` automatically discovers `chrome-headless-shell` in `~/.cache/anthobrowse` (Linux), `~/Library/Caches/anthobrowse` (macOS), or `%LOCALAPPDATA%\anthobrowse` (Windows), so it runs from any directory on `PATH`.

### 1. Build from Source (Optional)
If building from a local git clone, install `chrome-headless-shell` via `cargo run --release -- setup` (or the standalone scripts):

* **Linux / macOS:**
  ```bash
  chmod +x ./scripts/install-shell.sh
  ./scripts/install-shell.sh
  ```
* **Windows PowerShell:**
  ```powershell
  powershell -ExecutionPolicy Bypass -File .\scripts\install-shell.ps1
  ```

### 2. Build & Verify Locally
Runs a self-contained local loopback test server and local mock proxies (zero external network calls):
```bash
cargo run --release --example verify
```

### 3. CLI Usage
```bash
# Extract full HTML, visible-only HTML, visible text blocks, and JSON-LD/OpenGraph/__NEXT_DATA__ at 0 FPS
cargo run --release -- crawl "https://example.com" \
  --ready-selector "#app-hydrated" \
  --nav-timeout-ms 45000 --ready-timeout-ms 15000 \
  --html --visible-html --visible-only --extract-structured --force-dynamic \
  --capture-url "*/api/*"

# Fast bandwidth-saving crawl with HTTP-first static bypass & automatic fallback proxy escalation
cargo run --release -- crawl "https://example.com" \
  --http-first --bandwidth-saver --visible-only --extract-structured \
  --fallback-proxy "http://user:pass@residential.example.com:8080"

# Crawl at 0 FPS, check visibility, strip modals, and capture a full-page or cropped screenshot
cargo run --release -- crawl "https://example.com" \
  --selector "h1" \
  --screenshot full.png --full-page --strip-overlays \
  --proxy "socks5://user:pass@proxy.example.com:1080"

# Run a polite, resumable NDJSON batch with per-domain concurrency caps and retries
cargo run --release -- batch examples/urls.example.txt \
  --workers 2 --concurrency 12 --per-domain-concurrency 2 --retries 1 \
  --bandwidth-saver --http-first --visible-only --extract-structured \
  --out results/batch.jsonl --resume
```

### 4. Persistent Multiplexed Binary Daemon
Start the daemon on Linux (Unix Domain Socket + TCP) or Windows (TCP) with pre-warmed tabs, persistent asset cache, and Prometheus/healthz HTTP observability:
```bash
cargo run --release -- serve \
  --unix /tmp/anthobrowse.sock \
  --tcp 127.0.0.1:9876 \
  --metrics-http 127.0.0.1:9877 \
  --workers 4 \
  --prewarm-tabs 1 \
  --asset-cache-dir /tmp/anthobrowse-cache \
  --recycle-every 500
```

Connect from Python using [`clients/anthobrowse_client.py`](clients/anthobrowse_client.py):
```python
import asyncio
from clients.anthobrowse_client import AnthobrowseClient

async def main():
    client = await AnthobrowseClient.connect_tcp("127.0.0.1", 9876)
    # On Linux/macOS: await AnthobrowseClient.connect_unix("/tmp/anthobrowse.sock")

    res = await client.crawl(
        url="https://example.com",
        ready_selector="#app-ready",
        navigation_timeout_ms=45000,
        ready_timeout_ms=15000,
        capture_url_patterns=["*/api/pricing*"],
        extract_html={"include_html": True, "include_visible_html": True},
        extract_visible={"include_under_overlay": True, "max_blocks": 500},
        force_dynamic={"scroll_sweep": True, "snap_css_transitions": True},
        proxy="http://user:pass@proxy.example.com:8080",
        screenshot={"format": "jpeg", "quality": 82, "full_page": True, "strip_overlays": True},
    )
    print(len(res.meta.get("html") or ""), len(res.meta.get("visible_html") or ""))
    print(res.meta["visible_page"]["stats"])
    print("Captured API payloads:", len(res.meta.get("captured_responses", [])))
    with open("out.jpg", "wb") as f:
        f.write(res.screenshot_bytes)  # Raw JPEG bytes (zero Base64 decoding)

    # Recommended pipeline profile (dual HTML + visible text + raw & conditional uncovered full-page JPEG):
    flow = await client.crawl(
        block_media_during_crawl=False,
        navigation_timeout_ms=45000,
        ready_timeout_ms=15000,
        steps=[
            {"action": "goto", "url": "https://example.com"},
            {"action": "sleep", "ms": 2500},
            {"action": "force_dynamic", "options": {}},
            {"action": "extract_visible", "options": {}},
            {"action": "extract_html", "options": {"include_html": True, "include_visible_html": True}},
            {"action": "capture_screenshot", "format": "jpeg", "strip_overlays": False, "full_page": True},
            {"action": "capture_screenshot", "format": "jpeg", "strip_overlays": True, "only_if_overlays": True, "full_page": True},
        ],
    )
    print(flow.meta["step_results"][3]["visible_page"]["stats"])
    await client.close()

asyncio.run(main())
```

---

## Bandwidth & Computation Savings

For high-volume or proxy-metered crawls, Anthobrowse ships an opt-in bandwidth-saving layer (`--bandwidth-saver` in CLI, `bandwidth_saver: true` in daemon requests) with zero extra external dependencies:

* **Gzip-Compressed Shared Asset Cache (`--asset-cache`, `--asset-cache-mb 64`, `--asset-cache-dir <path>`, `--asset-cache-disk-mb 512`, `--asset-cache-ttl-secs 86400`):** Caches `200 OK` `Script`, `Stylesheet`, and `Font` responses across isolated `BrowserContext`s, domains, and worker recycles in a thread-safe LRU (`SharedAssetCache`) with **in-flight request coalescing** (so concurrent tabs hitting the same cold asset only fetch it once). Text assets are stored gzip-compressed in RAM and optionally persisted on disk in compact binary `.abcache` files with automatic TTL expiration (`Cache-Control: max-age` or default 24h TTL) and oldest-first disk cap pruning; already-compressed `woff`/`woff2` fonts are stored raw, and `no-store`/`private`/`max-age=0`/`Set-Cookie`/`Vary: Cookie|Authorization` responses are never cached.
* **Synthetic `200 OK` Stubbing ("Fake from Cache", `--stub-blocked`):** Intercepts blocked subresources via CDP `Fetch` and answers immediately with static `200 OK` stubs (1×1 transparent GIF for images—including extensionless CDN URLs like `/_next/image?...`—safe no-op JS SDK shims for `fbq`/`hj`/`Intercom`/`clarity`, `{}` JSON for analytics beacons, empty `<html>` for blocked 3rd-party iframes, and empty CSS/font/media) instead of hard-failing with `ERR_BLOCKED_BY_CLIENT`. Automatically lifts image stubbing during on-demand screenshot hydration.
* **Tiered Analytics, Social & Heavy Widget Blocking:**
  * `--block-analytics` (`block_analytics_keep_gtm: true`): Stubs pure analytics, ad, and session-replay hosts (Google Analytics, DoubleClick, Hotjar, FullStory, Clarity, Segment, Sentry, Datadog, etc.) while keeping `googletagmanager.com/gtm.js` intact so GTM-injected promos still render.
  * `--block-social-widgets` (`block_social_and_widgets: true`): Stubs social pixels/embeds (Facebook, TikTok, Instagram, Twitter/X, LinkedIn, Pinterest, YouTube/Vimeo) and heavy chat/3D-tour/map SDKs (Intercom, Drift, Zendesk, Crisp, LiveChat, Tawk, Matterport, Mapbox, Google Maps tiles).
* **Per-Type & Top-Host Bandwidth Telemetry:** `SessionTelemetry` reports `cache_hits`, `cache_bytes_saved`, `stubbed_requests`, `bytes_by_type`, and `top_hosts_by_bytes` on every crawl so you can see exactly where proxy bytes go.

```bash
# CLI: enable all bandwidth savers + optional disk cache persistence
anthobrowse crawl "https://example.com" --bandwidth-saver --asset-cache-dir /tmp/ab-cache

# Daemon: configure shared compressed RAM + disk cache, HTTP API/metrics + Bearer auth, autoscaling, domain profiles, persistent sessions, and fallback proxy
anthobrowse serve --tcp 127.0.0.1:9876 --metrics-http 127.0.0.1:9877 \
  --api-token "$ANTHOBROWSE_API_TOKEN" \
  --workers 2 --max-workers 6 --idle-scale-down-secs 120 \
  --domain-profiles /data/domain_profiles.json \
  --session-store /data/sessions.json \
  --asset-cache-mb 128 --asset-cache-dir /data/cache \
  --fallback-proxy "http://user:pass@residential.example.com:8080"
```

---

## Stealth, Multi-Engine Profiles & TLS Impersonation

Anthobrowse passes **22/22 (`isBot: false`)** on `deviceandbrowserinfo.com/are_you_a_bot` on stock `chrome-headless-shell` (without forking or patching Chromium): unused `Runtime.enable` calls are omitted (eliminating `isAutomatedWithCDP`), `acceptLanguage` uses clean BCP-47 tags so main-thread and WebWorker `navigator.languages` match, WebRTC proxy-leak guards are enabled on both Chrome and Firefox, and interactive `Click` / `Fill` steps dispatch genuine `isTrusted: true` CDP `Input.dispatchMouseEvent` (Bezier curve + hover/press dwell) and `Input.dispatchKeyEvent` events.

* **21 Browser Stealth Presets (`--profile <name|random>` / daemon `profile`):**
  * **Linux (10):** `linux_intel_1080`, `linux_amd_1440`, `linux_nvidia_1080`, `linux_laptop_1366`, `linux_intel_1440`, `linux_nvidia_1440`, `linux_amd_1080`, `linux_laptop_1536`, `linux_workstation_1920x1200`, `linux_laptop_1600`
  * **Windows (4):** `win11_desktop_1080`, `win11_desktop_1440`, `win11_laptop_1366`, `win11_laptop_1536`
  * **macOS (4):** `mac_m3_air`, `mac_m3_pro`, `mac_m2_mini`, `mac_m4_studio`
  * **Android Mobile (3):** `android_pixel_9`, `android_galaxy_s24`, `android_pixel_8a` (`mobile: true`, `hasTouch: true`, HiDPI `deviceScaleFactor` 2.625–3.0)
  * **Dynamic selectors:** `random` / `random_host` (randomly picks from the host-OS pool so WebWorker `navigator.platform` stays 22/22 consistent), `random_all`, `random_win`, `random_mac`, `random_linux`, `random_mobile`.
* **15 Modern `--http-first` TLS/HTTP2 Profiles + Family Randomizers (`--http-profile`, `--features tls-impersonate`):**
  * Compile with `--features tls-impersonate` (enabled in the published Docker image) for full BoringSSL JA3/JA4 + Akamai HTTP/2 frame emulation via `wreq` + `wreq-util`.
  * **Family randomizers:** `chrome` (and `auto`), `edge`, `firefox`, `safari`, and `random` (all 15) pick a concrete profile from their pool per request while keeping TLS, HTTP/2, `User-Agent`, `Accept`, and `Sec-CH-UA` consistent.
  * **Explicit pinned profiles:** `chrome_149_win`, `chrome_149_mac`, `chrome_149_linux`, `chrome_146_win`, `chrome_142_win`, `edge_148_win`, `edge_148_mac`, `firefox_151_win`, `firefox_151_mac`, `firefox_151_linux`, `firefox_146_win`, `safari_26_4_mac`, `safari_18_5_mac`, `safari_ios_26_2`, `opera_131_win`.
* **Native Zero-`geckodriver` Firefox / Camoufox WebDriver BiDi (`--engine firefox` / daemon `"engine": "firefox"`):**
  * Pass `--engine firefox [--firefox-bin /path/to/firefox]` on the CLI or `"engine": "firefox"` in daemon requests (set `ANTHOBROWSE_FIREFOX_BIN` to pin a custom Firefox/Camoufox binary; lazy-launched with zero idle RAM when unused).
* **3-Tier Timezone (`--timezone`), Locale (`--locale`) & Deterministic Micro-Noise (`--fingerprint-noise`):**
  * **Timezone:** Unset inherits the host OS / `TZ` (0 external calls, \$0); `--timezone Europe/London` applies an explicit IANA override; `--timezone auto` (strictly opt-in) performs a 1-hour cached GeoIP lookup through the session's proxy bridge.
  * **Locale:** `--locale de-DE` aligns `Emulation.setLocaleOverride` and `acceptLanguage` with non-US proxies.
  * **Fingerprint noise:** `--fingerprint-noise` / `fingerprint_noise: true` injects deterministic ±1 LSB Canvas & `1e-7` AudioContext micro-noise (stable per `context_key`, unique per unkeyed session).

```bash
# Chrome 0-FPS with randomized host-OS profile, locale/timezone, and deterministic micro-noise
anthobrowse crawl "https://example.com" --visible-only \
  --profile random --locale en-GB --timezone Europe/London --fingerprint-noise

# Mobile Android Chrome emulation
anthobrowse crawl "https://example.com" --visible-only --profile android_pixel_9

# Native Firefox / Camoufox WebDriver BiDi engine
anthobrowse crawl "https://example.com" --visible-only --engine firefox --profile linux_amd_1440

# HTTP-first with Safari/Firefox/Chrome TLS + HTTP/2 impersonation (requires --features tls-impersonate)
anthobrowse crawl "https://example.com" --http-first --http-profile safari --visible-only
```

---

## Orchestration, HTTP API, Session Handoff, MCP Server & SDKs

* **Cross-Origin Iframe Extraction (`include_cross_origin_iframes: true`, default on):** `extract_visible` automatically traverses non-junk cross-origin `<iframe>` documents (e.g. embedded SightMap, RentCafe, Entrata, and booking widgets) via CDP `Page.createIsolatedWorld` (with OOPIF `Target.attachToTarget` fallback under `--strict-isolation`) and tags extracted blocks with `frame_url`. Pass `--no-cross-origin-iframes` to opt out.
* **Two-Tier Proxy Escalation & Persistent Domain Profiles (`--fallback-proxy`, `--domain-profiles <path>`):** Tries direct/primary crawls first and automatically retries once via `fallback_proxy` on `401`/`403`/`429` or WAF blocks, persisting per-host escalation TTL, static vs. SPA history, and settle timings to JSON on `SIGTERM`/`SIGINT` shutdown.
* **HTTP/1.1 Keep-Alive `POST /crawl` + Streaming `POST /crawl/batch` (`--metrics-http`, `--api-token`):** Zero-dependency HTTP server exposing `POST /crawl`, `POST /crawl/batch` (set `"stream": true` for chunked `application/x-ndjson` streaming as each URL finishes), `GET /healthz` (including `live_daemon_sessions`), `GET /metrics` (Prometheus, including `anthobrowse_live_daemon_sessions`), and `GET /metrics.json`. Set `--api-token` / `ANTHOBROWSE_API_TOKEN` to require constant-time `Authorization: Bearer <token>` on crawl endpoints while keeping `/healthz` open.
* **Two-Way Browser ↔ HTTP Session Handoff (`export_session: true`, `context_key`, `--session-store`):** Log in or clear a JS challenge once in Chrome (exporting full `HttpOnly`/`Secure` cookies + matching `User-Agent`), then run subsequent `http_first: true` crawls on the same `context_key` over plain HTTP with **0 Chrome CPU** — or inject `cookies` & `extra_headers` directly into fresh Chrome sessions. Persist sessions across daemon restarts with `--session-store <path>` (`0600` permissions).
* **Worker Autoscaling (`--max-workers <N>`, `--idle-scale-down-secs 120`):** Spawns burst Chrome workers on demand when existing workers are saturated and reaps idle burst workers back down to `--workers`.
* **Built-In HTTP-First, Change Detection, Borderline Decision Escalation & Pure-Rust PDF Extraction (`--http-first`, `--decision-escalate`, `--if-none-match`, `--previous-content-hash`):** Fetches over plain HTTP first (with per-hop SSRF validation), short-circuits on `304 Not Modified` or matching `content_hash` (`not_modified: true`), extracts text from `application/pdf` (including `FlateDecode` + `ToUnicode` CMap) in pure Rust with **0 browser CPU**, or feeds prefetched HTML straight into `goto_document`. Opt-in per-request `--decision-escalate` (`decision_escalate: true`, optional `--escalation-goal`) runs a <1 ms borderline gate (`is_borderline_static_html`) and only queries the cached `DecisionBackend` when `StaticReady` HTML contains dynamic hints (`setTimeout`, SightMap/RentCafe, `"Loading..."`) or non-visible embedded JSON — attaching `meta.escalation` telemetry and falling back silently to deterministic logic when no decision model is configured.
* **Parallel Embedded-JSON vs. Visual-UI Reconciliation, Image-Only Overlays & One-Shot Schema Extraction (`reconcile_embedded`, `extract_schema`, `extract_prompt`):** Extracts `JSON-LD`, `__NEXT_DATA__`, `__NUXT__`, `__INITIAL_STATE__`, `__APOLLO_STATE__`, inline `<script type="application/json">` islands, Next.js App Router RSC chunks (`self.__next_f.push`), and captured XHR JSON in parallel with the occlusion-aware visibility pass, separating relevant facts into `verified_visible` (with `.00` currency/float normalization), `embedded_only` (non-visible), and `visible_only_highlights`. Active overlays containing prominent images with little/no text (e.g. image-only promo drawers) are preserved with `image_only: true` and `image_urls`, and one-shot `extract_prompt` / `extract_schema` on daemon/MCP crawls automatically attaches a JPEG screenshot when an image-only overlay is detected.
* **MCP Server Mode (`anthobrowse mcp [--http 127.0.0.1:8787 --auth-token ...]`) & Visibility-Filtered Markdown (`--markdown`, `--main-content-only`):** Zero-dependency JSON-RPC 2.0 server supporting both **stdio** and **persistent HTTP/1.1 keep-alive Streamable HTTP** (`POST /mcp`, `GET /health`, optional Bearer auth via `--auth-token` / `ANTHOBROWSE_MCP_TOKEN`, loopback `Origin` DNS-rebinding protection, `application/json` CSRF enforcement, and default SSRF blocking via `allow_private_network: false`) so **any MCP-capable agent or LLM** (Claude, Gemini, GPT, local Ollama/vLLM) can drive Anthobrowse directly at 0 FPS:
  * **Stateless tools:** `anthobrowse_crawl` (defaulting to clean visibility-filtered Markdown with optional `main_content_only` boilerplate stripping, embedded reconciliation, one-shot `extract_prompt`/`extract_schema`, optional `@a_NNN` handles, stealth `--profile`, `--http-profile`, `decision_escalate`, `--timezone`, `--locale`, `--engine`), `anthobrowse_extract_pdf`, `anthobrowse_screenshot`, and `anthobrowse_investigate` (under `--features decision`).
  * **Stateful interactive research sessions:** `anthobrowse_session_open` (supports `capture_url_patterns` for live XHR capture and returns `session_id`, Markdown, non-visible vs. verified-visible embedded/XHR diff, and compact `@a_NNN` handles), `anthobrowse_session_act` (`click`, `fill`, `select`, `goto`, `scroll`, `back`, `dismiss_cookies`, `force_dynamic`, `snapshot` using humanized `isTrusted: true` CDP input), `anthobrowse_session_screenshot` (native MCP JPEG image block), `anthobrowse_session_export` (Browser → HTTP cookie/header handoff), and `anthobrowse_session_close` (with automatic 10-minute idle TTL reaping).
* **Daemon Stateful Sessions & Python/TypeScript SDKs:** Zero-dependency async socket + HTTP Python package ([`clients/python/`](clients/python/pyproject.toml), [`clients/anthobrowse_client.py`](clients/anthobrowse_client.py)) and zero-dependency TypeScript/Node 18+ `fetch` client ([`clients/ts/anthobrowse.ts`](clients/ts/anthobrowse.ts)) expose both one-shot crawls (`reconcile_embedded`, `decision_escalate`, `extract_markdown`, `extract_prompt`, `extract_schema`) and persistent stateful sessions (`session_open` with `capture_url_patterns`, `session_act`, `session_screenshot`, `session_export`, `session_close`).
* **OpenAI-Compatible & Hybrid Parallel Decision Driver (`--provider openai-compat`, `--parallel-branches <N>`):** Plugs OpenAI, LiteLLM, OpenRouter, Ollama, or vLLM into `anthobrowse investigate`, pre-resolves clear deterministic signals before calling the LLM, supports full stealth parity (`--profile`, `--locale`, `--timezone`, `--fingerprint-noise`), cross-step evidence memory, `<visible_ui_evidence>` vs. `<non_visible_embedded_evidence>` extraction provenance, and optional multi-tab frontier scouting.

---

## Lightweight Action Probe & Decision-Driven Investigations

Anthobrowse supports fast, zero-ONNX browser driving for parallel data auditing across any web vertical without model downloads:

* **Default build (`--actions` / `probe_actions`):** Single-pass DOM probe (`src/action_probe.rs`, ~15–50 ms at 0 FPS) returning compact visible text with inline `@a_NNN` action handles, in-browser URL resolution & canonical deduplication, coalesced split prices (`$`, `€`, `£`), selectable `<select>` dropdown options (`[OPT]`), normalized content `<iframe>`/`<embed>`/`<object>` URLs (filtering ad/chat/analytics junk iframes), `[PDF]` link & `Content-Type: application/pdf` detection, collapsed DOM disclosure hints (`src/visibility.rs`), `window.open` / `target="_blank"` in-tab popup trapping, virtualized multi-band scroll harvesting, deterministic currency/percent/commercial signal extraction, CSS-hidden & Unicode-Tag prompt-injection filtering, and `[CONFIRM]` guards for destructive/payment/submit buttons.
* **Untrusted-Web Security & Isolation (`src/security.rs`):**
  * OS sandbox stays **on** by default, each session uses an isolated ephemeral `BrowserContext` (`256 MiB` V8 heap cap, worker auto-recycling, drive-by downloads denied via `Browser.setDownloadBehavior: "deny"`, non-proxied WebRTC UDP disabled), and `--strict-isolation` (`EngineConfig::strict_site_isolation`) keeps full `site-per-process` cross-origin renderer isolation enabled.
  * Non-`http(s)` schemes (`file://`, `chrome://`, `devtools://`, `javascript:`, `data:`) are unconditionally blocked, and `investigate` enforces private-network / loopback / cloud-metadata (`169.254.169.254`, `127.0.0.0/8`, RFC1918, IPv6 ULA/link-local, DNS rebinding, and per-hop PDF HTTP redirects) SSRF blocking by default (use `--allow-private-net` only for local test servers).
* **Opt-in `decision` feature (`--features decision`):** Exposes a provider-agnostic [`DecisionBackend`](src/decision/mod.rs) trait (`investigate_url` / `investigate_batch` work with any custom model via static generics or `Arc<dyn DecisionBackend>`, automatically adapting to each backend's `DecisionCapabilities` for images, PDFs, choice limits, and cost estimation). Ships with **Gemini Decision 2** (`GeminiDecisionClient` / `--provider gemini`, `POST /v1beta/decisions`, zero output tokens, ~\$0.10 / 1M input tokens) as the built-in default via `anthobrowse investigate` or the multiplexed daemon (`client.investigate(...)`):
  * **Priority frontier backtracking & final-step harvest:** Recovers from dead-ends, fast-tracks high-confidence embeds, and captures a zero-API post-mutation DOM/XHR snapshot when the final step clicks, selects, or fills an input.
  * **Multi-check audit specs & parameterized form inputs (`--check`, `--input key=value`):** Evaluates N typed `noul` / `choice` / `score` audit rules in one shared-input pass per page and exposes finite `f__a_NNN__<key>` choices so `gemini-decision-2` can drive search bars and filter gates at 0 output tokens.
  * **Multimodal & XHR coverage:** Directly scores `.pdf` links and extensionless `application/pdf` endpoints via the session's proxy bridge, snaps a single on-demand low-res JPEG frame (~256 tokens) on `<canvas>`, sparse-DOM, or unlabeled promo-banner pages, auto-dismisses blocking overlays, and attaches high-signal XHR/Fetch JSON API responses.
  * **Shared RPM/TPM governor, streaming JSONL (`--jsonl` + `--resume`), & optional JSON extraction (`--extract`):** Paces concurrent batches smoothly (auto-learning 429 ceilings), streams crash-safe `.jsonl` results as each audit finishes (resuming across quota resets via `--resume`), and optionally runs one `<untrusted_webpage_evidence>`-isolated `gemini-flash-lite-latest` structured-JSON pass over winning evidence.

```bash
# Default build: emit compact @a_NNN action snapshot + deterministic signals at 0 FPS
cargo run --release -- crawl "https://example.com" --force-dynamic --actions

# Opt-in decision feature: multi-check audit + parameterized search input + structured JSON extraction
export GEMINI_API_KEY="your-key" # or GEMINI_DECISION_API_KEY
# Optional gateway overrides (e.g. LiteLLM):
# export GEMINI_DECISION_ENDPOINT="https://<litellm-host>/gemini/v1beta/decisions"
# export GEMINI_GENERATE_BASE_URL="https://<litellm-host>/gemini/v1beta/models"
cargo run --release --features decision -- investigate "https://example.com" \
  --goal "Audit plan tiers, free-trial terms, SLA guarantees, and itemized fees." \
  --check "free_tier=Is a free tier or free trial explicitly offered?" \
  --check "pricing_disclosed=Are concrete plan prices or fee amounts visible?" \
  --input "query=pricing" \
  --extract "Return JSON with free_trial, plans (array of {name, price}), and fees (array of {name, amount})." \
  --strict-isolation --max-steps 6 --out report.json

# Run & resume large concurrent audits with streaming JSONL and shared RPM/TPM pacing
cargo run --release --features decision -- investigate \
  --batch audits.txt --concurrency 8 --workers 2 --tpm 45000 \
  --jsonl audits.jsonl --resume
```

---

## License

Licensed under the [MIT License](LICENSE).
