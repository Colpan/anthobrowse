mod batch;
mod demo_server;

use anthobrowse::{
    serve_tcp, AnthoEngine, DaemonClient, DaemonCrawlRequest, DaemonScreenshotSpec,
    DynamicLoadOptions, EngineConfig, ImageFormat, ScreenshotOptions, ScrollTarget, SessionOptions,
    UpstreamProxy, VisibleExtractOptions,
};
use anyhow::{bail, Context, Result};
use batch::{run_batch, BatchConfig};
use demo_server::{
    start_mock_authenticated_proxy, start_mock_socks5_proxy, verify_png_signature, VerifyServer,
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
            println!("  anthobrowse serve [--tcp 127.0.0.1:9876] [--unix /tmp/anthobrowse.sock] [--workers 2] [--recycle-every 500]");
            println!("  anthobrowse crawl <url> [--selector <css>]... [--visible-only] [--force-dynamic] [--scroll-to <css>] [--screenshot <out.png>] [--strip-overlays] [--clip <css>] [--proxy <url>]");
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
            _ => {}
        }
        i += 1;
    }

    let engine = AnthoEngine::launch(EngineConfig {
        binary_path: None,
        worker_processes: workers,
        max_crawls_per_worker: recycle_every,
    })
    .await?;

    let bound = serve_tcp(&tcp_bind, engine.clone()).await?;
    println!(
        "Anthobrowse Binary Multiplexed Daemon listening on tcp://{bound} (workers={workers}, recycle_every={recycle_every})"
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
    let mut scroll_selector: Option<String> = None;
    let mut screenshot_path: Option<String> = None;
    let mut strip_overlays = false;
    let mut clip_selector: Option<String> = None;
    let mut proxy_raw: Option<String> = None;
    let mut visible_only = false;
    let mut force_dynamic = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--selector" | "-s" if i + 1 < args.len() => {
                selectors.push(args[i + 1].clone());
                i += 1;
            }
            "--visible-only" => visible_only = true,
            "--force-dynamic" => force_dynamic = true,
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
            arg if !arg.starts_with('-') && url.is_none() => url = Some(arg.to_string()),
            _ => {}
        }
        i += 1;
    }

    let target_url = url.context("Missing <url> for `anthobrowse crawl <url>`")?;
    let engine = AnthoEngine::launch(EngineConfig::default()).await?;

    let proxy = proxy_raw.as_deref().map(UpstreamProxy::parse).transpose()?;
    let session = engine
        .new_session(SessionOptions {
            proxy,
            accelerate_timers: force_dynamic,
            ..Default::default()
        })
        .await?;

    session.goto(&target_url, None).await?;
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

    let sel_refs: Vec<&str> = if selectors.is_empty() && !visible_only {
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

    let saved_screenshot = match screenshot_path {
        Some(path) => {
            let bytes = session
                .capture_screenshot(ScreenshotOptions {
                    format: ImageFormat::from_path(&path),
                    strip_overlays,
                    hydrate_blocked_images: true,
                    scroll_to: scroll_selector.map(ScrollTarget::Selector),
                    selector_clip: clip_selector,
                })
                .await?;
            std::fs::write(&path, &bytes)?;
            Some(json!({ "path": path, "bytes": bytes.len() }))
        }
        None => None,
    };

    let telemetry = session.telemetry();
    session.close().await?;

    let output = json!({
        "url": target_url,
        "title": title,
        "telemetry": telemetry,
        "visibility": visibility,
        "visible_page": visible_page,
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
    })
    .await?;

    let initial_pids = engine.worker_pids().await;
    println!(
        "[1/4] Launched `chrome-headless-shell` ({}) — Initial PID: {:?}",
        engine.chrome_version().await,
        initial_pids
    );

    verify_visible_extract_and_spot_shot(&engine, &server, &base_url).await?;
    verify_force_dynamic(&engine, &base_url).await?;
    let (proxy_url, proxy_hits) = verify_dual_proxy_and_cookies(&engine, &base_url).await?;
    verify_daemon_and_recycle(&engine, &base_url, &proxy_url, &proxy_hits, &initial_pids).await?;

    println!("\nALL CHECKS PASSED!");
    Ok(())
}

async fn verify_visible_extract_and_spot_shot(
    engine: &Arc<AnthoEngine>,
    server: &VerifyServer,
    base_url: &str,
) -> Result<()> {
    println!("\n[2/4] Verifying 0-FPS Visible-Only Extraction + Below-the-Fold Spot Screenshot...");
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
        })
        .await?;
    let (dw, dh) = verify_png_signature(&deep_crop)?;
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
        "      Spot Crop ({dw}x{dh}, {} bytes) | painted_frames={} | img_hits(deep={deep_imgs}, offscreen_top={top_imgs})",
        deep_crop.len(),
        tel.painted_frames
    );
    if deep_after != Value::Bool(true) || deep_imgs != 1 || top_imgs != 0 || tel.painted_frames != 1
    {
        bail!("Spot capture or viewport-scoped image hydration failed");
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
    println!("\n[3/4] Verifying Simultaneous HTTP + SOCKS5 Proxies & Cookie/Storage Isolation...");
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
    println!("\n[4/4] Verifying Multiplexed Binary Daemon + Zero-Downtime Auto-Recycle...");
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
                extract_js: None,
                extract_visible: (idx == 1).then(VisibleExtractOptions::default),
                force_dynamic: None,
                accelerate_timers: false,
                proxy: (idx == 0).then_some(p_url),
                proxy_bypass_list: (idx == 0).then(|| "<-loopback>".to_string()),
                screenshot: want_shot.then(|| DaemonScreenshotSpec {
                    format: "png".to_string(),
                    quality: 82,
                    strip_overlays: true,
                    hydrate_blocked_images: false,
                    scroll_to: None,
                    selector_clip: Some("#hero-card".to_string()),
                }),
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
