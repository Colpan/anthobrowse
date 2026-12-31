use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Mutex;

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
}

impl Default for AssetCacheConfig {
    fn default() -> Self {
        Self {
            max_bytes: 64 * 1024 * 1024,
            max_entry_bytes: 2 * 1024 * 1024,
            disk_dir: None,
        }
    }
}

/// Runtime telemetry snapshot for [`SharedAssetCache`].
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AssetCacheStats {
    pub entries: usize,
    pub hits: u64,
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
}

/// Ready-to-serve asset returned on a cache hit.
#[derive(Clone, Debug)]
pub struct ResolvedCachedAsset {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body_base64: String,
    pub uncompressed_len: usize,
}

struct LruInner {
    entries: HashMap<String, StoredAsset>,
    order: VecDeque<String>,
    compressed_bytes: usize,
    uncompressed_bytes: usize,
    hits: u64,
    misses: u64,
    bytes_saved: u64,
}

/// Thread-safe, gzip-compressed LRU cache of static web assets (`Script`, `Stylesheet`, `Font`)
/// shared across all `BrowserContext`s, domains, and worker recycles inside an [`crate::AnthoEngine`].
pub struct SharedAssetCache {
    cfg: AssetCacheConfig,
    inner: Mutex<LruInner>,
}

impl SharedAssetCache {
    pub fn new(cfg: AssetCacheConfig) -> Self {
        if let Some(ref dir) = cfg.disk_dir {
            let _ = std::fs::create_dir_all(dir);
        }
        Self {
            cfg,
            inner: Mutex::new(LruInner {
                entries: HashMap::new(),
                order: VecDeque::new(),
                compressed_bytes: 0,
                uncompressed_bytes: 0,
                hits: 0,
                misses: 0,
                bytes_saved: 0,
            }),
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
            }
        }
        true
    }

    /// Looks up `url` in RAM (or optional disk cache), decompressing on hit and recording stats.
    pub fn get(&self, url: &str) -> Option<ResolvedCachedAsset> {
        let stored = {
            let mut g = self.inner.lock().ok()?;
            if let Some(entry) = g.entries.get(url).cloned() {
                g.hits = g.hits.saturating_add(1);
                g.bytes_saved = g.bytes_saved.saturating_add(entry.uncompressed_len as u64);
                // Promote key to most-recently-used.
                if let Some(pos) = g.order.iter().position(|k| k == url) {
                    g.order.remove(pos);
                }
                g.order.push_back(url.to_string());
                Some(entry)
            } else {
                None
            }
        };

        let stored = match stored {
            Some(s) => s,
            None => {
                // Check optional disk cache before recording a miss.
                if let Some(disk_entry) = self.read_from_disk(url) {
                    let resolved = decode_stored_asset(&disk_entry)?;
                    if let Ok(mut g) = self.inner.lock() {
                        g.hits = g.hits.saturating_add(1);
                        g.bytes_saved = g
                            .bytes_saved
                            .saturating_add(disk_entry.uncompressed_len as u64);
                        self.insert_locked(&mut g, url.to_string(), disk_entry);
                    }
                    return Some(resolved);
                }
                if let Ok(mut g) = self.inner.lock() {
                    g.misses = g.misses.saturating_add(1);
                }
                return None;
            }
        };

        decode_stored_asset(&stored)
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
        };
        self.write_to_disk(url, &entry);
        if let Ok(mut g) = self.inner.lock() {
            self.insert_locked(&mut g, url.to_string(), entry);
        }
    }

    pub fn stats(&self) -> AssetCacheStats {
        self.inner
            .lock()
            .map(|g| AssetCacheStats {
                entries: g.entries.len(),
                hits: g.hits,
                misses: g.misses,
                compressed_bytes: g.compressed_bytes as u64,
                uncompressed_bytes: g.uncompressed_bytes as u64,
                bytes_saved: g.bytes_saved,
            })
            .unwrap_or_default()
    }

    fn insert_locked(&self, g: &mut LruInner, key: String, entry: StoredAsset) {
        if entry.data.len() > self.cfg.max_bytes {
            return;
        }
        if let Some(old) = g.entries.remove(&key) {
            g.compressed_bytes = g.compressed_bytes.saturating_sub(old.data.len());
            g.uncompressed_bytes = g.uncompressed_bytes.saturating_sub(old.uncompressed_len);
            if let Some(pos) = g.order.iter().position(|k| k == &key) {
                g.order.remove(pos);
            }
        }
        while g.compressed_bytes + entry.data.len() > self.cfg.max_bytes {
            let Some(evict_key) = g.order.pop_front() else {
                break;
            };
            if let Some(old) = g.entries.remove(&evict_key) {
                g.compressed_bytes = g.compressed_bytes.saturating_sub(old.data.len());
                g.uncompressed_bytes = g.uncompressed_bytes.saturating_sub(old.uncompressed_len);
            }
        }
        g.compressed_bytes += entry.data.len();
        g.uncompressed_bytes += entry.uncompressed_len;
        g.entries.insert(key.clone(), entry);
        g.order.push_back(key);
    }

    fn disk_path(&self, url: &str) -> Option<PathBuf> {
        let dir = self.cfg.disk_dir.as_ref()?;
        Some(dir.join(format!("{:016x}.abcache", fnv1a_64(url.as_bytes()))))
    }

    fn write_to_disk(&self, url: &str, entry: &StoredAsset) {
        let Some(path) = self.disk_path(url) else {
            return;
        };
        #[derive(Serialize)]
        struct DiskMeta<'a> {
            status: u16,
            headers: &'a [(String, String)],
            gzip: bool,
            uncompressed_len: usize,
        }
        let meta = DiskMeta {
            status: entry.status,
            headers: &entry.headers,
            gzip: entry.gzip,
            uncompressed_len: entry.uncompressed_len,
        };
        let Ok(meta_bytes) = serde_json::to_vec(&meta) else {
            return;
        };
        let Ok(meta_len) = u32::try_from(meta_bytes.len()) else {
            return;
        };
        let mut buf = Vec::with_capacity(8 + meta_bytes.len() + entry.data.len());
        buf.extend_from_slice(b"ABC1");
        buf.extend_from_slice(&meta_len.to_le_bytes());
        buf.extend_from_slice(&meta_bytes);
        buf.extend_from_slice(&entry.data);
        let tmp = path.with_extension("abcache.tmp");
        if std::fs::write(&tmp, buf).is_ok() {
            let _ = std::fs::rename(tmp, path);
        }
    }

    fn read_from_disk(&self, url: &str) -> Option<StoredAsset> {
        let path = self.disk_path(url)?;
        let bytes = std::fs::read(path).ok()?;
        if bytes.len() < 8 || &bytes[0..4] != b"ABC1" {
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
        }
        let meta: DiskMeta = serde_json::from_slice(&bytes[8..payload_start]).ok()?;
        Some(StoredAsset {
            status: meta.status,
            headers: meta.headers,
            data: bytes[payload_start..].to_vec(),
            gzip: meta.gzip,
            uncompressed_len: meta.uncompressed_len,
        })
    }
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
        body_base64: B64.encode(&raw),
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
        assert_eq!(B64.decode(&hit.body_base64).unwrap(), js_a.as_bytes());
        assert_eq!(cache.stats().hits, 1);

        // Private / Set-Cookie responses must never be cached.
        let priv_headers = vec![
            (
                "content-type".to_string(),
                "application/javascript".to_string(),
            ),
            ("set-cookie".to_string(), "sid=secret".to_string()),
        ];
        cache.put(
            "https://cdn.example.com/private.js",
            "Script",
            200,
            &priv_headers,
            js_a.as_bytes(),
        );
        assert!(cache.get("https://cdn.example.com/private.js").is_none());
    }

    #[test]
    fn shared_cache_persists_compressed_entries_to_disk() {
        let dir = std::env::temp_dir().join(format!("ab-cache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let css = ".card { display: flex; padding: 16px; color: #222; }\n".repeat(30);
        let headers = vec![("content-type".to_string(), "text/css".to_string())];
        {
            let c1 = SharedAssetCache::new(AssetCacheConfig {
                max_bytes: 1024 * 1024,
                max_entry_bytes: 1024 * 1024,
                disk_dir: Some(dir.clone()),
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
        });
        let hit = c2
            .get("https://cdn.example.com/app.css")
            .expect("disk cache hit");
        assert_eq!(B64.decode(&hit.body_base64).unwrap(), css.as_bytes());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tiered_stubbing_keeps_gtm_and_stubs_analytics_social_and_extensionless_images() {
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
