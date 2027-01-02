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
        "setup" | "install-browser" => run_setup_cli(&args[1..]),
        "--version" | "-V" | "version" => {
            let mut feats: Vec<&str> = Vec::new();
            if cfg!(feature = "decision") {
                feats.push("decision");
            }
            if cfg!(feature = "tls-impersonate") {
                feats.push("tls-impersonate");
            }
            let features = if feats.is_empty() {
                "default".to_string()
            } else {
                feats.join(",")
            };
            println!("anthobrowse {} ({features})", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "serve" => run_serve_cli(&args[1..]).await,
        "crawl" => run_crawl_cli(&args[1..]).await,
        "batch" => run_batch_cli(&args[1..]).await,
        "mcp" => run_mcp_cli(&args[1..]).await,
        #[cfg(feature = "decision")]
        "investigate" => run_investigate_cli(&args[1..]).await,
        "verify" => {
            bail!("The self-verification suite is an example target to keep CLI release builds fast.\nRun: cargo run --release --example verify");
        }
        _ => {
            println!(
                "anthobrowse {} — Zero-FPS headless browser engine",
                env!("CARGO_PKG_VERSION")
            );
            println!("Usage:");
            println!("  anthobrowse setup [--dir <path>] [--force] [--check]");
            println!("  anthobrowse --version");
            println!("  anthobrowse serve [--tcp 127.0.0.1:9876] [--unix /tmp/anthobrowse.sock] [--metrics-http 127.0.0.1:9877] [--api-token <token>] [--workers 2] [--max-workers <N>] [--idle-scale-down-secs 120] [--domain-profiles <path>] [--session-store <path>] [--recycle-every 500] [--max-contexts-per-worker 4] [--prewarm-tabs 1] [--js-max-heap-mb 256] [--asset-cache-mb 64] [--asset-cache-dir <path>] [--asset-cache-disk-mb 512] [--asset-cache-ttl-secs 86400] [--fallback-proxy <url>] [--fallback-proxy-ttl-secs 3600] [--strict-isolation] [--headed] [--display :99] [--chrome-bin <path>]");
            println!("  anthobrowse crawl <url> [--engine chrome|firefox] [--firefox-bin <path>] [--profile <name|random>] [--timezone <IANA|auto>] [--locale <BCP-47>] [--fingerprint-noise] [--selector <css>]... [--ready-selector <css>] [--html] [--visible-html] [--compact-html] [--visible-only] [--markdown] [--main-content-only] [--extract-structured] [--no-cross-origin-iframes] [--http-first] [--http-profile <auto|random|chrome|edge|firefox|safari|...>] [--if-none-match <etag>] [--if-modified-since <date>] [--previous-content-hash <hash>] [--export-session] [--header <K: V>]... [--cookie <K=V>]... [--actions] [--force-dynamic] [--flush-timers-ms <ms>] [--dismiss-cookies] [--no-dismiss-cookies] [--expand-clicks <N>] [--accelerate-timers] [--bandwidth-saver] [--asset-cache] [--asset-cache-dir <path>] [--stub-blocked] [--block-analytics] [--block-social-widgets] [--no-block-media] [--no-block-video] [--block-url <pattern>]... [--block-fonts] [--block-trackers] [--block-private-net] [--strict-isolation] [--capture-url <pattern>]... [--nav-timeout-ms <ms>] [--ready-timeout-ms <ms>] [--scroll-to <css>] [--screenshot <out.png>] [--full-page] [--strip-overlays] [--clip <css>] [--viewport-width <px>] [--output-width <px>] [--proxy <url>] [--fallback-proxy <url>] [--headed] [--display :99] [--chrome-bin <path>]");
            #[cfg(feature = "decision")]
            println!("  anthobrowse investigate [<url> | --batch <urls.txt>] [--goal <text>] [--check <id=question>]... [--checks-file <checks.json>] [--input <key=value>]... [--extract <prompt>] [--extract-schema <schema.json>] [--extract-model gemini-flash-lite-latest] [--max-steps 6] [--parallel-branches 1] [--no-hybrid-deterministic] [--concurrency 4] [--workers 2] [--max-contexts-per-worker 4] [--rpm <N>] [--tpm <N>] [--max-tokens <N>] [--timeout-ms <ms>] [--no-backtrack] [--no-multimodal] [--no-xhr] [--allow-private-net] [--strict-isolation] [--provider gemini|openai-compat] [--model gemini-decision-2] [--proxy <url>] [--out <report.json>] [--jsonl <out.jsonl>] [--resume] [--headed] [--display :99] [--chrome-bin <path>]");
            println!("  anthobrowse batch [urls.txt] [--workers 2] [--concurrency 16] [--per-domain-concurrency 2] [--recycle-every 40] [--retries 1] [--timeout 15] [--screenshots 4] [--bandwidth-saver] [--http-first] [--visible-only] [--extract-structured] [--proxy <url>] [--fallback-proxy <url>] [--out <out.jsonl>] [--resume]");
            println!("  anthobrowse mcp [--workers 1] [--no-bandwidth-saver] [--no-http-first] [--chrome-bin <path>]");
            println!("  cargo run --release --example verify");
            Ok(())
        }
    }
}

fn run_setup_cli(args: &[String]) -> Result<()> {
    let mut target_dir: Option<std::path::PathBuf> = None;
    let mut force = false;
    let mut check_only = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" if i + 1 < args.len() => {
                target_dir = Some(std::path::PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--force" => force = true,
            "--check" => check_only = true,
            _ => {}
        }
        i += 1;
    }

    if check_only {
        let bin = anthobrowse::locate_headless_shell_binary()?;
        let ver = anthobrowse::probe_shell_version(&bin)?;
        println!("chrome-headless-shell: {} ({ver})", bin.display());
        return Ok(());
    }

    let bin = anthobrowse::install_headless_shell(target_dir.as_deref(), force)?;
    let ver = anthobrowse::probe_shell_version(&bin)?;
    println!("Ready: {} ({ver})", bin.display());
    Ok(())
}

async fn run_mcp_cli(args: &[String]) -> Result<()> {
    let mut cfg = anthobrowse::McpServerConfig::default();
    let mut http_bind: Option<String> = None;
    let mut auth_token: Option<String> = std::env::var("ANTHOBROWSE_MCP_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--http" if i + 1 < args.len() => {
                http_bind = Some(args[i + 1].clone());
                i += 1;
            }
            "--auth-token" if i + 1 < args.len() => {
                auth_token = Some(args[i + 1].clone());
                i += 1;
            }
            "--workers" if i + 1 < args.len() => {
                cfg.engine_config.worker_processes = args[i + 1].parse().unwrap_or(1);
                i += 1;
            }
            "--no-bandwidth-saver" => cfg.default_bandwidth_saver = false,
            "--no-http-first" => cfg.default_http_first = false,
            "--chrome-bin" if i + 1 < args.len() => {
                cfg.engine_config.binary_path = Some(std::path::PathBuf::from(&args[i + 1]));
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    if let Some(bind_addr) = http_bind {
        anthobrowse::run_mcp_http(&bind_addr, cfg, auth_token).await
    } else {
        anthobrowse::run_mcp_stdio(cfg).await
    }
}

#[cfg(feature = "decision")]
async fn run_investigate_cli(args: &[String]) -> Result<()> {
    use std::io::Write as _;

    let mut url: Option<String> = None;
    let mut batch_file: Option<String> = None;
    let mut goal: Option<String> = None;
    let mut checks: Vec<anthobrowse::AuditCheck> = Vec::new();
    let mut form_inputs: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    let mut extract_prompt: Option<String> = None;
    let mut extract_schema_path: Option<String> = None;
    let mut extract_model = anthobrowse::decision::DEFAULT_EXTRACTION_MODEL.to_string();
    let mut max_steps = 6usize;
    let mut parallel_branches = 1usize;
    let mut hybrid_deterministic_first = true;
    let mut concurrency = 4usize;
    let mut workers = 2usize;
    let mut max_contexts_per_worker = 4usize;
    let mut rpm: Option<u32> = None;
    let mut tpm: Option<u64> = None;
    let mut max_input_tokens: Option<u64> = None;
    let mut max_wall_time_ms: Option<u64> = None;
    let mut enable_backtracking = true;
    let mut multimodal_fallback = true;
    let mut capture_xhr_json = true;
    let mut reconcile_embedded_json = true;
    let mut use_visibility_pass = true;
    let mut allow_private_network = false;
    let mut strict_site_isolation = false;
    let mut provider: Option<String> = None;
    let mut model: Option<String> = None;
    let mut proxy_raw: Option<String> = None;
    let mut profile_raw: Option<String> = None;
    let mut locale_raw: Option<String> = None;
    let mut timezone_raw: Option<String> = None;
    let mut fingerprint_noise = false;
    let mut out_path: Option<String> = None;
    let mut jsonl_path: Option<String> = None;
    let mut resume = false;
    let mut headed = false;
    let mut display: Option<String> = None;
    let mut chrome_bin: Option<std::path::PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--batch" if i + 1 < args.len() => {
                batch_file = Some(args[i + 1].clone());
                i += 1;
            }
            "--goal" if i + 1 < args.len() => {
                goal = Some(args[i + 1].clone());
                i += 1;
            }
            "--check" if i + 1 < args.len() => {
                let raw = &args[i + 1];
                let (id, q) = raw
                    .split_once('=')
                    .or_else(|| raw.split_once(':'))
                    .with_context(|| {
                        format!("--check expects `<id>=<yes/no question>`, got: {raw}")
                    })?;
                checks.push(anthobrowse::AuditCheck::yes_no(id.trim(), q.trim()));
                i += 1;
            }
            "--checks-file" if i + 1 < args.len() => {
                let txt = std::fs::read_to_string(&args[i + 1])
                    .with_context(|| format!("failed to read --checks-file {}", args[i + 1]))?;
                let mut loaded: Vec<anthobrowse::AuditCheck> = serde_json::from_str(&txt)
                    .with_context(|| "invalid JSON array of AuditCheck in --checks-file")?;
                checks.append(&mut loaded);
                i += 1;
            }
            "--input" if i + 1 < args.len() => {
                let raw = &args[i + 1];
                let (k_raw, v_raw) = match raw.split_once('=') {
                    Some((k, v)) => (k.trim().to_string(), v.to_string()),
                    None => (format!("q{}", form_inputs.len() + 1), raw.clone()),
                };
                let clean_k: String = k_raw
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
                    .take(24)
                    .collect();
                let key = if clean_k.is_empty() {
                    format!("q{}", form_inputs.len() + 1)
                } else {
                    clean_k
                };
                form_inputs.insert(key, v_raw);
                i += 1;
            }
            "--extract" if i + 1 < args.len() => {
                extract_prompt = Some(args[i + 1].clone());
                i += 1;
            }
            "--extract-schema" if i + 1 < args.len() => {
                extract_schema_path = Some(args[i + 1].clone());
                i += 1;
            }
            "--extract-model" if i + 1 < args.len() => {
                extract_model = args[i + 1].clone();
                i += 1;
            }
            "--max-steps" if i + 1 < args.len() => {
                max_steps = args[i + 1].parse().unwrap_or(6);
                i += 1;
            }
            "--parallel-branches" if i + 1 < args.len() => {
                parallel_branches = args[i + 1].parse().unwrap_or(1);
                i += 1;
            }
            "--no-hybrid-deterministic" => hybrid_deterministic_first = false,
            "--concurrency" | "-c" if i + 1 < args.len() => {
                concurrency = args[i + 1].parse().unwrap_or(4);
                i += 1;
            }
            "--workers" if i + 1 < args.len() => {
                workers = args[i + 1].parse().unwrap_or(2);
                i += 1;
            }
            "--max-contexts-per-worker" if i + 1 < args.len() => {
                max_contexts_per_worker = args[i + 1].parse().unwrap_or(4);
                i += 1;
            }
            "--rpm" if i + 1 < args.len() => {
                rpm = args[i + 1].parse().ok();
                i += 1;
            }
            "--tpm" if i + 1 < args.len() => {
                tpm = args[i + 1].parse().ok();
                i += 1;
            }
            "--max-tokens" if i + 1 < args.len() => {
                max_input_tokens = args[i + 1].parse().ok();
                i += 1;
            }
            "--timeout-ms" if i + 1 < args.len() => {
                max_wall_time_ms = args[i + 1].parse().ok();
                i += 1;
            }
            "--no-backtrack" => enable_backtracking = false,
            "--no-multimodal" => multimodal_fallback = false,
            "--no-xhr" => capture_xhr_json = false,
            "--no-reconcile-embedded" => reconcile_embedded_json = false,
            "--no-visibility-pass" => use_visibility_pass = false,
            "--allow-private-net" => allow_private_network = true,
            "--strict-isolation" => strict_site_isolation = true,
            "--resume" => resume = true,
            "--provider" if i + 1 < args.len() => {
                provider = Some(args[i + 1].clone());
                i += 1;
            }
            "--model" if i + 1 < args.len() => {
                model = Some(args[i + 1].clone());
                i += 1;
            }
            "--proxy" if i + 1 < args.len() => {
                proxy_raw = Some(args[i + 1].clone());
                i += 1;
            }
            "--profile" if i + 1 < args.len() => {
                profile_raw = Some(args[i + 1].clone());
                i += 1;
            }
            "--locale" if i + 1 < args.len() => {
                locale_raw = Some(args[i + 1].clone());
                i += 1;
            }
            "--timezone" if i + 1 < args.len() => {
                timezone_raw = Some(args[i + 1].clone());
                i += 1;
            }
            "--fingerprint-noise" => fingerprint_noise = true,
            "--out" if i + 1 < args.len() => {
                out_path = Some(args[i + 1].clone());
                i += 1;
            }
            "--jsonl" if i + 1 < args.len() => {
                jsonl_path = Some(args[i + 1].clone());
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

    let default_goal = goal.unwrap_or_default();
    let mut targets: Vec<(String, String)> = if let Some(path) = batch_file {
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read batch file {path}"))?;
        let mut list = Vec::new();
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((u, g)) = trimmed.split_once('\t') {
                list.push((u.trim().to_string(), g.trim().to_string()));
            } else if !default_goal.is_empty() || !checks.is_empty() {
                list.push((trimmed.to_string(), default_goal.clone()));
            } else {
                bail!(
                    "Batch line missing tab-separated goal and no --goal or --check given: {trimmed}"
                );
            }
        }
        list
    } else {
        let u = url.context("Missing <url> or --batch <urls.txt> for `anthobrowse investigate`")?;
        if default_goal.is_empty() && checks.is_empty() {
            bail!("Missing --goal <text> or --check <id=question> for `anthobrowse investigate`");
        }
        vec![(u, default_goal)]
    };

    if resume {
        let Some(ref jl) = jsonl_path else {
            bail!("--resume requires --jsonl <out.jsonl>");
        };
        let done_keys = anthobrowse::load_completed_jsonl_keys(std::path::Path::new(jl))?;
        let before = targets.len();
        targets.retain(|(u, g)| {
            let eff_g = anthobrowse::resolve_effective_goal(g, &checks);
            let cu = anthobrowse::canonicalize_visit_url(u);
            !done_keys.contains(&(u.clone(), eff_g.clone())) && !done_keys.contains(&(cu, eff_g))
        });
        eprintln!(
            "Resume ({jl}): skipped {} already-completed target(s), {} remaining.",
            before.saturating_sub(targets.len()),
            targets.len()
        );
        if targets.is_empty() {
            println!("[]");
            return Ok(());
        }
    }

    let mut jsonl_writer = match jsonl_path {
        Some(ref jl) => {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .append(resume)
                .truncate(!resume)
                .open(jl)
                .with_context(|| format!("failed to open --jsonl output {jl}"))?;
            Some(std::io::BufWriter::new(file))
        }
        None => None,
    };

    let response_schema = match extract_schema_path {
        Some(ref p) => {
            let raw = std::fs::read_to_string(p)
                .with_context(|| format!("failed to read --extract-schema {p}"))?;
            Some(serde_json::from_str(&raw).context("invalid JSON in --extract-schema")?)
        }
        None => None,
    };
    let extract = extract_prompt.map(|prompt| anthobrowse::ExtractionSpec {
        prompt,
        response_schema,
        model: extract_model,
    });

    let client =
        anthobrowse::build_backend_from_env(provider.as_deref(), model.as_deref(), rpm, tpm)?;

    let proxy = proxy_raw.as_deref().map(UpstreamProxy::parse).transpose()?;
    let sess_opts = SessionOptions {
        proxy,
        profile: profile_raw,
        timezone: timezone_raw,
        locale: locale_raw,
        fingerprint_noise,
        ..Default::default()
    };
    let opts = anthobrowse::InvestigationOptions {
        max_steps,
        hybrid_deterministic_first,
        parallel_branches,
        enable_backtracking,
        multimodal_fallback,
        capture_xhr_json,
        reconcile_embedded_json,
        use_visibility_pass,
        allow_private_network,
        form_inputs,
        max_input_tokens,
        max_wall_time_ms,
        checks,
        extract,
        session: sess_opts,
        ..Default::default()
    };

    let engine = AnthoEngine::launch(EngineConfig {
        binary_path: chrome_bin,
        worker_processes: workers,
        max_contexts_per_worker,
        strict_site_isolation,
        browser_mode: if headed {
            BrowserMode::HeadedChrome { display }
        } else {
            BrowserMode::HeadlessShell0Fps
        },
        ..Default::default()
    })
    .await?;

    let reports = anthobrowse::investigate_batch_with_sink(
        &engine,
        &client,
        targets,
        concurrency,
        opts,
        |rep| {
            if let Some(ref mut w) = jsonl_writer {
                if let Ok(line) = serde_json::to_string(rep) {
                    let _ = writeln!(w, "{line}");
                    let _ = w.flush();
                }
            }
        },
    )
    .await;

    let json_text = if reports.len() == 1 {
        serde_json::to_string_pretty(&reports[0])?
    } else {
        serde_json::to_string_pretty(&reports)?
    };
    if let Some(path) = out_path {
        std::fs::write(&path, &json_text)?;
        eprintln!("Wrote investigation report(s) to {path}");
    }
    println!("{json_text}");
    Ok(())
}

async fn run_batch_cli(args: &[String]) -> Result<()> {
    let mut cfg = BatchConfig {
        urls_file: "examples/urls.example.txt".to_string(),
        workers: 2,
        concurrency: 16,
        per_domain_concurrency: 2,
        recycle_every: 35,
        timeout_secs: 15,
        retries: 1,
        sample_screenshots: 4,
        proxy: None,
        fallback_proxy: None,
        bandwidth_saver: false,
        http_first: false,
        visible_only: false,
        extract_structured: false,
        out_jsonl: None,
        resume: false,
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
            "--per-domain-concurrency" if i + 1 < args.len() => {
                cfg.per_domain_concurrency = args[i + 1].parse().unwrap_or(2);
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
            "--retries" if i + 1 < args.len() => {
                cfg.retries = args[i + 1].parse().unwrap_or(1);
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
            "--fallback-proxy" if i + 1 < args.len() => {
                cfg.fallback_proxy = Some(args[i + 1].clone());
                i += 1;
            }
            "--out" | "--jsonl" if i + 1 < args.len() => {
                cfg.out_jsonl = Some(args[i + 1].clone());
                i += 1;
            }
            "--resume" => cfg.resume = true,
            "--bandwidth-saver" => cfg.bandwidth_saver = true,
            "--http-first" => cfg.http_first = true,
            "--visible-only" => cfg.visible_only = true,
            "--extract-structured" => cfg.extract_structured = true,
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
    let mut metrics_http: Option<String> = None;
    let mut workers = 2usize;
    let mut max_workers: Option<usize> = None;
    let mut idle_scale_down_secs = 120u64;
    let mut domain_profiles_path: Option<std::path::PathBuf> = None;
    let mut session_store_path: Option<std::path::PathBuf> = None;
    let mut api_token: Option<String> = std::env::var("ANTHOBROWSE_API_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let mut recycle_every = 500u64;
    let mut max_contexts_per_worker = 4usize;
    let mut prewarm_tabs_per_worker = 1usize;
    let mut js_max_old_space_mb = 256u32;
    let mut asset_cache_mb = 64usize;
    let mut asset_cache_dir: Option<std::path::PathBuf> = None;
    let mut asset_cache_disk_mb = 512usize;
    let mut asset_cache_ttl_secs = 86_400u64;
    let mut fallback_proxy_raw: Option<String> = None;
    let mut fallback_proxy_ttl_secs = 3_600u64;
    let mut strict_site_isolation = false;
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
            "--metrics-http" if i + 1 < args.len() => {
                metrics_http = Some(args[i + 1].clone());
                i += 1;
            }
            "--api-token" if i + 1 < args.len() => {
                api_token = Some(args[i + 1].clone());
                i += 1;
            }
            "--workers" if i + 1 < args.len() => {
                workers = args[i + 1].parse().unwrap_or(2);
                i += 1;
            }
            "--max-workers" if i + 1 < args.len() => {
                max_workers = args[i + 1].parse().ok();
                i += 1;
            }
            "--idle-scale-down-secs" if i + 1 < args.len() => {
                idle_scale_down_secs = args[i + 1].parse().unwrap_or(120);
                i += 1;
            }
            "--domain-profiles" if i + 1 < args.len() => {
                domain_profiles_path = Some(std::path::PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--session-store" if i + 1 < args.len() => {
                session_store_path = Some(std::path::PathBuf::from(&args[i + 1]));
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
            "--prewarm-tabs" if i + 1 < args.len() => {
                prewarm_tabs_per_worker = args[i + 1].parse().unwrap_or(1);
                i += 1;
            }
            "--js-max-heap-mb" if i + 1 < args.len() => {
                js_max_old_space_mb = args[i + 1].parse().unwrap_or(256);
                i += 1;
            }
            "--asset-cache-mb" if i + 1 < args.len() => {
                asset_cache_mb = args[i + 1].parse().unwrap_or(64);
                i += 1;
            }
            "--asset-cache-dir" if i + 1 < args.len() => {
                asset_cache_dir = Some(std::path::PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--asset-cache-disk-mb" if i + 1 < args.len() => {
                asset_cache_disk_mb = args[i + 1].parse().unwrap_or(512);
                i += 1;
            }
            "--asset-cache-ttl-secs" if i + 1 < args.len() => {
                asset_cache_ttl_secs = args[i + 1].parse().unwrap_or(86_400);
                i += 1;
            }
            "--fallback-proxy" if i + 1 < args.len() => {
                fallback_proxy_raw = Some(args[i + 1].clone());
                i += 1;
            }
            "--fallback-proxy-ttl-secs" if i + 1 < args.len() => {
                fallback_proxy_ttl_secs = args[i + 1].parse().unwrap_or(3_600);
                i += 1;
            }
            "--strict-isolation" => strict_site_isolation = true,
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

    let fallback_proxy = fallback_proxy_raw
        .as_deref()
        .map(UpstreamProxy::parse)
        .transpose()?;
    let browser_mode = if headed {
        BrowserMode::HeadedChrome { display }
    } else {
        BrowserMode::HeadlessShell0Fps
    };
    let engine = AnthoEngine::launch(EngineConfig {
        binary_path: chrome_bin,
        worker_processes: workers,
        max_worker_processes: max_workers.unwrap_or(0),
        idle_scale_down_secs,
        domain_profiles_path,
        session_store_path,
        max_crawls_per_worker: recycle_every,
        browser_mode,
        js_max_old_space_mb,
        max_contexts_per_worker,
        prewarm_tabs_per_worker,
        strict_site_isolation,
        asset_cache_mb,
        asset_cache_dir,
        asset_cache_disk_mb,
        asset_cache_ttl_secs,
        fallback_proxy,
        fallback_proxy_ttl_secs,
        ..Default::default()
    })
    .await?;

    let bound = serve_tcp(&tcp_bind, engine.clone()).await?;
    println!(
        "Anthobrowse Binary Multiplexed Daemon listening on tcp://{bound} (workers={workers}, max_workers={}, max_contexts_per_worker={max_contexts_per_worker}, recycle_every={recycle_every}, asset_cache_mb={asset_cache_mb})",
        max_workers.unwrap_or(workers)
    );
    if let Some(ref m_addr) = metrics_http {
        let auth_enabled = api_token.as_deref().is_some_and(|t| !t.trim().is_empty());
        let m_bound =
            anthobrowse::serve_metrics_http_with_token(m_addr, engine.clone(), api_token).await?;
        println!(
            "Anthobrowse Observability & HTTP API listening on http://{m_bound} (GET /healthz, /metrics, /metrics.json; POST /crawl, /crawl/batch; bearer_auth={auth_enabled})"
        );
    }

    #[cfg(unix)]
    if let Some(ref sock) = unix_sock {
        anthobrowse::serve_unix(std::path::Path::new(sock), engine.clone()).await?;
        println!("Anthobrowse Unix Domain Socket listening on unix://{sock}");
    }
    #[cfg(not(unix))]
    if unix_sock.is_some() {
        println!("Note: --unix socket binding is enabled on Linux/macOS builds.");
    }

    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await?;
    }
    eprintln!("Shutting down Anthobrowse daemon...");
    engine.shutdown().await;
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
    let mut timezone: Option<String> = None;
    let mut profile: Option<String> = None;
    let mut locale: Option<String> = None;
    let mut fingerprint_noise = false;
    let mut output_width: Option<u32> = None;
    let mut proxy_raw: Option<String> = None;
    let mut fallback_proxy_raw: Option<String> = None;
    let mut visible_only = false;
    let mut include_markdown = false;
    let mut main_content_only = false;
    let mut extract_structured = false;
    let mut include_cross_origin_iframes = true;
    let mut http_first = false;
    let mut http_profile = anthobrowse::HttpProfile::Auto;
    let mut decision_escalate = false;
    #[allow(unused_variables)]
    let mut escalation_goal: Option<String> = None;
    #[allow(unused_variables)]
    let mut escalation_threshold: f64 = 0.55;
    let mut include_actions = false;
    let mut include_html = false;
    let mut include_visible_html = false;
    let mut compact_html = false;
    let mut force_dynamic = false;
    let mut accelerate_timers = false;
    let mut block_media_during_crawl = true;
    let mut block_video = true;
    let mut block_fonts = false;
    let mut block_trackers = false;
    let mut block_analytics_keep_gtm = false;
    let mut block_social_and_widgets = false;
    let mut stub_blocked_resources = false;
    let mut use_shared_cache = false;
    let mut asset_cache_dir: Option<std::path::PathBuf> = None;
    let mut block_private_network = false;
    let mut strict_site_isolation = false;
    let mut nav_timeout_ms: Option<u64> = None;
    let mut ready_timeout_ms: Option<u64> = None;
    let mut headed = false;
    let mut use_firefox = false;
    let mut display: Option<String> = None;
    let mut chrome_bin: Option<std::path::PathBuf> = None;
    let mut firefox_bin: Option<std::path::PathBuf> = None;
    let mut flush_timers_ms: Option<u64> = None;
    let mut dismiss_cookies: Option<bool> = None;
    let mut expand_clicks: Option<usize> = None;
    let mut if_none_match: Option<String> = None;
    let mut if_modified_since: Option<String> = None;
    let mut previous_content_hash: Option<String> = None;
    let mut export_session = false;
    let mut extra_headers: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    let mut cli_cookies: Vec<(String, String)> = Vec::new();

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
            "--actions" => include_actions = true,
            "--visible-html" => include_visible_html = true,
            "--compact-html" => compact_html = true,
            "--visible-only" => visible_only = true,
            "--markdown" => include_markdown = true,
            "--main-content-only" => main_content_only = true,
            "--extract-structured" => extract_structured = true,
            "--force-dynamic" => force_dynamic = true,
            "--accelerate-timers" => accelerate_timers = true,
            "--flush-timers-ms" if i + 1 < args.len() => {
                flush_timers_ms = args[i + 1].parse().ok();
                i += 1;
            }
            "--dismiss-cookies" => dismiss_cookies = Some(true),
            "--no-dismiss-cookies" => dismiss_cookies = Some(false),
            "--expand-clicks" if i + 1 < args.len() => {
                expand_clicks = args[i + 1].parse().ok();
                i += 1;
            }
            "--if-none-match" if i + 1 < args.len() => {
                if_none_match = Some(args[i + 1].clone());
                i += 1;
            }
            "--if-modified-since" if i + 1 < args.len() => {
                if_modified_since = Some(args[i + 1].clone());
                i += 1;
            }
            "--previous-content-hash" if i + 1 < args.len() => {
                previous_content_hash = Some(args[i + 1].clone());
                i += 1;
            }
            "--export-session" => export_session = true,
            "--header" | "-H" if i + 1 < args.len() => {
                if let Some((k, v)) = args[i + 1].split_once(':') {
                    extra_headers.insert(k.trim().to_string(), v.trim().to_string());
                }
                i += 1;
            }
            "--cookie" if i + 1 < args.len() => {
                if let Some((k, v)) = args[i + 1].split_once('=') {
                    cli_cookies.push((k.trim().to_string(), v.trim().to_string()));
                }
                i += 1;
            }
            "--bandwidth-saver" => {
                block_fonts = true;
                block_analytics_keep_gtm = true;
                block_social_and_widgets = true;
                stub_blocked_resources = true;
                use_shared_cache = true;
            }
            "--block-analytics" => block_analytics_keep_gtm = true,
            "--block-social-widgets" => block_social_and_widgets = true,
            "--stub-blocked" => stub_blocked_resources = true,
            "--asset-cache" => use_shared_cache = true,
            "--asset-cache-dir" if i + 1 < args.len() => {
                asset_cache_dir = Some(std::path::PathBuf::from(&args[i + 1]));
                use_shared_cache = true;
                i += 1;
            }
            "--no-block-media" => block_media_during_crawl = false,
            "--no-block-video" => block_video = false,
            "--block-fonts" => block_fonts = true,
            "--block-trackers" => block_trackers = true,
            "--block-private-net" => block_private_network = true,
            "--strict-isolation" => strict_site_isolation = true,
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
            "--timezone" if i + 1 < args.len() => {
                timezone = Some(args[i + 1].clone());
                i += 1;
            }
            "--profile" if i + 1 < args.len() => {
                profile = Some(args[i + 1].clone());
                i += 1;
            }
            "--locale" if i + 1 < args.len() => {
                locale = Some(args[i + 1].clone());
                i += 1;
            }
            "--fingerprint-noise" => fingerprint_noise = true,
            "--output-width" if i + 1 < args.len() => {
                output_width = args[i + 1].parse().ok();
                i += 1;
            }
            "--proxy" if i + 1 < args.len() => {
                proxy_raw = Some(args[i + 1].clone());
                i += 1;
            }
            "--fallback-proxy" if i + 1 < args.len() => {
                fallback_proxy_raw = Some(args[i + 1].clone());
                i += 1;
            }
            "--http-first" => http_first = true,
            "--http-profile" if i + 1 < args.len() => {
                http_profile = anthobrowse::HttpProfile::parse(&args[i + 1])?;
                i += 1;
            }
            "--decision-escalate" => decision_escalate = true,
            "--escalation-goal" if i + 1 < args.len() => {
                escalation_goal = Some(args[i + 1].clone());
                i += 1;
            }
            "--escalation-threshold" if i + 1 < args.len() => {
                escalation_threshold = args[i + 1].parse().unwrap_or(0.55);
                i += 1;
            }
            "--no-cross-origin-iframes" => include_cross_origin_iframes = false,
            "--headed" => headed = true,
            "--display" if i + 1 < args.len() => {
                display = Some(args[i + 1].clone());
                i += 1;
            }
            "--chrome-bin" if i + 1 < args.len() => {
                chrome_bin = Some(std::path::PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--firefox-bin" if i + 1 < args.len() => {
                firefox_bin = Some(std::path::PathBuf::from(&args[i + 1]));
                use_firefox = true;
                i += 1;
            }
            "--engine" if i + 1 < args.len() => {
                match args[i + 1].trim().to_ascii_lowercase().as_str() {
                    "firefox" | "gecko" | "bidi" => use_firefox = true,
                    "chrome" | "chromium" => use_firefox = false,
                    other => {
                        anyhow::bail!("Unknown --engine '{other}' (expected chrome or firefox)")
                    }
                }
                i += 1;
            }
            arg if !arg.starts_with('-') && url.is_none() => url = Some(arg.to_string()),
            _ => {}
        }
        i += 1;
    }

    let target_url = url.context("Missing <url> for `anthobrowse crawl <url>`")?;
    let defaults = SessionOptions::default();

    type PrefetchedDoc = (String, Vec<(String, String)>, String);
    let mut prefetched_doc: Option<PrefetchedDoc> = None;
    let mut prefetched_etag: Option<String> = None;
    let mut prefetched_last_modified: Option<String> = None;
    let mut use_fallback = false;
    if http_first || if_none_match.is_some() || if_modified_since.is_some() {
        let force_browser = screenshot_path.is_some()
            || include_actions
            || force_dynamic
            || !selectors.is_empty()
            || ready_selector.is_some()
            || expand_clicks.is_some_and(|c| c > 0);
        let cookie_header = (!cli_cookies.is_empty()).then(|| {
            cli_cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; ")
        });
        let cond = anthobrowse::ConditionalHeaders {
            if_none_match: if_none_match.clone(),
            if_modified_since: if_modified_since.clone(),
            cookie_header,
            user_agent: None,
            extra_headers: extra_headers.clone(),
            http_profile,
        };
        if let Ok(outcome) = anthobrowse::fetch_http_first_conditional(
            &target_url,
            proxy_raw.clone(),
            !block_private_network,
            nav_timeout_ms.unwrap_or(defaults.navigation_timeout_ms),
            force_browser,
            cond,
        )
        .await
        {
            match outcome {
                anthobrowse::HttpFirstOutcome::NotModified {
                    final_url,
                    etag,
                    last_modified,
                    ..
                } => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "url": final_url,
                            "not_modified": true,
                            "etag": etag,
                            "last_modified": last_modified,
                            "telemetry": {
                                "main_status_code": 304,
                                "network_requests": 1,
                                "network_encoded_bytes": 0,
                                "http_first_hit": true
                            }
                        }))?
                    );
                    return Ok(());
                }
                anthobrowse::HttpFirstOutcome::StaticReady {
                    final_url,
                    status,
                    title,
                    html,
                    visible_page,
                    encoded_bytes,
                    etag,
                    last_modified,
                } => {
                    let structured_for_gate = if extract_structured || decision_escalate {
                        Some(anthobrowse::extract_structured_from_html(&html))
                    } else {
                        None
                    };
                    #[allow(unused_mut)]
                    let mut escalated_by_decision = false;
                    #[cfg(not(feature = "decision"))]
                    let _ = (&escalation_goal, escalation_threshold);
                    #[cfg(feature = "decision")]
                    if decision_escalate {
                        let vis_text = visible_page.to_markdown(title.as_deref(), Some(&final_url));
                        let sd_ref = structured_for_gate.as_ref().cloned().unwrap_or_default();
                        if anthobrowse::is_borderline_static_html(
                            &html,
                            &vis_text,
                            &sd_ref,
                            escalation_goal.as_deref(),
                        ) {
                            if let Ok(backend) =
                                anthobrowse::build_backend_from_env(None, None, None, None)
                            {
                                if let Ok(dec) = anthobrowse::decide_browser_escalation(
                                    &backend,
                                    &final_url,
                                    &html,
                                    &vis_text,
                                    &sd_ref,
                                    escalation_goal.as_deref(),
                                    escalation_threshold,
                                )
                                .await
                                {
                                    if dec.escalate {
                                        prefetched_etag = etag.clone();
                                        prefetched_last_modified = last_modified.clone();
                                        escalated_by_decision = true;
                                    }
                                }
                            }
                        }
                    }
                    if !escalated_by_decision {
                        let structured_data = if extract_structured {
                            structured_for_gate
                        } else {
                            None
                        };
                        let content_hash = anthobrowse::compute_content_hash(
                            Some(&visible_page),
                            structured_data.as_ref(),
                            Some(&html),
                        );
                        let unchanged = previous_content_hash
                            .as_deref()
                            .zip(content_hash.as_deref())
                            .is_some_and(|(prev, cur)| prev == cur);
                        let markdown = (!unchanged && include_markdown)
                            .then(|| visible_page.to_markdown(title.as_deref(), Some(&final_url)));
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "url": final_url,
                                "title": title.unwrap_or_default(),
                                "not_modified": unchanged,
                                "content_hash": content_hash,
                                "etag": etag,
                                "last_modified": last_modified,
                                "html": if !unchanged && include_html { Some(html) } else { None },
                                "visible_page": if !unchanged && visible_only { Some(visible_page) } else { None },
                                "markdown": markdown,
                                "structured_data": if !unchanged { structured_data } else { None },
                                "telemetry": {
                                    "main_status_code": status,
                                    "network_requests": 1,
                                    "network_encoded_bytes": encoded_bytes,
                                    "http_first_hit": true
                                }
                            }))?
                        );
                        return Ok(());
                    }
                }
                anthobrowse::HttpFirstOutcome::Blocked { .. } if fallback_proxy_raw.is_some() => {
                    use_fallback = true;
                }
                anthobrowse::HttpFirstOutcome::NeedsBrowser {
                    final_url,
                    headers,
                    body_base64,
                    etag,
                    last_modified,
                    ..
                } => {
                    prefetched_doc = Some((final_url, headers, body_base64));
                    prefetched_etag = etag;
                    prefetched_last_modified = last_modified;
                }
                _ => {}
            }
        }
    }

    if use_firefox {
        let ff_engine = anthobrowse::FirefoxEngine::launch(anthobrowse::FirefoxConfig {
            binary_path: firefox_bin,
        })
        .await?;
        let active_proxy_raw = if use_fallback {
            fallback_proxy_raw.as_deref()
        } else {
            proxy_raw.as_deref()
        };
        let proxy = active_proxy_raw.map(UpstreamProxy::parse).transpose()?;
        let target_host = target_url
            .split_once("://")
            .map(|(_, r)| r)
            .unwrap_or(&target_url)
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("")
            .split(':')
            .next()
            .unwrap_or("")
            .to_string();
        let initial_cookies: Vec<anthobrowse::SessionCookie> = cli_cookies
            .iter()
            .map(|(k, v)| anthobrowse::SessionCookie {
                name: k.clone(),
                value: v.clone(),
                domain: target_host.clone(),
                path: "/".to_string(),
                secure: target_url.starts_with("https://"),
                ..Default::default()
            })
            .collect();
        let ff_opts = SessionOptions {
            proxy,
            block_private_network,
            navigation_timeout_ms: nav_timeout_ms.unwrap_or(defaults.navigation_timeout_ms),
            ready_timeout_ms: ready_timeout_ms.unwrap_or(defaults.ready_timeout_ms),
            viewport_width,
            timezone: timezone.clone(),
            profile: profile.clone(),
            locale: locale.clone(),
            fingerprint_noise,
            extra_headers: extra_headers.clone(),
            initial_cookies,
            ..defaults.clone()
        };
        let ff_sess = ff_engine.new_session(ff_opts).await?;
        ff_sess
            .goto_ready(&target_url, None, ready_selector.as_deref())
            .await?;
        if dismiss_cookies == Some(true) || force_dynamic {
            let _ = ff_sess.dismiss_cookie_banners().await;
        }
        let visible_page = ff_sess
            .extract_visible(VisibleExtractOptions {
                include_cross_origin_iframes: false,
                main_content_only,
                ..Default::default()
            })
            .await?;
        let title = ff_sess
            .evaluate("document.title")
            .await
            .ok()
            .and_then(|v| v.as_str().map(str::to_string));
        let structured_data = if extract_structured {
            ff_sess.extract_structured().await.ok()
        } else {
            None
        };
        let html_res = if include_html || include_visible_html {
            Some(
                ff_sess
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
        let actions = if include_actions {
            Some(
                ff_sess
                    .probe_actions(&anthobrowse::ActionProbeOptions::default())
                    .await?,
            )
        } else {
            None
        };
        let visibility = if selectors.is_empty() {
            Vec::new()
        } else {
            let refs: Vec<&str> = selectors.iter().map(String::as_str).collect();
            ff_sess.query_visibility(&refs).await?
        };
        let mut screenshot_saved: Option<String> = None;
        if let Some(ref sp) = screenshot_path {
            let fmt = ImageFormat::from_path(sp);
            let bytes = ff_sess
                .capture_screenshot(ScreenshotOptions {
                    format: fmt,
                    full_page,
                    strip_overlays,
                    output_width,
                    ..Default::default()
                })
                .await?;
            std::fs::write(sp, &bytes)?;
            screenshot_saved = Some(sp.clone());
        }
        let exported_session = if export_session {
            ff_sess.export_session().await.ok()
        } else {
            None
        };
        let telemetry = ff_sess.telemetry();
        let content_hash = anthobrowse::compute_content_hash(
            Some(&visible_page),
            structured_data.as_ref(),
            html_res.as_ref().and_then(|h| h.html.as_deref()),
        );
        let not_modified = previous_content_hash
            .as_deref()
            .zip(content_hash.as_deref())
            .is_some_and(|(prev, cur)| prev == cur);
        let _ = ff_sess.close().await;
        ff_engine.shutdown();

        let markdown =
            include_markdown.then(|| visible_page.to_markdown(title.as_deref(), Some(&target_url)));
        let out = serde_json::json!({
            "url": target_url,
            "engine": "firefox",
            "browser_version": ff_engine.browser_version,
            "title": title,
            "visible_page": visible_page,
            "markdown": markdown,
            "structured_data": structured_data,
            "html": html_res.as_ref().and_then(|h| h.html.as_ref()),
            "visible_html": html_res.as_ref().and_then(|h| h.visible_html.as_ref()),
            "actions": actions,
            "visibility": visibility,
            "screenshot": screenshot_saved,
            "content_hash": content_hash,
            "not_modified": not_modified,
            "session": exported_session,
            "telemetry": telemetry,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    let engine = AnthoEngine::launch(EngineConfig {
        binary_path: chrome_bin,
        strict_site_isolation,
        asset_cache_dir,
        prewarm_tabs_per_worker: 0,
        browser_mode: if headed {
            BrowserMode::HeadedChrome { display }
        } else {
            BrowserMode::HeadlessShell0Fps
        },
        ..Default::default()
    })
    .await?;

    let active_proxy_raw = if use_fallback {
        fallback_proxy_raw.as_deref()
    } else {
        proxy_raw.as_deref()
    };
    let proxy = active_proxy_raw.map(UpstreamProxy::parse).transpose()?;
    let has_captures = !capture_url_patterns.is_empty();
    let target_host = target_url
        .split_once("://")
        .map(|(_, r)| r)
        .unwrap_or(&target_url)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_string();
    let initial_cookies: Vec<anthobrowse::SessionCookie> = cli_cookies
        .iter()
        .map(|(k, v)| anthobrowse::SessionCookie {
            name: k.clone(),
            value: v.clone(),
            domain: target_host.clone(),
            path: "/".to_string(),
            secure: target_url.starts_with("https://"),
            ..Default::default()
        })
        .collect();
    let make_opts = |p: Option<UpstreamProxy>| SessionOptions {
        proxy: p,
        accelerate_timers,
        block_media_during_crawl,
        block_video,
        block_fonts,
        block_trackers,
        block_analytics_keep_gtm,
        block_social_and_widgets,
        stub_blocked_resources,
        use_shared_cache,
        block_private_network,
        navigation_timeout_ms: nav_timeout_ms.unwrap_or(defaults.navigation_timeout_ms),
        ready_timeout_ms: ready_timeout_ms.unwrap_or(defaults.ready_timeout_ms),
        extra_blocked_urls: extra_blocked_urls.clone(),
        capture_url_patterns: capture_url_patterns.clone(),
        viewport_width,
        timezone: timezone.clone(),
        profile: profile.clone(),
        locale: locale.clone(),
        fingerprint_noise,
        extra_headers: extra_headers.clone(),
        initial_cookies: initial_cookies.clone(),
        ..defaults.clone()
    };

    let mut session = engine.new_session(make_opts(proxy)).await?;
    let nav_res = if let Some((final_url, headers, body_b64)) = prefetched_doc.take() {
        session.goto_document(&final_url, &headers, &body_b64).await
    } else {
        session
            .goto_ready(&target_url, None, ready_selector.as_deref())
            .await
    };
    if let Err(err) = nav_res {
        if !use_fallback && fallback_proxy_raw.is_some() && session.telemetry().blocked_by.is_some()
        {
            let _ = session.close().await;
            let fb = fallback_proxy_raw
                .as_deref()
                .map(UpstreamProxy::parse)
                .transpose()?;
            session = engine.new_session(make_opts(fb)).await?;
            session
                .goto_ready(&target_url, None, ready_selector.as_deref())
                .await?;
        } else {
            return Err(err);
        }
    }
    if force_dynamic {
        let mut dl = DynamicLoadOptions::default();
        if let Some(ms) = flush_timers_ms {
            dl.flush_deferred_timers_ms = ms;
        }
        if let Some(dc) = dismiss_cookies {
            dl.dismiss_cookies = dc;
        }
        if let Some(clicks) = expand_clicks {
            dl.max_expand_clicks = clicks;
        }
        session.force_dynamic_load(&dl).await?;
    } else {
        if let Some(ms) = flush_timers_ms.filter(|&v| v > 0) {
            let _ = session.flush_deferred_timers(ms, 2_000).await?;
        }
        if dismiss_cookies == Some(true) {
            let _ = session.dismiss_cookie_banners().await?;
        }
        if let Some(clicks) = expand_clicks.filter(|&v| v > 0) {
            let _ = session.expand_dynamic_disclosures(clicks).await?;
        }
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
    let visible_page = if visible_only || include_markdown {
        Some(
            session
                .extract_visible(VisibleExtractOptions {
                    include_cross_origin_iframes,
                    main_content_only,
                    ..Default::default()
                })
                .await?,
        )
    } else {
        None
    };
    let structured_data = if extract_structured {
        Some(session.extract_structured().await?)
    } else {
        None
    };
    let actions = if include_actions {
        Some(
            session
                .probe_actions(&anthobrowse::ActionProbeOptions::default())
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

    let session_state = if export_session {
        session.export_session_handoff(None).await.ok()
    } else {
        None
    };
    let telemetry = session.telemetry();
    session.close().await?;

    let content_hash = anthobrowse::compute_content_hash(
        visible_page.as_ref(),
        structured_data.as_ref(),
        html_res.as_ref().and_then(|h| h.html.as_deref()),
    );
    let unchanged = previous_content_hash
        .as_deref()
        .zip(content_hash.as_deref())
        .is_some_and(|(prev, cur)| prev == cur);

    let markdown = if include_markdown {
        visible_page.as_ref().map(|vp| {
            vp.to_markdown(
                (!title.is_empty()).then_some(title.as_str()),
                Some(&target_url),
            )
        })
    } else {
        None
    };

    let output = json!({
        "url": target_url,
        "title": title,
        "not_modified": unchanged,
        "content_hash": content_hash,
        "etag": prefetched_etag,
        "last_modified": prefetched_last_modified,
        "session_state": session_state,
        "telemetry": telemetry,
        "html": html_res.as_ref().and_then(|r| r.html.as_ref()),
        "visible_html": html_res.as_ref().and_then(|r| r.visible_html.as_ref()),
        "visibility": visibility,
        "visible_page": if visible_only { visible_page } else { None },
        "markdown": markdown,
        "structured_data": structured_data,
        "actions": actions,
        "captured_responses": captured_responses,
        "screenshot": saved_screenshot,
    });
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}
