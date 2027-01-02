use crate::cache::{AssetCacheConfig, AssetCacheStats, SharedAssetCache};
use crate::cdp::CdpConnection;
use crate::domain_profile::DomainProfileStore;
use crate::proxy::{LocalProxyBridge, UpstreamProxy};
use crate::session::{dispose_cached_context, CrawlSession, SessionOptions, WarmTab};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::env;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, Notify, OwnedSemaphorePermit, RwLock, Semaphore};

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
    /// Minimum / baseline number of independent browser OS worker processes in the pool.
    pub worker_processes: usize,
    /// Optional maximum worker processes for automatic scale-up under burst load (`0` or `<= worker_processes` disables autoscaling).
    pub max_worker_processes: usize,
    /// Seconds an autoscaled extra worker must remain idle (`active_sessions == 0`) before being reaped (default `120`).
    pub idle_scale_down_secs: u64,
    /// Automatically drains and respawns each worker after this many crawls (`0` = disabled).
    /// Prevents V8 heap, font cache, and Blink arena fragmentation over multi-day runs.
    pub max_crawls_per_worker: u64,
    /// Browser launch mode (`HeadlessShell0Fps` default vs `HeadedChrome` for Xvfb).
    pub browser_mode: BrowserMode,
    /// Per-renderer V8 `--max-old-space-size` cap in MiB (default `256`).
    pub js_max_old_space_mb: u32,
    /// Maximum active concurrent contexts/tabs per browser worker process (default `4`, `0` = unlimited).
    /// Excess requests queue cleanly before starting navigation timers instead of overloading workers.
    pub max_contexts_per_worker: usize,
    /// Maximum number of warm reusable `BrowserContext` entries cached for `context_key` reuse (default `64`).
    pub max_cached_contexts: usize,
    /// Keep Chromium's full `site-per-process` cross-origin renderer isolation enabled instead of
    /// coalescing cross-origin iframes for lower RAM (recommended when crawling untrusted sites
    /// across shared workers).
    pub strict_site_isolation: bool,
    /// In-memory gzip-compressed shared asset cache size in MiB across all contexts/workers
    /// (default `64` MiB compressed ≈ ~250 MiB uncompressed; set `0` to disable).
    pub asset_cache_mb: usize,
    /// Optional disk directory to persist compressed `.abcache` entries across process restarts.
    pub asset_cache_dir: Option<PathBuf>,
    /// Maximum disk space in MiB for persisted `.abcache` files (default `512`).
    pub asset_cache_disk_mb: usize,
    /// Default TTL in seconds for cached static assets without `Cache-Control: max-age` (default `86_400` = 24h).
    pub asset_cache_ttl_secs: u64,
    /// Optional tier-2 fallback proxy (e.g. residential proxy) used automatically when a direct or
    /// primary-proxy crawl hits a `401`/`403`/`429` or anti-bot challenge (`blocked_by`).
    pub fallback_proxy: Option<UpstreamProxy>,
    /// How long (seconds) a blocked host is remembered so subsequent crawls go straight to
    /// `fallback_proxy` without wasting a direct attempt (default `3_600` = 1h).
    pub fallback_proxy_ttl_secs: u64,
    /// Optional JSON file path to persist learned per-domain profiles (proxy escalation, static/SPA
    /// hints, settle stats) across daemon restarts.
    pub domain_profiles_path: Option<PathBuf>,
    /// Optional JSON file path to persist `context_key` [`crate::SessionHandoff`] cookies and
    /// `User-Agent` across daemon restarts (flushed atomically on `shutdown()` with `0600` perms).
    pub session_store_path: Option<PathBuf>,
    /// Number of clean, pre-stealthed `about:blank` tabs kept pre-warmed per worker in the
    /// background so default crawls skip tab creation & stealth setup (default `1`, max `2`, `0` disables).
    pub prewarm_tabs_per_worker: usize,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            binary_path: None,
            worker_processes: 1,
            max_worker_processes: 0,
            idle_scale_down_secs: 120,
            max_crawls_per_worker: 500,
            browser_mode: BrowserMode::HeadlessShell0Fps,
            js_max_old_space_mb: 256,
            max_contexts_per_worker: 4,
            max_cached_contexts: 64,
            strict_site_isolation: false,
            asset_cache_mb: 64,
            asset_cache_dir: None,
            asset_cache_disk_mb: 512,
            asset_cache_ttl_secs: 86_400,
            fallback_proxy: None,
            fallback_proxy_ttl_secs: 3_600,
            domain_profiles_path: None,
            session_store_path: None,
            prewarm_tabs_per_worker: 1,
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
    pub peak_active_sessions: AtomicUsize,
    pub last_activity_unix: AtomicU64,
    pub(crate) session_slots: Option<Arc<Semaphore>>,
    pub session_drained: Notify,
    pub recycling: AtomicBool,
    pub dead: AtomicBool,
    pub(crate) warm_tabs: Mutex<VecDeque<WarmTab>>,
    pub(crate) warm_in_flight: AtomicUsize,
    pid: u32,
    child: std::sync::Mutex<Option<Child>>,
    profile_dir: PathBuf,
}

impl ShellWorker {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn is_healthy(&self) -> bool {
        !self.dead.load(Ordering::Acquire)
            && !self.recycling.load(Ordering::Acquire)
            && !self.cdp.is_disconnected()
    }

    pub(crate) fn mark_session_started(&self) -> u64 {
        let assigned = self.assigned_crawls.fetch_add(1, Ordering::Relaxed) + 1;
        let now_active = self.active_sessions.fetch_add(1, Ordering::AcqRel) + 1;
        self.peak_active_sessions
            .fetch_max(now_active, Ordering::AcqRel);
        self.last_activity_unix
            .store(now_unix_secs(), Ordering::Relaxed);
        assigned
    }

    /// Idempotently kills and reaps the underlying Chrome child process.
    pub(crate) fn terminate(&self) {
        self.dead.store(true, Ordering::Release);
        let child = self.child.lock().ok().and_then(|mut guard| guard.take());
        if let Some(mut child) = child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ShellWorker {
    fn drop(&mut self) {
        self.terminate();
        let _ = std::fs::remove_dir_all(&self.profile_dir);
    }
}

pub(crate) struct CachedContextGuard {
    pub(crate) worker: Arc<ShellWorker>,
    pub(crate) browser_context_id: String,
    pub(crate) proxy_bridge: Option<Arc<LocalProxyBridge>>,
}

impl Drop for CachedContextGuard {
    fn drop(&mut self) {
        let ctx_id = std::mem::take(&mut self.browser_context_id);
        let bridge = self.proxy_bridge.take();
        if ctx_id.is_empty()
            || self.worker.dead.load(Ordering::Acquire)
            || self.worker.cdp.is_disconnected()
        {
            drop(bridge);
            return;
        }
        let worker = self.worker.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                dispose_cached_context(&worker, &ctx_id).await;
                drop(bridge);
            });
        }
    }
}

struct CachedContext {
    guard: Arc<CachedContextGuard>,
    proxy: Option<UpstreamProxy>,
    proxy_bypass_list: String,
    last_used: Instant,
}

/// Live health, pool, proxy-escalation, and asset-cache metrics snapshot for [`AnthoEngine`].
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct EngineMetricsSnapshot {
    pub healthy_workers: usize,
    pub total_workers: usize,
    pub active_sessions: usize,
    pub peak_active_sessions: usize,
    pub total_recycles: u64,
    pub cached_contexts: usize,
    pub escalated_hosts: usize,
    pub asset_cache: Option<AssetCacheStats>,
}

/// Pool of stripped `chrome-headless-shell` processes running with
/// `--enable-begin-frame-control` (0 FPS idle compositor) and zero-downtime auto-recycling.
pub struct AnthoEngine {
    bin_path: PathBuf,
    browser_mode: BrowserMode,
    js_max_old_space_mb: u32,
    min_workers: usize,
    max_workers: usize,
    idle_scale_down_secs: u64,
    max_crawls_per_worker: u64,
    max_contexts_per_worker: usize,
    max_cached_contexts: usize,
    prewarm_tabs_per_worker: usize,
    strict_site_isolation: bool,
    workers: RwLock<Vec<Arc<ShellWorker>>>,
    cached_contexts: Mutex<HashMap<String, CachedContext>>,
    session_handoffs: std::sync::Mutex<HashMap<String, crate::session::SessionHandoff>>,
    session_store_path: Option<PathBuf>,
    asset_cache: Option<Arc<SharedAssetCache>>,
    fallback_proxy: Option<UpstreamProxy>,
    fallback_proxy_ttl_secs: u64,
    domain_profiles: Arc<DomainProfileStore>,
    scaling_up: AtomicBool,
    slot_available: Arc<Notify>,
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

        let js_max_old_space_mb = cfg.js_max_old_space_mb.max(64);
        let max_contexts_per_worker = cfg.max_contexts_per_worker;
        let prewarm_tabs_per_worker = cfg.prewarm_tabs_per_worker.min(2);
        let strict_site_isolation = cfg.strict_site_isolation;
        let min_workers = cfg.worker_processes.max(1);
        let max_workers = cfg.max_worker_processes.max(min_workers);
        let idle_scale_down_secs = cfg.idle_scale_down_secs.max(15);
        let mut workers = Vec::with_capacity(min_workers);
        for idx in 0..min_workers {
            let w = spawn_worker(
                &bin_path,
                idx as u64,
                &cfg.browser_mode,
                js_max_old_space_mb,
                max_contexts_per_worker,
                strict_site_isolation,
            )
            .await?;
            workers.push(Arc::new(w));
        }

        let asset_cache = if cfg.asset_cache_mb > 0 {
            Some(Arc::new(SharedAssetCache::new(AssetCacheConfig {
                max_bytes: cfg.asset_cache_mb * 1024 * 1024,
                disk_dir: cfg.asset_cache_dir,
                max_disk_bytes: cfg.asset_cache_disk_mb.saturating_mul(1024 * 1024),
                default_ttl_secs: cfg.asset_cache_ttl_secs,
                ..Default::default()
            })))
        } else {
            None
        };

        let domain_profiles = Arc::new(DomainProfileStore::load_or_new(cfg.domain_profiles_path));
        let loaded_handoffs: HashMap<String, crate::session::SessionHandoff> = cfg
            .session_store_path
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();

        let engine = Arc::new(Self {
            bin_path,
            browser_mode: cfg.browser_mode,
            js_max_old_space_mb,
            min_workers,
            max_workers,
            idle_scale_down_secs,
            max_crawls_per_worker: cfg.max_crawls_per_worker,
            max_contexts_per_worker,
            max_cached_contexts: cfg.max_cached_contexts,
            prewarm_tabs_per_worker,
            strict_site_isolation,
            workers: RwLock::new(workers.clone()),
            cached_contexts: Mutex::new(HashMap::new()),
            session_handoffs: std::sync::Mutex::new(loaded_handoffs),
            session_store_path: cfg.session_store_path,
            asset_cache,
            fallback_proxy: cfg.fallback_proxy,
            fallback_proxy_ttl_secs: cfg.fallback_proxy_ttl_secs.max(60),
            domain_profiles,
            scaling_up: AtomicBool::new(false),
            slot_available: Arc::new(Notify::new()),
            rr_index: AtomicUsize::new(0),
            next_worker_seq: AtomicU64::new(min_workers as u64),
            recycle_count: AtomicU64::new(0),
        });

        for (slot_idx, w) in workers.iter().enumerate() {
            engine.spawn_death_watcher(slot_idx, w);
            engine.spawn_prewarm_replenish(w);
        }
        if max_workers > min_workers {
            engine.spawn_idle_scaler();
        }

        Ok(engine)
    }

    pub fn asset_cache_stats(&self) -> Option<AssetCacheStats> {
        self.asset_cache.as_ref().map(|c| c.stats())
    }

    pub fn fallback_proxy(&self) -> Option<UpstreamProxy> {
        self.fallback_proxy.clone()
    }

    pub fn domain_profiles(&self) -> &Arc<DomainProfileStore> {
        &self.domain_profiles
    }

    /// Returns `true` if `url`'s host was recently blocked (`401`/`403`/`429`/WAF) and is still
    /// within `fallback_proxy_ttl`, so callers can route straight to the fallback proxy.
    pub fn should_use_fallback_proxy(&self, url: &str) -> bool {
        let host = extract_host_key(url);
        !host.is_empty() && self.domain_profiles.is_escalated(&host)
    }

    /// Records `url`'s host in per-domain proxy escalation memory until `fallback_proxy_ttl` expires.
    pub fn mark_host_escalated(&self, url: &str) {
        let host = extract_host_key(url);
        if !host.is_empty() {
            self.domain_profiles
                .mark_escalated(&host, self.fallback_proxy_ttl_secs);
        }
    }

    pub fn escalated_hosts_count(&self) -> usize {
        self.domain_profiles.escalated_count()
    }

    pub fn record_http_first_outcome(&self, url: &str, static_ready: bool) {
        let host = extract_host_key(url);
        if !host.is_empty() {
            self.domain_profiles.record_http_first(&host, static_ready);
        }
    }

    /// Returns `true` when `url`'s host has consistently required Chrome (SPA shell) in prior
    /// crawls, allowing `--http-first` to skip the wasted plain-HTTP round-trip.
    pub fn should_skip_http_first(&self, url: &str) -> bool {
        let host = extract_host_key(url);
        !host.is_empty() && self.domain_profiles.is_known_spa(&host)
    }

    /// Records observed navigation+settle latency (ms) for `url`'s host in the domain profile store.
    pub fn record_settle_ms(&self, url: &str, settle_ms: u64) {
        let host = extract_host_key(url);
        if !host.is_empty() {
            self.domain_profiles.record_settle_ms(&host, settle_ms);
        }
    }

    fn spawn_idle_scaler(self: &Arc<Self>) {
        let engine_weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                let Some(engine) = engine_weak.upgrade() else {
                    return;
                };
                let now = now_unix_secs();
                let mut reaped: Option<Arc<ShellWorker>> = None;
                {
                    let mut guard = engine.workers.write().await;
                    if guard.len() > engine.min_workers {
                        if let Some(pos) = guard.iter().rposition(|w| {
                            w.active_sessions.load(Ordering::Acquire) == 0
                                && !w.recycling.load(Ordering::Acquire)
                                && now.saturating_sub(w.last_activity_unix.load(Ordering::Relaxed))
                                    >= engine.idle_scale_down_secs
                        }) {
                            let w = guard.remove(pos);
                            w.recycling.store(true, Ordering::Release);
                            reaped = Some(w);
                        }
                    }
                }
                if let Some(w) = reaped {
                    w.dead.store(true, Ordering::Release);
                    w.warm_tabs.lock().await.clear();
                    let _ = tokio::task::spawn_blocking(move || w.terminate()).await;
                }
            }
        });
    }

    /// Live snapshot of worker health, active/peak sessions, recycles, escalated hosts, and cache stats.
    pub async fn metrics_snapshot(&self) -> EngineMetricsSnapshot {
        let workers = self.workers.read().await;
        let total_workers = workers.len();
        let mut healthy_workers = 0usize;
        let mut active_sessions = 0usize;
        let mut peak_active_sessions = 0usize;
        for w in workers.iter() {
            if w.is_healthy() {
                healthy_workers += 1;
            }
            active_sessions += w.active_sessions.load(Ordering::Acquire);
            peak_active_sessions += w.peak_active_sessions.load(Ordering::Acquire);
        }
        drop(workers);
        let cached_contexts = self.cached_contexts.lock().await.len();
        EngineMetricsSnapshot {
            healthy_workers,
            total_workers,
            active_sessions,
            peak_active_sessions,
            total_recycles: self.recycle_count.load(Ordering::Relaxed),
            cached_contexts,
            escalated_hosts: self.escalated_hosts_count(),
            asset_cache: self.asset_cache_stats(),
        }
    }

    pub async fn worker_pids(&self) -> Vec<u32> {
        self.workers.read().await.iter().map(|w| w.pid()).collect()
    }

    pub async fn worker_peak_active_sessions(&self) -> Vec<usize> {
        self.workers
            .read()
            .await
            .iter()
            .map(|w| w.peak_active_sessions.load(Ordering::Acquire))
            .collect()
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

    pub async fn cached_context_count(&self) -> usize {
        self.cached_contexts.lock().await.len()
    }

    pub async fn evict_context(&self, key: &str) -> bool {
        self.clear_session_handoff(key);
        let removed = self.cached_contexts.lock().await.remove(key);
        removed.is_some()
    }

    /// Caches exported browser cookies + User-Agent + extra headers for `context_key` so
    /// subsequent `--http-first` requests with the same `context_key` inherit the session.
    pub fn store_session_handoff(&self, key: &str, handoff: crate::session::SessionHandoff) {
        if let Ok(mut guard) = self.session_handoffs.lock() {
            if guard.len() >= self.max_cached_contexts.max(64) && !guard.contains_key(key) {
                if let Some(first) = guard.keys().next().cloned() {
                    guard.remove(&first);
                }
            }
            guard.insert(key.to_string(), handoff);
        }
    }

    pub fn get_session_handoff(&self, key: &str) -> Option<crate::session::SessionHandoff> {
        self.session_handoffs
            .lock()
            .ok()
            .and_then(|g| g.get(key).cloned())
    }

    pub fn clear_session_handoff(&self, key: &str) {
        if let Ok(mut guard) = self.session_handoffs.lock() {
            guard.remove(key);
        }
    }

    /// Atomically persists cached `context_key` session handoffs to `session_store_path` (if configured).
    pub fn flush_session_store(&self) {
        let Some(ref path) = self.session_store_path else {
            return;
        };
        let snapshot: HashMap<String, crate::session::SessionHandoff> =
            match self.session_handoffs.lock() {
                Ok(g) => g.clone(),
                Err(_) => return,
            };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let Ok(json_bytes) = serde_json::to_vec_pretty(&snapshot) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &json_bytes).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
            }
            let _ = std::fs::rename(&tmp, path);
        }
    }

    /// Gracefully drains active sessions (up to 5s), clears cached contexts and pre-warmed tabs,
    /// and explicitly kills/reaps every Chrome worker child process so container stops leave zero
    /// orphaned processes or temp profile dirs.
    pub async fn shutdown(&self) {
        let workers: Vec<Arc<ShellWorker>> = {
            let mut guard = self.workers.write().await;
            for w in guard.iter() {
                // Mark recycling=true first so `spawn_death_watcher` never respawns a worker
                // while we are shutting down.
                w.recycling.store(true, Ordering::Release);
            }
            std::mem::take(&mut *guard)
        };

        // Briefly wait for in-flight sessions to finish before terminating Chrome processes.
        let drain_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < drain_deadline
            && workers
                .iter()
                .any(|w| w.active_sessions.load(Ordering::Acquire) > 0)
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        for w in &workers {
            w.dead.store(true, Ordering::Release);
            w.warm_tabs.lock().await.clear();
        }
        self.cached_contexts.lock().await.clear();
        self.domain_profiles.flush();
        self.flush_session_store();

        let _ = tokio::task::spawn_blocking(move || {
            for w in &workers {
                w.terminate();
                let _ = std::fs::remove_dir_all(&w.profile_dir);
            }
        })
        .await;
    }

    fn spawn_death_watcher(self: &Arc<Self>, slot_idx: usize, worker: &Arc<ShellWorker>) {
        let engine_weak = Arc::downgrade(self);
        // Hold a Weak reference (not a strong Arc!) so retiring a worker drops its last strong
        // Arc and kills/reaps the Chrome process instead of deadlocking on close_notified().
        let worker_weak = Arc::downgrade(worker);
        let cdp = worker.cdp.clone();
        tokio::spawn(async move {
            cdp.close_notified().await;
            let Some(worker) = worker_weak.upgrade() else {
                return;
            };
            worker.dead.store(true, Ordering::Release);
            let Some(engine) = engine_weak.upgrade() else {
                return;
            };
            if worker
                .recycling
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                let _ = engine.replace_and_drain_worker(slot_idx, worker).await;
            }
        });
    }

    fn spawn_prewarm_replenish(self: &Arc<Self>, worker: &Arc<ShellWorker>) {
        let target = self.prewarm_tabs_per_worker;
        if target == 0 || !worker.is_healthy() {
            return;
        }
        // Hold Weak<ShellWorker> so background pre-warming never pins a retired worker alive.
        let worker_weak = Arc::downgrade(worker);
        tokio::spawn(async move {
            let Some(w) = worker_weak.upgrade() else {
                return;
            };
            if !w.is_healthy() {
                return;
            }
            let current = w.warm_tabs.lock().await.len();
            let in_flight = w.warm_in_flight.load(Ordering::Acquire);
            if current + in_flight >= target {
                return;
            }
            let to_spawn = target - (current + in_flight);
            for _ in 0..to_spawn {
                if !w.is_healthy() {
                    break;
                }
                w.warm_in_flight.fetch_add(1, Ordering::AcqRel);
                let res = CrawlSession::prewarm_tab(&w).await;
                w.warm_in_flight.fetch_sub(1, Ordering::AcqRel);
                if let Ok(tab) = res {
                    if w.is_healthy() {
                        let mut pool = w.warm_tabs.lock().await;
                        if pool.len() < target {
                            pool.push_back(tab);
                            continue;
                        }
                    }
                    // Worker recycled/died or pool already full: dispose unused warm context.
                    let _ = w
                        .cdp
                        .call_timeout(
                            "Target.disposeBrowserContext",
                            serde_json::json!({ "browserContextId": tab.browser_context_id }),
                            None,
                            Duration::from_secs(2),
                        )
                        .await;
                } else {
                    break;
                }
            }
        });
    }

    async fn acquire_least_loaded_worker(
        self: &Arc<Self>,
    ) -> Result<(usize, Arc<ShellWorker>, Option<OwnedSemaphorePermit>)> {
        loop {
            let notified = self.slot_available.notified();
            let start_idx = self.rr_index.fetch_add(1, Ordering::Relaxed);
            let mut candidates: Vec<(usize, usize, bool, Arc<ShellWorker>)> = Vec::new();
            let mut all_disconnected = true;
            let mut fallback_slot: Option<(usize, Arc<ShellWorker>)> = None;

            {
                let guard = self.workers.read().await;
                let len = guard.len();
                if len == 0 {
                    bail!("No worker processes available in AnthoEngine");
                }
                for offset in 0..len {
                    let idx = (start_idx + offset) % len;
                    let w = &guard[idx];
                    if fallback_slot.is_none() {
                        fallback_slot = Some((idx, w.clone()));
                    }
                    if w.dead.load(Ordering::Acquire) || w.cdp.is_disconnected() {
                        continue;
                    }
                    all_disconnected = false;
                    let load = w.active_sessions.load(Ordering::Relaxed);
                    let recycling = w.recycling.load(Ordering::Acquire);
                    candidates.push((idx, load, recycling, w.clone()));
                }
            }

            // Prefer healthy non-recycling workers with the lowest active load.
            candidates.sort_by_key(|(_, load, recycling, _)| (*recycling, *load));
            for (idx, _, _, w) in candidates {
                match w.session_slots {
                    Some(ref sem) => {
                        if let Ok(permit) = sem.clone().try_acquire_owned() {
                            return Ok((idx, w, Some(permit)));
                        }
                    }
                    None => return Ok((idx, w, None)),
                }
            }

            if all_disconnected {
                let Some((slot_idx, dead_worker)) = fallback_slot else {
                    bail!("No worker slots available");
                };
                if dead_worker
                    .recycling
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
                {
                    let _ = self
                        .replace_and_drain_worker(slot_idx, dead_worker.clone())
                        .await;
                } else {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                let guard = self.workers.read().await;
                let w = guard[slot_idx].clone();
                if w.dead.load(Ordering::Acquire) || w.cdp.is_disconnected() {
                    bail!("Worker process unavailable after self-heal attempt");
                }
                let permit = match w.session_slots {
                    Some(ref sem) => Some(
                        sem.clone()
                            .acquire_owned()
                            .await
                            .map_err(|_| anyhow!("Worker semaphore closed"))?,
                    ),
                    None => None,
                };
                return Ok((slot_idx, w, permit));
            }

            // If all existing workers are at capacity and autoscaling has headroom, spawn an extra worker.
            let current_len = self.workers.read().await.len();
            if current_len < self.max_workers
                && self
                    .scaling_up
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
            {
                let seq = self.next_worker_seq.fetch_add(1, Ordering::Relaxed);
                let spawned = spawn_worker(
                    &self.bin_path,
                    seq,
                    &self.browser_mode,
                    self.js_max_old_space_mb,
                    self.max_contexts_per_worker,
                    self.strict_site_isolation,
                )
                .await;
                self.scaling_up.store(false, Ordering::Release);
                if let Ok(w) = spawned {
                    let w = Arc::new(w);
                    let slot_idx = {
                        let mut guard = self.workers.write().await;
                        guard.push(w.clone());
                        guard.len() - 1
                    };
                    self.spawn_death_watcher(slot_idx, &w);
                    self.spawn_prewarm_replenish(&w);
                    self.slot_available.notify_waiters();
                    continue;
                }
            }

            // All live workers are at `max_contexts_per_worker`; wait until any slot or replacement frees up.
            tokio::select! {
                _ = notified => {}
                _ = tokio::time::sleep(Duration::from_millis(25)) => {}
            }
        }
    }

    async fn acquire_pinned_worker_permit(
        worker: &Arc<ShellWorker>,
    ) -> Option<Option<OwnedSemaphorePermit>> {
        let Some(ref sem) = worker.session_slots else {
            return worker.is_healthy().then_some(None);
        };
        if !worker.is_healthy() {
            return None;
        }
        tokio::select! {
            res = sem.clone().acquire_owned() => match res {
                Ok(p) if worker.is_healthy() => Some(Some(p)),
                _ => None,
            },
            _ = worker.cdp.close_notified() => None,
        }
    }

    fn maybe_schedule_worker_recycle(
        self: &Arc<Self>,
        slot_hint: Option<usize>,
        worker: &Arc<ShellWorker>,
        assigned: u64,
    ) {
        if self.max_crawls_per_worker > 0
            && assigned >= self.max_crawls_per_worker
            && worker
                .recycling
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            let engine_clone = Arc::clone(self);
            let retiring_worker = Arc::clone(worker);
            tokio::spawn(async move {
                let slot_idx = match slot_hint {
                    Some(idx) => idx,
                    None => {
                        let guard = engine_clone.workers.read().await;
                        match guard.iter().position(|w| Arc::ptr_eq(w, &retiring_worker)) {
                            Some(pos) => pos,
                            None => return,
                        }
                    }
                };
                let _ = engine_clone
                    .replace_and_drain_worker(slot_idx, retiring_worker)
                    .await;
            });
        }
    }

    /// Assigns a `CrawlSession` on the least-loaded healthy worker (or reuses a warm cached
    /// `BrowserContext` + `LocalProxyBridge` when `opts.context_key` matches), triggering background
    /// zero-downtime replacement if the worker reached `max_crawls_per_worker`.
    pub async fn new_session(self: &Arc<Self>, mut opts: SessionOptions) -> Result<CrawlSession> {
        let context_key = opts
            .context_key
            .take()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());
        opts.context_key = context_key.clone();

        if let (Some(ref key), true) = (&context_key, self.max_cached_contexts > 0) {
            let ttl = Duration::from_secs(opts.context_ttl_secs.max(1));
            let mut expired_or_replaced: Vec<CachedContext> = Vec::new();
            let cached_hit = {
                let mut guard = self.cached_contexts.lock().await;
                let now = Instant::now();
                let stale_keys: Vec<String> = guard
                    .iter()
                    .filter(|(_, e)| {
                        now.duration_since(e.last_used) > ttl || !e.guard.worker.is_healthy()
                    })
                    .map(|(k, _)| k.clone())
                    .collect();
                for sk in stale_keys {
                    if let Some(removed) = guard.remove(&sk) {
                        expired_or_replaced.push(removed);
                    }
                }

                if opts.reset_context {
                    if let Some(removed) = guard.remove(key) {
                        expired_or_replaced.push(removed);
                    }
                    None
                } else {
                    let compatible = guard.get(key).is_some_and(|e| {
                        e.proxy == opts.proxy
                            && e.proxy_bypass_list == opts.proxy_bypass_list
                            && e.guard.worker.is_healthy()
                    });
                    if compatible {
                        let entry = guard.get_mut(key).expect("checked compatibility above");
                        entry.last_used = now;
                        Some(entry.guard.clone())
                    } else {
                        if let Some(removed) = guard.remove(key) {
                            expired_or_replaced.push(removed);
                        }
                        None
                    }
                }
            };
            drop(expired_or_replaced);

            if let Some(ctx_guard) = cached_hit {
                let worker = ctx_guard.worker.clone();
                if let Some(permit) = Self::acquire_pinned_worker_permit(&worker).await {
                    let assigned = worker.mark_session_started();
                    self.maybe_schedule_worker_recycle(None, &worker, assigned);

                    match CrawlSession::open_in_existing_context(
                        worker.clone(),
                        ctx_guard.browser_context_id.clone(),
                        ctx_guard.proxy_bridge.clone(),
                        opts.clone(),
                        true,
                        false,
                        permit,
                        Some(self.slot_available.clone()),
                        self.asset_cache.clone(),
                    )
                    .await
                    {
                        Ok(mut sess) => {
                            sess.attach_context_guard(ctx_guard);
                            return Ok(sess);
                        }
                        Err(_) => {
                            if worker.active_sessions.fetch_sub(1, Ordering::AcqRel) == 1 {
                                worker.session_drained.notify_waiters();
                            }
                            self.slot_available.notify_waiters();
                            drop(ctx_guard);
                            self.evict_context(key).await;
                        }
                    }
                } else {
                    drop(ctx_guard);
                    self.evict_context(key).await;
                }
            }
        }

        let cache_context = context_key.is_some() && self.max_cached_contexts > 0;
        let (slot_idx, worker, permit) = self.acquire_least_loaded_worker().await?;
        let assigned = worker.mark_session_started();
        self.maybe_schedule_worker_recycle(Some(slot_idx), &worker, assigned);

        // Fast path: check out a pre-warmed, pre-stealthed `about:blank` tab when this crawl uses
        // default unproxied, non-keyed, default-viewport settings.
        if !cache_context
            && self.prewarm_tabs_per_worker > 0
            && opts.proxy.is_none()
            && opts.stealth.is_none()
            && opts.profile.is_none()
            && opts.locale.is_none()
            && !opts.fingerprint_noise
            && opts.viewport_width.is_none()
        {
            let warm = worker.warm_tabs.lock().await.pop_front();
            if let Some(tab) = warm {
                self.spawn_prewarm_replenish(&worker);
                match CrawlSession::attach_warm_tab(
                    worker.clone(),
                    tab,
                    opts,
                    permit,
                    Some(self.slot_available.clone()),
                    self.asset_cache.clone(),
                )
                .await
                {
                    Ok(sess) => return Ok(sess),
                    Err(e) => {
                        if worker.active_sessions.fetch_sub(1, Ordering::AcqRel) == 1 {
                            worker.session_drained.notify_waiters();
                        }
                        self.slot_available.notify_waiters();
                        return Err(e);
                    }
                }
            }
        }

        let opts_for_cache = opts.clone();
        match CrawlSession::create_context_and_tab(
            worker.clone(),
            opts,
            !cache_context,
            permit,
            Some(self.slot_available.clone()),
            self.asset_cache.clone(),
        )
        .await
        {
            Ok((mut sess, browser_context_id, proxy_bridge)) => {
                if let Some(key) = context_key {
                    if self.max_cached_contexts > 0 {
                        let ctx_guard = Arc::new(CachedContextGuard {
                            worker,
                            browser_context_id,
                            proxy_bridge,
                        });
                        sess.attach_context_guard(ctx_guard.clone());
                        let mut evicted: Option<CachedContext> = None;
                        {
                            let mut guard = self.cached_contexts.lock().await;
                            if guard.len() >= self.max_cached_contexts && !guard.contains_key(&key)
                            {
                                if let Some(lru_key) = guard
                                    .iter()
                                    .min_by_key(|(_, e)| e.last_used)
                                    .map(|(k, _)| k.clone())
                                {
                                    evicted = guard.remove(&lru_key);
                                }
                            }
                            guard.insert(
                                key,
                                CachedContext {
                                    guard: ctx_guard,
                                    proxy: opts_for_cache.proxy,
                                    proxy_bypass_list: opts_for_cache.proxy_bypass_list,
                                    last_used: Instant::now(),
                                },
                            );
                        }
                        drop(evicted);
                    }
                }
                Ok(sess)
            }
            Err(e) => {
                if worker.active_sessions.fetch_sub(1, Ordering::AcqRel) == 1 {
                    worker.session_drained.notify_waiters();
                }
                self.slot_available.notify_waiters();
                Err(e)
            }
        }
    }

    async fn replace_and_drain_worker(
        self: &Arc<Self>,
        slot_idx: usize,
        retiring: Arc<ShellWorker>,
    ) -> Result<()> {
        let seq = self.next_worker_seq.fetch_add(1, Ordering::Relaxed);
        // Spawn the replacement worker BEFORE swapping the slot so callers experience 0ms downtime!
        let replacement = Arc::new(
            spawn_worker(
                &self.bin_path,
                seq,
                &self.browser_mode,
                self.js_max_old_space_mb,
                self.max_contexts_per_worker,
                self.strict_site_isolation,
            )
            .await?,
        );

        let swapped = {
            let mut write_guard = self.workers.write().await;
            if slot_idx < write_guard.len() && Arc::ptr_eq(&write_guard[slot_idx], &retiring) {
                write_guard[slot_idx] = replacement.clone();
                self.recycle_count.fetch_add(1, Ordering::Relaxed);
                true
            } else {
                false
            }
        };

        if swapped {
            self.spawn_death_watcher(slot_idx, &replacement);
            self.spawn_prewarm_replenish(&replacement);
            self.slot_available.notify_waiters();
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

        // Mark dead before dropping cached contexts so `CachedContextGuard::drop` skips
        // unnecessary CDP disposal RPCs on the worker we are about to kill.
        retiring.dead.store(true, Ordering::Release);
        retiring.warm_tabs.lock().await.clear();

        let retired_contexts: Vec<CachedContext> = {
            let mut guard = self.cached_contexts.lock().await;
            let keys: Vec<String> = guard
                .iter()
                .filter(|(_, e)| Arc::ptr_eq(&e.guard.worker, &retiring))
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter().filter_map(|k| guard.remove(&k)).collect()
        };
        drop(retired_contexts);

        // Explicitly kill and reap the old Chrome child process right away (even if any caller
        // still holds a stray Arc), then drop `retiring` so `ShellWorker::drop` cleans `profile_dir`.
        let retiring_bg = retiring.clone();
        let _ = tokio::task::spawn_blocking(move || retiring_bg.terminate()).await;
        drop(retiring);
        Ok(())
    }
}

fn pick_free_port() -> Result<u16> {
    let l = TcpListener::bind(("127.0.0.1", 0))?;
    Ok(l.local_addr()?.port())
}

/// Returns the Chrome-for-Testing platform identifier for the current OS & CPU architecture.
pub fn current_chrome_for_testing_platform() -> Result<&'static str> {
    match (env::consts::OS, env::consts::ARCH) {
        ("linux", "x86_64") => Ok("linux64"),
        ("linux", "aarch64") => Ok("linux-arm64"),
        ("macos", "aarch64") => Ok("mac-arm64"),
        ("macos", "x86_64") => Ok("mac-x64"),
        ("windows", "x86_64") => Ok("win64"),
        ("windows", "x86") => Ok("win32"),
        (os, arch) => bail!("Unsupported platform for chrome-headless-shell: {os}-{arch}"),
    }
}

/// Default per-user cache directory where `anthobrowse setup` installs `chrome-headless-shell`.
/// Override with `ANTHOBROWSE_CACHE_DIR`.
pub fn default_browser_cache_dir() -> PathBuf {
    if let Ok(dir) = env::var("ANTHOBROWSE_CACHE_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = env::var("LOCALAPPDATA") {
            if !local.trim().is_empty() {
                return PathBuf::from(local).join("anthobrowse");
            }
        }
        if let Ok(profile) = env::var("USERPROFILE") {
            if !profile.trim().is_empty() {
                return PathBuf::from(profile).join(".cache").join("anthobrowse");
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = env::var("HOME") {
            if !home.trim().is_empty() {
                return PathBuf::from(home)
                    .join("Library")
                    .join("Caches")
                    .join("anthobrowse");
            }
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Ok(xdg) = env::var("XDG_CACHE_HOME") {
            if !xdg.trim().is_empty() {
                return PathBuf::from(xdg).join("anthobrowse");
            }
        }
        if let Ok(home) = env::var("HOME") {
            if !home.trim().is_empty() {
                return PathBuf::from(home).join(".cache").join("anthobrowse");
            }
        }
    }
    env::temp_dir().join("anthobrowse")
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
    let cache_dir = default_browser_cache_dir();

    let mut roots = vec![cwd, cache_dir];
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
        "chrome-headless-shell-win64/chrome-headless-shell.exe",
        "chrome-headless-shell-win32/chrome-headless-shell.exe",
        "chrome-headless-shell-linux64/chrome-headless-shell",
        "chrome-headless-shell-linux-arm64/chrome-headless-shell",
        "chrome-headless-shell-mac-arm64/chrome-headless-shell",
        "chrome-headless-shell-mac-x64/chrome-headless-shell",
        "bin/chrome-headless-shell-win64/chrome-headless-shell.exe",
        "bin/chrome-headless-shell-win32/chrome-headless-shell.exe",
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
        "Could not find `chrome-headless-shell` binary. Run `anthobrowse setup` (or set CHROME_HEADLESS_SHELL)."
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

async fn spawn_worker(
    bin: &Path,
    worker_seq: u64,
    mode: &BrowserMode,
    js_max_old_space_mb: u32,
    max_contexts_per_worker: usize,
    strict_site_isolation: bool,
) -> Result<ShellWorker> {
    let port = pick_free_port()?;
    let profile_dir = env::temp_dir().join(format!(
        "anthobrowse-profile-{}-{}-{}",
        std::process::id(),
        worker_seq,
        port
    ));
    std::fs::create_dir_all(&profile_dir)?;

    // Chromium's `headless/lib/browser/command_line_handler.cc` rejects combining
    // `--enable-begin-frame-control` with `--site-per-process`, so `strict_site_isolation`
    // runs headless OOPIF isolation without BeginFrame control.
    let is_begin_frame_controlled =
        matches!(mode, BrowserMode::HeadlessShell0Fps) && !strict_site_isolation;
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
    } else if matches!(mode, BrowserMode::HeadlessShell0Fps) {
        cmd.args(["--headless", "--disable-gpu", "--window-size=1920,1080"]);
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
    ]);
    if strict_site_isolation {
        cmd.args([
            "--site-per-process",
            "--disable-features=Translate,BackForwardCache,OptimizationHints,MediaRouter",
        ]);
    } else {
        // Coalesce cross-origin iframe renderers when low-RAM throughput is prioritized over strict site isolation.
        cmd.args([
            "--disable-site-isolation-trials",
            "--disable-features=IsolateOrigins,site-per-process,Translate,BackForwardCache,OptimizationHints,MediaRouter",
        ]);
    }
    cmd.args([
        &format!("--js-flags=--max-old-space-size={js_max_old_space_mb}"),
        // --- Prevent WebRTC UDP IP Leaks Around Per-Session Proxies ---
        "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
        // --- Memory & CPU Stripping Flags ---
        "--disable-extensions",
        "--disable-background-networking",
        "--disable-background-timer-throttling",
        "--disable-backgrounding-occluded-windows",
        "--disable-renderer-backgrounding",
        "--disable-breakpad",
        "--disable-hang-monitor",
        "--disable-ipc-flooding-protection",
        "--disk-cache-size=1",
        "--media-cache-size=1",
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
        "--lang=en-US",
    ]);
    if let Ok(out) = Command::new(bin).arg("--version").output() {
        let ver_str = String::from_utf8_lossy(&out.stdout);
        if let Some(ver) = ver_str
            .split_whitespace()
            .rev()
            .find(|tok| tok.chars().next().is_some_and(|c| c.is_ascii_digit()))
        {
            let clean_ua = crate::stealth::StealthProfile::default_for_version(ver).user_agent();
            cmd.arg(format!("--user-agent={clean_ua}"));
        }
    }
    cmd.arg("about:blank");
    let stderr_file = std::fs::File::create(profile_dir.join("shell-stderr.log"))?;
    cmd.stdout(Stdio::null()).stderr(Stdio::from(stderr_file));

    if env::var("CHROME_NO_SANDBOX").as_deref() == Ok("1") {
        cmd.arg("--no-sandbox");
    }
    if env::var("CHROME_DISABLE_DEV_SHM_USAGE").as_deref() == Ok("1") {
        cmd.arg("--disable-dev-shm-usage");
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

    let pid = child.id();
    Ok(ShellWorker {
        worker_seq,
        cdp_port: port,
        cdp,
        chrome_version,
        is_begin_frame_controlled,
        frame_lock: tokio::sync::Mutex::new(()),
        assigned_crawls: AtomicU64::new(0),
        active_sessions: AtomicUsize::new(0),
        peak_active_sessions: AtomicUsize::new(0),
        last_activity_unix: AtomicU64::new(now_unix_secs()),
        session_slots: (max_contexts_per_worker > 0)
            .then(|| Arc::new(Semaphore::new(max_contexts_per_worker))),
        session_drained: Notify::new(),
        recycling: AtomicBool::new(false),
        dead: AtomicBool::new(false),
        warm_tabs: Mutex::new(VecDeque::new()),
        warm_in_flight: AtomicUsize::new(0),
        pid,
        child: std::sync::Mutex::new(Some(child)),
        profile_dir,
    })
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn extract_host_key(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        host_port
            .split(']')
            .next()
            .unwrap_or(host_port)
            .trim_start_matches('[')
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    host.to_ascii_lowercase()
}
