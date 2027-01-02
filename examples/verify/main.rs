mod demo_server;

use anthobrowse::{
    serve_tcp, AnthoEngine, CrawlStep, DaemonClient, DaemonCrawlRequest, DaemonScreenshotSpec,
    DynamicLoadOptions, EngineConfig, HtmlExtractOptions, ImageFormat, ScreenshotOptions,
    SessionOptions, UpstreamProxy, VisibleExtractOptions,
};
use anyhow::{bail, Context, Result};
use demo_server::{
    start_mock_authenticated_proxy, start_mock_socks5_proxy, verify_jpeg_signature,
    verify_png_signature, VerifyServer,
};
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

#[tokio::main]
async fn main() -> Result<()> {
    run_verify_suite().await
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
        "[1/8] Launched `chrome-headless-shell` ({}) — Initial PID: {:?}",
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
    verify_real_world_fixes(&engine, &server, &base_url, &proxy_url).await?;
    engine.shutdown().await;
    if !engine.worker_pids().await.is_empty() {
        bail!("Expected AnthoEngine::shutdown() to clear all worker slots");
    }

    println!("\nALL CHECKS PASSED!");
    Ok(())
}

async fn verify_visible_extract_and_spot_shot(
    engine: &Arc<AnthoEngine>,
    server: &VerifyServer,
    base_url: &str,
) -> Result<()> {
    println!("\n[2/8] Verifying 0-FPS Visible-Only Extraction + Below-the-Fold Spot Screenshot...");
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

    let reflow_shot = sess
        .capture_screenshot(ScreenshotOptions {
            strip_overlays: true,
            hydrate_blocked_images: false,
            viewport_width: Some(1280),
            ..Default::default()
        })
        .await?;
    let (rw, rh) = verify_jpeg_signature(&reflow_shot)?;
    if rw != 1280 || rh != 1080 {
        bail!("Expected viewport_width=1280 screenshot to be 1280x1080, got {rw}x{rh}");
    }
    if sess.evaluate("window.innerWidth").await? != 1920 {
        bail!("Expected capture_screenshot to restore viewport width back to 1920");
    }

    let downscaled_vp = sess
        .capture_screenshot(ScreenshotOptions {
            strip_overlays: true,
            hydrate_blocked_images: false,
            viewport_width: Some(1280),
            output_width: Some(640),
            ..Default::default()
        })
        .await?;
    let (dvw, dvh) = verify_jpeg_signature(&downscaled_vp)?;
    if dvw != 640 || dvh != 540 {
        bail!("Expected viewport_width=1280 + output_width=640 to be 640x540, got {dvw}x{dvh}");
    }

    let downscaled_full = sess
        .capture_screenshot(ScreenshotOptions {
            strip_overlays: true,
            hydrate_blocked_images: false,
            full_page: true,
            output_width: Some(960),
            ..Default::default()
        })
        .await?;
    let (dfw, dfh) = verify_jpeg_signature(&downscaled_full)?;
    let expected_dfh = (fh as u64 * 960 + fw as u64 / 2) / fw as u64;
    if dfw != 960 || dfh as u64 != expected_dfh {
        bail!("Expected full_page + output_width=960 to be 960x{expected_dfh}, got {dfw}x{dfh}");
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
    println!("\n[3/8] Verifying Simultaneous HTTP + SOCKS5 Proxies & Cookie/Storage Isolation...");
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
    println!("\n[4/8] Verifying Multiplexed Binary Daemon + Zero-Downtime Auto-Recycle...");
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

    let recycle_deadline = Instant::now() + std::time::Duration::from_secs(3);
    let (mut final_pids, mut recycles) = (engine.worker_pids().await, engine.total_recycles());
    while (recycles == 0 || final_pids == initial_pids) && Instant::now() < recycle_deadline {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        final_pids = engine.worker_pids().await;
        recycles = engine.total_recycles();
    }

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

    // Regression check: retired Chrome worker PIDs must be killed and reaped, not leaked.
    #[cfg(unix)]
    {
        for &old_pid in initial_pids {
            if final_pids.contains(&old_pid) {
                continue;
            }
            let reap_deadline = Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let alive = std::process::Command::new("kill")
                    .args(["-0", &old_pid.to_string()])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
                if !alive {
                    break;
                }
                if Instant::now() >= reap_deadline {
                    bail!("Retired worker PID {old_pid} is still alive after auto-recycle (leaked Chrome process)");
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
    }
    Ok(())
}

async fn verify_shadow_iframe_capture_and_steps(
    engine: &Arc<AnthoEngine>,
    server: &VerifyServer,
    base_url: &str,
) -> Result<()> {
    println!(
        "\n[5/8] Verifying Shadow DOM / Same-Origin Iframe, Ready Selector, URL Blocking, XHR JSON Capture, and Multi-Step Pipeline..."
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
                viewport_width: None,
                output_width: None,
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
                viewport_width: None,
                output_width: None,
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
                viewport_width: None,
                output_width: None,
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
        "\n[6/8] Verifying Keyed BrowserContext Reuse, Cookie Clearing, and Proxy Telemetry..."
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
        "\n[7/8] Verifying Fast-Fail Anti-Bot Block Detection, Context Eviction, and Adaptive DOM Settling..."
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

async fn verify_real_world_fixes(
    engine: &Arc<AnthoEngine>,
    server: &VerifyServer,
    base_url: &str,
    proxy_url: &str,
) -> Result<()> {
    use base64::{engine::general_purpose::STANDARD as B64, Engine as _};

    println!(
        "\n[8/8] Verifying goto_document, Hung-Request Settle Exit, JS-Redirect Settle Reset, and Fixed-Popup Stripping..."
    );

    // 1 & 2) goto_document renders caller-supplied HTML with 0 main-document hits, while relative
    // assets, iframes, and Set-Cookie headers still work through Chrome.
    let hits_before = server.prefetched_page_hits.load(Ordering::Relaxed);
    let supplied_html = r#"<!DOCTYPE html><html><head><title>Prefetched Floorplans</title></head><body>
<h1>Prefetched Floorplans</h1>
<script src="/prefetched-asset.js"></script>
<iframe id="child-frame" src="/shadow-iframe"></iframe>
</body></html>"#;
    let body_b64 = B64.encode(supplied_html.as_bytes());
    let sess = engine.new_session(SessionOptions::default()).await?;
    let (step_outs, _) = sess
        .run_steps_with_options(
            &[CrawlStep::GotoDocument {
                url: format!("{base_url}/prefetched-page#units"),
                headers: vec![
                    (
                        "content-type".to_string(),
                        "text/html; charset=utf-8".to_string(),
                    ),
                    (
                        "set-cookie".to_string(),
                        "prefetched_ck=YES; Path=/".to_string(),
                    ),
                ],
                body_base64: body_b64.clone(),
            }],
            false,
        )
        .await?;
    if step_outs.len() != 1 || step_outs[0].action != "goto_document" {
        bail!("Unexpected goto_document step outputs: {step_outs:?}");
    }
    let hits_after = server.prefetched_page_hits.load(Ordering::Relaxed);
    if hits_after != hits_before {
        bail!(
            "Expected 0 server requests for /prefetched-page, got {}",
            hits_after - hits_before
        );
    }
    let asset_ok = sess
        .evaluate("window.__PREFETCH_ASSET_LOADED__ === true")
        .await?;
    let cookie_val = sess.evaluate("document.cookie").await?;
    let iframe_text = sess
        .evaluate("document.getElementById('child-frame').contentDocument.body.innerText")
        .await?;
    if asset_ok != Value::Bool(true)
        || !cookie_val
            .as_str()
            .unwrap_or("")
            .contains("prefetched_ck=YES")
        || !iframe_text
            .as_str()
            .unwrap_or("")
            .contains("Embedded Iframe Widget: Synced")
    {
        bail!("goto_document subresources/cookies/iframe check failed: asset={asset_ok}, cookie={cookie_val}, iframe={iframe_text}");
    }
    sess.close().await?;

    // 3) goto_document to a private/loopback address is refused when block_private_network is on.
    let ssrf_sess = engine
        .new_session(SessionOptions {
            block_private_network: true,
            ..Default::default()
        })
        .await?;
    let ssrf_res = ssrf_sess
        .goto_document(
            &format!("{base_url}/prefetched-page"),
            &[("content-type".to_string(), "text/html".to_string())],
            &body_b64,
        )
        .await;
    let _ = ssrf_sess.close().await;
    if ssrf_res.is_ok() {
        bail!("Expected goto_document to loopback to be refused when block_private_network=true");
    }

    // 4) A page with a hung request that never returns finishes well before ready_timeout_ms.
    let hung_sess = engine
        .new_session(SessionOptions {
            dom_settle_ms: 400,
            ready_timeout_ms: 15_000,
            ..Default::default()
        })
        .await?;
    let t_hung = Instant::now();
    hung_sess
        .goto_ready(&format!("{base_url}/hung-request-page"), None, None)
        .await?;
    let hung_ms = t_hung.elapsed().as_millis();
    hung_sess.close().await?;
    if hung_ms >= 10_000 {
        bail!("Expected hung-request page to exit early (<10s vs 15s ready_timeout_ms), took {hung_ms}ms");
    }

    // 5) A page that sits at readyState=complete longer than fallback_after (3s), redirects by
    // script, and then loads data after a timer + fetch is still captured in full (proves
    // ready_complete_since resets on document transitions).
    let redir_sess = engine
        .new_session(SessionOptions {
            dom_settle_ms: 700,
            ready_timeout_ms: 6_000,
            ..Default::default()
        })
        .await?;
    redir_sess
        .goto_ready(&format!("{base_url}/js-redirect-start"), None, None)
        .await?;
    let redir_html = redir_sess
        .extract_html(HtmlExtractOptions {
            include_html: true,
            ..Default::default()
        })
        .await?;
    redir_sess.close().await?;
    if !redir_html
        .html
        .as_deref()
        .unwrap_or("")
        .contains("Late Hydrated Floorplans")
    {
        bail!("Expected JS-redirected slow page to capture `Late Hydrated Floorplans`");
    }

    // 6) A position:fixed banner with a style-mutation loop on `display: none` strips cleanly without CDP timeout.
    let banner_sess = engine.new_session(SessionOptions::default()).await?;
    banner_sess
        .goto(&format!("{base_url}/fixed-banner-loop"), None)
        .await?;
    let stripped_n = banner_sess.strip_transient_overlays().await?;
    let banner_vis = banner_sess
        .evaluate("getComputedStyle(document.getElementById('cookie-banner')).visibility")
        .await?;
    banner_sess.close().await?;
    if stripped_n == 0 || banner_vis.as_str() != Some("hidden") {
        bail!("Expected fixed banner to be stripped via visibility:hidden (count={stripped_n}, visibility={banner_vis})");
    }

    // 7) Deferred 30s hidden-DOM popover + 10s timer->XHR popover + slow post-click modal settle.
    let t_def = Instant::now();
    let def_sess = engine.new_session(SessionOptions::default()).await?;
    def_sess
        .goto_ready(&format!("{base_url}/deferred-popovers"), None, None)
        .await?;
    def_sess
        .force_dynamic_load(&DynamicLoadOptions::default())
        .await?;
    let def_vis = def_sess
        .extract_visible(VisibleExtractOptions::default())
        .await?;
    let def_ms = t_def.elapsed().as_millis();
    let def_all_text = def_vis
        .main_blocks
        .iter()
        .map(|b| b.text.as_str())
        .chain(def_vis.overlays.iter().map(|o| o.text.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    if !def_all_text.contains("Receive December rent free")
        || !def_all_text.contains("$500 Off First Month + 6 Weeks Free")
    {
        bail!("Expected deferred 30s hidden-DOM and 10s timer->XHR popovers in visible text, got:\n{def_all_text}");
    }
    if def_ms >= 5_000 {
        bail!("Expected deferred timer flush to finish well under 5s (not 30s), took {def_ms}ms");
    }
    // Now click the button that triggers a 350ms timer + 250ms XHR modal and verify post-click settle captures it.
    def_sess
        .run_steps_with_options(
            &[CrawlStep::Click {
                selector: "#open-click-modal".to_string(),
            }],
            true,
        )
        .await?;
    let click_card = def_sess
        .evaluate("document.getElementById('click-deal-card')?.innerText || ''")
        .await?;
    def_sess.close().await?;
    if !click_card
        .as_str()
        .unwrap_or("")
        .contains("Click Deal Unlocked")
    {
        bail!("Expected adaptive post-click settle to capture slow click modal, got: {click_card}");
    }

    // 8) Stacked cookie-consent dimmer over promo banner + zero-height overflow ancestor with
    //    position:fixed popup (Popup Maker) + continuous style/timer animation settle speed.
    let t_edge = Instant::now();
    let edge_sess = engine
        .new_session(SessionOptions {
            dom_settle_ms: 400,
            ready_timeout_ms: 15_000,
            ..Default::default()
        })
        .await?;
    edge_sess
        .goto_ready(
            &format!("{base_url}/overlay-and-settle-edge-cases"),
            None,
            None,
        )
        .await?;
    let edge_ms = t_edge.elapsed().as_millis();
    if edge_ms >= 5_000 {
        bail!("Expected continuous style/timer animation to settle quickly (< 5s, not 15s), took {edge_ms}ms");
    }
    let edge_vis = edge_sess
        .extract_visible(VisibleExtractOptions::default())
        .await?;
    let edge_ov_text = edge_vis
        .overlays
        .iter()
        .map(|o| o.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    edge_sess.close().await?;
    if !edge_ov_text.contains("Receive 1/2 OFF Your First 4 Months of Rent!") {
        bail!(
            "Expected promo banner under cookie-consent dimmer in overlays, got:\n{edge_ov_text}"
        );
    }
    if !edge_ov_text.contains("December Rent Special: Waived Admin Fee") {
        bail!("Expected position:fixed modal inside zero-height overflow ancestor in overlays, got:\n{edge_ov_text}");
    }

    // 9) Opt-in monotonic expand_dynamic_disclosures: preserves initial Overview panel even when
    //    clicking Specials tab hides it, expands double-nested disclosures (Load More Fees -> View
    //    Restrictions), and skips carousel dots, sort/bed dropdowns, Read less, View All Photos, Apply, and nav links.
    let exp_sess = engine.new_session(SessionOptions::default()).await?;
    exp_sess
        .goto_ready(&format!("{base_url}/dynamic-disclosures"), None, None)
        .await?;
    exp_sess
        .force_dynamic_load(&DynamicLoadOptions {
            max_expand_clicks: 5,
            ..Default::default()
        })
        .await?;
    let exp_vis = exp_sess
        .extract_visible(VisibleExtractOptions::default())
        .await?;
    let exp_text = exp_vis
        .main_blocks
        .iter()
        .map(|b| b.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let bad_click = exp_sess
        .evaluate("window.__badClick || ''")
        .await?
        .as_str()
        .unwrap_or("")
        .to_string();
    let cookie_dismissed = exp_sess
        .evaluate("!!window.__cookieDismissed")
        .await?
        .as_bool()
        .unwrap_or(false);
    let stayed_path = exp_sess
        .evaluate("window.location.pathname")
        .await?
        .as_str()
        .unwrap_or("")
        .to_string();
    exp_sess.close().await?;
    if !cookie_dismissed {
        bail!("Expected dismiss_cookie_banners to accept/dismiss the cookie banner before expanding disclosures");
    }
    if !exp_text.contains("Standard studio and 1BR apartments.") {
        bail!("Expected monotonic merge to preserve initial Overview panel after tab switch, got:\n{exp_text}");
    }
    if !exp_text.contains("Tab XHR Special: $500 Off First Month + 6 Weeks Free") {
        bail!("Expected expand_dynamic_disclosures to capture lazy XHR tab, got:\n{exp_text}");
    }
    if !exp_text.contains("Monthly Trash Fee: $25/mo")
        || !exp_text.contains("Nested Restriction: 12-month lease minimum")
    {
        bail!("Expected expand_dynamic_disclosures to capture double-nested disclosures, got:\n{exp_text}");
    }
    if !bad_click.is_empty() || stayed_path != "/dynamic-disclosures" {
        bail!("Expected expand_dynamic_disclosures to skip false-positive controls (bad_click={bad_click:?}, path={stayed_path})");
    }

    // 10) Compressed cross-session SharedAssetCache + single-flight coalescing + synthetic 200 OK
    //     stubbing (extensionless images, analytics scripts, and 3rd-party iframes) + wire telemetry:
    //     Two completely separate isolated BrowserContexts crawl `/bandwidth-demo` CONCURRENTLY on
    //     a cold cache:
    //     - `/img-cdn?id=hero`, `/analytics-stub.js`, and `/blocked-widget-iframe` (subframe Document)
    //       are synthetically stubbed with 200 OK (0 server hits!).
    //     - `/shared-bundle.js` (120ms server delay) is coalesced via single-flight so the server
    //       only sees 1 request across both concurrent isolated contexts, then a 3rd sequential
    //       session also hits cache (still 1 server hit across 3 isolated sessions).
    let bw_opts = || SessionOptions {
        use_shared_cache: true,
        stub_blocked_resources: true,
        block_analytics_keep_gtm: true,
        block_social_and_widgets: true,
        extra_blocked_urls: vec![
            "*analytics-stub.js*".to_string(),
            "*blocked-widget-iframe*".to_string(),
        ],
        ..Default::default()
    };
    let bw_url = format!("{base_url}/bandwidth-demo");
    let (bw1, bw2) =
        tokio::try_join!(engine.new_session(bw_opts()), engine.new_session(bw_opts()))?;
    tokio::try_join!(
        bw1.goto_ready(&bw_url, None, None),
        bw2.goto_ready(&bw_url, None, None)
    )?;
    let bw1_out = bw1
        .evaluate("document.getElementById('bundle-out').textContent")
        .await?
        .as_str()
        .unwrap_or("")
        .to_string();
    let bw1_img_w = bw1
        .evaluate("document.getElementById('cdn-hero').naturalWidth")
        .await?
        .as_u64()
        .unwrap_or(0);
    let bw1_tel = bw1.telemetry();
    let bw2_out = bw2
        .evaluate("document.getElementById('bundle-out').textContent")
        .await?
        .as_str()
        .unwrap_or("")
        .to_string();
    let bw2_analytics = bw2
        .evaluate("!!window.__ANALYTICS_RAN__")
        .await?
        .as_bool()
        .unwrap_or(true);
    let bw2_tel = bw2.telemetry();
    bw1.close().await?;
    bw2.close().await?;

    let bw3 = engine.new_session(bw_opts()).await?;
    bw3.goto_ready(&bw_url, None, None).await?;
    let bw3_tel = bw3.telemetry();
    bw3.close().await?;

    let bundle_hits = server.shared_bundle_hits.load(Ordering::Relaxed);
    let cdn_img_hits = server.cdn_img_hits.load(Ordering::Relaxed);
    let ana_hits = server.analytics_stub_hits.load(Ordering::Relaxed);
    let iframe_hits = server.blocked_iframe_hits.load(Ordering::Relaxed);
    let cache_stats = engine
        .asset_cache_stats()
        .context("Expected SharedAssetCache to be active on engine")?;

    if bw1_out != "BUNDLE_OK:v1" || bw2_out != "BUNDLE_OK:v1" {
        bail!("Expected shared bundle to execute on both sessions, got {bw1_out:?} / {bw2_out:?}");
    }
    if bw1_img_w != 1 {
        bail!("Expected extensionless /img-cdn to be fulfilled with 1x1 GIF stub, got naturalWidth={bw1_img_w}");
    }
    if bw2_analytics {
        bail!("Expected /analytics-stub.js to be stubbed without running real analytics code");
    }
    if cdn_img_hits != 0 || ana_hits != 0 || iframe_hits != 0 {
        bail!("Expected 0 server hits for stubbed image/analytics/iframe, got img={cdn_img_hits}, analytics={ana_hits}, iframe={iframe_hits}");
    }
    if bundle_hits != 1 {
        bail!("Expected /shared-bundle.js to hit server exactly once across 2 concurrent + 1 warm isolated sessions, got {bundle_hits}");
    }
    if bw3_tel.cache_hits < 1 || bw3_tel.cache_bytes_saved == 0 || bw3_tel.stubbed_requests < 3 {
        bail!("Unexpected session 3 cache/stub telemetry: {bw3_tel:?}");
    }
    if (bw1_tel.cache_hits + bw2_tel.cache_hits) < 1 {
        bail!("Expected single-flight coalescing cache hit across concurrent sessions: bw1={bw1_tel:?}, bw2={bw2_tel:?}");
    }
    if bw1_tel.bytes_by_type.is_empty() || bw1_tel.top_hosts_by_bytes.is_empty() {
        bail!("Expected per-type and top-host bandwidth telemetry to be populated: {bw1_tel:?}");
    }
    if cache_stats.compressed_bytes == 0
        || cache_stats.compressed_bytes >= cache_stats.uncompressed_bytes
    {
        bail!("Expected gzip compression in SharedAssetCache: {cache_stats:?}");
    }

    // 11) Cross-origin iframe extraction, two-tier proxy escalation + domain memory,
    //     observability HTTP (/healthz & /metrics), and built-in http_first fast path:
    // 11a) Cross-origin iframe: 127.0.0.1 page embeds localhost child iframe.
    let x_sess = engine.new_session(SessionOptions::default()).await?;
    x_sess
        .goto_ready(&format!("{base_url}/xorigin-host"), None, None)
        .await?;
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    let x_vis = x_sess
        .extract_visible(VisibleExtractOptions::default())
        .await?;
    x_sess.close().await?;
    let x_from_child = x_vis.main_blocks.iter().any(|b| {
        b.text.contains("Unit 412 - 1 Bed / 1 Bath - $2,150/mo")
            && b.frame_url
                .as_deref()
                .is_some_and(|u| u.contains("/xorigin-child"))
    });
    if !x_from_child {
        bail!(
            "Expected cross-origin iframe text with frame_url, got: {:?}",
            x_vis.main_blocks
        );
    }

    // 11b) Two-tier proxy escalation + per-domain memory + /healthz & /metrics + http_first:
    let d_addr = serve_tcp("127.0.0.1:0", engine.clone()).await?;
    let d_client = DaemonClient::connect_tcp(d_addr).await?;
    let m_addr = anthobrowse::serve_metrics_http("127.0.0.1:0", engine.clone()).await?;

    // First crawl of /proxy-gated hits 403 direct -> auto-escalates to fallback_proxy -> 200 OK.
    let esc1 = d_client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/proxy-gated"),
            fallback_proxy: Some(proxy_url.to_string()),
            proxy_bypass_list: Some("<-loopback>".to_string()),
            extract_visible: Some(VisibleExtractOptions::default()),
            ..Default::default()
        })
        .await?;
    if !esc1.meta.ok {
        bail!(
            "Expected fallback_proxy escalation to succeed: {:?}",
            esc1.meta.error
        );
    }
    let esc1_tel = esc1.meta.telemetry.context("Missing telemetry on esc1")?;
    if !esc1_tel.proxy_escalated
        || !engine.should_use_fallback_proxy(&format!("{base_url}/proxy-gated"))
    {
        bail!("Expected proxy_escalated=true and host memorized: {esc1_tel:?}");
    }

    // Built-in http_first: static rich page returns without launching Chrome (http_first_hit=true)
    // AND extracts JSON-LD, OpenGraph, and __NEXT_DATA__ in pure Rust.
    let hf_static = d_client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/static-rich"),
            http_first: true,
            extract_visible: Some(VisibleExtractOptions::default()),
            extract_structured: true,
            ..Default::default()
        })
        .await?;
    let hf_sd = hf_static
        .meta
        .structured_data
        .as_ref()
        .context("Missing structured_data on http_first StaticReady")?;
    if !hf_static.meta.ok
        || !hf_static
            .meta
            .telemetry
            .as_ref()
            .is_some_and(|t| t.http_first_hit)
        || hf_sd.json_ld.len() != 1
        || hf_sd.open_graph.get("og:title").map(String::as_str) != Some("Static Property OG")
        || hf_sd
            .next_data
            .as_ref()
            .and_then(|v| v.pointer("/props/pageProps/promo"))
            .and_then(Value::as_str)
            != Some("Free Parking")
    {
        bail!(
            "Expected /static-rich to hit http_first static fast path with structured_data: {:?}",
            hf_static.meta
        );
    }

    // Verify browser-mode extract_structured returns identical JSON-LD + OG + __NEXT_DATA__.
    let br_sd_res = d_client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/static-rich"),
            extract_structured: true,
            ..Default::default()
        })
        .await?;
    let br_sd = br_sd_res
        .meta
        .structured_data
        .as_ref()
        .context("Missing structured_data on browser crawl")?;
    if br_sd.json_ld.len() != 1
        || br_sd.open_graph.get("og:title").map(String::as_str) != Some("Static Property OG")
    {
        bail!("Unexpected browser structured_data: {br_sd:?}");
    }

    // Noise-resistant DOM settle: a page with a .swiper carousel mutating every 100ms must
    // still settle promptly (< 4s) instead of burning the 10s ready_timeout_ms.
    let noisy_t0 = Instant::now();
    let noisy_res = d_client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/noisy-carousel"),
            ready_timeout_ms: Some(10_000),
            dom_settle_ms: Some(600),
            extract_visible: Some(VisibleExtractOptions::default()),
            ..Default::default()
        })
        .await?;
    let noisy_ms = noisy_t0.elapsed().as_millis();
    if !noisy_res.meta.ok || noisy_ms >= 4_000 {
        bail!(
            "Expected noisy .swiper carousel page to settle promptly (< 4s), took {noisy_ms}ms: {:?}",
            noisy_res.meta.error
        );
    }

    // Built-in http_first on SPA shell: fetches /spa-shell ONCE and feeds into goto_document.
    let spa_before = server.spa_shell_hits.load(Ordering::Relaxed);
    let hf_spa = d_client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/spa-shell"),
            http_first: true,
            extract_visible: Some(VisibleExtractOptions::default()),
            ..Default::default()
        })
        .await?;
    let spa_after = server.spa_shell_hits.load(Ordering::Relaxed);
    let spa_text: String = hf_spa
        .meta
        .visible_page
        .as_ref()
        .map(|vp| {
            vp.main_blocks
                .iter()
                .map(|b| b.text.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    if !hf_spa.meta.ok
        || (spa_after - spa_before) != 1
        || !spa_text.contains("Hydrated SPA Unit #508: $2,499/mo")
    {
        bail!(
            "Expected http_first SPA -> goto_document with 1 server hit and hydrated text (hits={}, text={spa_text:?})",
            spa_after - spa_before
        );
    }

    // Verify /healthz, /metrics, and POST /crawl HTTP JSON API + 304 Not Modified + content_hash + PDF extraction.
    let health_resp = ureq::get(&format!("http://{m_addr}/healthz"))
        .call()?
        .body_mut()
        .read_to_string()?;
    let prom_resp = ureq::get(&format!("http://{m_addr}/metrics"))
        .call()?
        .body_mut()
        .read_to_string()?;
    if !health_resp.contains("\"ok\":true")
        || !prom_resp.contains("anthobrowse_workers_healthy 1")
        || !prom_resp.contains("anthobrowse_escalated_hosts 1")
        || !prom_resp.contains("anthobrowse_asset_cache_hits_total")
        || !prom_resp.contains("anthobrowse_asset_cache_l1_hits_total")
    {
        bail!("Unexpected /healthz or /metrics output: health={health_resp} prom={prom_resp}");
    }

    // 11c) Conditional fetch (304 Not Modified via ETag + unchanged via previous_content_hash)
    let static_etag = hf_static
        .meta
        .etag
        .as_deref()
        .context("Missing ETag on /static-rich")?;
    let static_hash = hf_static
        .meta
        .content_hash
        .as_deref()
        .context("Missing content_hash on /static-rich")?;
    let cond_304 = d_client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/static-rich"),
            http_first: true,
            if_none_match: Some(static_etag.to_string()),
            ..Default::default()
        })
        .await?;
    if !cond_304.meta.ok || !cond_304.meta.not_modified {
        bail!(
            "Expected 304 Not Modified on matching ETag: {:?}",
            cond_304.meta
        );
    }
    let hash_304 = d_client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/static-rich"),
            http_first: true,
            previous_content_hash: Some(static_hash.to_string()),
            ..Default::default()
        })
        .await?;
    if !hash_304.meta.ok || !hash_304.meta.not_modified {
        bail!(
            "Expected not_modified=true on matching previous_content_hash: {:?}",
            hash_304.meta
        );
    }

    // 11d) Native pure-Rust PDF text extraction via http_first (0 Chrome CPU)
    let pdf_res = d_client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/sample.pdf"),
            http_first: true,
            extract_visible: Some(VisibleExtractOptions::default()),
            ..Default::default()
        })
        .await?;
    let pdf_text: String = pdf_res
        .meta
        .visible_page
        .as_ref()
        .map(|vp| {
            vp.main_blocks
                .iter()
                .map(|b| b.text.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    if !pdf_res.meta.ok
        || !pdf_res
            .meta
            .telemetry
            .as_ref()
            .is_some_and(|t| t.http_first_hit)
        || !pdf_text.contains("Move-In Special: $500 Off First Month")
    {
        bail!(
            "Expected pure-Rust PDF extraction on /sample.pdf, got text={pdf_text:?}, meta={:?}",
            pdf_res.meta
        );
    }

    // 11e) POST /crawl JSON HTTP API on metrics listener
    let post_body = serde_json::json!({
        "url": format!("{base_url}/static-rich"),
        "http_first": true,
        "extract_structured": true
    })
    .to_string();
    let post_resp_raw = ureq::post(&format!("http://{m_addr}/crawl"))
        .header("Content-Type", "application/json")
        .send(post_body.as_bytes())?
        .body_mut()
        .read_to_string()?;
    let post_resp: serde_json::Value = serde_json::from_str(&post_resp_raw)?;
    if post_resp["ok"] != serde_json::Value::Bool(true)
        || post_resp["structured_data"]["open_graph"]["og:title"] != "Static Property OG"
    {
        bail!("Unexpected POST /crawl HTTP response: {post_resp}");
    }

    // 11f) POST /crawl/batch concurrent HTTP JSON batch API
    let batch_body = serde_json::json!({
        "concurrency": 2,
        "requests": [
            { "url": format!("{base_url}/static-rich"), "http_first": true },
            { "url": format!("{base_url}/sample.pdf"), "http_first": true, "extract_visible": {} }
        ]
    })
    .to_string();
    let batch_raw = ureq::post(&format!("http://{m_addr}/crawl/batch"))
        .header("Content-Type", "application/json")
        .send(batch_body.as_bytes())?
        .body_mut()
        .read_to_string()?;
    let batch_resp: Vec<serde_json::Value> = serde_json::from_str(&batch_raw)?;
    if batch_resp.len() != 2
        || batch_resp[0]["ok"] != serde_json::Value::Bool(true)
        || batch_resp[1]["ok"] != serde_json::Value::Bool(true)
    {
        bail!("Unexpected POST /crawl/batch response: {batch_raw}");
    }

    // 11g) Two-way Browser <-> HTTP Session Handoff (HttpOnly cookies + User-Agent + extra_headers)
    let login_res = d_client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/auth-login"),
            context_key: Some("auth-handoff".to_string()),
            export_session: true,
            ..Default::default()
        })
        .await?;
    let exported = login_res
        .meta
        .session_state
        .as_ref()
        .context("Missing session_state on export_session=true")?;
    if !login_res.meta.ok
        || !exported
            .cookies
            .iter()
            .any(|c| c.name == "ab_auth" && c.value == "secret_token_99" && c.http_only)
    {
        bail!("Expected exported HttpOnly ab_auth cookie, got: {exported:?}");
    }

    // Automatic Browser -> HTTP handoff via shared context_key + extra_headers (0 Chrome CPU!)
    let mut auth_hdrs = std::collections::BTreeMap::new();
    auth_hdrs.insert("X-Api-Key".to_string(), "handoff-ok".to_string());
    let http_handoff = d_client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/auth-api"),
            context_key: Some("auth-handoff".to_string()),
            http_first: true,
            extra_headers: auth_hdrs.clone(),
            extract_visible: Some(VisibleExtractOptions::default()),
            ..Default::default()
        })
        .await?;
    let http_text: String = http_handoff
        .meta
        .visible_page
        .as_ref()
        .map(|vp| {
            vp.main_blocks
                .iter()
                .map(|b| b.text.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    if !http_handoff.meta.ok
        || !http_handoff
            .meta
            .telemetry
            .as_ref()
            .is_some_and(|t| t.http_first_hit)
        || !http_text.contains("Authenticated Dashboard: Balance $4,200")
    {
        bail!(
            "Expected Browser -> HTTP handoff via context_key to hit http_first=true with auth text, got text={http_text:?}, meta={:?}",
            http_handoff.meta
        );
    }

    // Explicit HTTP -> Browser injection into a fresh isolated Chrome context
    let browser_handoff = d_client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/auth-api"),
            cookies: exported.cookies.clone(),
            extra_headers: auth_hdrs,
            extract_visible: Some(VisibleExtractOptions::default()),
            ..Default::default()
        })
        .await?;
    let br_text: String = browser_handoff
        .meta
        .visible_page
        .as_ref()
        .map(|vp| {
            vp.main_blocks
                .iter()
                .map(|b| b.text.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    if !browser_handoff.meta.ok || !br_text.contains("Authenticated Dashboard: Balance $4,200") {
        bail!(
            "Expected HTTP -> Browser cookie/header injection to render auth page, got text={br_text:?}, meta={:?}",
            browser_handoff.meta
        );
    }

    // 11h) NDJSON streaming on POST /crawl/batch + Bearer token enforcement
    let stream_body = serde_json::json!({
        "concurrency": 2,
        "stream": true,
        "requests": [
            { "url": format!("{base_url}/static-rich"), "http_first": true },
            { "url": format!("{base_url}/sample.pdf"), "http_first": true, "extract_visible": {} }
        ]
    })
    .to_string();
    let stream_raw = ureq::post(&format!("http://{m_addr}/crawl/batch"))
        .header("Content-Type", "application/json")
        .send(stream_body.as_bytes())?
        .body_mut()
        .read_to_string()?;
    let ndjson_lines: Vec<serde_json::Value> = stream_raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<Vec<_>, _>>()?;
    if ndjson_lines.len() != 2
        || !ndjson_lines
            .iter()
            .all(|v| v["ok"] == serde_json::Value::Bool(true) && v["index"].is_u64())
    {
        bail!("Unexpected NDJSON streaming /crawl/batch output: {stream_raw}");
    }

    let authed_addr = anthobrowse::serve_metrics_http_with_token(
        "127.0.0.1:0",
        engine.clone(),
        Some("top-secret-tok".to_string()),
    )
    .await?;
    let authed_agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    let unauth_resp = authed_agent
        .post(&format!("http://{authed_addr}/crawl"))
        .header("Content-Type", "application/json")
        .send(post_body.as_bytes())?;
    if unauth_resp.status().as_u16() != 401 {
        bail!(
            "Expected 401 without Bearer token, got {}",
            unauth_resp.status()
        );
    }
    let ok_auth_resp = authed_agent
        .post(&format!("http://{authed_addr}/crawl"))
        .header("Content-Type", "application/json")
        .header("Authorization", "Bearer top-secret-tok")
        .send(post_body.as_bytes())?;
    if ok_auth_resp.status().as_u16() != 200 {
        bail!(
            "Expected 200 with valid Bearer token, got {}",
            ok_auth_resp.status()
        );
    }

    // 11i) v0.4.2 stealth profiles, mobile DPR/touch, timezone, locale, deterministic Canvas noise,
    // humanized isTrusted CDP Click/Fill, and optional Firefox BiDi daemon engine.
    let probe_js = r#"(() => {
        const c = document.createElement('canvas');
        c.width = 64; c.height = 32;
        const ctx = c.getContext('2d');
        ctx.fillStyle = '#123456'; ctx.fillRect(0, 0, 64, 32);
        ctx.fillStyle = '#abcdef'; ctx.fillText('antho', 4, 20);
        return {
            w: window.innerWidth,
            dpr: window.devicePixelRatio,
            touch: navigator.maxTouchPoints,
            lang: navigator.language,
            tz: Intl.DateTimeFormat().resolvedOptions().timeZone,
            canvas: c.toDataURL().slice(-32),
        };
    })()"#;

    let desk_res = d_client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/static-rich"),
            profile: Some("linux_amd_1440".to_string()),
            timezone: Some("Europe/Berlin".to_string()),
            locale: Some("de-DE".to_string()),
            extract_js: Some(probe_js.to_string()),
            ..Default::default()
        })
        .await?;
    let desk = desk_res
        .meta
        .extracted
        .as_ref()
        .context("Missing extracted JSON for linux_amd_1440")?;
    if desk["w"].as_u64() != Some(2560)
        || desk["tz"].as_str() != Some("Europe/Berlin")
        || desk["lang"].as_str() != Some("de-DE")
    {
        bail!("Unexpected desktop profile/locale/tz probe: {desk}");
    }

    let mob_res = d_client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/static-rich"),
            profile: Some("android_pixel_9".to_string()),
            extract_js: Some(probe_js.to_string()),
            ..Default::default()
        })
        .await?;
    let mob = mob_res
        .meta
        .extracted
        .as_ref()
        .context("Missing extracted JSON for android_pixel_9")?;
    let mob_dpr = mob["dpr"].as_f64().unwrap_or(0.0);
    if (mob_dpr - 2.625).abs() > 0.05 || mob["touch"].as_u64().unwrap_or(0) < 1 {
        bail!("Unexpected android_pixel_9 mobile probe: {mob}");
    }

    let noise_k1 = d_client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/static-rich"),
            context_key: Some("verify-noise-tenant".to_string()),
            fingerprint_noise: true,
            extract_js: Some(probe_js.to_string()),
            ..Default::default()
        })
        .await?;
    let noise_k2 = d_client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/static-rich"),
            context_key: Some("verify-noise-tenant".to_string()),
            fingerprint_noise: true,
            extract_js: Some(probe_js.to_string()),
            ..Default::default()
        })
        .await?;
    let noise_other = d_client
        .crawl(&DaemonCrawlRequest {
            url: format!("{base_url}/static-rich"),
            context_key: Some("verify-noise-tenant-b".to_string()),
            fingerprint_noise: true,
            extract_js: Some(probe_js.to_string()),
            ..Default::default()
        })
        .await?;
    let h1 = noise_k1
        .meta
        .extracted
        .as_ref()
        .and_then(|v| v["canvas"].as_str());
    let h2 = noise_k2
        .meta
        .extracted
        .as_ref()
        .and_then(|v| v["canvas"].as_str());
    let h3 = noise_other
        .meta
        .extracted
        .as_ref()
        .and_then(|v| v["canvas"].as_str());
    if h1.is_none() || h1 != h2 || h1 == h3 {
        bail!("Expected deterministic per-context_key Canvas noise (h1==h2!=h3), got h1={h1:?} h2={h2:?} h3={h3:?}");
    }

    // Humanized CDP Click & Fill must emit isTrusted: true events
    let trusted_html = r#"<!doctype html><html><body>
      <button id="btn" style="width:120px;height:40px;">Go</button>
      <input id="inp" type="text" style="width:200px;height:32px;" />
      <script>
        window.__res = { clickTrusted: false, keyTrusted: false };
        document.getElementById('btn').addEventListener('click', (e) => { window.__res.clickTrusted = !!e.isTrusted; });
        document.getElementById('inp').addEventListener('keydown', (e) => { if (e.isTrusted) window.__res.keyTrusted = true; });
      </script>
    </body></html>"#;
    let trusted_b64 = base64::engine::general_purpose::STANDARD.encode(trusted_html.as_bytes());
    let step_res = d_client
        .crawl(&DaemonCrawlRequest {
            steps: vec![
                CrawlStep::GotoDocument {
                    url: format!("{base_url}/trusted-input"),
                    headers: vec![("content-type".to_string(), "text/html; charset=utf-8".to_string())],
                    body_base64: trusted_b64,
                },
                CrawlStep::Click {
                    selector: "#btn".to_string(),
                },
                CrawlStep::Fill {
                    selector: "#inp".to_string(),
                    value: "hello42".to_string(),
                },
                CrawlStep::Evaluate {
                    expression: "({ clickTrusted: window.__res.clickTrusted, keyTrusted: window.__res.keyTrusted, val: document.getElementById('inp').value })".to_string(),
                },
            ],
            strict_steps: true,
            ..Default::default()
        })
        .await?;
    let eval_out = step_res
        .meta
        .step_results
        .last()
        .and_then(|s| s.extracted.as_ref())
        .context("Missing humanized input step evaluation")?;
    if eval_out["clickTrusted"] != serde_json::Value::Bool(true)
        || eval_out["keyTrusted"] != serde_json::Value::Bool(true)
        || eval_out["val"].as_str() != Some("hello42")
    {
        bail!("Expected humanized CDP Click/Fill to produce isTrusted:true + 'hello42', got {eval_out}");
    }

    let ff_checked = if anthobrowse::locate_firefox_binary().is_ok() {
        let ff_res = d_client
            .crawl(&DaemonCrawlRequest {
                url: format!("{base_url}/static-rich"),
                engine: Some("firefox".to_string()),
                profile: Some("linux_amd_1440".to_string()),
                locale: Some("en-GB".to_string()),
                extract_js: Some(probe_js.to_string()),
                ..Default::default()
            })
            .await?;
        let ff = ff_res
            .meta
            .extracted
            .as_ref()
            .context("Missing extracted JSON for daemon Firefox BiDi")?;
        if ff["w"].as_u64() != Some(2560) || ff["lang"].as_str() != Some("en-GB") {
            bail!("Unexpected daemon Firefox BiDi probe: {ff}");
        }
        true
    } else {
        false
    };

    println!(
        "      goto_document ok (0 main hits, asset+cookie+iframe ok, SSRF blocked) | hung-request exit ({hung_ms}ms < 15s) | JS-redirect slow data ok | fixed-popup strip ok | deferred popovers + click settle ok ({def_ms}ms) | stacked-overlay + fixed-escape + anim-settle ok ({edge_ms}ms) | cookie-dismiss + monotonic dynamic-disclosures ok | shared-cache + single-flight + 200-stubbing ok (1/3 bundle hits, 0 img/analytics/iframe hits, {}B -> {}B gzip) | xorigin-iframe + proxy-escalation + /healthz+/metrics + POST /crawl+/batch+ndjson+auth + 304/hash + PDF + Browser<->HTTP handoff + noisy-carousel ({noisy_ms}ms) + v0.4.2 profiles/mobile/locale/tz/noise/isTrusted-input (firefox_bidi={ff_checked}) ok",
        cache_stats.uncompressed_bytes,
        cache_stats.compressed_bytes
    );
    Ok(())
}
