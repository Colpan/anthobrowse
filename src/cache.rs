use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;

/// 43-byte 1x1 transparent GIF (pre-encoded base64 for zero-allocation image stubbing).
const TRANSPARENT_GIF_1X1_B64: &str = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
/// `/* ab:stub */`
const EMPTY_JS_STUB_B64: &str = "LyogYWI6c3R1YiAqLw==";
/// `window.fbq=window.fbq||function(){};`
const FBQ_JS_STUB_B64: &str = "d2luZG93LmZicT13aW5kb3cuZmJxfHxmdW5jdGlvbigpe307";
/// `window.hj=window.hj||function(){};`
const HJ_JS_STUB_B64: &str = "d2luZG93LmhqPXdpbmRvdy5oanx8ZnVuY3Rpb24oKXt9Ow==";
/// `window.Intercom=window.Intercom||function(){};`
const INTERCOM_JS_STUB_B64: &str =
    "d2luZG93LkludGVyY29tPXdpbmRvdy5JbnRlcmNvbXx8ZnVuY3Rpb24oKXt9Ow==";
/// `window.clarity=window.clarity||function(){};`
const CLARITY_JS_STUB_B64: &str = "d2luZG93LmNsYXJpdHk9d2luZG93LmNsYXJpdHl8fGZ1bmN0aW9uKCl7fTs=";
/// `{}`
const EMPTY_JSON_STUB_B64: &str = "e30=";
/// `<!DOCTYPE html><html><head></head><body></body></html>`
const EMPTY_HTML_STUB_B64: &str =
    "PCFET0NUWVBFIGh0bWw+PGh0bWw+PGhlYWQ+PC9oZWFkPjxib2R5PjwvYm9keT48L2h0bWw+";

/// Analytics & session-replay hosts safe to block/stub while keeping `googletagmanager.com/gtm.js`
/// intact so GTM-injected promos/modals continue to render.
const ANALYTICS_KEEP_GTM_SUBSTRINGS: &[&str] = &[
    "google-analytics.com",
    "stats.g.doubleclick.net",
    "doubleclick.net",
    "googlesyndication.com",
    "googleadservices.com",
    "hotjar.com",
    "hotjar.io",
    "fullstory.com",
    "clarity.ms",
    "mouseflow.com",
    "crazyegg.com",
    "luckyorange.com",
    "heapanalytics.com",
    "mixpanel.com",
    "amplitude.com",
    "cdn.segment.com",
    "api.segment.io",
    "sentry.io",
    "browser-intake-datadoghq",
    "datadoghq-browser-agent",
    "js-agent.newrelic.com",
    "bam.nr-data.net",
    "pendo.io",
    "bat.bing.com",
    "adservice.google.",
    "scorecardresearch.com",
    "quantserve.com",
    "hubspot.com/hs-scripts",
    "js.hs-analytics.net",
    "js.hs-banner.com",
    "js.hsadspixel.net",
    "marketo.net",
    "munchkin.marketo.net",
    "pardot.com",
    "demdex.net",
    "omtrdc.net",
    "posthog.com",
];

/// Social media pixels/embeds and heavy third-party chat, 3D tour, and map SDKs.
const SOCIAL_AND_WIDGET_SUBSTRINGS: &[&str] = &[
    // Social pixels & embeds
    "connect.facebook.net",
    "facebook.com/tr",
    "facebook.com/plugins",
    "analytics.tiktok.com",
    "tiktok.com/embed",
    "instagram.com/embed",
    "platform.twitter.com",
    "syndication.twitter.com",
    "static.ads-twitter.com",
    "snap.licdn.com",
    "px.ads.linkedin.com",
    "s.pinimg.com/ct/",
    "ct.pinterest.com",
    "sc-static.net/scevent",
    "alb.reddit.com",
    "redditstatic.com/ads",
    "youtube.com/embed",
    "youtube-nocookie.com/embed",
    "ytimg.com",
    "vimeo.com/video",
    "player.vimeo.com",
    // Heavy chat, 3D tour & map widgets
    "widget.intercom.io",
    "js.intercomcdn.com",
    "js.driftt.com",
    "static.zdassets.com",
    "ekr.zdassets.com",
    "client.crisp.chat",
    "cdn.livechatinc.com",
    "embed.tawk.to",
    "cdn.eliseai.com",
    "meetelise.com",
    "sierra.chat",
    "cdn.userway.org",
    "acsbapp.com",
    "my.matterport.com",
    "static.matterport.com",
    "api.mapbox.com",
    "tiles.mapbox.com",
    "maps.googleapis.com/maps/api/js",
    "maps.googleapis.com/maps/vt",
    "maps.gstatic.com/mapfiles",
    "khms0.googleapis.com",
    "khms1.googleapis.com",
];

/// A zero-allocation synthetic `200 OK` response returned via CDP `Fetch.fulfillRequest`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntheticStub {
    pub status: u16,
    pub content_type: &'static str,
    pub body_base64: &'static str,
}

/// Controls which requests are intercepted and fulfilled with instant synthetic `200 OK` stubs.
#[derive(Clone, Debug, Default)]
pub struct StubPolicy {
    pub stub_images: bool,
    pub stub_video: bool,
    pub stub_fonts: bool,
    pub block_analytics_keep_gtm: bool,
    pub block_social_and_widgets: bool,
    pub block_trackers: bool,
    pub extra_blocked_urls: Vec<String>,
}

impl StubPolicy {
    pub fn any_active(&self) -> bool {
        self.stub_images
            || self.stub_video
            || self.stub_fonts
            || self.block_analytics_keep_gtm
            || self.block_social_and_widgets
            || self.block_trackers
            || !self.extra_blocked_urls.is_empty()
    }
}

/// Decides whether an intercepted request should be fulfilled immediately with a synthetic stub.
pub fn match_synthetic_stub(
    policy: &StubPolicy,
    resource_type: &str,
    url: &str,
) -> Option<SyntheticStub> {
    if !policy.any_active() {
        return None;
    }
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("data:") || lower.starts_with("blob:") {
        return None;
    }

    // 1) Resource-type level stubbing (catches extensionless CDN URLs like `/_next/image?...`).
    if policy.stub_images && resource_type.eq_ignore_ascii_case("Image") {
        return Some(SyntheticStub {
            status: 200,
            content_type: "image/gif",
            body_base64: TRANSPARENT_GIF_1X1_B64,
        });
    }
    if policy.stub_video && resource_type.eq_ignore_ascii_case("Media") {
        return Some(SyntheticStub {
            status: 200,
            content_type: "application/octet-stream",
            body_base64: "",
        });
    }
    if policy.stub_fonts && resource_type.eq_ignore_ascii_case("Font") {
        return Some(SyntheticStub {
            status: 200,
            content_type: "font/woff2",
            body_base64: "",
        });
    }

    // 2) Tiered domain/path blocking (keep GTM allowed unless `block_trackers` is explicitly set).
    let mut matched_domain = false;
    if policy.block_analytics_keep_gtm
        && !lower.contains("googletagmanager.com/gtm.js")
        && ANALYTICS_KEEP_GTM_SUBSTRINGS
            .iter()
            .any(|p| lower.contains(p))
    {
        matched_domain = true;
    }
    if !matched_domain
        && policy.block_social_and_widgets
        && SOCIAL_AND_WIDGET_SUBSTRINGS
            .iter()
            .any(|p| lower.contains(p))
    {
        matched_domain = true;
    }
    if !matched_domain
        && policy.block_trackers
        && (lower.contains("googletagmanager.com")
            || ANALYTICS_KEEP_GTM_SUBSTRINGS
                .iter()
                .any(|p| lower.contains(p)))
    {
        matched_domain = true;
    }
    if !matched_domain && !policy.extra_blocked_urls.is_empty() {
        for pat in &policy.extra_blocked_urls {
            if crate::cdp::wildcard_match(pat, url) {
                matched_domain = true;
                break;
            }
        }
    }

    if !matched_domain {
        return None;
    }

    Some(stub_for_resource_type(resource_type, &lower))
}

fn stub_for_resource_type(resource_type: &str, lower_url: &str) -> SyntheticStub {
    if resource_type.eq_ignore_ascii_case("Script") {
        let body = if lower_url.contains("facebook") || lower_url.contains("fbevents") {
            FBQ_JS_STUB_B64
        } else if lower_url.contains("hotjar") {
            HJ_JS_STUB_B64
        } else if lower_url.contains("intercom") {
            INTERCOM_JS_STUB_B64
        } else if lower_url.contains("clarity.ms") {
            CLARITY_JS_STUB_B64
        } else {
            EMPTY_JS_STUB_B64
        };
        SyntheticStub {
            status: 200,
            content_type: "application/javascript; charset=utf-8",
            body_base64: body,
        }
    } else if resource_type.eq_ignore_ascii_case("Stylesheet") {
        SyntheticStub {
            status: 200,
            content_type: "text/css; charset=utf-8",
            body_base64: "",
        }
    } else if resource_type.eq_ignore_ascii_case("Image") {
        SyntheticStub {
            status: 200,
            content_type: "image/gif",
            body_base64: TRANSPARENT_GIF_1X1_B64,
        }
    } else if resource_type.eq_ignore_ascii_case("XHR")
        || resource_type.eq_ignore_ascii_case("Fetch")
    {
        SyntheticStub {
            status: 200,
            content_type: "application/json; charset=utf-8",
            body_base64: EMPTY_JSON_STUB_B64,
        }
    } else if resource_type.eq_ignore_ascii_case("Document") {
        SyntheticStub {
            status: 200,
            content_type: "text/html; charset=utf-8",
            body_base64: EMPTY_HTML_STUB_B64,
        }
    } else {
        SyntheticStub {
            status: 200,
            content_type: "text/plain; charset=utf-8",
            body_base64: "",
        }
    }
}

/// Configuration for the compressed cross-session [`SharedAssetCache`].
#[derive(Clone, Debug)]
pub struct AssetCacheConfig {
    /// Maximum total compressed bytes held in RAM (default `64 MiB`, ~250–300 MiB uncompressed).
    pub max_bytes: usize,
    /// Maximum uncompressed size of a single cached asset (default `2 MiB`).
    pub max_entry_bytes: usize,
    /// Optional directory to persist compressed `.abcache` files across process restarts.
    pub disk_dir: Option<PathBuf>,
    /// Maximum total compressed bytes allowed on disk in `disk_dir` (default `512 MiB`).
    /// When exceeded, the oldest `.abcache` files are pruned down to 80% of the cap.
    pub max_disk_bytes: usize,
    /// Default TTL in seconds when a cacheable response omits `Cache-Control: max-age=...`
    /// (default `86_400` = 24 hours; explicit `max-age` values are clamped to `[60s, 7d]`).
    pub default_ttl_secs: u64,
}

impl Default for AssetCacheConfig {
    fn default() -> Self {
        Self {
            max_bytes: 64 * 1024 * 1024,
            max_entry_bytes: 2 * 1024 * 1024,
            disk_dir: None,
            max_disk_bytes: 512 * 1024 * 1024,
            default_ttl_secs: 86_400,
        }
    }
}

const MAX_TTL_SECS: u64 = 7 * 86_400;
const L1_MAX_ENTRIES: usize = 32;
const L1_MAX_BYTES: usize = 16 * 1024 * 1024;
const L1_MAX_ENTRY_BYTES: usize = 1024 * 1024;

/// Runtime telemetry snapshot for [`SharedAssetCache`].
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AssetCacheStats {
    pub entries: usize,
    pub hits: u64,
    #[serde(default)]
    pub l1_hits: u64,
    pub misses: u64,
    pub compressed_bytes: u64,
    pub uncompressed_bytes: u64,
    pub bytes_saved: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredAsset {
    status: u16,
    headers: Vec<(String, String)>,
    /// Compressed bytes if `gzip == true`, otherwise raw bytes (e.g. already-compressed woff2).
    data: Vec<u8>,
    gzip: bool,
    uncompressed_len: usize,
    /// Unix timestamp (seconds) after which this entry is expired and evicted.
    #[serde(default)]
    expires_at_unix: u64,
    #[serde(skip)]
    last_tick: u64,
}

/// Ready-to-serve asset returned on a cache hit.
#[derive(Clone, Debug)]
pub struct ResolvedCachedAsset {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    /// Pre-Base64'd response body wrapped in `Arc` so hot L1 hits are zero-copy.
    pub body_base64: Arc<String>,
    pub uncompressed_len: usize,
}

#[derive(Clone, Debug)]
struct L1Entry {
    asset: ResolvedCachedAsset,
    expires_at_unix: u64,
    approx_bytes: usize,
    last_tick: u64,
}

/// RAII guard for an in-flight cache-miss fetch. Dropping it removes the URL from the in-flight map
/// and wakes all concurrent sessions waiting on the same asset (even if the fetch errored or closed).
pub struct InFlightGuard {
    inflight: Arc<Mutex<HashMap<String, Arc<Notify>>>>,
    url: String,
    notify: Arc<Notify>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.inflight.lock() {
            if map
                .get(&self.url)
                .is_some_and(|existing| Arc::ptr_eq(existing, &self.notify))
            {
                map.remove(&self.url);
            }
        }
        self.notify.notify_waiters();
    }
}

/// Result of looking up a URL with single-flight coalescing across concurrent sessions.
pub enum CacheLookup {
    /// Already in cache (RAM or disk) and not expired.
    Hit(ResolvedCachedAsset),
    /// Another session is currently fetching this exact URL; await `Notify::notified()` then re-check `get()`.
    Wait(Arc<Notify>),
    /// This caller won the claim to fetch the URL from network; drop the guard once `put()` finishes.
    Fetch(InFlightGuard),
}

struct LruInner {
    /// Hot L1 tier: pre-Base64'd `Arc<String>` entries for zero-decompression repeat hits.
    l1_entries: HashMap<Arc<str>, L1Entry>,
    l1_order: BTreeMap<u64, Arc<str>>,
    l1_bytes: usize,
    l1_hits: u64,
    /// L2 tier: gzip-compressed RAM LRU.
    entries: HashMap<Arc<str>, StoredAsset>,
    order: BTreeMap<u64, Arc<str>>,
    tick: u64,
    compressed_bytes: usize,
    uncompressed_bytes: usize,
    hits: u64,
    misses: u64,
    bytes_saved: u64,
}

impl LruInner {
    #[inline]
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }
}

/// Thread-safe, two-tier (hot pre-Base64 L1 + gzip-compressed L2 RAM/disk) LRU cache of static web
/// assets (`Script`, `Stylesheet`, `Font`) shared across all `BrowserContext`s, domains, and worker
/// recycles inside an [`crate::AnthoEngine`].
pub struct SharedAssetCache {
    cfg: AssetCacheConfig,
    inner: Mutex<LruInner>,
    inflight: Arc<Mutex<HashMap<String, Arc<Notify>>>>,
    disk_writes: Arc<AtomicU64>,
}

impl SharedAssetCache {
    pub fn new(cfg: AssetCacheConfig) -> Self {
        if let Some(ref dir) = cfg.disk_dir {
            let _ = std::fs::create_dir_all(dir);
        }
        Self {
            cfg,
            inner: Mutex::new(LruInner {
                l1_entries: HashMap::new(),
                l1_order: BTreeMap::new(),
                l1_bytes: 0,
                l1_hits: 0,
                entries: HashMap::new(),
                order: BTreeMap::new(),
                tick: 0,
                compressed_bytes: 0,
                uncompressed_bytes: 0,
                hits: 0,
                misses: 0,
                bytes_saved: 0,
            }),
            inflight: Arc::new(Mutex::new(HashMap::new())),
            disk_writes: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Returns `true` if a response is safe and worthwhile to store in the shared cross-origin cache.
    pub fn is_cacheable(
        resource_type: &str,
        status: u16,
        headers: &[(String, String)],
        body_len: usize,
    ) -> bool {
        if status != 200 || body_len == 0 {
            return false;
        }
        if !matches!(resource_type, "Script" | "Stylesheet" | "Font") {
            return false;
        }
        for (k, v) in headers {
            let kl = k.to_ascii_lowercase();
            if kl == "set-cookie" {
                return false;
            }
            if kl == "cache-control" {
                let vl = v.to_ascii_lowercase();
                if vl.contains("no-store") || vl.contains("private") {
                    return false;
                }
                if parse_max_age_secs(&vl) == Some(0) {
                    return false;
                }
            }
            if kl == "vary" {
                let vl = v.to_ascii_lowercase();
                if vl.split(',').any(|tok| {
                    let t = tok.trim();
                    t == "*" || t == "cookie" || t == "authorization"
                }) {
                    return false;
                }
            }
        }
        true
    }

    /// Looks up `url` in hot L1 pre-Base64 RAM, then L2 compressed RAM (or optional disk cache),
    /// decompressing on L2/disk hit and promoting to L1. Expired entries are evicted.
    pub fn get(&self, url: &str) -> Option<ResolvedCachedAsset> {
        let now = now_unix_secs();
        let stored = {
            let mut g = self.inner.lock().ok()?;
            // Fast path: hot L1 pre-Base64 hit (zero decompression, zero Base64, zero String alloc).
            if let Some((key_arc, old_tick, expired, asset)) =
                g.l1_entries.get_key_value(url).map(|(k, l1)| {
                    let exp = l1.expires_at_unix > 0 && now >= l1.expires_at_unix;
                    (k.clone(), l1.last_tick, exp, l1.asset.clone())
                })
            {
                if expired {
                    Self::remove_l1_locked(&mut g, url);
                } else {
                    g.hits = g.hits.saturating_add(1);
                    g.l1_hits = g.l1_hits.saturating_add(1);
                    g.bytes_saved = g.bytes_saved.saturating_add(asset.uncompressed_len as u64);
                    let new_tick = g.next_tick();
                    g.l1_order.remove(&old_tick);
                    if let Some(l1) = g.l1_entries.get_mut(url) {
                        l1.last_tick = new_tick;
                    }
                    g.l1_order.insert(new_tick, key_arc);
                    return Some(asset);
                }
            }
            if let Some((key_arc, old_tick, expired)) =
                g.entries.get_key_value(url).map(|(k, e)| {
                    let exp = e.expires_at_unix > 0 && now >= e.expires_at_unix;
                    (k.clone(), e.last_tick, exp)
                })
            {
                if expired {
                    if let Some(old) = g.entries.remove(url) {
                        g.compressed_bytes = g.compressed_bytes.saturating_sub(old.data.len());
                        g.uncompressed_bytes =
                            g.uncompressed_bytes.saturating_sub(old.uncompressed_len);
                        g.order.remove(&old.last_tick);
                    }
                    None
                } else {
                    let new_tick = g.next_tick();
                    g.order.remove(&old_tick);
                    let cloned = {
                        let entry = g.entries.get_mut(url)?;
                        entry.last_tick = new_tick;
                        entry.clone()
                    };
                    g.order.insert(new_tick, key_arc);
                    g.hits = g.hits.saturating_add(1);
                    g.bytes_saved = g.bytes_saved.saturating_add(cloned.uncompressed_len as u64);
                    Some(cloned)
                }
            } else {
                None
            }
        };

        let stored = match stored {
            Some(s) => s,
            None => {
                // Check optional disk cache before recording a miss.
                if let Some(disk_entry) = self.read_from_disk(url, now) {
                    let expires_at_unix = disk_entry.expires_at_unix;
                    let resolved = decode_stored_asset(&disk_entry)?;
                    if let Ok(mut g) = self.inner.lock() {
                        g.hits = g.hits.saturating_add(1);
                        g.bytes_saved = g
                            .bytes_saved
                            .saturating_add(disk_entry.uncompressed_len as u64);
                        let key: Arc<str> = Arc::from(url);
                        self.insert_locked(&mut g, key.clone(), disk_entry);
                        Self::promote_l1_locked(&mut g, key, &resolved, expires_at_unix);
                    }
                    return Some(resolved);
                }
                if let Ok(mut g) = self.inner.lock() {
                    g.misses = g.misses.saturating_add(1);
                }
                return None;
            }
        };

        let expires_at_unix = stored.expires_at_unix;
        let resolved = decode_stored_asset(&stored)?;
        if let Ok(mut g) = self.inner.lock() {
            Self::promote_l1_locked(&mut g, Arc::from(url), &resolved, expires_at_unix);
        }
        Some(resolved)
    }

    /// Looks up `url` with single-flight coalescing across concurrent sessions.
    pub fn lookup_or_claim(&self, url: &str) -> CacheLookup {
        if let Some(hit) = self.get(url) {
            return CacheLookup::Hit(hit);
        }
        let Ok(mut map) = self.inflight.lock() else {
            let notify = Arc::new(Notify::new());
            return CacheLookup::Fetch(InFlightGuard {
                inflight: self.inflight.clone(),
                url: url.to_string(),
                notify,
            });
        };
        if let Some(existing) = map.get(url) {
            return CacheLookup::Wait(existing.clone());
        }
        let notify = Arc::new(Notify::new());
        map.insert(url.to_string(), notify.clone());
        CacheLookup::Fetch(InFlightGuard {
            inflight: self.inflight.clone(),
            url: url.to_string(),
            notify,
        })
    }

    /// Compresses and inserts a `200 OK` static asset into the shared LRU (and optional disk cache).
    pub fn put(
        &self,
        url: &str,
        resource_type: &str,
        status: u16,
        headers: &[(String, String)],
        raw_body: &[u8],
    ) {
        if raw_body.len() > self.cfg.max_entry_bytes
            || !Self::is_cacheable(resource_type, status, headers, raw_body.len())
        {
            return;
        }
        let ttl_secs = compute_ttl_secs(headers, self.cfg.default_ttl_secs);
        let expires_at_unix = now_unix_secs().saturating_add(ttl_secs);
        let filtered_headers = filter_cached_headers(headers);
        let already_compressed = is_already_compressed_asset(resource_type, url, &filtered_headers);
        let (data, gzip) = if already_compressed || raw_body.len() < 128 {
            (raw_body.to_vec(), false)
        } else {
            match gzip_compress(raw_body) {
                Ok(comp) if comp.len() < raw_body.len() => (comp, true),
                _ => (raw_body.to_vec(), false),
            }
        };
        let entry = StoredAsset {
            status,
            headers: filtered_headers,
            data,
            gzip,
            uncompressed_len: raw_body.len(),
            expires_at_unix,
            last_tick: 0,
        };
        self.write_to_disk(url, &entry);
        if let Ok(mut g) = self.inner.lock() {
            self.insert_locked(&mut g, Arc::from(url), entry);
        }
    }

    pub fn stats(&self) -> AssetCacheStats {
        self.inner
            .lock()
            .map(|g| AssetCacheStats {
                entries: g.entries.len(),
                hits: g.hits,
                l1_hits: g.l1_hits,
                misses: g.misses,
                compressed_bytes: g.compressed_bytes as u64,
                uncompressed_bytes: g.uncompressed_bytes as u64,
                bytes_saved: g.bytes_saved,
            })
            .unwrap_or_default()
    }

    fn remove_l1_locked(g: &mut LruInner, key: &str) {
        if let Some(old) = g.l1_entries.remove(key) {
            g.l1_bytes = g.l1_bytes.saturating_sub(old.approx_bytes);
            g.l1_order.remove(&old.last_tick);
        }
    }

    fn promote_l1_locked(
        g: &mut LruInner,
        key: Arc<str>,
        asset: &ResolvedCachedAsset,
        expires_at_unix: u64,
    ) {
        let approx_bytes = asset.body_base64.len();
        if asset.uncompressed_len > L1_MAX_ENTRY_BYTES || approx_bytes > L1_MAX_BYTES {
            return;
        }
        Self::remove_l1_locked(g, &key);
        while g.l1_entries.len() >= L1_MAX_ENTRIES || g.l1_bytes + approx_bytes > L1_MAX_BYTES {
            let Some((_, evict_key)) = g.l1_order.pop_first() else {
                break;
            };
            if let Some(old) = g.l1_entries.remove(&evict_key) {
                g.l1_bytes = g.l1_bytes.saturating_sub(old.approx_bytes);
            }
        }
        let tick = g.next_tick();
        g.l1_bytes = g.l1_bytes.saturating_add(approx_bytes);
        g.l1_entries.insert(
            key.clone(),
            L1Entry {
                asset: asset.clone(),
                expires_at_unix,
                approx_bytes,
                last_tick: tick,
            },
        );
        g.l1_order.insert(tick, key);
    }

    fn insert_locked(&self, g: &mut LruInner, key: Arc<str>, mut entry: StoredAsset) {
        if entry.data.len() > self.cfg.max_bytes {
            return;
        }
        // Invalidate any stale L1 copy when L2 is updated.
        Self::remove_l1_locked(g, &key);
        if let Some(old) = g.entries.remove(&key) {
            g.compressed_bytes = g.compressed_bytes.saturating_sub(old.data.len());
            g.uncompressed_bytes = g.uncompressed_bytes.saturating_sub(old.uncompressed_len);
            g.order.remove(&old.last_tick);
        }
        while g.compressed_bytes + entry.data.len() > self.cfg.max_bytes {
            let Some((_, evict_key)) = g.order.pop_first() else {
                break;
            };
            if let Some(old) = g.entries.remove(&evict_key) {
                g.compressed_bytes = g.compressed_bytes.saturating_sub(old.data.len());
                g.uncompressed_bytes = g.uncompressed_bytes.saturating_sub(old.uncompressed_len);
            }
        }
        let tick = g.next_tick();
        entry.last_tick = tick;
        g.compressed_bytes += entry.data.len();
        g.uncompressed_bytes += entry.uncompressed_len;
        g.entries.insert(key.clone(), entry);
        g.order.insert(tick, key);
    }

    fn disk_path(&self, url: &str) -> Option<PathBuf> {
        let dir = self.cfg.disk_dir.as_ref()?;
        Some(dir.join(format!("{:016x}.abcache", fnv1a_64(url.as_bytes()))))
    }

    fn write_to_disk(&self, url: &str, entry: &StoredAsset) {
        let Some(path) = self.disk_path(url) else {
            return;
        };
        if self.cfg.max_disk_bytes == 0 || entry.data.len() > self.cfg.max_disk_bytes {
            return;
        }
        #[derive(Serialize)]
        struct DiskMeta<'a> {
            status: u16,
            headers: &'a [(String, String)],
            gzip: bool,
            uncompressed_len: usize,
            expires_at_unix: u64,
        }
        let meta = DiskMeta {
            status: entry.status,
            headers: &entry.headers,
            gzip: entry.gzip,
            uncompressed_len: entry.uncompressed_len,
            expires_at_unix: entry.expires_at_unix,
        };
        let Ok(meta_bytes) = serde_json::to_vec(&meta) else {
            return;
        };
        let Ok(meta_len) = u32::try_from(meta_bytes.len()) else {
            return;
        };
        let mut buf = Vec::with_capacity(8 + meta_bytes.len() + entry.data.len());
        buf.extend_from_slice(b"ABC2");
        buf.extend_from_slice(&meta_len.to_le_bytes());
        buf.extend_from_slice(&meta_bytes);
        buf.extend_from_slice(&entry.data);
        let disk_dir = self.cfg.disk_dir.clone();
        let max_disk_bytes = self.cfg.max_disk_bytes;
        let disk_writes = self.disk_writes.clone();
        let write_job = move || {
            let tmp = path.with_extension("abcache.tmp");
            if std::fs::write(&tmp, buf).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
                let writes = disk_writes.fetch_add(1, Ordering::Relaxed) + 1;
                // Prune periodically (or eagerly when cap is small, e.g. in tests).
                if writes.is_multiple_of(32) || max_disk_bytes <= 1024 * 1024 {
                    if let Some(ref dir) = disk_dir {
                        prune_disk_dir(dir, max_disk_bytes);
                    }
                }
            }
        };
        // Offload disk I/O onto the blocking pool when running inside Tokio so async fetch loops never stall.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(write_job);
        } else {
            write_job();
        }
    }

    fn read_from_disk(&self, url: &str, now_unix: u64) -> Option<StoredAsset> {
        let path = self.disk_path(url)?;
        let bytes = std::fs::read(&path).ok()?;
        if bytes.len() < 8 || (&bytes[0..4] != b"ABC2" && &bytes[0..4] != b"ABC1") {
            return None;
        }
        let meta_len = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
        let payload_start = 8usize.checked_add(meta_len)?;
        if payload_start > bytes.len() {
            return None;
        }
        #[derive(Deserialize)]
        struct DiskMeta {
            status: u16,
            headers: Vec<(String, String)>,
            gzip: bool,
            uncompressed_len: usize,
            #[serde(default)]
            expires_at_unix: u64,
        }
        let meta: DiskMeta = serde_json::from_slice(&bytes[8..payload_start]).ok()?;
        if meta.expires_at_unix > 0 && now_unix >= meta.expires_at_unix {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        Some(StoredAsset {
            status: meta.status,
            headers: meta.headers,
            data: bytes[payload_start..].to_vec(),
            gzip: meta.gzip,
            uncompressed_len: meta.uncompressed_len,
            expires_at_unix: meta.expires_at_unix,
            last_tick: 0,
        })
    }
}

fn prune_disk_dir(dir: &std::path::Path, max_disk_bytes: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total: u64 = 0;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) != Some("abcache") {
            continue;
        }
        if let Ok(md) = entry.metadata() {
            let sz = md.len();
            let mtime = md.modified().unwrap_or(UNIX_EPOCH);
            total = total.saturating_add(sz);
            files.push((p, sz, mtime));
        }
    }
    let cap = max_disk_bytes as u64;
    if total <= cap {
        return;
    }
    // Delete oldest files first down to 80% of cap to avoid thrashing on every write.
    let target = (cap * 4) / 5;
    files.sort_by_key(|(_, _, mtime)| *mtime);
    for (p, sz, _) in files {
        if total <= target {
            break;
        }
        if std::fs::remove_file(p).is_ok() {
            total = total.saturating_sub(sz);
        }
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn parse_max_age_secs(lower_cc: &str) -> Option<u64> {
    for part in lower_cc.split(',') {
        let trimmed = part.trim();
        if let Some(val) = trimmed.strip_prefix("max-age=") {
            let digits = val.trim().trim_matches('"');
            if let Ok(secs) = digits.parse::<u64>() {
                return Some(secs);
            }
        }
    }
    None
}

fn compute_ttl_secs(headers: &[(String, String)], default_ttl: u64) -> u64 {
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("cache-control") {
            if let Some(secs) = parse_max_age_secs(&v.to_ascii_lowercase()) {
                return secs.clamp(60, MAX_TTL_SECS);
            }
        }
    }
    default_ttl.clamp(60, MAX_TTL_SECS)
}

fn filter_cached_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (k, v) in headers {
        let kl = k.to_ascii_lowercase();
        if matches!(
            kl.as_str(),
            "content-type"
                | "access-control-allow-origin"
                | "access-control-allow-credentials"
                | "timing-allow-origin"
                | "cache-control"
        ) {
            out.push((k.clone(), v.clone()));
        }
    }
    out
}

fn is_already_compressed_asset(
    resource_type: &str,
    url: &str,
    headers: &[(String, String)],
) -> bool {
    if resource_type.eq_ignore_ascii_case("Font") {
        let lower = url.to_ascii_lowercase();
        if lower.contains(".woff2") || lower.contains(".woff") {
            return true;
        }
        for (k, v) in headers {
            if k.eq_ignore_ascii_case("content-type") && v.to_ascii_lowercase().contains("woff") {
                return true;
            }
        }
    }
    false
}

fn gzip_compress(raw: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut enc = GzEncoder::new(Vec::with_capacity(raw.len() / 3), Compression::fast());
    enc.write_all(raw)?;
    enc.finish()
}

fn gzip_decompress(data: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut dec = GzDecoder::new(data);
    let mut out = Vec::new();
    dec.read_to_end(&mut out)?;
    Ok(out)
}

fn decode_stored_asset(entry: &StoredAsset) -> Option<ResolvedCachedAsset> {
    let raw = if entry.gzip {
        gzip_decompress(&entry.data).ok()?
    } else {
        entry.data.clone()
    };
    Some(ResolvedCachedAsset {
        status: entry.status,
        headers: entry.headers.clone(),
        body_base64: Arc::new(B64.encode(&raw)),
        uncompressed_len: entry.uncompressed_len,
    })
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_cache_compresses_and_evicts_lru() {
        let cache = SharedAssetCache::new(AssetCacheConfig {
            max_bytes: 512,
            max_entry_bytes: 64 * 1024,
            disk_dir: None,
            ..Default::default()
        });
        let js_a = "function hello() { return 'hello world'; }\n".repeat(40);
        let headers = vec![
            (
                "content-type".to_string(),
                "application/javascript".to_string(),
            ),
            (
                "cache-control".to_string(),
                "public, max-age=3600".to_string(),
            ),
        ];
        cache.put(
            "https://cdn.example.com/a.js",
            "Script",
            200,
            &headers,
            js_a.as_bytes(),
        );
        let st = cache.stats();
        assert_eq!(st.entries, 1);
        assert!(
            st.compressed_bytes < st.uncompressed_bytes / 4,
            "expected >4x gzip compression on repetitive JS: {st:?}"
        );

        let hit = cache
            .get("https://cdn.example.com/a.js")
            .expect("cache hit");
        assert_eq!(
            B64.decode(hit.body_base64.as_str()).unwrap(),
            js_a.as_bytes()
        );
        assert_eq!(cache.stats().hits, 1);
        assert_eq!(cache.stats().l1_hits, 0);

        // Second lookup must hit the pre-Base64'd L1 tier with zero decompression and share the Arc.
        let hit2 = cache
            .get("https://cdn.example.com/a.js")
            .expect("L1 cache hit");
        assert!(
            Arc::ptr_eq(&hit.body_base64, &hit2.body_base64),
            "expected L1 hit to share pre-Base64 Arc<String>"
        );
        assert_eq!(cache.stats().hits, 2);
        assert_eq!(cache.stats().l1_hits, 1);

        // Private / Set-Cookie / Vary: Cookie / max-age=0 responses must never be cached.
        for bad_headers in [
            vec![("set-cookie".to_string(), "sid=secret".to_string())],
            vec![("vary".to_string(), "Accept-Encoding, Cookie".to_string())],
            vec![("vary".to_string(), "Authorization".to_string())],
            vec![("cache-control".to_string(), "public, max-age=0".to_string())],
        ] {
            cache.put(
                "https://cdn.example.com/private.js",
                "Script",
                200,
                &bad_headers,
                js_a.as_bytes(),
            );
            assert!(cache.get("https://cdn.example.com/private.js").is_none());
        }
    }

    #[test]
    fn shared_cache_persists_compressed_entries_to_disk_and_prunes_cap() {
        let dir = std::env::temp_dir().join(format!("ab-cache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let css = ".card { display: flex; padding: 16px; color: #222; }\n".repeat(30);
        let headers = vec![("content-type".to_string(), "text/css".to_string())];
        {
            let c1 = SharedAssetCache::new(AssetCacheConfig {
                max_bytes: 1024 * 1024,
                max_entry_bytes: 1024 * 1024,
                disk_dir: Some(dir.clone()),
                max_disk_bytes: 1024 * 1024,
                default_ttl_secs: 3600,
            });
            c1.put(
                "https://cdn.example.com/app.css",
                "Stylesheet",
                200,
                &headers,
                css.as_bytes(),
            );
        }
        // New cache instance should read the compressed entry back from disk.
        let c2 = SharedAssetCache::new(AssetCacheConfig {
            max_bytes: 1024 * 1024,
            max_entry_bytes: 1024 * 1024,
            disk_dir: Some(dir.clone()),
            max_disk_bytes: 1024 * 1024,
            default_ttl_secs: 3600,
        });
        let hit = c2
            .get("https://cdn.example.com/app.css")
            .expect("disk cache hit");
        assert_eq!(
            B64.decode(hit.body_base64.as_str()).unwrap(),
            css.as_bytes()
        );

        // Enforce a tiny disk cap so older `.abcache` files are pruned automatically.
        let c3 = SharedAssetCache::new(AssetCacheConfig {
            max_bytes: 1024 * 1024,
            max_entry_bytes: 1024 * 1024,
            disk_dir: Some(dir.clone()),
            max_disk_bytes: 500,
            default_ttl_secs: 3600,
        });
        for idx in 0..6 {
            let body = format!("/* unique bundle {idx} */ ") + &css;
            c3.put(
                &format!("https://cdn.example.com/b{idx}.css"),
                "Stylesheet",
                200,
                &headers,
                body.as_bytes(),
            );
        }
        let disk_total: u64 = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter_map(|e| e.metadata().ok().map(|m| m.len()))
            .sum();
        assert!(
            disk_total <= 500,
            "expected disk pruning to enforce 500B cap, got {disk_total}B"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn shared_cache_single_flight_coalesces_concurrent_cold_fetches() {
        let cache = Arc::new(SharedAssetCache::new(AssetCacheConfig::default()));
        let url = "https://cdn.example.com/vendor.js";
        let guard = match cache.lookup_or_claim(url) {
            CacheLookup::Fetch(g) => g,
            _ => panic!("expected first caller to win Fetch claim"),
        };
        let waiter = match cache.lookup_or_claim(url) {
            CacheLookup::Wait(n) => n,
            _ => panic!("expected second concurrent caller to Wait"),
        };
        let c_bg = cache.clone();
        let wait_task = tokio::spawn(async move {
            waiter.notified().await;
            c_bg.get(url)
        });
        tokio::task::yield_now().await;
        cache.put(
            url,
            "Script",
            200,
            &[(
                "content-type".to_string(),
                "application/javascript".to_string(),
            )],
            b"window.__VENDOR__=1;",
        );
        drop(guard);
        let hit = wait_task.await.unwrap().expect("waiter should see hit");
        assert_eq!(
            B64.decode(hit.body_base64.as_str()).unwrap(),
            b"window.__VENDOR__=1;"
        );
    }

    #[test]
    fn tiered_stubbing_keeps_gtm_and_stubs_analytics_social_iframes_and_extensionless_images() {
        let policy = StubPolicy {
            stub_images: true,
            stub_video: true,
            stub_fonts: false,
            block_analytics_keep_gtm: true,
            block_social_and_widgets: true,
            block_trackers: false,
            extra_blocked_urls: vec![],
        };
        // GTM itself stays allowed so GTM-injected promos work.
        assert!(match_synthetic_stub(
            &policy,
            "Script",
            "https://www.googletagmanager.com/gtm.js?id=GTM-123"
        )
        .is_none());
        // Pure analytics / session replay / social / chat / maps are stubbed.
        assert_eq!(
            match_synthetic_stub(
                &policy,
                "XHR",
                "https://www.google-analytics.com/g/collect?v=2"
            )
            .unwrap()
            .body_base64,
            EMPTY_JSON_STUB_B64
        );
        assert_eq!(
            match_synthetic_stub(
                &policy,
                "Script",
                "https://connect.facebook.net/en_US/fbevents.js"
            )
            .unwrap()
            .body_base64,
            FBQ_JS_STUB_B64
        );
        assert!(
            match_synthetic_stub(&policy, "Script", "https://widget.intercom.io/widget/abc")
                .is_some()
        );
        // 3rd-party social/tour/map iframes get an empty HTML stub.
        let iframe_stub = match_synthetic_stub(
            &policy,
            "Document",
            "https://www.youtube.com/embed/dQw4w9WgXcQ",
        )
        .expect("youtube iframe stub");
        assert_eq!(iframe_stub.content_type, "text/html; charset=utf-8");
        assert_eq!(iframe_stub.body_base64, EMPTY_HTML_STUB_B64);
        // Extensionless CDN images are caught by resourceType == Image!
        assert_eq!(
            match_synthetic_stub(
                &policy,
                "Image",
                "https://example.com/_next/image?url=%2Fhero&w=1920&q=75"
            )
            .unwrap()
            .content_type,
            "image/gif"
        );
    }
}
