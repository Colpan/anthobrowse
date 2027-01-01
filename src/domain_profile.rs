use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Learned per-host operational traits persisted across daemon restarts and batch runs.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DomainProfile {
    /// Unix timestamp (seconds) until which this host should route directly to `fallback_proxy`.
    #[serde(default)]
    pub escalated_until_unix: u64,
    /// Number of times `--http-first` succeeded with `StaticReady` on this host.
    #[serde(default)]
    pub http_first_static_hits: u64,
    /// Number of times `--http-first` fell back to `NeedsBrowser` (SPA / dynamic) on this host.
    #[serde(default)]
    pub http_first_spa_misses: u64,
    /// Number of times this host hit slow settle (`>= 5s`).
    #[serde(default)]
    pub slow_settle_hits: u64,
    /// Exponential moving average of settle latency in milliseconds.
    #[serde(default)]
    pub avg_settle_ms: u64,
    /// Last updated Unix timestamp (seconds).
    #[serde(default)]
    pub last_seen_unix: u64,
}

/// Thread-safe, optionally persisted per-domain adaptive profile store.
pub struct DomainProfileStore {
    persist_path: Option<PathBuf>,
    profiles: Mutex<HashMap<String, DomainProfile>>,
    dirty_writes: AtomicU64,
}

impl DomainProfileStore {
    /// Loads existing profiles from `persist_path` (if provided and readable), or starts empty.
    pub fn load_or_new(persist_path: Option<PathBuf>) -> Self {
        let loaded = persist_path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|raw| serde_json::from_str::<HashMap<String, DomainProfile>>(&raw).ok())
            .unwrap_or_default();
        Self {
            persist_path,
            profiles: Mutex::new(loaded),
            dirty_writes: AtomicU64::new(0),
        }
    }

    pub fn is_escalated(&self, host: &str) -> bool {
        let now = now_unix_secs();
        let Ok(mut guard) = self.profiles.lock() else {
            return false;
        };
        if let Some(p) = guard.get_mut(host) {
            if p.escalated_until_unix > now {
                return true;
            }
            p.escalated_until_unix = 0;
        }
        false
    }

    pub fn mark_escalated(&self, host: &str, ttl_secs: u64) {
        let now = now_unix_secs();
        if let Ok(mut guard) = self.profiles.lock() {
            let entry = guard.entry(host.to_string()).or_default();
            entry.escalated_until_unix = now.saturating_add(ttl_secs);
            entry.last_seen_unix = now;
        }
        self.maybe_flush();
    }

    pub fn escalated_count(&self) -> usize {
        let now = now_unix_secs();
        self.profiles
            .lock()
            .map(|g| g.values().filter(|p| p.escalated_until_unix > now).count())
            .unwrap_or(0)
    }

    pub fn record_http_first(&self, host: &str, static_ready: bool) {
        let now = now_unix_secs();
        if let Ok(mut guard) = self.profiles.lock() {
            let entry = guard.entry(host.to_string()).or_default();
            if static_ready {
                entry.http_first_static_hits = entry.http_first_static_hits.saturating_add(1);
            } else {
                entry.http_first_spa_misses = entry.http_first_spa_misses.saturating_add(1);
            }
            entry.last_seen_unix = now;
        }
        self.maybe_flush();
    }

    /// Returns `true` when this host has repeatedly proven to be a dynamic SPA (never static),
    /// allowing callers to skip speculative HTTP-first probes if desired.
    pub fn is_known_spa(&self, host: &str) -> bool {
        self.profiles
            .lock()
            .ok()
            .and_then(|g| g.get(host).cloned())
            .is_some_and(|p| p.http_first_spa_misses >= 3 && p.http_first_static_hits == 0)
    }

    pub fn record_settle_ms(&self, host: &str, elapsed_ms: u64) {
        let now = now_unix_secs();
        if let Ok(mut guard) = self.profiles.lock() {
            let entry = guard.entry(host.to_string()).or_default();
            if elapsed_ms >= 5_000 {
                entry.slow_settle_hits = entry.slow_settle_hits.saturating_add(1);
            }
            entry.avg_settle_ms = if entry.avg_settle_ms == 0 {
                elapsed_ms
            } else {
                (entry.avg_settle_ms * 3 + elapsed_ms) / 4
            };
            entry.last_seen_unix = now;
        }
        self.maybe_flush();
    }

    pub fn len(&self) -> usize {
        self.profiles.lock().map(|g| g.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Atomically flushes learned domain profiles to disk (if `persist_path` was configured).
    pub fn flush(&self) {
        let Some(ref path) = self.persist_path else {
            return;
        };
        let snapshot: HashMap<String, DomainProfile> = match self.profiles.lock() {
            Ok(g) => g.clone(),
            Err(_) => return,
        };
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        if let Ok(json) = serde_json::to_string_pretty(&snapshot) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            }
        }
    }

    fn maybe_flush(&self) {
        if self.persist_path.is_none() {
            return;
        }
        let n = self.dirty_writes.fetch_add(1, Ordering::Relaxed) + 1;
        if n.is_multiple_of(8) {
            self.flush();
        }
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persists_and_reloads_domain_profiles_and_escalation_ttl() {
        let path = std::env::temp_dir().join(format!("ab-domains-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);

        {
            let store = DomainProfileStore::load_or_new(Some(path.clone()));
            store.mark_escalated("blocked.example.com", 3600);
            store.record_http_first("spa.example.com", false);
            store.record_http_first("spa.example.com", false);
            store.record_http_first("spa.example.com", false);
            store.record_settle_ms("slow.example.com", 7200);
            store.flush();
        }

        let reloaded = DomainProfileStore::load_or_new(Some(path.clone()));
        assert!(reloaded.is_escalated("blocked.example.com"));
        assert_eq!(reloaded.escalated_count(), 1);
        assert!(reloaded.is_known_spa("spa.example.com"));
        assert!(!reloaded.is_known_spa("blocked.example.com"));
        let _ = std::fs::remove_file(&path);
    }
}
