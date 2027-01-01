use crate::visibility::{
    BoundingRect, VisibleExtractionStats, VisiblePageExtraction, VisibleTextBlock,
};
use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use flate2::read::GzDecoder;
use std::io::Read as _;
use std::time::Duration;

const MAX_HTTP_FIRST_BYTES: usize = 8 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

/// Result of a built-in `--http-first` probe before launching a browser tab.
#[derive(Clone, Debug)]
pub enum HttpFirstOutcome {
    /// Complete static HTML with substantial readable content and no SPA shell / WAF challenge:
    /// satisfied directly over plain HTTP with zero browser CPU.
    StaticReady {
        final_url: String,
        status: u16,
        title: Option<String>,
        html: String,
        visible_page: VisiblePageExtraction,
        encoded_bytes: u64,
    },
    /// Page needs browser JS execution (or caller requested screenshots/actions/dynamic load).
    /// Feed `headers` + `body_base64` straight into [`crate::CrawlSession::goto_document`] to
    /// render without requesting the main document a second time.
    NeedsBrowser {
        final_url: String,
        headers: Vec<(String, String)>,
        body_base64: String,
        encoded_bytes: u64,
    },
    /// Plain HTTP hit a `401`/`403`/`429` or anti-bot challenge page.
    Blocked {
        final_url: String,
        status: u16,
        reason: String,
    },
}

/// Fetches `url` over plain HTTP/HTTPS (validating every redirect hop for SSRF), decompresses
/// gzip if present, and decides whether the page is already complete static HTML or should be
/// handed straight into `CrawlSession::goto_document` without fetching the document twice.
pub async fn fetch_http_first(
    url: &str,
    proxy_url: Option<String>,
    allow_private_network: bool,
    timeout_ms: u64,
    force_browser: bool,
) -> Result<HttpFirstOutcome> {
    let initial = url.to_string();
    let timeout = Duration::from_millis(timeout_ms.clamp(2_000, 60_000));
    tokio::task::spawn_blocking(move || -> Result<HttpFirstOutcome> {
        let resolve_dns = proxy_url.is_none();
        let mut builder = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .http_status_as_error(false)
            .max_redirects(0)
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .provider(ureq::tls::TlsProvider::NativeTls)
                    .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                    .build(),
            );
        if let Some(ref p) = proxy_url {
            let proxy = ureq::Proxy::new(p).with_context(|| format!("invalid proxy URL: {p}"))?;
            builder = builder.proxy(Some(proxy));
        }
        let agent: ureq::Agent = builder.build().into();

        let mut current = initial;
        for hop in 0..=MAX_REDIRECTS {
            crate::security::validate_navigation_url_sync(
                &current,
                allow_private_network,
                resolve_dns,
            )?;
            let mut resp = agent
                .get(&current)
                .header(
                    "User-Agent",
                    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
                )
                .header(
                    "Accept",
                    "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
                )
                .header("Accept-Language", "en-US,en;q=0.9")
                .header("Accept-Encoding", "gzip")
                .header("Upgrade-Insecure-Requests", "1")
                .header("Sec-Fetch-Dest", "document")
                .header("Sec-Fetch-Mode", "navigate")
                .header("Sec-Fetch-Site", "none")
                .header("Sec-Fetch-User", "?1")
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

            let mut is_gzip = false;
            let mut content_type = String::new();
            let mut clean_headers: Vec<(String, String)> = Vec::new();
            for (k, v) in resp.headers().iter() {
                let name = k.as_str();
                let Ok(val) = v.to_str() else {
                    continue;
                };
                let lower = name.to_ascii_lowercase();
                if lower == "content-encoding" && val.to_ascii_lowercase().contains("gzip") {
                    is_gzip = true;
                }
                if lower == "content-type" {
                    content_type = val.to_ascii_lowercase();
                }
                if matches!(
                    lower.as_str(),
                    "content-length" | "content-encoding" | "transfer-encoding" | "connection"
                ) {
                    continue;
                }
                clean_headers.push((name.to_string(), val.to_string()));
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

            let mut wire_buf = Vec::new();
            resp.body_mut()
                .as_reader()
                .take((MAX_HTTP_FIRST_BYTES + 1) as u64)
                .read_to_end(&mut wire_buf)?;
            if wire_buf.len() > MAX_HTTP_FIRST_BYTES {
                bail!("HTTP-first response exceeds 8 MiB limit");
            }
            let encoded_bytes = wire_buf.len() as u64;

            let raw_body = if is_gzip {
                let mut dec = GzDecoder::new(wire_buf.as_slice());
                let mut out = Vec::new();
                if dec.read_to_end(&mut out).is_ok() {
                    out
                } else {
                    wire_buf
                }
            } else {
                wire_buf
            };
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
                });
            }

            return Ok(HttpFirstOutcome::NeedsBrowser {
                final_url: current,
                headers: clean_headers,
                body_base64: B64.encode(&raw_body),
                encoded_bytes,
            });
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
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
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
}
