use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Structured metadata & hydration payloads extracted at zero extra network/paint cost.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StructuredPageData {
    /// Parsed `<script type="application/ld+json">` blocks (schema.org pricing, offers, listings, FAQs).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub json_ld: Vec<Value>,
    /// OpenGraph (`og:*`), Twitter Card (`twitter:*`), `description`, and `canonical` metadata.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub open_graph: BTreeMap<String, String>,
    /// Parsed `<script id="__NEXT_DATA__">` JSON payload (capped at 256 KiB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_data: Option<Value>,
    /// Optional small client hydration state globals (`__NUXT__`, `__INITIAL_STATE__`, `__APOLLO_STATE__`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub embedded_state: BTreeMap<String, Value>,
}

impl StructuredPageData {
    pub fn is_empty(&self) -> bool {
        self.json_ld.is_empty()
            && self.open_graph.is_empty()
            && self.next_data.is_none()
            && self.embedded_state.is_empty()
    }
}

/// Fast (<2 ms), 0-FPS DOM extractor for JSON-LD, OpenGraph/meta, `__NEXT_DATA__`, and small
/// hydration globals (`__NUXT__`, `__INITIAL_STATE__`, `__APOLLO_STATE__`).
pub const EXTRACT_STRUCTURED_JS: &str = r#"(() => {
  const MAX_BLOB = 262144;
  const json_ld = [];
  const open_graph = {};
  let next_data = null;
  const embedded_state = {};

  let ldBytes = 0;
  for (const el of document.querySelectorAll('script[type="application/ld+json"]')) {
    if (json_ld.length >= 32 || ldBytes >= MAX_BLOB) break;
    const raw = (el.textContent || '').trim();
    if (!raw || raw.length > MAX_BLOB) continue;
    try {
      const parsed = JSON.parse(raw);
      json_ld.push(parsed);
      ldBytes += raw.length;
    } catch (_) {}
  }

  for (const m of document.querySelectorAll('meta[property], meta[name]')) {
    const key = (m.getAttribute('property') || m.getAttribute('name') || '').trim().toLowerCase();
    if (!key) continue;
    if (!(key.startsWith('og:') || key.startsWith('twitter:') || key === 'description' || key === 'keywords')) continue;
    const content = (m.getAttribute('content') || '').trim();
    if (content && !open_graph[key]) {
      open_graph[key] = content.slice(0, 2000);
    }
  }
  const canon = document.querySelector('link[rel="canonical"]');
  if (canon) {
    const href = (canon.getAttribute('href') || '').trim();
    if (href) open_graph['canonical'] = href.slice(0, 2000);
  }

  const nextEl = document.getElementById('__NEXT_DATA__');
  if (nextEl) {
    const raw = (nextEl.textContent || '').trim();
    if (raw && raw.length <= MAX_BLOB) {
      try { next_data = JSON.parse(raw); } catch (_) {}
    }
  }

  let stateBytes = 0;
  for (const name of ['__NUXT__', '__INITIAL_STATE__', '__APOLLO_STATE__']) {
    if (stateBytes >= MAX_BLOB) break;
    try {
      const val = window[name];
      if (val && typeof val === 'object') {
        const serialized = JSON.stringify(val);
        if (serialized && serialized.length <= MAX_BLOB - stateBytes) {
          embedded_state[name] = JSON.parse(serialized);
          stateBytes += serialized.length;
        }
      }
    } catch (_) {}
  }

  return { json_ld, open_graph, next_data, embedded_state };
})()"#;

/// Pure-Rust extractor for the `--http-first` `StaticReady` path so static HTML hits get
/// JSON-LD, OpenGraph/meta, and `__NEXT_DATA__` with zero browser CPU.
pub fn extract_structured_from_html(html: &str) -> StructuredPageData {
    const MAX_BLOB: usize = 256 * 1024;
    let mut out = StructuredPageData::default();
    let lower = html.to_ascii_lowercase();

    // 1. Scan <script ...>...</script> tags for application/ld+json and id="__NEXT_DATA__".
    let mut pos = 0usize;
    let mut ld_bytes = 0usize;
    while let Some(rel) = lower[pos..].find("<script") {
        let start = pos + rel;
        let Some(gt_rel) = lower[start..].find('>') else {
            break;
        };
        let open_tag = &lower[start..start + gt_rel + 1];
        let body_start = start + gt_rel + 1;
        let Some(close_rel) = lower[body_start..].find("</script>") else {
            break;
        };
        let body_end = body_start + close_rel;
        let raw_body = html[body_start..body_end].trim();

        if open_tag.contains("application/ld+json")
            && out.json_ld.len() < 32
            && !raw_body.is_empty()
            && raw_body.len() <= MAX_BLOB
            && ld_bytes + raw_body.len() <= MAX_BLOB
        {
            if let Ok(parsed) = serde_json::from_str::<Value>(raw_body) {
                ld_bytes += raw_body.len();
                out.json_ld.push(parsed);
            }
        } else if out.next_data.is_none()
            && (open_tag.contains("id=\"__next_data__\"")
                || open_tag.contains("id='__next_data__'"))
            && !raw_body.is_empty()
            && raw_body.len() <= MAX_BLOB
        {
            if let Ok(parsed) = serde_json::from_str::<Value>(raw_body) {
                out.next_data = Some(parsed);
            }
        }
        pos = body_end + "</script>".len();
    }

    // 2. Scan <meta ...> tags for og:*, twitter:*, description, keywords.
    pos = 0;
    while let Some(rel) = lower[pos..].find("<meta") {
        let start = pos + rel;
        let Some(gt_rel) = lower[start..].find('>') else {
            break;
        };
        let tag = &html[start..start + gt_rel + 1];
        let key = extract_html_attr(tag, "property")
            .or_else(|| extract_html_attr(tag, "name"))
            .map(|s| s.trim().to_ascii_lowercase());
        if let Some(k) = key {
            if k.starts_with("og:")
                || k.starts_with("twitter:")
                || k == "description"
                || k == "keywords"
            {
                if let Some(val) = extract_html_attr(tag, "content") {
                    let v = decode_attr_entities(val.trim());
                    if !v.is_empty() {
                        out.open_graph
                            .entry(k)
                            .or_insert_with(|| v.chars().take(2000).collect());
                    }
                }
            }
        }
        pos = start + gt_rel + 1;
    }

    // 3. Scan <link rel="canonical" href="...">
    pos = 0;
    while let Some(rel) = lower[pos..].find("<link") {
        let start = pos + rel;
        let Some(gt_rel) = lower[start..].find('>') else {
            break;
        };
        let tag = &html[start..start + gt_rel + 1];
        if extract_html_attr(tag, "rel").is_some_and(|r| r.trim().eq_ignore_ascii_case("canonical"))
        {
            if let Some(href) = extract_html_attr(tag, "href") {
                let h = decode_attr_entities(href.trim());
                if !h.is_empty() {
                    out.open_graph
                        .entry("canonical".to_string())
                        .or_insert_with(|| h.chars().take(2000).collect());
                    break;
                }
            }
        }
        pos = start + gt_rel + 1;
    }

    out
}

fn extract_html_attr(tag: &str, attr: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{attr}=");
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find(&needle) {
        let idx = search_from + rel;
        let prev_ok = idx == 0
            || lower.as_bytes()[idx - 1].is_ascii_whitespace()
            || lower.as_bytes()[idx - 1] == b'<';
        if !prev_ok {
            search_from = idx + needle.len();
            continue;
        }
        let val_start = idx + needle.len();
        let rest = &tag[val_start..];
        let mut chars = rest.chars();
        let quote = chars.next()?;
        if quote == '"' || quote == '\'' {
            let after_quote = &rest[quote.len_utf8()..];
            let end = after_quote.find(quote)?;
            return Some(after_quote[..end].to_string());
        } else {
            let end = rest
                .find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
                .unwrap_or(rest.len());
            return Some(rest[..end].to_string());
        }
    }
    None
}

fn decode_attr_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_json_ld_open_graph_canonical_and_next_data_from_html() {
        let html = r#"<!doctype html>
        <html><head>
          <meta property="og:title" content="Sunset Lofts &amp; Suites">
          <meta name="description" content="Luxury 2BR apartments">
          <link rel="canonical" href="https://example.com/sunset-lofts">
          <script type="application/ld+json">{"@type":"ApartmentComplex","name":"Sunset Lofts","offers":{"price":2150}}</script>
          <script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"concession":"1 Month Free"}}}</script>
        </head><body><h1>Hello</h1></body></html>"#;

        let data = extract_structured_from_html(html);
        assert_eq!(data.json_ld.len(), 1);
        assert_eq!(data.json_ld[0]["name"], "Sunset Lofts");
        assert_eq!(data.json_ld[0]["offers"]["price"], 2150);
        assert_eq!(
            data.open_graph.get("og:title").map(String::as_str),
            Some("Sunset Lofts & Suites")
        );
        assert_eq!(
            data.open_graph.get("canonical").map(String::as_str),
            Some("https://example.com/sunset-lofts")
        );
        assert_eq!(
            data.next_data.as_ref().unwrap()["props"]["pageProps"]["concession"],
            "1 Month Free"
        );
    }
}
