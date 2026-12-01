use crate::cdp::CdpConnection;
use crate::session::{CrawlSession, SessionOptions};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::env;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Notify, RwLock};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum BrowserMode {
    /// Uses `chrome-headless-shell` with `--enable-begin-frame-control` (0 FPS idle, lowest RAM/CPU).
    #[default]
    HeadlessShell0Fps,
    /// Uses full Chrome/Chromium without `--headless` (e.g. under Xvfb `DISPLAY=:99`) to avoid
    /// headless-shell tells when benchmarking block rates.
    HeadedChrome {
        #[serde(default)]
        display: Option<String>,
    },
}

#[derive(Clone, Debug)]
pub struct EngineConfig {
    /// Explicit path to browser binary (`chrome-headless-shell` or `chrome`). Auto-detected if `None`.
    pub binary_path: Option<PathBuf>,
    /// Number of independent browser OS worker processes in the pool.
    pub worker_processes: usize,
    /// Automatically drains and respawns each worker after this many crawls (`0` = disabled).
    /// Prevents V8 heap, font cache, and Blink arena fragmentation over multi-day runs.
    pub max_crawls_per_worker: u64,
    /// Browser launch mode (`HeadlessShell0Fps` default vs `HeadedChrome` for Xvfb).
    pub browser_mode: BrowserMode,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            binary_path: None,
            worker_processes: 1,
            max_crawls_per_worker: 500,
            browser_mode: BrowserMode::HeadlessShell0Fps,
        }
    }
}

pub struct ShellWorker {
    pub worker_seq: u64,
    pub cdp_port: u16,
    pub cdp: Arc<CdpConnection>,
    pub chrome_version: String,
    pub is_begin_frame_controlled: bool,
    /// Serializes `<1ms` `HeadlessExperimental.beginFrame` ticks per worker so concurrent tabs
    /// never race overlapping BeginFrame RPCs inside Viz's display compositor.
    pub frame_lock: tokio::sync::Mutex<()>,
    pub assigned_crawls: AtomicU64,
    pub active_sessions: AtomicUsize,
    pub session_drained: Notify,
    pub recycling: AtomicBool,
    child: Child,
    profile_dir: PathBuf,
}

impl ShellWorker {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for ShellWorker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.profile_dir);
    }
}

/// Pool of stripped `chrome-headless-shell` processes running with
/// `--enable-begin-frame-control` (0 FPS idle compositor) and zero-downtime auto-recycling.
pub struct AnthoEngine {
    bin_path: PathBuf,
    browser_mode: BrowserMode,
    max_crawls_per_worker: u64,
    workers: RwLock<Vec<Arc<ShellWorker>>>,
    rr_index: AtomicUsize,
    next_worker_seq: AtomicU64,
    recycle_count: AtomicU64,
}

impl AnthoEngine {
    pub async fn launch(cfg: EngineConfig) -> Result<Arc<Self>> {
        let bin_path = match cfg.binary_path {
            Some(p) => p,
            None => match cfg.browser_mode {
                BrowserMode::HeadlessShell0Fps => locate_headless_shell_binary()?,
                BrowserMode::HeadedChrome { .. } => locate_full_chrome_binary()?,
            },
        };

        let count = cfg.worker_processes.max(1);
        let mut workers = Vec::with_capacity(count);
        for idx in 0..count {
            let w = spawn_worker(&bin_path, idx as u64, &cfg.browser_mode).await?;
            workers.push(Arc::new(w));
        }

        Ok(Arc::new(Self {
            bin_path,
            browser_mode: cfg.browser_mode,
            max_crawls_per_worker: cfg.max_crawls_per_worker,
            workers: RwLock::new(workers),
            rr_index: AtomicUsize::new(0),
            next_worker_seq: AtomicU64::new(count as u64),
            recycle_count: AtomicU64::new(0),
        }))
    }

    pub async fn worker_pids(&self) -> Vec<u32> {
        self.workers.read().await.iter().map(|w| w.pid()).collect()
    }

    pub fn total_recycles(&self) -> u64 {
        self.recycle_count.load(Ordering::Relaxed)
    }

    pub async fn chrome_version(&self) -> String {
        self.workers
            .read()
            .await
            .first()
            .map(|w| w.chrome_version.clone())
            .unwrap_or_else(|| "158.0.0.0".to_string())
    }

    /// Assigns an isolated `CrawlSession` on the next healthy worker, triggering a
    /// background zero-downtime replacement if the worker reached `max_crawls_per_worker`.
    pub async fn new_session(self: &Arc<Self>, opts: SessionOptions) -> Result<CrawlSession> {
        let (slot_idx, worker) = {
            let guard = self.workers.read().await;
            let idx = self.rr_index.fetch_add(1, Ordering::Relaxed) % guard.len();
            (idx, guard[idx].clone())
        };

        let assigned = worker.assigned_crawls.fetch_add(1, Ordering::Relaxed) + 1;
        worker.active_sessions.fetch_add(1, Ordering::Relaxed);

        if self.max_crawls_per_worker > 0
            && assigned >= self.max_crawls_per_worker
            && worker
                .recycling
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            let engine_clone = Arc::clone(self);
            let retiring_worker = Arc::clone(&worker);
            tokio::spawn(async move {
                let _ = engine_clone
                    .replace_and_drain_worker(slot_idx, retiring_worker)
                    .await;
            });
        }

        match CrawlSession::create(worker.clone(), opts).await {
            Ok(s) => Ok(s),
            Err(e) => {
                if worker.active_sessions.fetch_sub(1, Ordering::AcqRel) == 1 {
                    worker.session_drained.notify_waiters();
                }
                Err(e)
            }
        }
    }

    async fn replace_and_drain_worker(
        &self,
        slot_idx: usize,
        retiring: Arc<ShellWorker>,
    ) -> Result<()> {
        let seq = self.next_worker_seq.fetch_add(1, Ordering::Relaxed);
        // Spawn the replacement worker BEFORE swapping the slot so callers experience 0ms downtime!
        let replacement = Arc::new(spawn_worker(&self.bin_path, seq, &self.browser_mode).await?);

        {
            let mut write_guard = self.workers.write().await;
            if slot_idx < write_guard.len() && Arc::ptr_eq(&write_guard[slot_idx], &retiring) {
                write_guard[slot_idx] = replacement;
                self.recycle_count.fetch_add(1, Ordering::Relaxed);
            }
        }

        // Wait gracefully for all in-flight sessions on `retiring` to finish (up to 60s safety cap)
        let drain_wait = async {
            loop {
                let notified = retiring.session_drained.notified();
                if retiring.active_sessions.load(Ordering::Acquire) == 0 {
                    break;
                }
                notified.await;
            }
        };
        let _ = tokio::time::timeout(Duration::from_secs(60), drain_wait).await;
        // `retiring` drops here once all sessions drop their Arc<ShellWorker>, killing old PID & temp dir!
        drop(retiring);
        Ok(())
    }
}

fn pick_free_port() -> Result<u16> {
    let l = TcpListener::bind(("127.0.0.1", 0))?;
    Ok(l.local_addr()?.port())
}

pub fn locate_headless_shell_binary() -> Result<PathBuf> {
    if let Ok(p) = env::var("CHROME_HEADLESS_SHELL") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return Ok(pb);
        }
    }

    let exe_dir = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()));
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    let mut roots = vec![cwd];
    if let Some(ed) = exe_dir {
        roots.push(ed.clone());
        if let Some(p1) = ed.parent() {
            roots.push(p1.to_path_buf());
            if let Some(p2) = p1.parent() {
                roots.push(p2.to_path_buf());
            }
        }
    }

    let rel_candidates = [
        "bin/chrome-headless-shell-win64/chrome-headless-shell.exe",
        "bin/chrome-headless-shell-linux64/chrome-headless-shell",
        "bin/chrome-headless-shell-linux-arm64/chrome-headless-shell",
        "bin/chrome-headless-shell-mac-arm64/chrome-headless-shell",
        "bin/chrome-headless-shell-mac-x64/chrome-headless-shell",
    ];

    for r in &roots {
        for rel in &rel_candidates {
            let candidate = r.join(rel);
            if candidate.exists() {
                return Ok(candidate);
            }
        }
    }

    bail!(
        "Could not find `chrome-headless-shell` binary. Run `./scripts/install-shell.sh` on Linux/macOS or set CHROME_HEADLESS_SHELL."
    )
}

pub fn locate_full_chrome_binary() -> Result<PathBuf> {
    if let Ok(p) = env::var("CHROME_BIN") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return Ok(pb);
        }
    }

    let candidates = [
        "/usr/bin/google-chrome",
        "/usr/bin/google-chrome-stable",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
    ];
    for c in candidates {
        let p = PathBuf::from(c);
        if p.exists() {
            return Ok(p);
        }
    }

    bail!("Could not find full Chrome/Chromium binary. Set CHROME_BIN or pass EngineConfig::binary_path.")
}

async fn spawn_worker(bin: &Path, worker_seq: u64, mode: &BrowserMode) -> Result<ShellWorker> {
    let port = pick_free_port()?;
    let profile_dir = env::temp_dir().join(format!(
        "anthobrowse-profile-{}-{}-{}",
        std::process::id(),
        worker_seq,
        port
    ));
    std::fs::create_dir_all(&profile_dir)?;

    let is_begin_frame_controlled = matches!(mode, BrowserMode::HeadlessShell0Fps);
    let mut cmd = Command::new(bin);
    if is_begin_frame_controlled {
        cmd.args([
            "--headless",
            "--enable-begin-frame-control",
            "--run-all-compositor-stages-before-draw",
            "--disable-new-content-rendering-timeout",
            "--disable-threaded-animation",
            "--disable-threaded-scrolling",
            "--disable-checker-imaging",
            "--disable-image-animation-resync",
            "--disable-gpu",
        ]);
    } else {
        cmd.arg("--window-size=1920,1080");
        if let BrowserMode::HeadedChrome {
            display: Some(ref disp),
        } = mode
        {
            cmd.env("DISPLAY", disp);
        }
    }

    cmd.args([
        &format!("--remote-debugging-port={port}"),
        "--remote-allow-origins=*",
        &format!("--user-data-dir={}", profile_dir.display()),
        // --- Prevent Cross-Origin Iframe Renderer Process Explosion & Cap V8 Heap ---
        "--disable-site-isolation-trials",
        "--disable-features=IsolateOrigins,site-per-process,Translate,BackForwardCache,OptimizationHints,MediaRouter",
        "--js-flags=--max-old-space-size=128",
        // --- Prevent WebRTC UDP IP Leaks Around Per-Session Proxies ---
        "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
        // --- Memory & CPU Stripping Flags ---
        "--disable-extensions",
        "--disable-background-networking",
        "--disable-background-timer-throttling",
        "--disable-renderer-backgrounding",
        "--disable-sync",
        "--disable-translate",
        "--disable-component-update",
        "--disable-default-apps",
        "--disable-domain-reliability",
        "--disable-client-side-phishing-detection",
        "--metrics-recording-only",
        "--mute-audio",
        "--no-first-run",
        "--no-default-browser-check",
        "--password-store=basic",
        "about:blank",
    ]);
    let stderr_file = std::fs::File::create(profile_dir.join("shell-stderr.log"))?;
    cmd.stdout(Stdio::null()).stderr(Stdio::from(stderr_file));

    if env::var("CHROME_NO_SANDBOX").as_deref() == Ok("1") {
        cmd.arg("--no-sandbox");
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("Failed spawning {}", bin.display()))?;

    let mut ready = false;
    for _ in 0..60 {
        if let Some(status) = child.try_wait()? {
            bail!("chrome-headless-shell exited prematurely with status {status}");
        }
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    if !ready {
        let _ = child.kill();
        bail!("chrome-headless-shell failed to open CDP port {port} within 5s");
    }

    let ws_url = CdpConnection::discover_ws_url("127.0.0.1", port).await?;
    let cdp = CdpConnection::connect(&ws_url).await?;

    let ver_info = cdp
        .call("Browser.getVersion", serde_json::json!({}), None)
        .await
        .unwrap_or(Value::Null);
    let raw_product = ver_info
        .get("product")
        .and_then(|s| s.as_str())
        .unwrap_or("Chrome/158.0.8127.88");
    let chrome_version = raw_product
        .split('/')
        .nth(1)
        .ok_or_else(|| anyhow!("Unexpected product version"))
        .unwrap_or("158.0.8127.88")
        .to_string();

    Ok(ShellWorker {
        worker_seq,
        cdp_port: port,
        cdp,
        chrome_version,
        is_begin_frame_controlled,
        frame_lock: tokio::sync::Mutex::new(()),
        assigned_crawls: AtomicU64::new(0),
        active_sessions: AtomicUsize::new(0),
        session_drained: Notify::new(),
        recycling: AtomicBool::new(false),
        child,
        profile_dir,
    })
}
