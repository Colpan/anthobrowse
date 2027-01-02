use crate::visibility::{
    BoundingRect, VisibleExtractionStats, VisiblePageExtraction, VisibleTextBlock,
};
use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use flate2::read::GzDecoder;
use serde::Serialize;
use std::io::Read as _;
use std::time::Duration;

const MAX_HTTP_FIRST_BYTES: usize = 8 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

/// Browser fingerprint profile used by `--http-first` (both navigation headers and, when compiled
/// with `--features tls-impersonate`, full BoringSSL JA3/JA4 TLS + HTTP/2 frame emulation).
///
/// Generic family names (`Chrome`, `Edge`, `Firefox`, `Safari`) randomly select a concrete profile
/// from that browser family per request; use the explicit versioned/OS variants (e.g.
/// `chrome_149_win`, `edge_148_win`, `firefox_151_win`, `safari_26_4_mac`) to pin a specific one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HttpProfile {
    /// Default browser profile (resolves to a random modern Chrome profile).
    #[default]
    Auto,
    /// Randomly selects from all 15 concrete browser profiles per request.
    Random,
    /// Randomly selects a Chrome profile per request (`CHROME_PROFILES`).
    Chrome,
    /// Randomly selects an Edge profile per request (`EDGE_PROFILES`).
    Edge,
    /// Randomly selects a Firefox profile per request (`FIREFOX_PROFILES`).
    Firefox,
    /// Randomly selects a Safari profile per request (`SAFARI_PROFILES`).
    Safari,
    /// Google Chrome 149 on Windows.
    #[serde(rename = "chrome_149_win")]
    Chrome149Win,
    /// Google Chrome 149 on macOS.
    #[serde(rename = "chrome_149_mac")]
    Chrome149Mac,
    /// Google Chrome 149 on Linux.
    #[serde(rename = "chrome_149_linux")]
    Chrome149Linux,
    /// Google Chrome 146 on Windows.
    #[serde(rename = "chrome_146_win")]
    Chrome146Win,
    /// Google Chrome 142 on Windows.
    #[serde(rename = "chrome_142_win")]
    Chrome142Win,
    /// Microsoft Edge 148 on Windows.
    #[serde(rename = "edge_148_win")]
    Edge148Win,
    /// Microsoft Edge 148 on macOS.
    #[serde(rename = "edge_148_mac")]
    Edge148Mac,
    /// Mozilla Firefox 151 on Windows.
    #[serde(rename = "firefox_151_win")]
    Firefox151Win,
    /// Mozilla Firefox 151 on macOS.
    #[serde(rename = "firefox_151_mac")]
    Firefox151Mac,
    /// Mozilla Firefox 151 on Linux.
    #[serde(rename = "firefox_151_linux")]
    Firefox151Linux,
    /// Mozilla Firefox 146 on Windows.
    #[serde(rename = "firefox_146_win")]
    Firefox146Win,
    /// Apple Safari 26.4 on macOS.
    #[serde(rename = "safari_26_4_mac")]
    Safari26_4Mac,
    /// Apple Safari 18.5 on macOS.
    #[serde(rename = "safari_18_5_mac")]
    Safari18_5Mac,
    /// Apple Safari iOS 26.2 on iPhone.
    #[serde(rename = "safari_ios_26_2")]
    SafariIos26_2,
    /// Opera 131 on Windows.
    #[serde(rename = "opera_131_win")]
    Opera131Win,
}

impl<'de> serde::Deserialize<'de> for HttpProfile {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

impl HttpProfile {
    /// Concrete Chrome profiles selected by `HttpProfile::Chrome`.
    pub const CHROME_PROFILES: &'static [Self] = &[
        Self::Chrome149Win,
        Self::Chrome149Mac,
        Self::Chrome149Linux,
        Self::Chrome146Win,
        Self::Chrome142Win,
    ];

    /// Concrete Edge profiles selected by `HttpProfile::Edge`.
    pub const EDGE_PROFILES: &'static [Self] = &[Self::Edge148Win, Self::Edge148Mac];

    /// Concrete Firefox profiles selected by `HttpProfile::Firefox`.
    pub const FIREFOX_PROFILES: &'static [Self] = &[
        Self::Firefox151Win,
        Self::Firefox151Mac,
        Self::Firefox151Linux,
        Self::Firefox146Win,
    ];

    /// Concrete Safari profiles selected by `HttpProfile::Safari`.
    pub const SAFARI_PROFILES: &'static [Self] = &[
        Self::Safari26_4Mac,
        Self::Safari18_5Mac,
        Self::SafariIos26_2,
    ];

    /// All 15 concrete HTTP/TLS browser profiles (used by `HttpProfile::Random`).
    pub const ALL_CONCRETE: &'static [Self] = &[
        Self::Chrome149Win,
        Self::Chrome149Mac,
        Self::Chrome149Linux,
        Self::Chrome146Win,
        Self::Chrome142Win,
        Self::Edge148Win,
        Self::Edge148Mac,
        Self::Firefox151Win,
        Self::Firefox151Mac,
        Self::Firefox151Linux,
        Self::Firefox146Win,
        Self::Safari26_4Mac,
        Self::Safari18_5Mac,
        Self::SafariIos26_2,
        Self::Opera131Win,
    ];

    pub fn parse(s: &str) -> Result<Self> {
        let norm = s.trim().to_ascii_lowercase().replace(['-', '.'], "_");
        match norm.as_str() {
            "" | "auto" => Ok(Self::Auto),
            "random" => Ok(Self::Random),
            // Generic family randomizers
            "chrome" | "chromium" => Ok(Self::Chrome),
            "edge" => Ok(Self::Edge),
            "firefox" | "gecko" => Ok(Self::Firefox),
            "safari" | "webkit" => Ok(Self::Safari),
            // Explicit Chrome profiles
            "chrome_149_win" | "chrome_149" | "chrome_win" => Ok(Self::Chrome149Win),
            "chrome_149_mac" | "chrome_mac" | "chrome_macos" => Ok(Self::Chrome149Mac),
            "chrome_149_linux" | "chrome_linux" => Ok(Self::Chrome149Linux),
            "chrome_146_win" | "chrome_146" => Ok(Self::Chrome146Win),
            "chrome_142_win" | "chrome_142" => Ok(Self::Chrome142Win),
            // Explicit Edge profiles
            "edge_148_win" | "edge_148" | "edge_win" => Ok(Self::Edge148Win),
            "edge_148_mac" | "edge_mac" | "edge_macos" => Ok(Self::Edge148Mac),
            // Explicit Firefox profiles
            "firefox_151_win" | "firefox_151" | "firefox_win" => Ok(Self::Firefox151Win),
            "firefox_151_mac" | "firefox_mac" | "firefox_macos" => Ok(Self::Firefox151Mac),
            "firefox_151_linux" | "firefox_linux" => Ok(Self::Firefox151Linux),
            "firefox_146_win" | "firefox_146" => Ok(Self::Firefox146Win),
            // Explicit Safari profiles
            "safari_26_4_mac" | "safari_26_4" | "safari_mac" => Ok(Self::Safari26_4Mac),
            "safari_18_5_mac" | "safari_18_5" => Ok(Self::Safari18_5Mac),
            "safari_ios_26_2" | "safari_ios" | "ios" => Ok(Self::SafariIos26_2),
            // Explicit Opera profile
            "opera_131_win" | "opera_131" | "opera" => Ok(Self::Opera131Win),
            other => {
                bail!(
                    "Invalid http_profile '{other}' (expected auto, random, chrome, edge, firefox, safari, chrome_149_win, chrome_149_mac, chrome_149_linux, chrome_146_win, chrome_142_win, edge_148_win, edge_148_mac, firefox_151_win, firefox_151_mac, firefox_151_linux, firefox_146_win, safari_26_4_mac, safari_18_5_mac, safari_ios_26_2, or opera_131_win)"
                )
            }
        }
    }

    pub fn resolve(self) -> Self {
        let pick =
            |pool: &'static [Self]| pool[crate::stealth::pick_pseudo_random_index(pool.len())];
        match self {
            Self::Auto | Self::Chrome => pick(Self::CHROME_PROFILES),
            Self::Edge => pick(Self::EDGE_PROFILES),
            Self::Firefox => pick(Self::FIREFOX_PROFILES),
            Self::Safari => pick(Self::SAFARI_PROFILES),
            Self::Random => pick(Self::ALL_CONCRETE),
            concrete => concrete,
        }
    }

    pub fn default_user_agent(self) -> &'static str {
        match self.resolve() {
            Self::Chrome149Win
            | Self::Auto
            | Self::Random
            | Self::Chrome
            | Self::Edge
            | Self::Firefox
            | Self::Safari => {
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36"
            }
            Self::Chrome149Mac => {
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36"
            }
            Self::Chrome149Linux => {
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36"
            }
            Self::Chrome146Win => {
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36"
            }
            Self::Chrome142Win => {
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36"
            }
            Self::Edge148Win => {
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/148.0.0.0 Safari/537.36 Edg/148.0.0.0"
            }
            Self::Edge148Mac => {
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/148.0.0.0 Safari/537.36 Edg/148.0.0.0"
            }
            Self::Firefox151Win => {
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:151.0) Gecko/20100101 Firefox/151.0"
            }
            Self::Firefox151Mac => {
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10.15; rv:151.0) Gecko/20100101 Firefox/151.0"
            }
            Self::Firefox151Linux => {
                "Mozilla/5.0 (X11; Linux x86_64; rv:151.0) Gecko/20100101 Firefox/151.0"
            }
            Self::Firefox146Win => {
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:146.0) Gecko/20100101 Firefox/146.0"
            }
            Self::Safari26_4Mac => {
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.4 Safari/605.1.15"
            }
            Self::Safari18_5Mac => {
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.5 Safari/605.1.15"
            }
            Self::SafariIos26_2 => {
                "Mozilla/5.0 (iPhone; CPU iPhone OS 18_7 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.2 Mobile/15E148 Safari/604.1"
            }
            Self::Opera131Win => {
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/147.0.0.0 Safari/537.36 OPR/131.0.0.0"
            }
        }
    }

    pub fn default_accept(self) -> &'static str {
        match self.resolve() {
            Self::Chrome149Win
            | Self::Chrome149Mac
            | Self::Chrome149Linux
            | Self::Chrome146Win
            | Self::Chrome142Win
            | Self::Edge148Win
            | Self::Edge148Mac
            | Self::Opera131Win
            | Self::Auto
            | Self::Random
            | Self::Chrome
            | Self::Edge => {
                "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8"
            }
            Self::Firefox151Win
            | Self::Firefox151Mac
            | Self::Firefox151Linux
            | Self::Firefox146Win
            | Self::Safari26_4Mac
            | Self::Safari18_5Mac
            | Self::SafariIos26_2
            | Self::Firefox
            | Self::Safari => "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        }
    }

    pub fn client_hints_headers(self) -> &'static [(&'static str, &'static str)] {
        match self.resolve() {
            Self::Chrome149Win | Self::Auto | Self::Random | Self::Chrome | Self::Edge => &[
                (
                    "Sec-CH-UA",
                    r#""Not;A=Brand";v="99", "Google Chrome";v="149", "Chromium";v="149""#,
                ),
                ("Sec-CH-UA-Mobile", "?0"),
                ("Sec-CH-UA-Platform", r#""Windows""#),
            ],
            Self::Chrome149Mac => &[
                (
                    "Sec-CH-UA",
                    r#""Not;A=Brand";v="99", "Google Chrome";v="149", "Chromium";v="149""#,
                ),
                ("Sec-CH-UA-Mobile", "?0"),
                ("Sec-CH-UA-Platform", r#""macOS""#),
            ],
            Self::Chrome149Linux => &[
                (
                    "Sec-CH-UA",
                    r#""Not;A=Brand";v="99", "Google Chrome";v="149", "Chromium";v="149""#,
                ),
                ("Sec-CH-UA-Mobile", "?0"),
                ("Sec-CH-UA-Platform", r#""Linux""#),
            ],
            Self::Chrome146Win => &[
                (
                    "Sec-CH-UA",
                    r#""Not;A=Brand";v="99", "Google Chrome";v="146", "Chromium";v="146""#,
                ),
                ("Sec-CH-UA-Mobile", "?0"),
                ("Sec-CH-UA-Platform", r#""Windows""#),
            ],
            Self::Chrome142Win => &[
                (
                    "Sec-CH-UA",
                    r#""Not;A=Brand";v="99", "Google Chrome";v="142", "Chromium";v="142""#,
                ),
                ("Sec-CH-UA-Mobile", "?0"),
                ("Sec-CH-UA-Platform", r#""Windows""#),
            ],
            Self::Edge148Win => &[
                (
                    "Sec-CH-UA",
                    r#""Not;A=Brand";v="99", "Microsoft Edge";v="148", "Chromium";v="148""#,
                ),
                ("Sec-CH-UA-Mobile", "?0"),
                ("Sec-CH-UA-Platform", r#""Windows""#),
            ],
            Self::Edge148Mac => &[
                (
                    "Sec-CH-UA",
                    r#""Not;A=Brand";v="99", "Microsoft Edge";v="148", "Chromium";v="148""#,
                ),
                ("Sec-CH-UA-Mobile", "?0"),
                ("Sec-CH-UA-Platform", r#""macOS""#),
            ],
            Self::Opera131Win => &[
                (
                    "Sec-CH-UA",
                    r#""Opera";v="131", "Not.A/Brand";v="8", "Chromium";v="147""#,
                ),
                ("Sec-CH-UA-Mobile", "?0"),
                ("Sec-CH-UA-Platform", r#""Windows""#),
            ],
            Self::Firefox151Win
            | Self::Firefox151Mac
            | Self::Firefox151Linux
            | Self::Firefox146Win
            | Self::Safari26_4Mac
            | Self::Safari18_5Mac
            | Self::SafariIos26_2
            | Self::Firefox
            | Self::Safari => &[],
        }
    }
}

/// Returns `true` when this binary was compiled with `--features tls-impersonate` (full BoringSSL
/// Chrome/Firefox/Safari JA3/JA4 TLS + HTTP/2 impersonation on `--http-first`).
pub const fn tls_impersonation_compiled() -> bool {
    cfg!(feature = "tls-impersonate")
}

/// Result of a built-in `--http-first` probe before launching a browser tab.
#[derive(Clone, Debug)]
pub enum HttpFirstOutcome {
    /// Server returned `304 Not Modified` for `If-None-Match` / `If-Modified-Since`: zero body
    /// transferred, zero Chrome CPU, and downstream LLM extraction can be skipped completely.
    NotModified {
        final_url: String,
        status: u16,
        etag: Option<String>,
        last_modified: Option<String>,
    },
    /// Complete static HTML (or extracted PDF document) with substantial readable content and no
    /// SPA shell / WAF challenge: satisfied directly over plain HTTP with zero browser CPU.
    StaticReady {
        final_url: String,
        status: u16,
        title: Option<String>,
        html: String,
        visible_page: VisiblePageExtraction,
        encoded_bytes: u64,
        etag: Option<String>,
        last_modified: Option<String>,
    },
    /// Page needs browser JS execution (or caller requested screenshots/actions/dynamic load).
    /// Feed `headers` + `body_base64` straight into [`crate::CrawlSession::goto_document`] to
    /// render without requesting the main document a second time.
    NeedsBrowser {
        final_url: String,
        headers: Vec<(String, String)>,
        body_base64: String,
        encoded_bytes: u64,
        etag: Option<String>,
        last_modified: Option<String>,
    },
    /// Plain HTTP hit a `401`/`403`/`429` or anti-bot challenge page.
    Blocked {
        final_url: String,
        status: u16,
        reason: String,
    },
}

/// Optional conditional-fetch validators (`If-None-Match` / `If-Modified-Since`) and
/// Browser → HTTP session handoff headers (`Cookie`, matching `User-Agent`, `Authorization`, etc.).
#[derive(Clone, Debug, Default)]
pub struct ConditionalHeaders {
    pub if_none_match: Option<String>,
    pub if_modified_since: Option<String>,
    pub cookie_header: Option<String>,
    pub user_agent: Option<String>,
    pub extra_headers: std::collections::BTreeMap<String, String>,
    pub http_profile: HttpProfile,
}

/// Computes a stable 64-bit hex fingerprint over normalized visible text (and optional structured
/// data or HTML fallback) for recurring-audit change detection (`previous_content_hash`).
pub fn compute_content_hash(
    visible: Option<&VisiblePageExtraction>,
    structured: Option<&crate::structured::StructuredPageData>,
    html: Option<&str>,
) -> Option<String> {
    fn feed_str(h: &mut u64, fed: &mut bool, s: &str) {
        for tok in s.split_whitespace() {
            *fed = true;
            for &b in tok.as_bytes() {
                *h ^= u64::from(b);
                *h = h.wrapping_mul(0x100000001b3);
            }
            *h ^= 0x20;
            *h = h.wrapping_mul(0x100000001b3);
        }
    }

    let mut h: u64 = 0xcbf29ce484222325;
    let mut fed = false;

    if let Some(vp) = visible {
        for b in &vp.main_blocks {
            feed_str(&mut h, &mut fed, &b.text);
        }
        for ov in &vp.overlays {
            feed_str(&mut h, &mut fed, &ov.text);
        }
    }
    if !fed {
        if let Some(raw_html) = html {
            let (_, blocks) = extract_static_visible_blocks(raw_html);
            for b in &blocks {
                feed_str(&mut h, &mut fed, &b.text);
            }
        }
    }
    if !fed {
        if let Some(sd) = structured {
            if !sd.is_empty() {
                if let Ok(s) = serde_json::to_string(sd) {
                    feed_str(&mut h, &mut fed, &s);
                }
            }
        }
    }
    fed.then(|| format!("{h:016x}"))
}

/// Fetches `url` over plain HTTP/HTTPS (validating every redirect hop for SSRF), decompresses
/// gzip/Brotli if present, handles `304 Not Modified` and `application/pdf`, and decides whether
/// the page is already complete static HTML or should be handed straight into `goto_document`.
pub async fn fetch_http_first(
    url: &str,
    proxy_url: Option<String>,
    allow_private_network: bool,
    timeout_ms: u64,
    force_browser: bool,
) -> Result<HttpFirstOutcome> {
    fetch_http_first_conditional(
        url,
        proxy_url,
        allow_private_network,
        timeout_ms,
        force_browser,
        ConditionalHeaders::default(),
    )
    .await
}

fn origin_key(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("http", url));
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    format!(
        "{}://{}",
        scheme.to_ascii_lowercase(),
        auth.to_ascii_lowercase()
    )
}

pub(crate) fn decode_body_encoding(wire_buf: Vec<u8>, content_encoding: &str) -> Vec<u8> {
    let enc = content_encoding.trim().to_ascii_lowercase();
    if enc.contains("br") {
        let mut dec = brotli_decompressor::Decompressor::new(wire_buf.as_slice(), 4096);
        let mut out = Vec::new();
        if dec
            .by_ref()
            .take((MAX_HTTP_FIRST_BYTES + 1) as u64)
            .read_to_end(&mut out)
            .is_ok()
            && out.len() <= MAX_HTTP_FIRST_BYTES
        {
            return out;
        }
        return wire_buf;
    }
    if enc.contains("gzip") {
        let mut dec = GzDecoder::new(wire_buf.as_slice());
        let mut out = Vec::new();
        if dec
            .by_ref()
            .take((MAX_HTTP_FIRST_BYTES + 1) as u64)
            .read_to_end(&mut out)
            .is_ok()
            && out.len() <= MAX_HTTP_FIRST_BYTES
        {
            return out;
        }
        return wire_buf;
    }
    wire_buf
}

#[allow(clippy::too_many_arguments)]
fn classify_http_first_response(
    current: String,
    status: u16,
    content_type: &str,
    content_encoding: &str,
    mut clean_headers: Vec<(String, String)>,
    etag: Option<String>,
    last_modified: Option<String>,
    wire_buf: Vec<u8>,
    force_browser: bool,
    if_none_match: Option<String>,
    if_modified_since: Option<String>,
) -> Result<HttpFirstOutcome> {
    if status == 304 {
        return Ok(HttpFirstOutcome::NotModified {
            final_url: current,
            status,
            etag: etag.or(if_none_match),
            last_modified: last_modified.or(if_modified_since),
        });
    }

    if !clean_headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
    {
        clean_headers.push((
            "content-type".to_string(),
            "text/html; charset=utf-8".to_string(),
        ));
    }

    let encoded_bytes = wire_buf.len() as u64;
    let raw_body = decode_body_encoding(wire_buf, content_encoding);

    // Native pure-Rust PDF extraction when the response is a PDF (0 Chrome CPU!).
    if status == 200 && (content_type.contains("application/pdf") || raw_body.starts_with(b"%PDF-"))
    {
        if let Ok(pdf) = crate::pdf::extract_pdf_text_from_bytes(&raw_body) {
            let visible_page = pdf.to_visible_page();
            return Ok(HttpFirstOutcome::StaticReady {
                final_url: current,
                status,
                title: Some(format!("PDF ({} pages)", pdf.page_count)),
                html: pdf.full_text,
                visible_page,
                encoded_bytes,
                etag,
                last_modified,
            });
        }
    }

    let html = String::from_utf8_lossy(&raw_body).into_owned();

    if let Some(reason) = detect_http_block(status, &html) {
        return Ok(HttpFirstOutcome::Blocked {
            final_url: current,
            status,
            reason,
        });
    }
    if status != 200 || (!content_type.is_empty() && !content_type.contains("html")) {
        return Ok(HttpFirstOutcome::NeedsBrowser {
            final_url: current,
            headers: clean_headers,
            body_base64: B64.encode(&raw_body),
            encoded_bytes,
            etag,
            last_modified,
        });
    }

    let (title, blocks) = extract_static_visible_blocks(&html);
    if !force_browser && looks_like_complete_static_html(&html, &blocks) {
        let main_blocks_count = blocks.len();
        let visible_page = VisiblePageExtraction {
            main_blocks: blocks,
            overlays: Vec::new(),
            stats: VisibleExtractionStats {
                total_dom_elements: main_blocks_count as u64,
                hidden_elements_skipped: 0,
                occluded_elements_skipped: 0,
                main_blocks_count,
                overlays_count: 0,
            },
        };
        return Ok(HttpFirstOutcome::StaticReady {
            final_url: current,
            status,
            title,
            html,
            visible_page,
            encoded_bytes,
            etag,
            last_modified,
        });
    }

    Ok(HttpFirstOutcome::NeedsBrowser {
        final_url: current,
        headers: clean_headers,
        body_base64: B64.encode(&raw_body),
        encoded_bytes,
        etag,
        last_modified,
    })
}

/// Same as [`fetch_http_first`] with optional `If-None-Match` / `If-Modified-Since` headers,
/// Browser → HTTP session handoff (`Cookie`, `User-Agent`, `extra_headers`), and browser
/// TLS/HTTP2 impersonation profile (`http_profile`).
pub async fn fetch_http_first_conditional(
    url: &str,
    proxy_url: Option<String>,
    allow_private_network: bool,
    timeout_ms: u64,
    force_browser: bool,
    cond: ConditionalHeaders,
) -> Result<HttpFirstOutcome> {
    #[cfg(feature = "tls-impersonate")]
    {
        fetch_http_first_wreq(
            url,
            proxy_url,
            allow_private_network,
            timeout_ms,
            force_browser,
            cond,
        )
        .await
    }
    #[cfg(not(feature = "tls-impersonate"))]
    {
        fetch_http_first_ureq(
            url,
            proxy_url,
            allow_private_network,
            timeout_ms,
            force_browser,
            cond,
        )
        .await
    }
}

#[cfg(feature = "tls-impersonate")]
async fn fetch_http_first_wreq(
    url: &str,
    proxy_url: Option<String>,
    allow_private_network: bool,
    timeout_ms: u64,
    force_browser: bool,
    cond: ConditionalHeaders,
) -> Result<HttpFirstOutcome> {
    use wreq_util::{Emulation, Platform, Profile};

    let initial = url.to_string();
    let initial_origin = origin_key(&initial);
    let timeout = Duration::from_millis(timeout_ms.clamp(2_000, 60_000));
    let resolve_dns = proxy_url.is_none();
    let profile = cond.http_profile.resolve();
    let (wreq_profile, wreq_platform) = match profile {
        HttpProfile::Chrome149Win
        | HttpProfile::Auto
        | HttpProfile::Random
        | HttpProfile::Chrome
        | HttpProfile::Edge
        | HttpProfile::Firefox
        | HttpProfile::Safari => (Profile::Chrome149, Platform::Windows),
        HttpProfile::Chrome149Mac => (Profile::Chrome149, Platform::MacOS),
        HttpProfile::Chrome149Linux => (Profile::Chrome149, Platform::Linux),
        HttpProfile::Chrome146Win => (Profile::Chrome146, Platform::Windows),
        HttpProfile::Chrome142Win => (Profile::Chrome142, Platform::Windows),
        HttpProfile::Edge148Win => (Profile::Edge148, Platform::Windows),
        HttpProfile::Edge148Mac => (Profile::Edge148, Platform::MacOS),
        HttpProfile::Firefox151Win => (Profile::Firefox151, Platform::Windows),
        HttpProfile::Firefox151Mac => (Profile::Firefox151, Platform::MacOS),
        HttpProfile::Firefox151Linux => (Profile::Firefox151, Platform::Linux),
        HttpProfile::Firefox146Win => (Profile::Firefox146, Platform::Windows),
        HttpProfile::Safari26_4Mac => (Profile::Safari26_4, Platform::MacOS),
        HttpProfile::Safari18_5Mac => (Profile::Safari18_5, Platform::MacOS),
        HttpProfile::SafariIos26_2 => (Profile::SafariIos26_2, Platform::IOS),
        HttpProfile::Opera131Win => (Profile::Opera131, Platform::Windows),
    };
    let emulation = Emulation::builder()
        .profile(wreq_profile)
        .platform(wreq_platform)
        .build();

    let mut builder = wreq::Client::builder()
        .emulation(emulation)
        .redirect(wreq::redirect::Policy::none())
        .timeout(timeout);
    if let Some(ref p) = proxy_url {
        let proxy = wreq::Proxy::all(p).with_context(|| format!("invalid proxy URL: {p}"))?;
        builder = builder.proxy(proxy);
    }
    let client = builder
        .build()
        .context("Failed building TLS-impersonating HTTP client")?;

    let explicit_ua = cond
        .user_agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut current = initial;
    for hop in 0..=MAX_REDIRECTS {
        crate::security::validate_navigation_url_async(
            &current,
            allow_private_network,
            resolve_dns,
        )
        .await?;
        let same_origin = origin_key(&current) == initial_origin;
        let mut req = client
            .get(&current)
            .header("Accept", profile.default_accept())
            .header("Accept-Language", "en-US,en;q=0.9")
            .header("Accept-Encoding", "gzip, br")
            .header("Upgrade-Insecure-Requests", "1")
            .header("Sec-Fetch-Dest", "document")
            .header("Sec-Fetch-Mode", "navigate")
            .header("Sec-Fetch-Site", "none")
            .header("Sec-Fetch-User", "?1");
        if let Some(ua) = explicit_ua {
            req = req.header("User-Agent", ua);
        }
        if let Some(ref etag) = cond.if_none_match {
            if !etag.trim().is_empty() {
                req = req.header("If-None-Match", etag.trim());
            }
        }
        if let Some(ref ims) = cond.if_modified_since {
            if !ims.trim().is_empty() {
                req = req.header("If-Modified-Since", ims.trim());
            }
        }
        if same_origin {
            if let Some(ref cookie) = cond.cookie_header {
                if !cookie.trim().is_empty() {
                    req = req.header("Cookie", cookie.trim());
                }
            }
        }
        for (k, v) in &cond.extra_headers {
            let kt = k.trim();
            if kt.is_empty() {
                continue;
            }
            if !same_origin
                && (kt.eq_ignore_ascii_case("authorization") || kt.eq_ignore_ascii_case("cookie"))
            {
                continue;
            }
            req = req.header(kt, v);
        }

        let resp = req
            .send()
            .await
            .with_context(|| format!("HTTP-first GET failed for {current}"))?;
        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if hop >= MAX_REDIRECTS {
                bail!("HTTP-first GET exceeded {MAX_REDIRECTS} redirects from {current}");
            }
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .context("HTTP-first redirect missing Location header")?;
            current = crate::security::resolve_http_redirect_url(&current, loc)?;
            continue;
        }

        let mut content_encoding = String::new();
        let mut content_type = String::new();
        let mut etag: Option<String> = None;
        let mut last_modified: Option<String> = None;
        let mut clean_headers: Vec<(String, String)> = Vec::new();
        for (k, v) in resp.headers().iter() {
            let name = k.as_str();
            let Ok(val) = v.to_str() else {
                continue;
            };
            let lower = name.to_ascii_lowercase();
            if lower == "content-encoding" {
                content_encoding = val.to_ascii_lowercase();
            }
            if lower == "content-type" {
                content_type = val.to_ascii_lowercase();
            }
            if lower == "etag" {
                etag = Some(val.to_string());
            }
            if lower == "last-modified" {
                last_modified = Some(val.to_string());
            }
            if matches!(
                lower.as_str(),
                "content-length" | "content-encoding" | "transfer-encoding" | "connection"
            ) {
                continue;
            }
            clean_headers.push((name.to_string(), val.to_string()));
        }

        if status == 304 {
            return classify_http_first_response(
                current,
                status,
                &content_type,
                &content_encoding,
                clean_headers,
                etag,
                last_modified,
                Vec::new(),
                force_browser,
                cond.if_none_match,
                cond.if_modified_since,
            );
        }

        let bytes = resp
            .bytes()
            .await
            .with_context(|| format!("Failed reading HTTP-first body for {current}"))?;
        if bytes.len() > MAX_HTTP_FIRST_BYTES {
            bail!("HTTP-first response exceeds 8 MiB limit");
        }
        return classify_http_first_response(
            current,
            status,
            &content_type,
            &content_encoding,
            clean_headers,
            etag,
            last_modified,
            bytes.to_vec(),
            force_browser,
            cond.if_none_match,
            cond.if_modified_since,
        );
    }
    bail!("HTTP-first redirect loop")
}

#[cfg(not(feature = "tls-impersonate"))]
async fn fetch_http_first_ureq(
    url: &str,
    proxy_url: Option<String>,
    allow_private_network: bool,
    timeout_ms: u64,
    force_browser: bool,
    cond: ConditionalHeaders,
) -> Result<HttpFirstOutcome> {
    let initial = url.to_string();
    let initial_origin = origin_key(&initial);
    let timeout = Duration::from_millis(timeout_ms.clamp(2_000, 60_000));
    tokio::task::spawn_blocking(move || -> Result<HttpFirstOutcome> {
        let resolve_dns = proxy_url.is_none();
        let mut builder = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .http_status_as_error(false)
            .max_redirects(0)
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .provider(ureq::tls::TlsProvider::Rustls)
                    .root_certs(ureq::tls::RootCerts::WebPki)
                    .build(),
            );
        if let Some(ref p) = proxy_url {
            let proxy = ureq::Proxy::new(p).with_context(|| format!("invalid proxy URL: {p}"))?;
            builder = builder.proxy(Some(proxy));
        }
        let agent: ureq::Agent = builder.build().into();

        let profile = cond.http_profile.resolve();
        let ua = cond
            .user_agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| profile.default_user_agent());

        let mut current = initial;
        for hop in 0..=MAX_REDIRECTS {
            crate::security::validate_navigation_url_sync(
                &current,
                allow_private_network,
                resolve_dns,
            )?;
            let same_origin = origin_key(&current) == initial_origin;
            let mut req = agent
                .get(&current)
                .header("User-Agent", ua)
                .header("Accept", profile.default_accept())
                .header("Accept-Language", "en-US,en;q=0.9")
                .header("Accept-Encoding", "gzip, br")
                .header("Upgrade-Insecure-Requests", "1")
                .header("Sec-Fetch-Dest", "document")
                .header("Sec-Fetch-Mode", "navigate")
                .header("Sec-Fetch-Site", "none")
                .header("Sec-Fetch-User", "?1");
            for &(hk, hv) in profile.client_hints_headers() {
                req = req.header(hk, hv);
            }
            if let Some(ref etag) = cond.if_none_match {
                if !etag.trim().is_empty() {
                    req = req.header("If-None-Match", etag.trim());
                }
            }
            if let Some(ref ims) = cond.if_modified_since {
                if !ims.trim().is_empty() {
                    req = req.header("If-Modified-Since", ims.trim());
                }
            }
            if same_origin {
                if let Some(ref cookie) = cond.cookie_header {
                    if !cookie.trim().is_empty() {
                        req = req.header("Cookie", cookie.trim());
                    }
                }
            }
            for (k, v) in &cond.extra_headers {
                let kt = k.trim();
                if kt.is_empty() {
                    continue;
                }
                // Never leak Authorization or Cookie across cross-origin redirects.
                if !same_origin
                    && (kt.eq_ignore_ascii_case("authorization")
                        || kt.eq_ignore_ascii_case("cookie"))
                {
                    continue;
                }
                req = req.header(kt, v);
            }
            let mut resp = req
                .call()
                .with_context(|| format!("HTTP-first GET failed for {current}"))?;

            let status = resp.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if hop >= MAX_REDIRECTS {
                    bail!("HTTP-first GET exceeded {MAX_REDIRECTS} redirects from {current}");
                }
                let loc = resp
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .context("HTTP-first redirect missing Location header")?;
                current = crate::security::resolve_http_redirect_url(&current, loc)?;
                continue;
            }

            let mut content_encoding = String::new();
            let mut content_type = String::new();
            let mut etag: Option<String> = None;
            let mut last_modified: Option<String> = None;
            let mut clean_headers: Vec<(String, String)> = Vec::new();
            for (k, v) in resp.headers().iter() {
                let name = k.as_str();
                let Ok(val) = v.to_str() else {
                    continue;
                };
                let lower = name.to_ascii_lowercase();
                if lower == "content-encoding" {
                    content_encoding = val.to_ascii_lowercase();
                }
                if lower == "content-type" {
                    content_type = val.to_ascii_lowercase();
                }
                if lower == "etag" {
                    etag = Some(val.to_string());
                }
                if lower == "last-modified" {
                    last_modified = Some(val.to_string());
                }
                if matches!(
                    lower.as_str(),
                    "content-length" | "content-encoding" | "transfer-encoding" | "connection"
                ) {
                    continue;
                }
                clean_headers.push((name.to_string(), val.to_string()));
            }

            let mut wire_buf = Vec::new();
            if status != 304 {
                resp.body_mut()
                    .as_reader()
                    .take((MAX_HTTP_FIRST_BYTES + 1) as u64)
                    .read_to_end(&mut wire_buf)?;
                if wire_buf.len() > MAX_HTTP_FIRST_BYTES {
                    bail!("HTTP-first response exceeds 8 MiB limit");
                }
            }

            return classify_http_first_response(
                current,
                status,
                &content_type,
                &content_encoding,
                clean_headers,
                etag,
                last_modified,
                wire_buf,
                force_browser,
                cond.if_none_match,
                cond.if_modified_since,
            );
        }
        bail!("HTTP-first redirect loop")
    })
    .await
    .context("HTTP-first blocking task panicked")?
}

fn detect_http_block(status: u16, html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    if lower.contains("just a moment...")
        || lower.contains("cf-browser-verification")
        || lower.contains("challenges.cloudflare.com")
    {
        return Some("cloudflare".to_string());
    }
    if lower.contains("access denied") && lower.contains("edgesuite") {
        return Some("akamai".to_string());
    }
    if lower.contains("geo.captcha-delivery.com") || lower.contains("datadome") {
        return Some("datadome".to_string());
    }
    match status {
        401 => Some("http_401".to_string()),
        403 => Some("http_403".to_string()),
        429 => Some("http_429".to_string()),
        _ => None,
    }
}

/// Heuristic deciding whether plain HTTP HTML already contains complete readable content
/// (skipping Chrome completely) vs. being an empty JS SPA shell or embedding interactive
/// cross-origin iframes (e.g. SightMap/RentCafe floorplans) that need `goto_document`.
pub fn looks_like_complete_static_html(html: &str, blocks: &[VisibleTextBlock]) -> bool {
    let lower = html.to_ascii_lowercase();
    let total_chars: usize = blocks.iter().map(|b| b.text.len()).sum();
    if total_chars < 350 || (blocks.len() < 3 && total_chars < 1_000) {
        return false;
    }
    // Reject obvious client-side SPA shells or "enable JavaScript" placeholders.
    if total_chars < 1_200
        && (lower.contains("enable javascript")
            || lower.contains("you need to enable javascript")
            || lower.contains("<div id=\"root\"></div>")
            || lower.contains("<div id=\"app\"></div>")
            || lower.contains("<div id=\"__next\"></div>")
            || lower.contains("loading..."))
    {
        return false;
    }
    // If the page embeds a non-tracking cross-origin iframe (e.g. SightMap, RentCafe, Yardi
    // floorplan widget), hand the already-fetched HTML to `goto_document` so Chrome renders it.
    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find("<iframe") {
        let start = pos + rel;
        let Some(gt_rel) = lower[start..].find('>') else {
            break;
        };
        let tag = &lower[start..start + gt_rel + 1];
        if (tag.contains("src=\"http") || tag.contains("src='http"))
            && !tag.contains("googletagmanager.com")
            && !tag.contains("doubleclick.net")
            && !tag.contains("facebook.com/tr")
        {
            return false;
        }
        pos = start + gt_rel + 1;
    }
    true
}

fn matches_tag_name(lower_prefix: &str, tag: &str) -> bool {
    lower_prefix.starts_with(tag)
        && lower_prefix
            .as_bytes()
            .get(tag.len())
            .is_none_or(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
}

/// Fast pure-Rust extractor for static HTML `<title>` and visible text blocks (skipping
/// `<script>`, `<style>`, `<noscript>`, `<svg>`, `<template>`, and HTML comments).
pub fn extract_static_visible_blocks(html: &str) -> (Option<String>, Vec<VisibleTextBlock>) {
    let title = extract_tag_inner(html, "title").map(|t| collapse_ws(&decode_basic_entities(&t)));

    let mut stripped = String::with_capacity(html.len());
    let bytes = html.as_bytes();
    let mut i = 0usize;
    let mut skip_end_tag: Option<&'static [u8]> = None;

    while i < bytes.len() {
        if let Some(end_pat) = skip_end_tag {
            if bytes[i..].len() >= end_pat.len()
                && bytes[i..i + end_pat.len()].eq_ignore_ascii_case(end_pat)
            {
                i += end_pat.len();
                skip_end_tag = None;
            } else {
                i += 1;
            }
            continue;
        }
        if bytes[i..].starts_with(b"<!--") {
            if let Some(end) = html[i + 4..].find("-->") {
                i += 4 + end + 3;
            } else {
                break;
            }
            continue;
        }
        if bytes[i] == b'<' {
            let rest = &html[i + 1..];
            let lower_prefix: String = rest
                .chars()
                .take(12)
                .collect::<String>()
                .to_ascii_lowercase();
            if matches_tag_name(&lower_prefix, "script") {
                skip_end_tag = Some(b"</script>");
            } else if matches_tag_name(&lower_prefix, "style") {
                skip_end_tag = Some(b"</style>");
            } else if matches_tag_name(&lower_prefix, "noscript") {
                skip_end_tag = Some(b"</noscript>");
            } else if matches_tag_name(&lower_prefix, "svg") {
                skip_end_tag = Some(b"</svg>");
            } else if matches_tag_name(&lower_prefix, "template") {
                skip_end_tag = Some(b"</template>");
            } else if matches_tag_name(&lower_prefix, "head") {
                skip_end_tag = Some(b"</head>");
            }
            if let Some(gt) = html[i..].find('>') {
                stripped.push('\n');
                i += gt + 1;
                continue;
            }
        }
        let ch = html[i..].chars().next().unwrap_or(' ');
        stripped.push(ch);
        i += ch.len_utf8();
    }

    let mut blocks = Vec::new();
    for line in stripped.lines() {
        let clean = collapse_ws(&decode_basic_entities(line));
        if clean.len() < 2 {
            continue;
        }
        blocks.push(VisibleTextBlock {
            tag: "text".to_string(),
            text: clean,
            href: None,
            rect: BoundingRect {
                x: 0.0,
                y: 0.0,
                w: 0.0,
                h: 0.0,
            },
            under_overlay: false,
            frame_url: None,
        });
        if blocks.len() >= 500 {
            break;
        }
    }
    (title.filter(|t| !t.is_empty()), blocks)
}

fn extract_tag_inner(html: &str, tag: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let start = lower.find(&open)?;
    let gt = lower[start..].find('>')? + start + 1;
    let end = lower[gt..].find(&close)? + gt;
    Some(html[gt..end].to_string())
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn decode_basic_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let mut decoded = None;
        let mut consumed = 0usize;
        if let Some(semi) = after.find(';') {
            if semi > 0 && semi <= 12 {
                let ent = &after[..semi];
                decoded = match ent {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    "nbsp" => Some(' '),
                    "mdash" => Some('—'),
                    "ndash" => Some('–'),
                    "rsquo" => Some('’'),
                    "lsquo" => Some('‘'),
                    "rdquo" => Some('”'),
                    "ldquo" => Some('“'),
                    "bull" => Some('•'),
                    _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                        u32::from_str_radix(&ent[2..], 16)
                            .ok()
                            .and_then(char::from_u32)
                    }
                    _ if ent.starts_with('#') => {
                        ent[1..].parse::<u32>().ok().and_then(char::from_u32)
                    }
                    _ => None,
                };
                if decoded.is_some() {
                    consumed = semi + 1;
                }
            }
        }
        if let Some(ch) = decoded {
            out.push(ch);
            rest = &after[consumed..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_html_classifier_accepts_rich_static_and_rejects_spa_shell() {
        let rich = format!(
            "<!DOCTYPE html><html><head><title>Pricing &amp; Plans</title><script>var secret='ignore — 日本語 — café';</script></head><body><h1>Enterprise Pricing</h1><p>{}</p><p>All plans include 99.99% uptime SLA and 24/7 support.</p><p>Contact sales for volume discounts.</p></body></html>",
            "Transparent monthly pricing starting at $49/mo with unlimited API calls. ".repeat(8)
        );
        let (title, blocks) = extract_static_visible_blocks(&rich);
        assert_eq!(title.as_deref(), Some("Pricing & Plans"));
        assert!(!blocks.iter().any(|b| b.text.contains("secret")));
        assert!(looks_like_complete_static_html(&rich, &blocks));

        // Single-article 2-block static HTML (like httpbin.org/html) should also be StaticReady.
        let article = format!(
            "<html><body><h1>Herman Melville - Moby-Dick</h1><p>{}</p></body></html>",
            "Call me Ishmael. Some years ago—never mind how long precisely. ".repeat(20)
        );
        let (_, article_blocks) = extract_static_visible_blocks(&article);
        assert_eq!(article_blocks.len(), 2);
        assert!(looks_like_complete_static_html(&article, &article_blocks));

        let spa = "<!DOCTYPE html><html><head><title>App</title></head><body><div id=\"root\"></div><script src=\"/bundle.js\"></script></body></html>";
        let (_, spa_blocks) = extract_static_visible_blocks(spa);
        assert!(!looks_like_complete_static_html(spa, &spa_blocks));
    }

    #[test]
    fn http_profile_headers_and_brotli_decoding() {
        assert_eq!(HttpProfile::ALL_CONCRETE.len(), 15);
        for (raw, expected) in [
            ("auto", HttpProfile::Auto),
            ("random", HttpProfile::Random),
            ("chrome", HttpProfile::Chrome),
            ("edge", HttpProfile::Edge),
            ("firefox", HttpProfile::Firefox),
            ("safari", HttpProfile::Safari),
            ("chrome_149_win", HttpProfile::Chrome149Win),
            ("chrome_149_mac", HttpProfile::Chrome149Mac),
            ("chrome-linux", HttpProfile::Chrome149Linux),
            ("chrome_146_win", HttpProfile::Chrome146Win),
            ("chrome_142", HttpProfile::Chrome142Win),
            ("edge_148_win", HttpProfile::Edge148Win),
            ("edge_148_mac", HttpProfile::Edge148Mac),
            ("firefox_151_win", HttpProfile::Firefox151Win),
            ("firefox_mac", HttpProfile::Firefox151Mac),
            ("firefox_linux", HttpProfile::Firefox151Linux),
            ("firefox_146", HttpProfile::Firefox146Win),
            ("safari_26_4_mac", HttpProfile::Safari26_4Mac),
            ("safari_18.5", HttpProfile::Safari18_5Mac),
            ("safari_ios", HttpProfile::SafariIos26_2),
            ("opera_131_win", HttpProfile::Opera131Win),
        ] {
            let parsed = HttpProfile::parse(raw).unwrap();
            assert_eq!(parsed, expected);
            assert!(!parsed.default_user_agent().is_empty());
        }
        assert!(HttpProfile::parse("invalid").is_err());

        // Generic family names resolve within their respective pools.
        for _ in 0..8 {
            assert!(HttpProfile::CHROME_PROFILES.contains(&HttpProfile::Chrome.resolve()));
            assert!(HttpProfile::EDGE_PROFILES.contains(&HttpProfile::Edge.resolve()));
            assert!(HttpProfile::FIREFOX_PROFILES.contains(&HttpProfile::Firefox.resolve()));
            assert!(HttpProfile::SAFARI_PROFILES.contains(&HttpProfile::Safari.resolve()));
            assert!(HttpProfile::ALL_CONCRETE.contains(&HttpProfile::Random.resolve()));
        }

        // Chromium-family profiles send Sec-CH-UA client hints; Firefox and Safari do not.
        assert!(!HttpProfile::Chrome149Win.client_hints_headers().is_empty());
        assert!(!HttpProfile::Edge148Win.client_hints_headers().is_empty());
        assert!(!HttpProfile::Opera131Win.client_hints_headers().is_empty());
        assert!(HttpProfile::Firefox151Win.client_hints_headers().is_empty());
        assert!(HttpProfile::Safari26_4Mac.client_hints_headers().is_empty());
        assert!(HttpProfile::SafariIos26_2.client_hints_headers().is_empty());

        // Valid Brotli stream for "hello brotli" (RFC 7932 uncompressed meta-block).
        let br_bytes = [
            0xb0, 0x00, 0x10, b'h', b'e', b'l', b'l', b'o', b' ', b'b', b'r', b'o', b't', b'l',
            b'i', 0x03,
        ];
        assert_eq!(
            decode_body_encoding(br_bytes.to_vec(), "br"),
            b"hello brotli"
        );
    }
}
