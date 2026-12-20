mod batch;

use anthobrowse::{
    serve_tcp, AnthoEngine, BrowserMode, DynamicLoadOptions, EngineConfig, HtmlExtractOptions,
    ImageFormat, ScreenshotOptions, ScrollTarget, SessionOptions, UpstreamProxy,
    VisibleExtractOptions,
};
use anyhow::{bail, Context, Result};
use batch::{run_batch, BatchConfig};
use serde_json::json;
use std::env;

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let subcmd = args.first().map(String::as_str).unwrap_or("");

    match subcmd {
        "serve" => run_serve_cli(&args[1..]).await,
        "crawl" => run_crawl_cli(&args[1..]).await,
        "batch" => run_batch_cli(&args[1..]).await,
        #[cfg(feature = "perception")]
        "replay" => run_replay_cli(&args[1..]).await,
        "verify" => {
            bail!("The self-verification suite is an example target to keep CLI release builds fast.\nRun: cargo run --release --example verify");
        }
        _ => {
            println!("Usage:");
            println!("  anthobrowse serve [--tcp 127.0.0.1:9876] [--unix /tmp/anthobrowse.sock] [--workers 2] [--recycle-every 500] [--max-contexts-per-worker 4] [--js-max-heap-mb 256] [--headed] [--display :99] [--chrome-bin <path>]");
            println!("  anthobrowse crawl <url> [--selector <css>]... [--ready-selector <css>] [--html] [--visible-html] [--compact-html] [--visible-only] [--force-dynamic] [--accelerate-timers] [--no-block-media] [--no-block-video] [--block-url <pattern>]... [--block-fonts] [--block-trackers] [--capture-url <pattern>]... [--nav-timeout-ms <ms>] [--ready-timeout-ms <ms>] [--scroll-to <css>] [--screenshot <out.png>] [--full-page] [--strip-overlays] [--clip <css>] [--viewport-width <px>] [--output-width <px>] [--proxy <url>] [--headed] [--display :99] [--chrome-bin <path>] [--perceive] [--perceive-full-page] [--max-bands <N>] [--perceive-crops <auto|always|never>] [--perceive-no-crops] [--include-disclosures] [--model-dir <path>]");
            #[cfg(feature = "perception")]
            println!("  anthobrowse replay <workflow.json> [--input '<json>'] [--model-dir <path>] [--proxy <url>] [--headed] [--display :99] [--chrome-bin <path>]");
            println!("  anthobrowse batch [urls.txt] [--workers 2] [--concurrency 16] [--recycle-every 40] [--screenshots 4]");
            println!("  cargo run --release --example verify");
            Ok(())
        }
    }
}

#[cfg(feature = "perception")]
async fn run_replay_cli(args: &[String]) -> Result<()> {
    let mut workflow_path: Option<std::path::PathBuf> = None;
    let mut inputs: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut model_dir: Option<std::path::PathBuf> = None;
    let mut proxy_raw: Option<String> = None;
    let mut headed = false;
    let mut display: Option<String> = None;
    let mut chrome_bin: Option<std::path::PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--input" if i + 1 < args.len() => {
                inputs = serde_json::from_str(&args[i + 1])
                    .with_context(|| "invalid JSON for --input")?;
                i += 1;
            }
            "--model-dir" if i + 1 < args.len() => {
                model_dir = Some(std::path::PathBuf::from(&args[i + 1]));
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
            arg if !arg.starts_with('-') && workflow_path.is_none() => {
                workflow_path = Some(std::path::PathBuf::from(arg));
            }
            _ => {}
        }
        i += 1;
    }

    let wf_path = workflow_path.context("Missing <workflow.json> for `anthobrowse replay`")?;
    let spec = anthobrowse::WorkflowSpec::load_from_file(&wf_path)?;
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
    let session = engine
        .new_session(SessionOptions {
            proxy,
            ..Default::default()
        })
        .await?;

    let res = session
        .run_workflow_default(&spec, &inputs, model_dir.as_deref())
        .await?;
    let _ = session.close().await;
    println!("{}", serde_json::to_string_pretty(&res)?);
    if !res.ok {
        std::process::exit(1);
    }
    Ok(())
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
    let mut viewport_width: Option<u32> = None;
    let mut output_width: Option<u32> = None;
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
    #[cfg(feature = "perception")]
    let mut perceive_enabled = false;
    #[cfg(feature = "perception")]
    let mut perceive_full_page = false;
    #[cfg(feature = "perception")]
    let mut perceive_max_bands: usize = 8;
    #[cfg(feature = "perception")]
    let mut perceive_crops = anthobrowse::FovealCropMode::Auto;
    #[cfg(feature = "perception")]
    let mut perceive_include_disclosures = false;
    #[cfg(feature = "perception")]
    let mut perceive_model_dir: Option<std::path::PathBuf> = None;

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
            "--viewport-width" if i + 1 < args.len() => {
                viewport_width = args[i + 1].parse().ok();
                i += 1;
            }
            "--output-width" if i + 1 < args.len() => {
                output_width = args[i + 1].parse().ok();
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
            #[cfg(feature = "perception")]
            "--perceive" => perceive_enabled = true,
            #[cfg(feature = "perception")]
            "--perceive-full-page" => {
                perceive_enabled = true;
                perceive_full_page = true;
            }
            #[cfg(feature = "perception")]
            "--max-bands" if i + 1 < args.len() => {
                if let Ok(n) = args[i + 1].parse::<usize>() {
                    perceive_max_bands = n.max(1);
                }
                i += 1;
            }
            #[cfg(feature = "perception")]
            "--perceive-no-crops" => {
                perceive_enabled = true;
                perceive_crops = anthobrowse::FovealCropMode::Never;
            }
            #[cfg(feature = "perception")]
            "--perceive-crops" if i + 1 < args.len() => {
                perceive_enabled = true;
                perceive_crops = match args[i + 1].to_ascii_lowercase().as_str() {
                    "always" => anthobrowse::FovealCropMode::Always,
                    "never" | "none" | "off" => anthobrowse::FovealCropMode::Never,
                    _ => anthobrowse::FovealCropMode::Auto,
                };
                i += 1;
            }
            #[cfg(feature = "perception")]
            "--include-disclosures" => {
                perceive_enabled = true;
                perceive_include_disclosures = true;
            }
            #[cfg(feature = "perception")]
            "--model-dir" if i + 1 < args.len() => {
                perceive_enabled = true;
                perceive_model_dir = Some(std::path::PathBuf::from(&args[i + 1]));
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
            viewport_width,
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

    #[cfg(feature = "perception")]
    let (perception_out, full_page_out) = if perceive_enabled {
        let obs_opts = anthobrowse::ObserveOptions {
            foveal_crops: perceive_crops,
            include_disclosures: perceive_include_disclosures,
            model_dir: perceive_model_dir,
            ..Default::default()
        };
        if perceive_full_page {
            let fp = session
                .observe_full_page_default(&anthobrowse::FullPageObserveOptions {
                    observe: obs_opts,
                    max_bands: perceive_max_bands,
                    ..Default::default()
                })
                .await?;
            (None, Some(fp))
        } else {
            let p = session.observe_page_default(&obs_opts).await?;
            (Some(p), None)
        }
    } else {
        (None, None)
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
                    viewport_width,
                    output_width,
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

    #[cfg_attr(not(feature = "perception"), allow(unused_mut))]
    let mut output = json!({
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
    #[cfg(feature = "perception")]
    if let Some(p) = perception_out {
        output["perception"] = serde_json::to_value(p)?;
    }
    #[cfg(feature = "perception")]
    if let Some(fp) = full_page_out {
        output["full_page_perception"] = serde_json::to_value(fp)?;
    }
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}
