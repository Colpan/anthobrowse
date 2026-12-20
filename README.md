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
  * Chain `Goto`, `Click`, `Fill`, `Select`, `WaitForSelector`, `Sleep`, `ScrollTo`, `ForceDynamic`, `ExtractVisible`, `QueryVisibility`, `Evaluate`, and `CaptureScreenshot` inside a single warm session—keeping form state, React/Vue controlled inputs, cookies, and API captures intact across steps, with zero-Base64 sliced PNG/JPEG output in daemon responses (`step_screenshots`).
* **Force Dynamic Content (`force_dynamic_load` / `--force-dynamic`):**
  * Snaps CSS transitions to `0.001s` (without clamping JS timers unless `--accelerate-timers` is explicitly set), sweeps viewport scroll to trigger `IntersectionObserver` sections, and waits for newly triggered XHR/Fetch requests to settle—all at **0 FPS**.
* **Per-Session Proxy Tunnel & Optional Keyed Context Reuse (`proxy.rs` / `engine.rs`):**
  * By default each concurrent session uses an isolated `Target.createBrowserContext` (separate cookie jar, `localStorage`, `IndexedDB`, and cache) paired with an ephemeral pure-Rust TCP `CONNECT` / `SOCKS5` bridge supporting `http://[user:pass@]host:port` and `socks5://[user:pass@]host:port`.
  * Pass `context_key` (with optional `context_ttl_secs`, `clear_cookies_on_reuse`, and `reset_context`) to pin and reuse a warm `BrowserContext` + `LocalProxyBridge` across crawls on a stable proxy IP—preserving TLS/HTTP2 sockets, Blink's JS/font/asset cache, and cookies (or wiping cookies between domains while keeping the warm cache), auto-evicting burned keys on anti-bot block, and returning `proxy_connect_ms`, `main_status_code`, `blocked_by`, and `context_reused` telemetry in `meta["telemetry"]` (even on failed crawls).
  - Preserves native Chrome BoringSSL TLS (JA3/JA4) + HTTP/2 fingerprints end-to-end, enforces remote proxy DNS resolution, bounds proxy handshakes with fast timeouts + `TCP_NODELAY`, and disables non-proxied WebRTC UDP (`--force-webrtc-ip-handling-policy=disable_non_proxied_udp`).
* **Stealth Alignment (`stealth.rs`):**
  * Version-matched `User-Agent` and `Sec-CH-UA` Client Hints, aligned `1920x1080` screen/outer dimensions, `navigator.webdriver = false`, `window.chrome`, PDF plugins, and clean WebGL vendor/renderer strings.
* **Zero-Base64 Multiplexed Binary Daemon (`daemon.rs`), Least-Loaded Pool & Crash Recovery (`engine.rs`):**
  * Persistent **Unix Domain Socket** (`--unix /tmp/anthobrowse.sock` on Linux/macOS) and **`TCP_NODELAY`** server (`--tcp 127.0.0.1:9876`) with zero Base64 image bloat (`[u32 req_id][u32 meta_len][u32 img_len][json_meta][raw_image_bytes]`) and `spawn_blocking` offloaded RGB JPEG stitching.
  * Routes new sessions to the least-loaded healthy worker capped at `--max-contexts-per-worker` (default `4`, queuing excess requests cleanly before starting navigation timers), automatically detects and replaces crashed CDP workers, and recycles workers cleanly after `--recycle-every` crawls with configurable V8 heap (`--js-max-heap-mb`, default `256` MiB). Includes [`clients/anthobrowse_client.py`](clients/anthobrowse_client.py).

---

## Quick Start

### 1. Install `chrome-headless-shell`
Download the standalone Chrome for Testing `chrome-headless-shell` binary (ignored from git via `.gitignore`):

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
# Extract full HTML, visible-only HTML, and visible text blocks through a slow proxy at 0 FPS
cargo run --release -- crawl "https://example.com" \
  --ready-selector "#app-hydrated" \
  --nav-timeout-ms 45000 --ready-timeout-ms 15000 \
  --html --visible-html --visible-only --force-dynamic \
  --capture-url "*/api/*"

# Crawl at 0 FPS, check visibility, strip modals, and capture a full-page or cropped screenshot
cargo run --release -- crawl "https://example.com" \
  --selector "h1" \
  --screenshot full.png --full-page --strip-overlays \
  --proxy "socks5://user:pass@proxy.example.com:1080"

# Run a batch from a URL file
cargo run --release -- batch examples/urls.example.txt --workers 2 --concurrency 8
```

### 4. Persistent Multiplexed Binary Daemon
Start the daemon on Linux (Unix Domain Socket + TCP) or Windows (TCP):
```bash
cargo run --release -- serve \
  --unix /tmp/anthobrowse.sock \
  --tcp 127.0.0.1:9876 \
  --workers 4 \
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

## Optional Local Perception (`--features perception`)

Anthobrowse supports two complementary modes:
* **Mode 1 — Fast scraping (default build, zero ONNX):** Lean binary, strict 0-FPS idle `chrome-headless-shell`, `extract_html` / `extract_visible`, proxy tunneling, stealth, and warm contexts.
* **Mode 2 — Agent driving & hard pages (`--features perception`):** Opt-in native Rust perception layer (zero Node.js/Python runtime) powered by ONNX Runtime (`ort`) and external Apache-2.0 web-perception model weights (see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)).

### Mode 2 Capabilities
* **Smart 0-FPS foveal crops (`auto` default):** Captures a single painted frame only when icon-only or visually-disabled controls are present; plain DOM/form pages remain at true **0 FPS**.
* **Multi-band full-page scanning & inner scrollers:** Sweeps overlapping viewport bands with paintless ticks, automatically detects dominant inner scroll containers (SPAs, embeds, dashboards), snaps CSS scroll-reveal animations (`INSTANT_CSS_TRANSITIONS_JS`), and deduplicates sticky/parallax elements across bands (guarded by `in_shadow_open`).
* **Shared disclosure discovery:** Reuses `visibility.rs` disclosure rules (`details`, ARIA tabs, `aria-controls`, accordions, non-form info modals) to annotate visible triggers with `[hidden tab: ...]` cues; pass `--include-disclosures` (or `include_disclosures: true`) to attach sanitized collapsed panel text.
* **Non-DOM surface & truncation cues:** Surfaces `<iframe>`, `<embed>`, `<object>`, and large `<canvas>` nodes (normalizing `//` URLs) and emits `# ... truncated (N more nodes in nodes JSON)` whenever `view_1d` hits its line cap (`80` viewport / `260` full-page).
* **Layer 1A + 1B anti-prompt-injection:** Strips invisible Unicode/bidi/Tag characters, redacts micro-font/zero-opacity/opaque-flat-contrast text in Layer 1A, and audits rendered RGB pixel contrast in Layer 1B whenever a frame is captured. *(Note: `--perceive-no-crops` / `foveal_crops: "never"` stays at strict 0 FPS and skips Layer 1B, so transparent-background white-on-white injections are only caught in `auto`/`always` modes.)*
* **Node-grounded actions & commit guard:** `ClickNode`, `FillNode`, and `SelectNode` accept `@n<idx>` handles, uniqueness-verified CSS selectors, or self-healing `anchor128` embeddings (`min_score` + `min_margin`), blocking irreversible clicks unless `allow_commit: true`.
* **0-token workflow replay (`anthobrowse-workflow-v1`):** Parameterized JSON workflows (`{{key}}` templates) replayed via `anchor128` matching with optional CSS fallback.

### CLI Usage
Point `ANTHOBROWSE_MODEL_DIR` (or `--model-dir`) at a directory containing `cyclade-1-int8.onnx` and `potion101_32k/potion101_vocab.json` (also auto-checks `~/.anthobrowse/models` and `~/.cyclade/models`):

```bash
# Single-viewport semantic perception (smart Auto 0-FPS crops)
cargo run --release --features perception -- crawl "https://example.com" --perceive

# Multi-band full-page semantic perception + collapsed disclosure text
cargo run --release --features perception -- crawl "https://example.com" --perceive-full-page --max-bands 6 --include-disclosures

# Replay a recorded anchor128 workflow at 0 LLM tokens
cargo run --release --features perception -- replay workflow.json --input '{"query":"rust"}'
```

---

## License

Licensed under the [MIT License](LICENSE). Optional `perception` components include code and external model compatibility governed by the Apache License, Version 2.0; see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
