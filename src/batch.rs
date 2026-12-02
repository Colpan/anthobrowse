use anthobrowse::{
    AnthoEngine, ElementVisibility, EngineConfig, ImageFormat, ScreenshotOptions, SessionOptions,
    SessionTelemetry, UpstreamProxy,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

#[derive(Clone, Debug)]
pub struct BatchConfig {
    pub urls_file: String,
    pub workers: usize,
    pub concurrency: usize,
    pub recycle_every: u64,
    pub timeout_secs: u64,
    pub sample_screenshots: usize,
    pub proxy: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UrlCrawlRecord {
    pub index: usize,
    pub input_url: String,
    pub final_url: Option<String>,
    pub outcome: String, // "ok" | "challenge_or_blocked" | "timeout_or_net_error"
    pub error: Option<String>,
    pub elapsed_ms: f64,
    pub title: Option<String>,
    pub framework_hint: Option<String>,
    pub dom_total_elements: u64,
    pub dom_hidden_elements: u64,
    pub active_overlays_count: u64,
    #[serde(default)]
    pub overlay_previews: Vec<String>,
    #[serde(default)]
    pub key_elements: Vec<ElementVisibility>,
    pub screenshot_saved: Option<String>,
    pub telemetry: Option<SessionTelemetry>,
}

impl UrlCrawlRecord {
    fn failed(index: usize, input_url: String, elapsed_ms: f64, error: String) -> Self {
        Self {
            index,
            input_url,
            final_url: None,
            outcome: "timeout_or_net_error".to_string(),
            error: Some(error),
            elapsed_ms,
            title: None,
            framework_hint: None,
            dom_total_elements: 0,
            dom_hidden_elements: 0,
            active_overlays_count: 0,
            overlay_previews: Vec::new(),
            key_elements: Vec::new(),
            screenshot_saved: None,
            telemetry: None,
        }
    }
}

const PAGE_INSPECT_JS: &str = r#"(() => {
  const title = (document.title || '').trim();
  const bodyText = (document.body ? document.body.innerText || '' : '').slice(0, 600);

  // Read-only detection of anti-bot / challenge interstitials (never interact or wait out)
  const isChallenge =
    title === 'Just a moment...' ||
    title === 'Attention Required! | Cloudflare' ||
    title.includes('Access Denied') ||
    title.includes('Security Check') ||
    !!document.querySelector('#challenge-running, #cf-challenge-running, .cf-turnstile, iframe[src*="challenges.cloudflare.com"]');

  // Detect common frontend stacks (Next.js, Nuxt, Webflow, WordPress, etc.)
  const hints = [];
  if (window.__NEXT_DATA__ || document.getElementById('__NEXT_DATA__') || document.querySelector('script[src*="/_next/"]')) hints.push('Next.js');
  if (window.__NUXT__ || document.getElementById('__NUXT_DATA__')) hints.push('Nuxt');
  if (document.querySelector('html[data-wf-site], script[src*="webflow"]')) hints.push('Webflow');
  if (document.querySelector('link[href*="wp-content"], script[src*="wp-content"]')) hints.push('WordPress');

  const vw = window.innerWidth || 1920;
  const vh = window.innerHeight || 1080;
  const all = document.querySelectorAll('*');
  let hiddenCount = 0;
  const overlays = [];

  for (const el of all) {
    if (el === document.documentElement || el === document.body) continue;
    const s = window.getComputedStyle(el);
    if (s.display === 'none' || s.visibility === 'hidden' || parseFloat(s.opacity || '1') <= 0.01) {
      hiddenCount++;
      continue;
    }
    const r = el.getBoundingClientRect();
    if (r.width <= 0.5 || r.height <= 0.5) {
      hiddenCount++;
      continue;
    }

    if (el.tagName === 'HEADER' || el.tagName === 'NAV') continue;
    const pos = s.position;
    const role = (el.getAttribute('role') || '').toLowerCase();
    const ariaModal = el.getAttribute('aria-modal') === 'true';
    const onW = Math.max(0, Math.min(r.right, vw) - Math.max(r.left, 0));
    const onH = Math.max(0, Math.min(r.bottom, vh) - Math.max(r.top, 0));
    if (onW <= 20 || onH <= 20) continue;
    const areaRatio = (onW * onH) / Math.max(1, vw * vh);
    const spansBottom = pos === 'fixed' && r.bottom >= vh - 20 && onW >= vw * 0.7 && onH <= 320;
    const z = parseInt(s.zIndex || '0', 10) || 0;
    const hasPaint = ['IFRAME', 'IMG', 'SVG', 'CANVAS', 'VIDEO'].includes(el.tagName)
      || (s.backgroundColor && s.backgroundColor !== 'transparent' && !/^rgba?\([^)]*,\s*0(?:\.0+)?\)$/.test(s.backgroundColor))
      || (el.textContent || '').trim().length > 0;

    if ((ariaModal || role === 'dialog' || role === 'alertdialog' || (hasPaint && ((pos === 'fixed' || pos === 'sticky') && (areaRatio >= 0.14 || spansBottom) && z >= 100 || (pos === 'fixed' && z >= 500 && onW >= 250 && onH >= 110)))) && overlays.length < 5) {
      const label = (el.id ? '#' + el.id : el.tagName.toLowerCase() + (el.className && typeof el.className === 'string' ? '.' + el.className.trim().split(/\s+/)[0] : ''));
      const snippet = (el.textContent || '').replace(/\s+/g, ' ').trim().slice(0, 80);
      if (snippet.length > 0 || areaRatio >= 0.2 || el.tagName === 'IFRAME') {
        overlays.push(label + (snippet ? ': "' + snippet + '"' : ''));
      }
    }
  }

  return {
    finalUrl: location.href,
    title,
    isChallenge,
    frameworkHint: hints.length ? hints.join('+') : 'Custom/SSR',
    totalElements: all.length,
    hiddenElements: hiddenCount,
    overlays,
    bodySnippet: bodyText.replace(/\s+/g, ' ').trim().slice(0, 120)
  };
})()"#;

fn sample_windows_workers_rss_cpu(root_pids: &[u32]) -> Option<(f64, f64, usize)> {
    if !cfg!(target_os = "windows") || root_pids.is_empty() {
        return None;
    }
    let seeds = root_pids
        .iter()
        .map(|p| format!("[void]$pids.Add([uint32]{p})"))
        .collect::<Vec<_>>()
        .join("; ");
    let script = format!(
        r#"
$all = Get-CimInstance Win32_Process | Select-Object ProcessId, ParentProcessId
$pids = New-Object System.Collections.Generic.HashSet[uint32]
{seeds}
$added = $true
while ($added) {{
  $added = $false
  foreach ($p in $all) {{
    if ($pids.Contains([uint32]$p.ParentProcessId) -and -not $pids.Contains([uint32]$p.ProcessId)) {{
      [void]$pids.Add([uint32]$p.ProcessId)
      $added = $true
    }}
  }}
}}
$rss = 0; $cpu = 0.0; $cnt = 0
foreach ($id in $pids) {{
  $gp = Get-Process -Id $id -ErrorAction SilentlyContinue
  if ($gp) {{ $rss += $gp.WorkingSet64; $cpu += $gp.CPU; $cnt += 1 }}
}}
Write-Output "$rss,$cpu,$cnt"
"#
    );
    let out = Command::new("powershell")
        .args(["-NoProfile", "-Command", &script])
        .output()
        .ok()?;
    let txt = String::from_utf8_lossy(&out.stdout);
    let parts: Vec<&str> = txt.trim().split(',').collect();
    if parts.len() == 3 {
        let rss = parts[0].parse::<f64>().ok()? / (1024.0 * 1024.0);
        let cpu = parts[1].parse::<f64>().unwrap_or(0.0);
        let cnt = parts[2].parse::<usize>().unwrap_or(1);
        return Some((rss, cpu, cnt));
    }
    None
}

pub async fn run_batch(cfg: BatchConfig) -> Result<()> {
    let raw = std::fs::read_to_string(&cfg.urls_file)
        .with_context(|| format!("Failed reading {}", cfg.urls_file))?;
    let urls: Vec<String> = raw
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();

    println!(
        "=== Anthobrowse Real-World Batch Crawl ({} URLs | workers={} | concurrency={} | recycle_every={}) ===",
        urls.len(),
        cfg.workers,
        cfg.concurrency,
        cfg.recycle_every
    );

    let engine = AnthoEngine::launch(EngineConfig {
        binary_path: None,
        worker_processes: cfg.workers,
        max_crawls_per_worker: cfg.recycle_every,
        ..Default::default()
    })
    .await?;

    let init_pids = engine.worker_pids().await;
    let idle_sample = sample_windows_workers_rss_cpu(&init_pids);
    if let Some((rss, _, procs)) = idle_sample {
        println!(
            "Initial Pool Idle Footprint: {:.1} MB RSS across {} OS processes (workers={})",
            rss, procs, cfg.workers
        );
    }

    // Background sampler tracking peak & average RSS + process count across active workers
    let stop_sampler = Arc::new(AtomicBool::new(false));
    let samples: Arc<Mutex<Vec<(f64, usize)>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let stop_flag = stop_sampler.clone();
        let eng_ref = engine.clone();
        let samp_ref = samples.clone();
        tokio::spawn(async move {
            while !stop_flag.load(Ordering::Relaxed) {
                let pids = eng_ref.worker_pids().await;
                if let Some((rss, _, procs)) = sample_windows_workers_rss_cpu(&pids) {
                    if let Ok(mut guard) = samp_ref.lock() {
                        guard.push((rss, procs));
                    }
                }
                tokio::time::sleep(Duration::from_millis(1200)).await;
            }
        });
    }

    std::fs::create_dir_all("results/batch_screenshots")?;
    let sem = Arc::new(Semaphore::new(cfg.concurrency));
    let shots_taken = Arc::new(AtomicUsize::new(0));
    let completed_counter = Arc::new(AtomicUsize::new(0));
    let total_urls = urls.len();

    let batch_start = Instant::now();
    let mut handles = Vec::with_capacity(total_urls);

    for (idx, url) in urls.into_iter().enumerate() {
        let permit_pool = sem.clone();
        let eng = engine.clone();
        let proxy_cfg = cfg.proxy.clone();
        let timeout_dur = Duration::from_secs(cfg.timeout_secs);
        let max_shots = cfg.sample_screenshots;
        let shots_ref = shots_taken.clone();
        let done_ref = completed_counter.clone();

        handles.push(tokio::spawn(async move {
            let _permit = permit_pool.acquire().await.unwrap();
            let t0 = Instant::now();

            let work = async {
                let proxy = proxy_cfg.as_deref().map(UpstreamProxy::parse).transpose()?;
                let sess = eng
                    .new_session(SessionOptions {
                        proxy,
                        ..Default::default()
                    })
                    .await?;

                // Real-world navigation: settle when readyState == 'complete' OR interactive DOM settled
                sess.goto(&url, None).await?;
                // Two extra paintless ticks separated by 180ms so post-load modals mount at 0 FPS
                tokio::time::sleep(Duration::from_millis(180)).await;
                let _ = sess.tick_paintless(2).await;

                let inspect: Value = sess.evaluate(PAGE_INSPECT_JS).await?;
                let is_challenge = inspect
                    .get("isChallenge")
                    .and_then(|b| b.as_bool())
                    .unwrap_or(false);
                let final_url = inspect
                    .get("finalUrl")
                    .and_then(|s| s.as_str())
                    .map(|s| s.to_string());
                let title = inspect
                    .get("title")
                    .and_then(|s| s.as_str())
                    .map(|s| s.to_string());
                let fw = inspect
                    .get("frameworkHint")
                    .and_then(|s| s.as_str())
                    .map(|s| s.to_string());
                let total_el = inspect
                    .get("totalElements")
                    .and_then(|n| n.as_u64())
                    .unwrap_or(0);
                let hidden_el = inspect
                    .get("hiddenElements")
                    .and_then(|n| n.as_u64())
                    .unwrap_or(0);
                let overlays: Vec<String> = inspect
                    .get("overlays")
                    .and_then(|a| serde_json::from_value(a.clone()).ok())
                    .unwrap_or_default();

                // Strictly do not interact with or wait out any challenge page
                if is_challenge {
                    let tel = sess.telemetry();
                    let _ = sess.close().await;
                    return Ok::<UrlCrawlRecord, anyhow::Error>(UrlCrawlRecord {
                        index: idx,
                        input_url: url.clone(),
                        final_url,
                        outcome: "challenge_or_blocked".to_string(),
                        error: None,
                        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                        title,
                        framework_hint: fw,
                        dom_total_elements: total_el,
                        dom_hidden_elements: hidden_el,
                        active_overlays_count: overlays.len() as u64,
                        overlay_previews: overlays,
                        key_elements: Vec::new(),
                        screenshot_saved: None,
                        telemetry: Some(tel),
                    });
                }

                // Query visibility of primary semantic page elements at 0 FPS
                let key_elements = sess
                    .query_visibility(&[
                        "h1",
                        "main, [role='main'], article, #main-content, .hero",
                        "[class*='promo' i], [class*='banner' i], [class*='announcement' i]",
                        "a[href]",
                    ])
                    .await
                    .unwrap_or_default();

                // Capture on-demand single-frame sample screenshots (preferring pages with overlays to prove stripping!)
                let mut saved_shot = None;
                if !overlays.is_empty() {
                    let prev = shots_ref.fetch_add(1, Ordering::Relaxed);
                    if prev < max_shots {
                        if let Ok(jpg) = sess
                            .capture_screenshot(ScreenshotOptions {
                                format: ImageFormat::Jpeg(80),
                                strip_overlays: true,
                                hydrate_blocked_images: true,
                                ..Default::default()
                            })
                            .await
                        {
                            let path = format!("results/batch_screenshots/sample_{idx}_clean.jpg");
                            let _ = std::fs::write(&path, &jpg);
                            saved_shot = Some(path);
                        }
                    }
                }

                let tel = sess.telemetry();
                let _ = sess.close().await;

                Ok(UrlCrawlRecord {
                    index: idx,
                    input_url: url.clone(),
                    final_url,
                    outcome: "ok".to_string(),
                    error: None,
                    elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                    title,
                    framework_hint: fw,
                    dom_total_elements: total_el,
                    dom_hidden_elements: hidden_el,
                    active_overlays_count: overlays.len() as u64,
                    overlay_previews: overlays,
                    key_elements,
                    screenshot_saved: saved_shot,
                    telemetry: Some(tel),
                })
            };

            let record = match tokio::time::timeout(timeout_dur, work).await {
                Ok(Ok(rec)) => rec,
                Ok(Err(e)) => UrlCrawlRecord::failed(
                    idx,
                    url,
                    t0.elapsed().as_secs_f64() * 1000.0,
                    e.to_string(),
                ),
                Err(_) => UrlCrawlRecord::failed(
                    idx,
                    url,
                    t0.elapsed().as_secs_f64() * 1000.0,
                    format!("Timed out after {}s", cfg.timeout_secs),
                ),
            };

            let done = done_ref.fetch_add(1, Ordering::Relaxed) + 1;
            if done.is_multiple_of(10) || done == total_urls {
                println!(
                    "  [{:>2}/{}] {:<12} {:>6.0}ms | {}",
                    done, total_urls, record.outcome, record.elapsed_ms, record.input_url
                );
            }
            record
        }));
    }

    let mut records = Vec::with_capacity(total_urls);
    for h in handles {
        if let Ok(r) = h.await {
            records.push(r);
        }
    }
    let wall_secs = batch_start.elapsed().as_secs_f64();
    stop_sampler.store(true, Ordering::Relaxed);

    let final_pids = engine.worker_pids().await;
    let final_sample = sample_windows_workers_rss_cpu(&final_pids);
    let collected_samples = samples.lock().map(|g| g.clone()).unwrap_or_default();

    let peak_rss_mb = collected_samples
        .iter()
        .map(|(r, _)| *r)
        .fold(0.0f64, f64::max);
    let avg_rss_mb = if collected_samples.is_empty() {
        0.0
    } else {
        collected_samples.iter().map(|(r, _)| *r).sum::<f64>() / (collected_samples.len() as f64)
    };
    let peak_procs = collected_samples.iter().map(|(_, p)| *p).max().unwrap_or(0);

    let ok_count = records.iter().filter(|r| r.outcome == "ok").count();
    let challenge_count = records
        .iter()
        .filter(|r| r.outcome == "challenge_or_blocked")
        .count();
    let err_count = records
        .iter()
        .filter(|r| r.outcome == "timeout_or_net_error")
        .count();
    let pages_with_overlays = records
        .iter()
        .filter(|r| r.active_overlays_count > 0)
        .count();
    let total_dom: u64 = records.iter().map(|r| r.dom_total_elements).sum();
    let total_hidden: u64 = records.iter().map(|r| r.dom_hidden_elements).sum();
    let zero_paint_pages = records
        .iter()
        .filter(|r| {
            r.telemetry
                .as_ref()
                .map(|t| t.painted_frames == 0)
                .unwrap_or(false)
        })
        .count();

    let mut ok_lats: Vec<f64> = records
        .iter()
        .filter(|r| r.outcome == "ok")
        .map(|r| r.elapsed_ms)
        .collect();
    ok_lats.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p50_ms = ok_lats.get(ok_lats.len() / 2).copied().unwrap_or(0.0);
    let p90_ms = ok_lats
        .get((ok_lats.len() * 90) / 100)
        .copied()
        .unwrap_or(0.0);

    println!(
        "\n=== Anthobrowse Batch Crawl Summary ({} URLs) ===",
        total_urls
    );
    println!(
        "Wall Time: {:.2}s ({:.2} URLs/sec overall) | latency p50: {:.0}ms, p90: {:.0}ms",
        wall_secs,
        (total_urls as f64) / wall_secs.max(0.001),
        p50_ms,
        p90_ms
    );
    println!(
        "Outcomes:  {} OK | {} Challenge/Blocked (skipped) | {} Timeout/Dead Domain",
        ok_count, challenge_count, err_count
    );
    println!(
        "Memory:    Avg {:.1} MB RSS | Peak {:.1} MB RSS (max {} OS procs across {} workers) | Post-batch: {:.1} MB | Auto-recycles: {}",
        avg_rss_mb,
        peak_rss_mb,
        peak_procs,
        cfg.workers,
        final_sample.map(|(r, _, _)| r).unwrap_or(0.0),
        engine.total_recycles()
    );
    println!(
        "Zero-Paint: {}/{} crawls painted 0 frames | Pages w/ Active Modals/Overlays: {} | Hidden DOM nodes filtered: {}/{} ({:.1}%)",
        zero_paint_pages,
        records.len(),
        pages_with_overlays,
        total_hidden,
        total_dom,
        if total_dom > 0 { (total_hidden as f64 * 100.0) / (total_dom as f64) } else { 0.0 }
    );

    let summary_json = json!({
        "totalUrls": total_urls,
        "wallSecs": wall_secs,
        "urlsPerSec": (total_urls as f64) / wall_secs.max(0.001),
        "p50Ms": p50_ms,
        "p90Ms": p90_ms,
        "outcomes": {
            "ok": ok_count,
            "challengeOrBlocked": challenge_count,
            "timeoutOrNetError": err_count
        },
        "memory": {
            "avgRssMb": avg_rss_mb,
            "peakRssMb": peak_rss_mb,
            "peakProcesses": peak_procs,
            "postBatchRssMb": final_sample.map(|(r, _, _)| r),
            "workerRecycles": engine.total_recycles()
        },
        "visibilityStats": {
            "zeroPaintPages": zero_paint_pages,
            "pagesWithActiveOverlays": pages_with_overlays,
            "totalDomElements": total_dom,
            "totalHiddenElements": total_hidden
        },
        "records": records
    });

    std::fs::create_dir_all("results")?;
    std::fs::write(
        "results/batch_report.json",
        serde_json::to_string_pretty(&summary_json)?,
    )?;
    println!("Saved detailed per-URL report to results/batch_report.json");
    Ok(())
}
