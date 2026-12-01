# Anthobrowse

> *Named after **anthotype** photographs—capturing minimal, light-touch exposures of the web only on demand.*

A high-throughput, memory-efficient headless browser wrapper & multiplexed binary daemon written in **Rust**, powered by standalone **`chrome-headless-shell`** with **0-FPS Deterministic `BeginFrame` Control**.

Anthobrowse eliminates Chromium's continuous 60 Hz pixel-rendering loop during normal crawling while keeping **100% real Blink + V8 fidelity**—and lets you paint **one single on-demand frame** at any spot on a page (then immediately drop back to 0 FPS).

---

## Key Features

* **0-FPS Paintless Crawling (`--enable-begin-frame-control`):**
  * Disables autonomous VSync painting. JS hydration, `requestAnimationFrame`, `IntersectionObserver`, and CSS layout execute via `HeadlessExperimental.beginFrame({ noDisplayUpdates: true })` with zero pixel rasterization.
* **On-Demand Single-Frame Screenshots (`capture_screenshot`):**
  * Blocks images, fonts, and media streams at the C++ network layer (`Network.setBlockedURLs`) while crawling.
  * When a screenshot is requested, optionally scrolls off-screen elements into view (`scroll_to`), strips covering modals/cookie banners in `<1ms` (`strip_overlays`), hydrates **only `<img>` elements intersecting the active viewport**, paints **1 single frame** (`noDisplayUpdates: false`), crops to an optional CSS selector (`selector_clip`), and immediately returns to **0 FPS**.
* **CSS Visibility & Virtual Overlay Piercing (`query_visibility`):**
  * Classifies selectors as `visible`, `visible_if_overlay_closed` (detects content underneath modals/banners without clicking close), `occluded` (covered by local opaque elements), `hidden` (`display: none`, `visibility: hidden`, `opacity: 0`, `0x0`, off-screen, overflow-clipped), or `missing`.
* **Visible-Only DOM & Overlay Text Extractor (`extract_visible` / `--visible-only`):**
  * Single-pass, subtree-pruned walker returning **only visibly rendered main-page text blocks** (`main_blocks`) plus **separated modal/banner overlay text** (`overlays`), automatically discarding hidden CMS markup and occluded traps while keeping under-overlay content (`under_overlay: true`).
* **Force Dynamic Content (`force_dynamic_load` / `--force-dynamic`):**
  * Clamps delayed `setTimeout` triggers (`100ms..=10s` -> `<=35ms`), snaps CSS transitions/animations to `0.001s`, runs a paintless viewport scroll sweep, and waits briefly for newly triggered XHR/Fetch requests to settle—all at **0 FPS**.
* **Per-Session Proxy Tunnel & Full Context Isolation (`proxy.rs`):**
  * Each concurrent session uses an isolated `Target.createBrowserContext` (separate cookie jar, `localStorage`, `IndexedDB`, and cache) paired with an ephemeral pure-Rust TCP `CONNECT` / `SOCKS5` bridge supporting `http://[user:pass@]host:port` and `socks5://[user:pass@]host:port`.
  - Preserves native Chrome BoringSSL TLS (JA3/JA4) + HTTP/2 fingerprints end-to-end, enforces remote proxy DNS resolution, and disables non-proxied WebRTC UDP (`--force-webrtc-ip-handling-policy=disable_non_proxied_udp`).
* **Stealth Alignment (`stealth.rs`):**
  * Version-matched `User-Agent` and `Sec-CH-UA` Client Hints, aligned `1920x1080` screen/outer dimensions, `navigator.webdriver = false`, `window.chrome`, PDF plugins, and clean WebGL vendor/renderer strings.
* **Zero-Base64 Multiplexed Binary Daemon (`daemon.rs`) & Auto-Recycling (`engine.rs`):**
  * Persistent **Unix Domain Socket** (`--unix /tmp/anthobrowse.sock` on Linux/macOS) and **`TCP_NODELAY`** server (`--tcp 127.0.0.1:9876`) with zero Base64 image bloat (`[u32 req_id][u32 meta_len][u32 img_len][json_meta][raw_image_bytes]`).
  * Includes a zero-dependency async Python client at [`clients/anthobrowse_client.py`](clients/anthobrowse_client.py) and zero-downtime worker process recycling (`max_crawls_per_worker`).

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
cargo run --release -- verify
```

### 3. CLI Usage
```bash
# Extract only visible text blocks + separated overlays, forcing scroll/timer content at 0 FPS
cargo run --release -- crawl "https://example.com" --visible-only --force-dynamic

# Crawl at 0 FPS, check visibility, scroll to a spot, strip modals, and paint 1 cropped screenshot
cargo run --release -- crawl "https://example.com" \
  --selector "h1" \
  --scroll-to "#pricing" \
  --clip "#pricing" \
  --screenshot pricing.png \
  --strip-overlays \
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
        extract_visible={"include_under_overlay": True, "max_blocks": 500},
        force_dynamic={"scroll_sweep": True, "snap_css_transitions": True},
        proxy="http://user:pass@proxy.example.com:8080",
        screenshot={"format": "jpeg", "quality": 82, "strip_overlays": True},
    )
    print(res.meta["visible_page"]["stats"])
    with open("out.jpg", "wb") as f:
        f.write(res.screenshot_bytes)  # Raw JPEG bytes (zero Base64 decoding)
    await client.close()

asyncio.run(main())
```

---

## License

Licensed under the [MIT License](LICENSE).
