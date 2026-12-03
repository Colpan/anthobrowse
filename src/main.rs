mod batch;
mod demo_server;

use anthobrowse::{
    serve_tcp, AnthoEngine, BrowserMode, CrawlStep, DaemonClient, DaemonCrawlRequest,
    DaemonScreenshotSpec, DynamicLoadOptions, EngineConfig, HtmlExtractOptions, ImageFormat,
    ScreenshotOptions, ScrollTarget, SessionOptions, UpstreamProxy, VisibleExtractOptions,
};
use anyhow::{bail, Context, Result};
use batch::{run_batch, BatchConfig};
use demo_server::{
    start_mock_authenticated_proxy, start_mock_socks5_proxy, verify_jpeg_signature,
    verify_png_signature, VerifyServer,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::env;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let subcmd = args.first().map(String::as_str).unwrap_or("verify");

    match subcmd {
        "serve" => run_serve_cli(&args[1..]).await,
        "crawl" => run_crawl_cli(&args[1..]).await,
        "batch" => run_batch_cli(&args[1..]).await,
        "verify" => run_verify_suite().await,
        _ => {
            println!("Usage:");
            println!("  anthobrowse verify");
            println!("  anthobrowse batch [urls.txt] [--workers 2] [--concurrency 16] [--recycle-every 40] [--screenshots 4]");
            println!("  anthobrowse serve [--tcp 127.0.0.1:9876] [--unix /tmp/anthobrowse.sock] [--workers 2] [--recycle-every 500] [--max-contexts-per-worker 4] [--js-max-heap-mb 256] [--headed] [--display :99] [--chrome-bin <path>]");
            println!("  anthobrowse crawl <url> [--selector <css>]... [--ready-selector <css>] [--html] [--visible-html] [--compact-html] [--visible-only] [--force-dynamic] [--accelerate-timers] [--no-block-media] [--no-block-video] [--block-url <pattern>]... [--block-fonts] [--block-trackers] [--capture-url <pattern>]... [--nav-timeout-ms <ms>] [--ready-timeout-ms <ms>] [--scroll-to <css>] [--screenshot <out.png>] [--full-page] [--strip-overlays] [--clip <css>] [--proxy <url>] [--headed] [--display :99] [--chrome-bin <path>]");
            Ok(())
        }
    }
}

async fn run_batch_cli(args: &[String]) -> Result<()> {
    let mut cfg = BatchConfig {
        urls_file: "examples/urls.example.txt".to_string(),
        workers: 2,
        concurrency: 16,
        recycle_every: 35,
        timeout_secs: 15,
        sample_screenshots: 4,
        proxy: None,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--workers" if i + 1 < args.len() => {
                cfg.workers = args[i + 1].parse().unwrap_or(2);
                i += 1;
            }
            "--concurrency" | "-c" if i + 1 < args.len() => {
                cfg.concurrency = args[i + 1].parse().unwrap_or(16);
                i += 1;
            }
            "--recycle-every" if i + 1 < args.len() => {
                cfg.recycle_every = args[i + 1].parse().unwrap_or(35);
                i += 1;
            }
            "--timeout" if i + 1 < args.len() => {
                cfg.timeout_secs = args[i + 1].parse().unwrap_or(15);
                i += 1;
            }
            "--screenshots" if i + 1 < args.len() => {
                cfg.sample_screenshots = args[i + 1].parse().unwrap_or(4);
                i += 1;
            }
            "--proxy" if i + 1 < args.len() => {
                cfg.proxy = Some(args[i + 1].clone());
                i += 1;
            }
            arg if !arg.starts_with('-') => cfg.urls_file = arg.to_string(),
            _ => {}
        }
        i += 1;
    }
    run_batch(cfg).await
}

async fn run_serve_cli(args: &[String]) -> Result<()> {
    let mut tcp_bind = "127.0.0.1:9876".to_string();
    #[allow(unused_mut)]
    let mut unix_sock: Option<String> = None;
    let mut workers = 2usize;
    let mut recycle_every = 500u64;
    let mut max_contexts_per_worker = 4usize;
    let mut js_max_old_space_mb = 256u32;
    let mut headed = false;
    let mut display: Option<String> = None;
    let mut chrome_bin: Option<std::path::PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--tcp" if i + 1 < args.len() => {
                tcp_bind = args[i + 1].clone();
                i += 1;
            }
            "--unix" if i + 1 < args.len() => {
                unix_sock = Some(args[i + 1].clone());
                i += 1;
            }
            "--workers" if i + 1 < args.len() => {
                workers = args[i + 1].parse().unwrap_or(2);
                i += 1;
            }
            "--recycle-every" if i + 1 < args.len() => {
                recycle_every = args[i + 1].parse().unwrap_or(500);
                i += 1;
            }
            "--max-contexts-per-worker" if i + 1 < args.len() => {
                max_contexts_per_worker = args[i + 1].parse().unwrap_or(4);
                i += 1;
            }
            "--js-max-heap-mb" if i + 1 < args.len() => {
                js_max_old_space_mb = args[i + 1].parse().unwrap_or(256);
                i += 1;
            }
            "--headed" => headed = true,
            "--display" if i + 1 < args.len() => {
                display = Some(args[i + 1].clone());
                i += 1;
            }
            "--chrome-bin" if i + 1 < args.len() => {
                chrome_bin = Some(std::path::PathBuf::from(&args[i + 1]));
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }

    let browser_mode = if headed {
        BrowserMode::HeadedChrome { display }
    } else {
        BrowserMode::HeadlessShell0Fps
    };
    let engine = AnthoEngine::launch(EngineConfig {
        binary_path: chrome_bin,
        worker_processes: workers,
        max_crawls_per_worker: recycle_every,
        browser_mode,
        js_max_old_space_mb,
        max_contexts_per_worker,
        ..Default::default()
    })
    .await?;

    let bound = serve_tcp(&tcp_bind, engine.clone()).await?;
    println!(
        "Anthobrowse Binary Multiplexed Daemon listening on tcp://{bound} (workers={workers}, max_contexts_per_worker={max_contexts_per_worker}, recycle_every={recycle_every})"
    );

    #[cfg(unix)]
    if let Some(ref sock) = unix_sock {
        anthobrowse::serve_unix(std::path::Path::new(sock), engine.clone()).await?;
        println!("Anthobrowse Unix Domain Socket listening on unix://{sock}");
    }
    #[cfg(not(unix))]
    if unix_sock.is_some() {
        println!("Note: --unix socket binding is enabled on Linux/macOS builds.");
    }

    tokio::signal::ctrl_c().await?;
    Ok(())
}

async fn run_crawl_cli(args: &[String]) -> Result<()> {
    let mut url: Option<String> = None;
    let mut selectors: Vec<String> = Vec::new();
    let mut ready_selector: Option<String> = None;
    let mut extra_blocked_urls: Vec<String> = Vec::new();
    let mut capture_url_patterns: Vec<String> = Vec::new();
    let mut scroll_selector: Option<String> = None;
    let mut screenshot_path: Option<String> = None;
    let mut strip_overlays = false;
    let mut full_page = false;
    let mut clip_selector: Option<String> = None;
    let mut proxy_raw: Option<String> = None;
    let mut visible_only = false;
    let mut include_html = false;
    let mut include_visible_html = false;
    let mut compact_html = false;
    let mut force_dynamic = false;
    let mut accelerate_timers = false;
    let mut block_media_during_crawl = true;
    let mut block_video = true;
    let mut block_fonts = false;
    let mut block_trackers = false;
    let mut nav_timeout_ms: Option<u64> = None;
    let mut ready_timeout_ms: Option<u64> = None;
    let mut headed = false;
    let mut display: Option<String> = None;
    let mut chrome_bin: Option<std::path::PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--selector" | "-s" if i + 1 < args.len() => {
                selectors.push(args[i + 1].clone());
                i += 1;
            }
            "--ready-selector" if i + 1 < args.len() => {
                ready_selector = Some(args[i + 1].clone());
                i += 1;
            }
            "--block-url" if i + 1 < args.len() => {
                extra_blocked_urls.push(args[i + 1].clone());
                i += 1;
            }
            "--capture-url" if i + 1 < args.len() => {
                capture_url_patterns.push(args[i + 1].clone());
                i += 1;
            }
            "--html" => include_html = true,
            "--visible-html" => include_visible_html = true,
            "--compact-html" => compact_html = true,
            "--visible-only" => visible_only = true,
            "--force-dynamic" => force_dynamic = true,
            "--accelerate-timers" => accelerate_timers = true,
            "--no-block-media" => block_media_during_crawl = false,
            "--no-block-video" => block_video = false,
            "--block-fonts" => block_fonts = true,
            "--block-trackers" => block_trackers = true,
            "--full-page" => full_page = true,
            "--nav-timeout-ms" if i + 1 < args.len() => {
                nav_timeout_ms = args[i + 1].parse().ok();
                i += 1;
            }
            "--ready-timeout-ms" if i + 1 < args.len() => {
                ready_timeout_ms = args[i + 1].parse().ok();
                i += 1;
            }
            "--scroll-to" if i + 1 < args.len() => {
                scroll_selector = Some(args[i + 1].clone());
                i += 1;
            }
            "--screenshot" | "-o" if i + 1 < args.len() => {
                screenshot_path = Some(args[i + 1].clone());
                i += 1;
            }
            "--strip-overlays" => strip_overlays = true,
            "--clip" if i + 1 < args.len() => {
                clip_selector = Some(args[i + 1].clone());
                i += 1;
            }
            "--proxy" if i + 1 < args.len() => {
                proxy_raw = Some(args[i + 1].clone());
                i += 1;
            }
            "--headed" => headed = true,
            "--display" if i + 1 < args.len() => {
                display = Some(args[i + 1].clone());
                i += 1;
            }
            "--chrome-bin" if i + 1 < args.len() => {
                chrome_bin = Some(std::path::PathBuf::from(&args[i + 1]));
                i += 1;
            }
            arg if !arg.starts_with('-') && url.is_none() => url = Some(arg.to_string()),
            _ => {}
        }
        i += 1;
    }

    let target_url = url.context("Missing <url> for `anthobrowse crawl <url>`")?;
    let engine = AnthoEngine::launch(EngineConfig {
        binary_path: chrome_bin,
        browser_mode: if headed {
            BrowserMode::HeadedChrome { display }
        } else {
            BrowserMode::HeadlessShell0Fps
        },
        ..Default::default()
    })
    .await?;

    let proxy = proxy_raw.as_deref().map(UpstreamProxy::parse).transpose()?;
    let has_captures = !capture_url_patterns.is_empty();
    let defaults = SessionOptions::default();
    let session = engine
        .new_session(SessionOptions {
            proxy,
            accelerate_timers,
            block_media_during_crawl,
            block_video,
            block_fonts,
            block_trackers,
            navigation_timeout_ms: nav_timeout_ms.unwrap_or(defaults.navigation_timeout_ms),
            ready_timeout_ms: ready_timeout_ms.unwrap_or(defaults.ready_timeout_ms),
            extra_blocked_urls,
            capture_url_patterns,
            ..defaults
        })
        .await?;

    session
        .goto_ready(&target_url, None, ready_selector.as_deref())
        .await?;
    if force_dynamic {
        session
            .force_dynamic_load(&DynamicLoadOptions::default())
            .await?;
    }

    let title = session
        .evaluate("document.title")
        .await?
        .as_str()
        .unwrap_or("")
        .to_string();

    let sel_refs: Vec<&str> =
        if selectors.is_empty() && !visible_only && !include_html && !include_visible_html {
            vec!["body"]
        } else {
            selectors.iter().map(String::as_str).collect()
        };
    let visibility = if sel_refs.is_empty() {
        Vec::new()
    } else {
        session.query_visibility(&sel_refs).await?
    };
    let visible_page = if visible_only {
        Some(
            session
                .extract_visible(VisibleExtractOptions::default())
                .await?,
        )
    } else {
        None
    };
    let html_res = if include_html || include_visible_html {
        Some(
            session
                .extract_html(HtmlExtractOptions {
                    include_html,
                    include_visible_html,
                    compact_attributes: compact_html,
                    ..Default::default()
                })
                .await?,
        )
    } else {
        None
    };

    let saved_screenshot = match screenshot_path {
        Some(path) => {
            let bytes = session
                .capture_screenshot(ScreenshotOptions {
                    format: ImageFormat::from_path(&path),
                    strip_overlays,
                    hydrate_blocked_images: true,
                    full_page,
                    scroll_to: scroll_selector.map(ScrollTarget::Selector),
                    selector_clip: clip_selector,
                    ..Default::default()
                })
                .await?;
            std::fs::write(&path, &bytes)?;
            Some(json!({ "path": path, "bytes": bytes.len() }))
        }
        None => None,
    };

    let captured_responses = if has_captures {
        session.take_captured_responses().await?
    } else {
        Vec::new()
    };

    let telemetry = session.telemetry();
    session.close().await?;

    let output = json!({
        "url": target_url,
        "title": title,
        "telemetry": telemetry,
        "html": html_res.as_ref().and_then(|r| r.html.as_ref()),
        "visible_html": html_res.as_ref().and_then(|r| r.visible_html.as_ref()),
        "visibility": visibility,
        "visible_page": visible_page,
        "captured_responses": captured_responses,
        "screenshot": saved_screenshot,
    });
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

async fn run_verify_suite() -> Result<()> {
    println!("=== Anthobrowse Self-Verification Suite ===\n");

    let server = VerifyServer::start().await?;
    let base_url = server.base_url();

    // Small `max_crawls_per_worker` ensures the suite exercises zero-downtime worker recycling
    let engine = AnthoEngine::launch(EngineConfig {
        binary_path: None,
        worker_processes: 1,
        max_crawls_per_worker: 4,
        ..Default::default()
    })
    .await?;

    let initial_pids = engine.worker_pids().await;
    println!(
        "[1/7] Launched `chrome-headless-shell` ({}) — Initial PID: {:?}",
        engine.chrome_version().await,
        initial_pids
    );

    verify_visible_extract_and_spot_shot(&engine, &server, &base_url).await?;
    verify_force_dynamic(&engine, &base_url).await?;
    let (proxy_url, proxy_hits) = verify_dual_proxy_and_cookies(&engine, &base_url).await?;
    verify_daemon_and_recycle(&engine, &base_url, &proxy_url, &proxy_hits, &initial_pids).await?;
    verify_shadow_iframe_capture_and_steps(&engine, &server, &base_url).await?;
    verify_context_reuse_and_telemetry(&base_url, &proxy_url).await?;
    verify_block_fast_fail_and_adaptive_settle(&base_url).await?;

    println!("\nALL CHECKS PASSED!");
    Ok(())
}

async fn verify_visible_extract_and_spot_shot(
    engine: &Arc<AnthoEngine>,
    server: &VerifyServer,
    base_url: &str,
) -> Result<()> {
    println!("\n[2/7] Verifying 0-FPS Visible-Only Extraction + Below-the-Fold Spot Screenshot...");
    let suite_url = format!("{base_url}/suite");
    let sess = engine.new_session(SessionOptions::default()).await?;
    sess.goto(&suite_url, Some("window.__HYDRATED__ === true"))
        .await?;

    if sess.evaluate("!!window.__DEEP_INTERSECTED__").await? != Value::Bool(false) {
        bail!("Expected deep IntersectionObserver to be false before scrolling");
    }

    let vis = sess
        .extract_visible(VisibleExtractOptions::default())
        .await?;
    let main_text: String = vis
        .main_blocks
        .iter()
        .map(|b| b.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let overlay_text: String = vis
        .overlays
        .iter()
        .map(|o| o.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    for forbidden in [
        "Draft $99",
        "Hidden SKU",
        "Invisible Promo",
        "Zero box text",
        "Offscreen honeypot",
        "Clipped below overflow:hidden",
        "TRAP_DO_NOT_SCRAPE",
    ] {
        if main_text.contains(forbidden) {
            bail!("Visible-only extractor leaked hidden/occluded text: {forbidden}");
        }
    }
    if main_text.contains("Newsletter & Cookie Consent")
        || !overlay_text.contains("Newsletter & Cookie Consent")
    {
        bail!("Modal text was not isolated into `overlays`");
    }
    let has_under_modal = vis
        .main_blocks
        .iter()
        .any(|b| b.text.contains("Verified Stock: 42 Units Ready") && b.under_overlay);
    if !has_under_modal || !main_text.contains("Member Hydrated Deal: $219.00") {
        bail!("Missing expected visible/under-overlay main block");
    }

    let deep_crop = sess
        .capture_screenshot(ScreenshotOptions {
            format: ImageFormat::Png,
            strip_overlays: true,
            hydrate_blocked_images: true,
            scroll_to: None,
            selector_clip: Some("#deep-spot-card".to_string()),
            ..Default::default()
        })
        .await?;
    let (dw, dh) = verify_png_signature(&deep_crop)?;
    let deep_crop_jpeg = sess
        .capture_screenshot(ScreenshotOptions {
            selector_clip: Some("#deep-spot-card".to_string()),
            hydrate_blocked_images: false,
            ..Default::default()
        })
        .await?;
    let (djw, djh) = verify_jpeg_signature(&deep_crop_jpeg)?;
    if djw != dw || djh != dh {
        bail!("Expected clipped JPEG ({djw}x{djh}) to match PNG crop ({dw}x{dh})");
    }
    let full_page_png = sess
        .capture_screenshot(ScreenshotOptions {
            format: ImageFormat::Png,
            strip_overlays: true,
            hydrate_blocked_images: false,
            full_page: true,
            ..Default::default()
        })
        .await?;
    let (fw, fh) = verify_png_signature(&full_page_png)?;
    if fw < 1920 || fh <= 1500 {
        bail!("Expected full_page PNG taller than 1500px, got {fw}x{fh}");
    }
    let full_page_jpeg = sess
        .capture_screenshot(ScreenshotOptions {
            strip_overlays: true,
            hydrate_blocked_images: false,
            full_page: true,
            ..Default::default()
        })
        .await?;
    let (fjw, fjh) = verify_jpeg_signature(&full_page_jpeg)?;
    if fjw != fw || fjh != fh {
        bail!("Expected full_page JPEG ({fjw}x{fjh}) to match PNG ({fw}x{fh})");
    }
    let deep_after = sess.evaluate("!!window.__DEEP_INTERSECTED__").await?;
    let top_imgs = server.top_image_hits.load(Ordering::Relaxed);
    let deep_imgs = server.deep_image_hits.load(Ordering::Relaxed);
    let tel = sess.telemetry();
    sess.close().await?;

    println!(
        "      Visible-Only: {} main blocks, {} overlays (skipped {} hidden, {} occluded)",
        vis.stats.main_blocks_count,
        vis.stats.overlays_count,
        vis.stats.hidden_elements_skipped,
        vis.stats.occluded_elements_skipped
    );
    println!(
        "      Spot Crop ({dw}x{dh}, {} bytes) | Full-Page ({fw}x{fh}, {} bytes) | painted_frames={} | img_hits(deep={deep_imgs}, offscreen_top={top_imgs})",
        deep_crop.len(),
        full_page_png.len(),
        tel.painted_frames
    );
    if deep_after != Value::Bool(true) || deep_imgs != 1 || top_imgs != 0 || tel.painted_frames < 2
    {
        bail!("Spot/full-page capture or viewport-scoped image hydration failed");
    }
    Ok(())
}

async fn verify_force_dynamic(engine: &Arc<AnthoEngine>, base_url: &str) -> Result<()> {
    let t0 = Instant::now();
    let sess = engine
        .new_session(SessionOptions {
            accelerate_timers: true,
            ..Default::default()
        })
        .await?;
    sess.goto(&format!("{base_url}/dynamic-suite"), None)
        .await?;
    sess.force_dynamic_load(&DynamicLoadOptions::default())
        .await?;
    let vis = sess
        .extract_visible(VisibleExtractOptions::default())
        .await?;
    let tel = sess.telemetry();
    sess.close().await?;

    let text: String = vis
        .main_blocks
        .iter()
        .map(|b| b.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    println!(
        "      force_dynamic_load (4s timer + 2.6k px scroll fetch + 2.5s CSS reveal): {:.1}ms (painted_frames={})",
        t0.elapsed().as_secs_f64() * 1000.0,
        tel.painted_frames
    );
    if !text.contains("4s Delayed Promo: 2 Months Free")
        || !text.contains("Scroll-Triggered Live Price: $219.00 (42 units)")
        || tel.painted_frames != 0
    {
        bail!("force_dynamic_load missed dynamic content");
    }
    Ok(())
}

async fn verify_dual_proxy_and_cookies(
    engine: &Arc<AnthoEngine>,
    base_url: &str,
) -> Result<(String, Arc<std::sync::atomic::AtomicU64>)> {
    println!("\n[3/7] Verifying Simultaneous HTTP + SOCKS5 Proxies & Cookie/Storage Isolation...");
    let (addr_a, hits_a) = start_mock_authenticated_proxy("user1:pass1").await?;
    let (addr_b, hits_b) = start_mock_socks5_proxy("user2", "pass2").await?;
    let proxy_a = format!("http://user1:pass1@127.0.0.1:{}", addr_a.port());
    let proxy_b = format!("socks5://user2:pass2@127.0.0.1:{}", addr_b.port());

    let sess_a = engine
        .new_session(SessionOptions {
            proxy: Some(UpstreamProxy::parse(&proxy_a)?),
            proxy_bypass_list: "<-loopback>".to_string(),
            ..Default::default()
        })
        .await?;
    let sess_b = engine
        .new_session(SessionOptions {
            proxy: Some(UpstreamProxy::parse(&proxy_b)?),
            proxy_bypass_list: "<-loopback>".to_string(),
            ..Default::default()
        })
        .await?;

    let url_a = format!("{base_url}/cookie-test?val=ALPHA");
    let url_b = format!("{base_url}/cookie-test?val=BETA");
    let (ra, rb) = tokio::join!(sess_a.goto(&url_a, None), sess_b.goto(&url_b, None));
    ra?;
    rb?;

    sess_a
        .evaluate("localStorage.setItem('k', 'VAL_A')")
        .await?;
    sess_b
        .evaluate("localStorage.setItem('k', 'VAL_B')")
        .await?;
    let state_a = sess_a
        .evaluate("({ cookie: document.cookie, ls: localStorage.getItem('k') })")
        .await?;
    let state_b = sess_b
        .evaluate("({ cookie: document.cookie, ls: localStorage.getItem('k') })")
        .await?;
    sess_a.close().await?;
    sess_b.close().await?;

    let ha = hits_a.load(Ordering::Relaxed);
    let hb = hits_b.load(Ordering::Relaxed);
    println!(
        "      HTTP Proxy A (hits={ha}) -> {state_a} | SOCKS5 Proxy B (hits={hb}) -> {state_b}"
    );
    if ha == 0
        || hb == 0
        || state_a.get("cookie").and_then(Value::as_str) != Some("session_tag=ALPHA")
        || state_b.get("cookie").and_then(Value::as_str) != Some("session_tag=BETA")
        || state_a.get("ls").and_then(Value::as_str) != Some("VAL_A")
        || state_b.get("ls").and_then(Value::as_str) != Some("VAL_B")
    {
        bail!("Dual-proxy or cookie/localStorage isolation check failed");
    }
    Ok((proxy_a, hits_a))
}

async fn verify_daemon_and_recycle(
    engine: &Arc<AnthoEngine>,
    base_url: &str,
    proxy_url: &str,
    proxy_hits: &Arc<std::sync::atomic::AtomicU64>,
    initial_pids: &[u32],
) -> Result<()> {
    println!("\n[4/7] Verifying Multiplexed Binary Daemon + Zero-Downtime Auto-Recycle...");
    let daemon_addr = serve_tcp("127.0.0.1:0", engine.clone()).await?;
    let client = DaemonClient::connect_tcp(daemon_addr).await?;
    let suite_url = format!("{base_url}/suite");

    let t0 = Instant::now();
    let mut tasks = Vec::with_capacity(16);
    for idx in 0usize..16 {
        let cli = client.clone();
        let u = suite_url.clone();
        let p_url = proxy_url.to_string();
        tasks.push(tokio::spawn(async move {
            let want_shot = idx.is_multiple_of(5);
            let req = DaemonCrawlRequest {
                url: u,
                selectors: vec!["#target-visible-hero".to_string()],
                ready_js: Some("window.__HYDRATED__ === true".to_string()),
                extract_visible: (idx == 1).then(VisibleExtractOptions::default),
                proxy: (idx == 0).then_some(p_url),
                proxy_bypass_list: (idx == 0).then(|| "<-loopback>".to_string()),
                screenshot: want_shot.then(|| DaemonScreenshotSpec {
                    format: "png".to_string(),
                    quality: 82,
                    strip_overlays: true,
                    hydrate_blocked_images: false,
                    selector_clip: Some("#hero-card".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let res = cli.crawl(&req).await?;
            if !res.meta.ok {
                bail!("Daemon crawl error: {:?}", res.meta.error);
            }
            if want_shot {
                verify_png_signature(&res.screenshot_bytes)?;
            }
            Ok::<(u64, usize), anyhow::Error>((
                res.meta.telemetry.map(|t| t.worker_seq).unwrap_or(0),
                res.screenshot_bytes.len(),
            ))
        }));
    }

    let mut worker_seqs = BTreeSet::new();
    let mut shots = 0usize;
    for t in tasks {
        let (wseq, len) = t.await??;
        worker_seqs.insert(wseq);
        if len > 0 {
            shots += 1;
        }
    }
    let elapsed = t0.elapsed().as_secs_f64();

    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let final_pids = engine.worker_pids().await;
    let recycles = engine.total_recycles();

    println!(
        "      16 multiplexed RPC crawls ({shots} raw PNGs) in {elapsed:.2}s ({:.1} crawls/s) | daemon proxy hits={}",
        16.0 / elapsed.max(0.001),
        proxy_hits.load(Ordering::Relaxed)
    );
    println!(
        "      Worker Auto-Recycle: recycles={recycles} | seqs={worker_seqs:?} | PID {initial_pids:?} -> {final_pids:?}"
    );

    if recycles == 0 || initial_pids == final_pids {
        bail!("Expected worker process to auto-recycle and rotate PID");
    }
    Ok(())
}

async fn verify_shadow_iframe_capture_and_steps(
    engine: &Arc<AnthoEngine>,
    server: &VerifyServer,
    base_url: &str,
) -> Result<()> {
    println!(
        "\n[5/7] Verifying Shadow DOM / Same-Origin Iframe, Ready Selector, URL Blocking, XHR JSON Capture, and Multi-Step Pipeline..."
    );
    let bg_hits_before = server.deep_image_hits.load(Ordering::Relaxed);
    let daemon_addr = serve_tcp("127.0.0.1:0", engine.clone()).await?;
    let client = DaemonClient::connect_tcp(daemon_addr).await?;
    let page_url = format!("{base_url}/multi-step-shadow");

    let req = DaemonCrawlRequest {
        extra_blocked_urls: vec!["*/blocked-tracker.js*".to_string()],
        capture_url_patterns: vec!["*/api/search*".to_string()],
        steps: vec![
            CrawlStep::Goto {
                url: page_url,
                ready_js: None,
                ready_selector: Some("#ready-target".to_string()),
            },
            CrawlStep::QueryVisibility {
                selectors: vec![
                    "#shadow-title".to_string(),
                    "#iframe-badge".to_string(),
                    "#ready-target".to_string(),
                ],
            },
            CrawlStep::Fill {
                selector: "#query-input".to_string(),
                value: "lens-50mm".to_string(),
            },
            CrawlStep::Select {
                selector: "#tier-select".to_string(),
                value: "pro".to_string(),
            },
            CrawlStep::Click {
                selector: "#submit-search".to_string(),
            },
            CrawlStep::WaitForSelector {
                selector: "#result-banner".to_string(),
                timeout_ms: 4000,
            },
            CrawlStep::Evaluate {
                expression: "({ tracker: Boolean(window.__TRACKER_LOADED__), gtm: Boolean(window.__GTM_POPUP_READY__) })".to_string(),
            },
            CrawlStep::ExtractVisible {
                options: VisibleExtractOptions::default(),
            },
            CrawlStep::ExtractHtml {
                options: HtmlExtractOptions {
                    include_html: true,
                    include_visible_html: true,
                    compact_attributes: false,
                    ..Default::default()
                },
            },
            CrawlStep::CaptureScreenshot {
                format: "jpeg".to_string(),
                quality: 82,
                strip_overlays: false,
                only_if_overlays: false,
                hydrate_blocked_images: true,
                full_page: true,
                scroll_to: None,
                selector_clip: None,
            },
            CrawlStep::CaptureScreenshot {
                format: "jpeg".to_string(),
                quality: 82,
                strip_overlays: true,
                only_if_overlays: true,
                hydrate_blocked_images: false,
                full_page: true,
                scroll_to: None,
                selector_clip: None,
            },
            CrawlStep::CaptureScreenshot {
                format: "jpeg".to_string(),
                quality: 82,
                strip_overlays: true,
                only_if_overlays: true,
                hydrate_blocked_images: false,
                full_page: true,
                scroll_to: None,
                selector_clip: None,
            },
            CrawlStep::Evaluate {
                expression: "({ dialog: document.getElementById('concession-dialog')?.hasAttribute('data-anthobrowse-stripped'), cookie: document.getElementById('floating-cookie-box')?.hasAttribute('data-anthobrowse-stripped'), nav: document.getElementById('sticky-site-nav')?.hasAttribute('data-anthobrowse-stripped'), empty: document.getElementById('empty-tracker-anchor')?.hasAttribute('data-anthobrowse-stripped'), offscreen: document.getElementById('offscreen-drawer')?.hasAttribute('data-anthobrowse-stripped') })".to_string(),
            },
            CrawlStep::WaitForSelector {
                selector: "#missing-optional-banner".to_string(),
                timeout_ms: 80,
            },
        ],
        ..Default::default()
    };

    let res = client.crawl(&req).await?;
    if !res.meta.ok {
        bail!("Multi-step pipeline error: {:?}", res.meta.error);
    }

    let vis_step = res
        .meta
        .step_results
        .get(1)
        .context("Missing QueryVisibility step")?;
    for v in &vis_step.visibility {
        if v.state != anthobrowse::VisibilityState::Visible {
            bail!(
                "Expected pierced element {} to be Visible, got {:?}",
                v.selector,
                v.state
            );
        }
    }

    let script_flags = res
        .meta
        .step_results
        .get(6)
        .and_then(|s| s.extracted.as_ref())
        .context("Missing script flags step")?;
    if script_flags.get("tracker").and_then(Value::as_bool) != Some(false) {
        bail!("Expected extra_blocked_urls to block /blocked-tracker.js: {script_flags}");
    }
    if script_flags.get("gtm").and_then(Value::as_bool) != Some(true) {
        bail!("Expected GTM script to NOT be blocked by default: {script_flags}");
    }

    let visible_page = res
        .meta
        .step_results
        .get(7)
        .and_then(|s| s.visible_page.as_ref())
        .context("Missing ExtractVisible step")?;
    if visible_page.stats.overlays_count != 2 {
        bail!(
            "Expected ExtractVisible to detect exactly 2 active overlays (concession + floating cookie), got {}: {:?}",
            visible_page.stats.overlays_count,
            visible_page.overlays
        );
    }
    let visible_text = visible_page
        .main_blocks
        .iter()
        .map(|b| b.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    for needle in [
        "Shadow Component Visible Title",
        "Slotted Offer Badge",
        "Embedded Iframe Widget: Synced",
        "Hydrated Ready Target",
        "Result: lens-50mm [pro] $499",
    ] {
        if !visible_text.contains(needle) {
            bail!("Expected visible extraction to contain `{needle}`, got:\n{visible_text}");
        }
    }

    let html_res = res
        .meta
        .step_results
        .get(8)
        .and_then(|s| s.html_result.as_ref())
        .context("Missing ExtractHtml step result")?;
    let all_html = html_res.html.as_deref().unwrap_or("");
    let vis_html = html_res.visible_html.as_deref().unwrap_or("");
    for needle in [
        "Hidden CMS SEO Junk",
        "<template shadowrootmode=\"open\">",
        "Shadow Component Visible Title",
        "data-anthobrowse-frame=\"same-origin\"",
        "Embedded Iframe Widget: Synced",
    ] {
        if !all_html.contains(needle) {
            bail!("Expected full HTML to contain `{needle}`");
        }
    }
    for needle in [
        "<template shadowrootmode=\"open\">",
        "Shadow Component Visible Title",
        "Slotted Offer Badge",
        "Concession Special: 11 Weeks Free",
        "data-anthobrowse-frame=\"same-origin\"",
        "Embedded Iframe Widget: Synced",
        "Result: lens-50mm [pro] $499",
    ] {
        if !vis_html.contains(needle) {
            bail!("Expected visible HTML to contain `{needle}`");
        }
    }
    if vis_html.contains("Hidden CMS SEO Junk") {
        bail!("Expected visible HTML to prune display:none #hidden-seo");
    }

    let api_capture = res
        .meta
        .captured_responses
        .iter()
        .find(|c| c.url.contains("/api/search"))
        .context("Expected /api/search response in captured_responses")?;
    if api_capture
        .json
        .as_ref()
        .and_then(|j| j.get("tier"))
        .and_then(Value::as_str)
        != Some("pro")
    {
        bail!("Unexpected captured JSON payload: {:?}", api_capture.json);
    }

    if res.meta.step_screenshots.len() != 2 {
        bail!(
            "Expected 2 consecutive full-page step_screenshots, got {}",
            res.meta.step_screenshots.len()
        );
    }
    let s0 = &res.meta.step_screenshots[0];
    let s1 = &res.meta.step_screenshots[1];
    let jpg0 = &res.screenshot_bytes[s0.byte_offset..s0.byte_offset + s0.byte_len];
    let jpg1 = &res.screenshot_bytes[s1.byte_offset..s1.byte_offset + s1.byte_len];
    let (w0, h0) = verify_jpeg_signature(jpg0)?;
    let (w1, h1) = verify_jpeg_signature(jpg1)?;
    if w0 < 1920 || h0 < 2200 || w1 < 1920 || h1 < 2200 {
        bail!("Expected both full-page step JPEGs >=1920x2200, got {w0}x{h0} & {w1}x{h1}");
    }

    let skipped_shot = res
        .meta
        .step_results
        .get(11)
        .context("Missing conditional skipped screenshot step")?;
    if skipped_shot.screenshot_index.is_some()
        || skipped_shot
            .extracted
            .as_ref()
            .and_then(|v| v.get("skipped"))
            .and_then(Value::as_str)
            != Some("no_transient_overlays")
    {
        bail!("Expected only_if_overlays screenshot step to skip cleanly: {skipped_shot:?}");
    }

    let strip_audit = res
        .meta
        .step_results
        .get(12)
        .and_then(|s| s.extracted.as_ref())
        .context("Missing strip_overlays audit step")?;
    if strip_audit.get("dialog").and_then(Value::as_bool) != Some(true)
        || strip_audit.get("cookie").and_then(Value::as_bool) != Some(true)
        || strip_audit.get("nav").and_then(Value::as_bool) != Some(false)
        || strip_audit.get("empty").and_then(Value::as_bool) != Some(false)
        || strip_audit.get("offscreen").and_then(Value::as_bool) != Some(false)
    {
        bail!("Unexpected strip_overlays target audit: {strip_audit}");
    }

    let soft_err_step = res
        .meta
        .step_results
        .get(13)
        .context("Missing intentional soft-fail step")?;
    if soft_err_step.error.is_none() {
        bail!("Expected soft-fail WaitForSelector step to record StepOutput::error");
    }
    let bg_hits_after = server.deep_image_hits.load(Ordering::Relaxed);
    if bg_hits_after <= bg_hits_before {
        bail!("Expected CSS background-image hydration on /deep-spot-thumb.png ({bg_hits_before} -> {bg_hits_after})");
    }

    println!(
        "      Shadow + Slot + Iframe + Popover kept in visible_html=true | 2x full-page JPEGs ({w0}x{h0}, {w1}x{h1}) | CSS bg hydrated (+{}) | soft-step preserved HTML ({}B/{}B) | XHR captured={}",
        bg_hits_after - bg_hits_before,
        all_html.len(),
        vis_html.len(),
        api_capture.url
    );
    Ok(())
}

async fn verify_context_reuse_and_telemetry(base_url: &str, proxy_url: &str) -> Result<()> {
    println!(
        "\n[6/7] Verifying Keyed BrowserContext Reuse, Cookie Clearing, and Proxy Telemetry..."
    );
    let engine = AnthoEngine::launch(EngineConfig {
        worker_processes: 2,
        max_crawls_per_worker: 100,
        ..Default::default()
    })
    .await?;
    let daemon_addr = serve_tcp("127.0.0.1:0", engine.clone()).await?;
    let client = DaemonClient::connect_tcp(daemon_addr).await?;
    let key = "sticky-ip-alpha".to_string();

    // 1) Initial crawl under `context_key` sets a cookie and warms BrowserContext + LocalProxyBridge
    let first = client
        .crawl(&DaemonCrawlRequest {
            proxy: Some(proxy_url.to_string()),
            proxy_bypass_list: Some("<-loopback>".to_string()),
            context_key: Some(key.clone()),
            steps: vec![
                CrawlStep::Goto {
                    url: format!("{base_url}/cookie-test?val=STICKY"),
                    ready_js: None,
                    ready_selector: None,
                },
                CrawlStep::Evaluate {
                    expression:
                        "(() => { document.cookie = 'reuse_marker=KEPT; path=/'; return document.cookie; })()"
                            .to_string(),
                },
            ],
            ..Default::default()
        })
        .await?;
    if !first.meta.ok {
        bail!("Initial keyed crawl failed: {:?}", first.meta.error);
    }
    let t1 = first
        .meta
        .telemetry
        .context("Missing telemetry on crawl 1")?;
    if t1.context_reused || t1.context_key.as_deref() != Some(key.as_str()) {
        bail!("Expected first keyed crawl to initialize fresh context: {t1:?}");
    }
    if t1.main_status_code != Some(200) || t1.proxy_connect_ms.is_none() || t1.proxy_errors != 0 {
        bail!("Unexpected proxy/document telemetry on crawl 1: {t1:?}");
    }

    // 2) Subsequent crawl with same `context_key` reuses warm BrowserContext + cookies
    let second = client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/suite"),
            proxy: Some(proxy_url.to_string()),
            proxy_bypass_list: Some("<-loopback>".to_string()),
            context_key: Some(key.clone()),
            extract_js: Some("document.cookie".to_string()),
            ..Default::default()
        })
        .await?;
    if !second.meta.ok {
        bail!("Reused keyed crawl failed: {:?}", second.meta.error);
    }
    let t2 = second
        .meta
        .telemetry
        .context("Missing telemetry on crawl 2")?;
    let cookies2 = second
        .meta
        .extracted
        .as_ref()
        .and_then(Value::as_str)
        .unwrap_or("");
    if !t2.context_reused || !cookies2.contains("reuse_marker=KEPT") {
        bail!("Expected context reuse and preserved cookie (`{cookies2}`): {t2:?}");
    }

    // 3) Reuse with `clear_cookies_on_reuse: true` keeps context warm while wiping cookies
    let third = client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/suite"),
            proxy: Some(proxy_url.to_string()),
            proxy_bypass_list: Some("<-loopback>".to_string()),
            context_key: Some(key.clone()),
            clear_cookies_on_reuse: true,
            extract_js: Some("document.cookie".to_string()),
            ..Default::default()
        })
        .await?;
    let t3 = third
        .meta
        .telemetry
        .context("Missing telemetry on crawl 3")?;
    let cookies3 = third
        .meta
        .extracted
        .as_ref()
        .and_then(Value::as_str)
        .unwrap_or("");
    if !t3.context_reused || cookies3.contains("reuse_marker=KEPT") {
        bail!("Expected clear_cookies_on_reuse to clear cookies (`{cookies3}`): {t3:?}");
    }

    // 4) `reset_context: true` replaces cached BrowserContext cleanly
    let fourth = client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/suite"),
            proxy: Some(proxy_url.to_string()),
            proxy_bypass_list: Some("<-loopback>".to_string()),
            context_key: Some(key.clone()),
            reset_context: true,
            ..Default::default()
        })
        .await?;
    let t4 = fourth
        .meta
        .telemetry
        .context("Missing telemetry on crawl 4")?;
    if t4.context_reused {
        bail!("Expected reset_context=true to force fresh context: {t4:?}");
    }

    let before_evict = engine.cached_context_count().await;
    let evicted = engine.evict_context(&key).await;
    let after_evict = engine.cached_context_count().await;
    if !evicted || before_evict == 0 || after_evict != before_evict - 1 {
        bail!("Expected evict_context to remove cached entry ({before_evict} -> {after_evict})");
    }

    // 5) Per-worker concurrency cap queues bursts without overloading a worker process
    let capped_engine = AnthoEngine::launch(EngineConfig {
        worker_processes: 1,
        max_crawls_per_worker: 50,
        max_contexts_per_worker: 2,
        ..Default::default()
    })
    .await?;
    let capped_addr = serve_tcp("127.0.0.1:0", capped_engine.clone()).await?;
    let capped_client = DaemonClient::connect_tcp(capped_addr).await?;
    let mut futs = Vec::new();
    for idx in 0..5 {
        let c = capped_client.clone();
        let u = format!("{base_url}/suite?burst={idx}");
        futs.push(tokio::spawn(async move {
            c.crawl(&DaemonCrawlRequest {
                steps: vec![
                    CrawlStep::Goto {
                        url: u,
                        ready_js: None,
                        ready_selector: None,
                    },
                    CrawlStep::Sleep { ms: 60 },
                ],
                ..Default::default()
            })
            .await
        }));
    }
    for fut in futs {
        let res = fut.await??;
        if !res.meta.ok {
            bail!("Capped burst crawl failed: {:?}", res.meta.error);
        }
    }
    let peaks = capped_engine.worker_peak_active_sessions().await;
    if peaks != vec![2] {
        bail!("Expected per-worker peak active sessions == [2], got {peaks:?}");
    }

    println!(
        "      Context reuse ok (key={key}, status={:?}, proxy_ms={:?}, reqs={}) | cleared cookies ok | reset & evict ok | per-worker cap peak={peaks:?}",
        t1.main_status_code, t1.proxy_connect_ms, t1.network_requests
    );
    Ok(())
}

async fn verify_block_fast_fail_and_adaptive_settle(base_url: &str) -> Result<()> {
    println!(
        "\n[7/7] Verifying Fast-Fail Anti-Bot Block Detection, Context Eviction, and Adaptive DOM Settling..."
    );
    let engine = AnthoEngine::launch(EngineConfig {
        worker_processes: 1,
        max_crawls_per_worker: 50,
        ..Default::default()
    })
    .await?;
    let daemon_addr = serve_tcp("127.0.0.1:0", engine.clone()).await?;
    let client = DaemonClient::connect_tcp(daemon_addr).await?;

    // a) Cloudflare 403 block fails fast (< 2s vs 10s ready_timeout) and auto-evicts burned context_key
    let t_cf = Instant::now();
    let cf = client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/cf-block"),
            context_key: Some("burn-ip".to_string()),
            ready_timeout_ms: Some(10_000),
            ..Default::default()
        })
        .await?;
    let cf_ms = t_cf.elapsed().as_millis();
    let cf_tel = cf
        .meta
        .telemetry
        .context("Missing telemetry on failed /cf-block crawl")?;
    if cf.meta.ok
        || cf_ms >= 2000
        || cf_tel.blocked_by.as_deref() != Some("cloudflare")
        || cf_tel.main_status_code != Some(403)
    {
        bail!(
            "Unexpected /cf-block result (elapsed={cf_ms}ms, ok={}, tel={cf_tel:?}, err={:?})",
            cf.meta.ok,
            cf.meta.error
        );
    }
    if engine.cached_context_count().await != 0 {
        bail!(
            "Expected blocked context_key 'burn-ip' to be auto-evicted, remaining={}",
            engine.cached_context_count().await
        );
    }

    // b) Akamai 403 block fails fast
    let t_ak = Instant::now();
    let ak = client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/akamai-block"),
            ready_timeout_ms: Some(10_000),
            ..Default::default()
        })
        .await?;
    let ak_ms = t_ak.elapsed().as_millis();
    let ak_tel = ak
        .meta
        .telemetry
        .context("Missing telemetry on failed /akamai-block crawl")?;
    if ak.meta.ok
        || ak_ms >= 2000
        || ak_tel.blocked_by.as_deref() != Some("akamai")
        || ak_tel.main_status_code != Some(403)
    {
        bail!(
            "Unexpected /akamai-block result (elapsed={ak_ms}ms, ok={}, tel={ak_tel:?})",
            ak.meta.ok
        );
    }

    // c) 404 returns cleanly with fail_fast_on_not_found=false and fails fast when true
    let nf_ok = client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/not-found"),
            ..Default::default()
        })
        .await?;
    let nf_ok_tel = nf_ok
        .meta
        .telemetry
        .context("Missing telemetry on /not-found")?;
    if !nf_ok.meta.ok || nf_ok_tel.main_status_code != Some(404) || nf_ok_tel.blocked_by.is_some() {
        bail!(
            "Expected 404 to succeed with default options: ok={}, tel={nf_ok_tel:?}",
            nf_ok.meta.ok
        );
    }

    let nf_fail = client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/not-found"),
            fail_fast_on_not_found: true,
            ..Default::default()
        })
        .await?;
    let nf_fail_tel = nf_fail
        .meta
        .telemetry
        .context("Missing telemetry on fail_fast_on_not_found")?;
    if nf_fail.meta.ok
        || nf_fail_tel.main_status_code != Some(404)
        || nf_fail_tel.blocked_by.is_some()
        || !nf_fail.meta.error.as_deref().unwrap_or("").contains("404")
    {
        bail!(
            "Expected fail_fast_on_not_found=true to fail fast on 404 without setting blocked_by: ok={}, err={:?}, tel={nf_fail_tel:?}",
            nf_fail.meta.ok,
            nf_fail.meta.error
        );
    }

    // d) Opt-in dom_settle_ms settles slow SPA hydration (~720ms after load) without ready_selector or sleep
    let slow = client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/slow-hydrate"),
            dom_settle_ms: Some(250),
            extract_html: Some(HtmlExtractOptions {
                include_html: true,
                include_visible_html: false,
                ..Default::default()
            }),
            ..Default::default()
        })
        .await?;
    if !slow.meta.ok {
        bail!("Slow hydration crawl failed: {:?}", slow.meta.error);
    }
    let slow_html = slow.meta.html.unwrap_or_default();
    if !slow_html.contains("Late Hydrated Floorplans") || !slow_html.contains("18 Units Available")
    {
        bail!("Adaptive DOM settle returned incomplete HTML: {slow_html}");
    }

    // e) Horizontal carousel slides (left-scrolled, right-queued, and display:none cycled slides) remain visible without leaking traps
    let car = client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/carousel"),
            extract_visible: Some(VisibleExtractOptions::default()),
            extract_html: Some(HtmlExtractOptions {
                include_html: false,
                include_visible_html: true,
                ..Default::default()
            }),
            ..Default::default()
        })
        .await?;
    if !car.meta.ok {
        bail!("Carousel crawl failed: {:?}", car.meta.error);
    }
    let car_vis_text: String = car
        .meta
        .visible_page
        .as_ref()
        .context("Missing visible_page on /carousel")?
        .main_blocks
        .iter()
        .map(|b| b.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let car_vis_html = car
        .meta
        .visible_html
        .as_deref()
        .context("Missing visible_html on /carousel")?;
    for expected in [
        "Military Concession $1000 Off",
        "Welcome Home Tour",
        "1 Month Free Lease Special",
        "Nurse Appreciation Bonus $500",
    ] {
        if !car_vis_text.contains(expected) {
            bail!("Carousel visible_page missed slide text `{expected}`:\n{car_vis_text}");
        }
        if !car_vis_html.contains(expected) {
            bail!("Carousel visible_html missed slide text `{expected}`:\n{car_vis_html}");
        }
    }
    if !car_vis_html.contains("Special Banner") {
        bail!("Carousel visible_html dropped image inside offscreen slide:\n{car_vis_html}");
    }
    for forbidden in [
        "SLIDE_INNER_TRAP",
        "HIDDEN_MOBILE_CAROUSEL",
        "OUTSIDE_OFFSCREEN_TRAP",
    ] {
        if car_vis_text.contains(forbidden) || car_vis_html.contains(forbidden) {
            bail!("Carousel extractor leaked hidden trap `{forbidden}`");
        }
    }

    // f) Collapsed DOM disclosures (ARIA tabs, Bootstrap tab-panes, <details>, max-height:0 accordions, Read More pairs)
    // remain extractable via visible triggers while nav dropdowns, modals, and inner traps stay excluded
    let disc = client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/disclosures"),
            extract_visible: Some(VisibleExtractOptions::default()),
            extract_html: Some(HtmlExtractOptions {
                include_html: false,
                include_visible_html: true,
                ..Default::default()
            }),
            ..Default::default()
        })
        .await?;
    if !disc.meta.ok {
        bail!("Disclosures crawl failed: {:?}", disc.meta.error);
    }
    let disc_vis_text: String = disc
        .meta
        .visible_page
        .as_ref()
        .context("Missing visible_page on /disclosures")?
        .main_blocks
        .iter()
        .map(|b| b.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let disc_vis_html = disc
        .meta
        .visible_html
        .as_deref()
        .context("Missing visible_html on /disclosures")?;
    for (expected_text, expected_html) in [
        ("Monthly Base Rent: $1800", "Monthly Base Rent: $1800"),
        (
            "Pet Fee $350 and Pet Rent $35/mo",
            "Pet Fee $350 and Pet Rent $35/mo",
        ),
        ("Amenity Fee $50 Package", "Amenity Fee $50 Package"),
        ("Garage Parking $125/mo", "Garage Parking $125/mo"),
        (
            "Application & Admin Fee $250",
            "Application &amp; Admin Fee $250",
        ),
        (
            "Full amenity list includes rooftop pool and co-working lounge.",
            "Full amenity list includes rooftop pool and co-working lounge.",
        ),
        ("Rooftop Pool & Sky Lounge", "Rooftop Pool &amp; Sky Lounge"),
        ("24-Hour Fitness Center", "24-Hour Fitness Center"),
        (
            "Infrared sauna & meditation deck",
            "Infrared sauna &amp; meditation deck",
        ),
        (
            "Stainless Steel Appliances & Quartz Counters",
            "Stainless Steel Appliances &amp; Quartz Counters",
        ),
        ("EV Charging Stations", "EV Charging Stations"),
    ] {
        if !disc_vis_text.contains(expected_text) {
            bail!("Disclosures visible_page missed `{expected_text}`:\n{disc_vis_text}");
        }
        if !disc_vis_html.contains(expected_html) {
            bail!("Disclosures visible_html missed `{expected_html}`:\n{disc_vis_html}");
        }
    }
    for forbidden in [
        "NAV_MEGA_MENU_TRAP",
        "INNER_PANEL_TRAP",
        "SR_PANEL_TRAP",
        "MODAL_FORM_TRAP",
        "HIDDEN_MOBILE_ACCORDION_TRAP",
    ] {
        if disc_vis_text.contains(forbidden) || disc_vis_html.contains(forbidden) {
            bail!("Disclosures extractor leaked forbidden trap `{forbidden}`");
        }
    }

    println!(
        "      Fast-fail ok (cf={cf_ms}ms/evicted, akamai={ak_ms}ms, 404 opt-in ok) | slow-hydrate ({} chars) | carousel + disclosures ok",
        slow_html.len()
    );
    Ok(())
}
