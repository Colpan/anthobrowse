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
    /// Inline `<script type="application/json">` data islands (excluding `__NEXT_DATA__`), keyed by `id` or index.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub application_json: BTreeMap<String, Value>,
    /// Structured JSON objects recovered from Next.js App Router RSC flight scripts (`self.__next_f.push(...)`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rsc_chunks: Vec<Value>,
}

impl StructuredPageData {
    pub fn is_empty(&self) -> bool {
        self.json_ld.is_empty()
            && self.open_graph.is_empty()
            && self.next_data.is_none()
            && self.embedded_state.is_empty()
            && self.application_json.is_empty()
            && self.rsc_chunks.is_empty()
    }
}

/// Fast (<2 ms), 0-FPS DOM extractor for JSON-LD, OpenGraph/meta, `__NEXT_DATA__`, inline
/// `application/json` data islands, Next.js App Router RSC chunks, and small hydration globals.
pub const EXTRACT_STRUCTURED_JS: &str = r#"(() => {
  const MAX_BLOB = 262144;
  const json_ld = [];
  const open_graph = {};
  let next_data = null;
  const embedded_state = {};
  const application_json = {};
  const rsc_chunks = [];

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

  let appJsonBytes = 0;
  let appJsonIdx = 0;
  for (const el of document.querySelectorAll('script[type="application/json"]')) {
    if (el.id === '__NEXT_DATA__') continue;
    if (appJsonIdx >= 16 || appJsonBytes >= MAX_BLOB) break;
    const raw = (el.textContent || '').trim();
    if (!raw || raw.length > MAX_BLOB - appJsonBytes) continue;
    try {
      const parsed = JSON.parse(raw);
      if (parsed && typeof parsed === 'object') {
        const key = (el.id || el.getAttribute('data-island') || ('island_' + appJsonIdx)).slice(0, 64);
        application_json[key] = parsed;
        appJsonBytes += raw.length;
        appJsonIdx++;
      }
    } catch (_) {}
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

  // Next.js App Router RSC flight chunks (self.__next_f)
  try {
    const nextF = window.__next_f;
    if (Array.isArray(nextF)) {
      let rscBytes = 0;
      for (const entry of nextF) {
        if (rsc_chunks.length >= 24 || rscBytes >= 131072) break;
        if (!Array.isArray(entry) || typeof entry[1] !== 'string') continue;
        const payload = entry[1];
        for (const line of payload.split('\n')) {
          const colon = line.indexOf(':');
          if (colon < 0 || colon > 8) continue;
          const body = line.slice(colon + 1).trim();
          if (!(body.startsWith('{') || body.startsWith('[')) || body.length < 24 || body.length > 65536) continue;
          try {
            const parsed = JSON.parse(body);
            if (parsed && typeof parsed === 'object') {
              rsc_chunks.push(parsed);
              rscBytes += body.length;
              if (rsc_chunks.length >= 24 || rscBytes >= 131072) break;
            }
          } catch (_) {}
        }
      }
    }
  } catch (_) {}

  return { json_ld, open_graph, next_data, embedded_state, application_json, rsc_chunks };
})()"#;

/// Pure-Rust extractor for the `--http-first` `StaticReady` path so static HTML hits get
/// JSON-LD, OpenGraph/meta, `__NEXT_DATA__`, inline `application/json`, and RSC flight chunks
/// with zero browser CPU.
pub fn extract_structured_from_html(html: &str) -> StructuredPageData {
    const MAX_BLOB: usize = 256 * 1024;
    let mut out = StructuredPageData::default();
    let lower = html.to_ascii_lowercase();

    // 1. Scan <script ...>...</script> tags for application/ld+json, __NEXT_DATA__,
    // inline application/json data islands, and Next.js App Router self.__next_f.push chunks.
    let mut pos = 0usize;
    let mut ld_bytes = 0usize;
    let mut app_json_bytes = 0usize;
    let mut app_json_idx = 0usize;
    let mut rsc_bytes = 0usize;
    while let Some(rel) = lower[pos..].find("<script") {
        let start = pos + rel;
        let Some(gt_rel) = lower[start..].find('>') else {
            break;
        };
        let open_tag_orig = &html[start..start + gt_rel + 1];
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
        } else if open_tag.contains("application/json")
            && app_json_idx < 16
            && !raw_body.is_empty()
            && raw_body.len() <= MAX_BLOB.saturating_sub(app_json_bytes)
        {
            if let Ok(parsed) = serde_json::from_str::<Value>(raw_body) {
                if parsed.is_object() || parsed.is_array() {
                    let key = extract_html_attr(open_tag_orig, "id")
                        .or_else(|| extract_html_attr(open_tag_orig, "data-island"))
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| format!("island_{app_json_idx}"));
                    app_json_bytes += raw_body.len();
                    app_json_idx += 1;
                    out.application_json
                        .insert(key.chars().take(64).collect(), parsed);
                }
            }
        } else if raw_body.contains("__next_f.push(")
            && out.rsc_chunks.len() < 24
            && rsc_bytes < 131_072
        {
            extract_rsc_chunks_from_script(raw_body, &mut out.rsc_chunks, &mut rsc_bytes);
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

fn extract_rsc_chunks_from_script(script: &str, out: &mut Vec<Value>, bytes_used: &mut usize) {
    let marker = "__next_f.push(";
    let mut pos = 0usize;
    while let Some(rel) = script[pos..].find(marker) {
        if out.len() >= 24 || *bytes_used >= 131_072 {
            break;
        }
        let arg_start = pos + rel + marker.len();
        let Some(arg_end_rel) = script[arg_start..].find(')') else {
            break;
        };
        let arg_str = script[arg_start..arg_start + arg_end_rel].trim();
        if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(arg_str) {
            if let Some(Value::String(payload)) = arr.get(1) {
                for line in payload.lines() {
                    if out.len() >= 24 || *bytes_used >= 131_072 {
                        break;
                    }
                    let Some(colon) = line.find(':') else {
                        continue;
                    };
                    if colon > 8 {
                        continue;
                    }
                    let body = line[colon + 1..].trim();
                    if !(body.starts_with('{') || body.starts_with('['))
                        || body.len() < 24
                        || body.len() > 65_536
                    {
                        continue;
                    }
                    if let Ok(parsed) = serde_json::from_str::<Value>(body) {
                        if parsed.is_object() || parsed.is_array() {
                            *bytes_used += body.len();
                            out.push(parsed);
                        }
                    }
                }
            }
        }
        pos = arg_start + arg_end_rel + 1;
    }
}

/// Visibility provenance of an extracted fact when cross-checked against the rendered UI pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactVisibility {
    /// Present in embedded/XHR JSON and corroborated in the rendered visible UI.
    VerifiedVisible,
    /// Present in embedded/XHR JSON, NOT confirmed in the rendered visible UI.
    EmbeddedOnly,
    /// Present in the rendered visible UI, NOT found in embedded/XHR JSON.
    VisibleOnly,
}

/// A single leaf fact extracted from embedded page JSON or XHR payloads and cross-checked against
/// the visibility pass.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddedFact {
    /// Source bucket, e.g. `"json_ld"`, `"__NEXT_DATA__"`, `"__INITIAL_STATE__"`, `"application_json"`, `"rsc"`, `"xhr"`.
    pub source: String,
    /// Dotted JSON path to the leaf value (e.g. `"props.pageProps.specials[0].headline"`).
    pub path: String,
    /// Compact human-readable value string.
    pub value: String,
    /// Cross-check verdict against rendered visible UI text.
    pub visibility: FactVisibility,
    /// Heuristic relevance score (`1..=10`) relative to the goal/keywords and universal high-signal patterns.
    pub relevance: u8,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconciliationSummary {
    pub total_embedded_candidates: usize,
    pub verified_visible_count: usize,
    pub embedded_only_count: usize,
    pub visible_only_highlight_count: usize,
}

/// Cross-check diff between non-visible embedded/XHR JSON data and the rendered visible UI pass.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VisibilityReconciliation {
    /// Relevant embedded facts corroborated in the rendered visible UI.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verified_visible: Vec<EmbeddedFact>,
    /// Relevant embedded facts present ONLY in non-visible embedded JSON / XHR (not rendered on screen).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub embedded_only: Vec<EmbeddedFact>,
    /// High-signal lines present in the rendered visible UI that do not appear in embedded JSON.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visible_only_highlights: Vec<String>,
    pub summary: ReconciliationSummary,
}

impl VisibilityReconciliation {
    pub fn is_empty(&self) -> bool {
        self.verified_visible.is_empty()
            && self.embedded_only.is_empty()
            && self.visible_only_highlights.is_empty()
    }

    /// Format a compact, explicitly provenance-tagged block for LLM decision/extraction prompts.
    pub fn to_prompt_block(&self, max_chars: usize) -> String {
        if self.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        if !self.embedded_only.is_empty() {
            out.push_str(
                "# non_visible_embedded_data (NOT confirmed visible in UI — verify before treating as user-visible):\n",
            );
            for fact in &self.embedded_only {
                let line = format!("- [{} | {}] {}\n", fact.source, fact.path, fact.value);
                if out.len() + line.len() > max_chars {
                    break;
                }
                out.push_str(&line);
            }
        }
        if !self.verified_visible.is_empty() && out.len() + 64 < max_chars {
            out.push_str("# verified_visible_embedded_data (confirmed in rendered UI):\n");
            for fact in self.verified_visible.iter().take(12) {
                let line = format!("- [{} | {}] {}\n", fact.source, fact.path, fact.value);
                if out.len() + line.len() > max_chars {
                    break;
                }
                out.push_str(&line);
            }
        }
        if !self.visible_only_highlights.is_empty() && out.len() + 64 < max_chars {
            out.push_str(
                "# visible_only_highlights (rendered in UI, absent from embedded JSON):\n",
            );
            for hl in self.visible_only_highlights.iter().take(8) {
                let line = format!("- {hl}\n");
                if out.len() + line.len() > max_chars {
                    break;
                }
                out.push_str(&line);
            }
        }
        out
    }

    /// Render a compact Markdown section for MCP/CLI consumers showing non-visible embedded facts.
    pub fn to_markdown_section(&self, max_items: usize) -> String {
        if self.embedded_only.is_empty() && self.verified_visible.is_empty() {
            return String::new();
        }
        let mut md = String::new();
        if !self.embedded_only.is_empty() {
            md.push_str("\n## Embedded Data (Non-Visible)\n\n");
            for fact in self.embedded_only.iter().take(max_items) {
                md.push_str(&format!(
                    "- `[{} | {}]` {} *(not visible in UI)*\n",
                    fact.source, fact.path, fact.value
                ));
            }
        }
        if !self.verified_visible.is_empty() {
            md.push_str("\n## Embedded Data (Verified Visible)\n\n");
            for fact in self.verified_visible.iter().take(max_items.min(10)) {
                md.push_str(&format!(
                    "- `[{} | {}]` {}\n",
                    fact.source, fact.path, fact.value
                ));
            }
        }
        md
    }
}

/// Cross-check embedded page JSON (`JSON-LD`, `__NEXT_DATA__`, hydration globals, `application/json`,
/// RSC flight chunks) and captured XHR JSON against the rendered `visible_text` from the visibility
/// pass. Returns strictly separated `verified_visible`, `embedded_only`, and `visible_only_highlights`.
pub fn reconcile_embedded_with_visible(
    structured: &StructuredPageData,
    captured_xhr: &[(String, String)],
    visible_text: &str,
    goal_or_keywords: Option<&str>,
    max_facts: usize,
) -> VisibilityReconciliation {
    let max_facts = max_facts.clamp(4, 128);
    let goal_tokens = goal_or_keywords
        .map(extract_query_tokens)
        .unwrap_or_default();
    let norm_visible = normalize_for_match(visible_text);
    let visible_tokens: std::collections::HashSet<&str> = norm_visible
        .split_whitespace()
        .filter(|t| t.len() >= 2)
        .collect();

    let mut raw_leaves: Vec<(String, String, String)> = Vec::new();
    let mut scan_budget = 2000usize;

    for (idx, block) in structured.json_ld.iter().enumerate() {
        let prefix = if structured.json_ld.len() == 1 {
            String::new()
        } else {
            format!("[{idx}]")
        };
        flatten_json_leaves(
            "json_ld",
            &prefix,
            block,
            0,
            &mut scan_budget,
            &mut raw_leaves,
        );
    }
    if let Some(ref nd) = structured.next_data {
        flatten_json_leaves(
            "__NEXT_DATA__",
            "",
            nd,
            0,
            &mut scan_budget,
            &mut raw_leaves,
        );
    }
    for (name, val) in &structured.embedded_state {
        flatten_json_leaves(name, "", val, 0, &mut scan_budget, &mut raw_leaves);
    }
    for (name, val) in &structured.application_json {
        let src = format!("application_json:{name}");
        flatten_json_leaves(&src, "", val, 0, &mut scan_budget, &mut raw_leaves);
    }
    for (idx, val) in structured.rsc_chunks.iter().enumerate() {
        let prefix = format!("[{idx}]");
        flatten_json_leaves("rsc", &prefix, val, 0, &mut scan_budget, &mut raw_leaves);
    }
    for (idx, (url, body)) in captured_xhr.iter().take(6).enumerate() {
        if let Ok(parsed) = serde_json::from_str::<Value>(body) {
            let short_src = format!(
                "xhr[{}]:{}",
                idx,
                url.split('?')
                    .next()
                    .unwrap_or(url)
                    .rsplit('/')
                    .next()
                    .unwrap_or("api")
            );
            flatten_json_leaves(
                &short_src,
                "",
                &parsed,
                0,
                &mut scan_budget,
                &mut raw_leaves,
            );
        }
    }

    // Precompute whitespace-free visible text once (O(M) instead of O(N*M) inside the leaf loop).
    let compact_visible: String = norm_visible
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();

    // Collect high-signal visible lines up front so we only build `embedded_corpus` when needed.
    let candidate_visible_lines: Vec<(&str, String)> = if raw_leaves.is_empty() {
        Vec::new()
    } else {
        let mut seen_hl = std::collections::HashSet::<String>::new();
        let mut out = Vec::new();
        for raw_line in visible_text.lines() {
            let line = raw_line.trim();
            if line.len() < 8 || line.len() > 220 {
                continue;
            }
            if !is_high_signal_visible_line(line, &goal_tokens) {
                continue;
            }
            let norm_line = normalize_for_match(line);
            if norm_line.len() < 6 || !seen_hl.insert(norm_line.clone()) {
                continue;
            }
            out.push((line, norm_line));
            if out.len() >= 24 {
                break;
            }
        }
        out
    };

    let embedded_corpus = if candidate_visible_lines.is_empty() {
        String::new()
    } else {
        let mut corpus = String::with_capacity(4096);
        for (_, _, v) in &raw_leaves {
            if corpus.len() < 128 * 1024 {
                corpus.push(' ');
                corpus.push_str(&normalize_for_match(v));
            }
        }
        corpus
    };

    let mut scored: Vec<EmbeddedFact> = Vec::new();
    let mut seen_norm_values = std::collections::HashSet::<String>::new();

    for (source, path, value) in raw_leaves {
        if is_noisy_path(&path) || is_noisy_value(&value, &path, &goal_tokens) {
            continue;
        }
        let rel = score_fact_relevance(&path, &value, &goal_tokens);
        let min_rel = if goal_tokens.is_empty() { 3 } else { 2 };
        if rel < min_rel {
            continue;
        }
        let norm_val = normalize_for_match(&value);
        if norm_val.len() < 2 || !seen_norm_values.insert(norm_val.clone()) {
            continue;
        }

        let is_vis =
            value_present_in_visible(&norm_val, &norm_visible, &compact_visible, &visible_tokens);
        let visibility = if is_vis {
            FactVisibility::VerifiedVisible
        } else {
            FactVisibility::EmbeddedOnly
        };
        scored.push(EmbeddedFact {
            source,
            path,
            value: value.chars().take(240).collect(),
            visibility,
            relevance: rel,
        });
    }

    // Sort highest relevance first, preferring cleaner sources on ties.
    scored.sort_by(|a, b| {
        b.relevance
            .cmp(&a.relevance)
            .then_with(|| source_priority(&a.source).cmp(&source_priority(&b.source)))
            .then_with(|| a.path.cmp(&b.path))
    });

    let total_embedded_candidates = scored.len();
    let mut verified_visible = Vec::new();
    let mut embedded_only = Vec::new();
    for fact in scored {
        match fact.visibility {
            FactVisibility::VerifiedVisible => {
                if verified_visible.len() < max_facts {
                    verified_visible.push(fact);
                }
            }
            FactVisibility::EmbeddedOnly => {
                if embedded_only.len() < max_facts {
                    embedded_only.push(fact);
                }
            }
            FactVisibility::VisibleOnly => {}
        }
    }

    // Reverse check: find high-signal visible UI lines absent from embedded JSON.
    let mut visible_only_highlights = Vec::new();
    if !embedded_corpus.is_empty() {
        for (line, norm_line) in candidate_visible_lines {
            if !embedded_corpus.contains(&norm_line) {
                visible_only_highlights.push(line.to_string());
                if visible_only_highlights.len() >= 12 {
                    break;
                }
            }
        }
    }

    let summary = ReconciliationSummary {
        total_embedded_candidates,
        verified_visible_count: verified_visible.len(),
        embedded_only_count: embedded_only.len(),
        visible_only_highlight_count: visible_only_highlights.len(),
    };

    VisibilityReconciliation {
        verified_visible,
        embedded_only,
        visible_only_highlights,
        summary,
    }
}

/// Fast (<1 ms) pure-Rust gate that checks whether a `StaticReady` HTTP-first HTML document has
/// borderline dynamic signals (delayed timers, embedded widgets, loading placeholders, or relevant
/// non-visible embedded JSON facts) warranting a second-stage decision-model escalation check.
pub fn is_borderline_static_html(
    html: &str,
    visible_text: &str,
    structured: &StructuredPageData,
    goal: Option<&str>,
) -> bool {
    let lower = html.to_ascii_lowercase();
    const BORDERLINE_HINTS: &[&str] = &[
        "settimeout",
        "sightmap",
        "rentcafe",
        "loading...",
        "enable javascript",
        "modal",
        "popup",
        "popover",
    ];
    if BORDERLINE_HINTS.iter().any(|h| lower.contains(h)) {
        return true;
    }
    if !structured.is_empty() {
        let rec = reconcile_embedded_with_visible(structured, &[], visible_text, goal, 8);
        if rec.summary.embedded_only_count > 0 {
            return true;
        }
    }
    false
}

fn flatten_json_leaves(
    source: &str,
    prefix: &str,
    val: &Value,
    depth: usize,
    budget: &mut usize,
    out: &mut Vec<(String, String, String)>,
) {
    if depth > 12 || *budget == 0 {
        return;
    }
    match val {
        Value::Null | Value::Bool(_) => {}
        Value::Number(n) => {
            if !prefix.is_empty() {
                *budget = budget.saturating_sub(1);
                out.push((source.to_string(), prefix.to_string(), n.to_string()));
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if !trimmed.is_empty() && trimmed.len() <= 500 {
                *budget = budget.saturating_sub(1);
                out.push((source.to_string(), prefix.to_string(), trimmed.to_string()));
            }
        }
        Value::Array(arr) => {
            for (i, item) in arr.iter().take(48).enumerate() {
                if *budget == 0 {
                    break;
                }
                let next = if prefix.is_empty() {
                    format!("[{i}]")
                } else {
                    format!("{prefix}[{i}]")
                };
                flatten_json_leaves(source, &next, item, depth + 1, budget, out);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                if *budget == 0 {
                    break;
                }
                if is_noisy_key(k) {
                    continue;
                }
                let next = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                flatten_json_leaves(source, &next, v, depth + 1, budget, out);
            }
        }
    }
}

fn is_noisy_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    matches!(
        k.as_str(),
        "@context"
            | "__typename"
            | "nonce"
            | "csrf"
            | "csrftoken"
            | "buildid"
            | "assetprefix"
            | "runtimeconfig"
            | "scriptloader"
            | "classname"
            | "class"
            | "style"
            | "styles"
            | "svg"
            | "viewbox"
            | "xmlns"
            | "gtm"
            | "gtmid"
            | "gaid"
            | "pixelid"
            | "fbpixel"
            | "sentrydsn"
            | "recaptcha"
            | "grecaptcha"
            | "trackingid"
            | "analyticsid"
    ) || k.starts_with("utm_")
        || k.ends_with("hash")
        || k.ends_with("checksum")
        || k.ends_with("signature")
        || k.ends_with("token")
}

fn is_noisy_path(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    p.contains("webpack")
        || p.contains("analytics")
        || p.contains("telemetry")
        || p.contains("tracking")
        || p.contains("cookieconsent")
        || p.contains("onetrust")
}

fn is_noisy_value(val: &str, path: &str, goal_tokens: &[String]) -> bool {
    let trimmed = val.trim();
    if trimmed.len() < 2 {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    // Skip raw URLs / image paths unless the goal specifically asks for links/PDFs.
    let wants_url = goal_tokens
        .iter()
        .any(|t| matches!(t.as_str(), "url" | "link" | "pdf" | "brochure" | "image"));
    if !wants_url
        && (lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with('/')
            || lower.ends_with(".png")
            || lower.ends_with(".jpg")
            || lower.ends_with(".jpeg")
            || lower.ends_with(".webp")
            || lower.ends_with(".svg")
            || lower.ends_with(".js")
            || lower.ends_with(".css"))
    {
        return true;
    }
    // Skip pure UUIDs / long hex hashes.
    if trimmed.len() >= 24
        && trimmed
            .chars()
            .all(|c| c.is_ascii_hexdigit() || c == '-' || c == '_')
    {
        return true;
    }
    // Skip bare numbers unless the path indicates a meaningful metric/price/count.
    if trimmed.chars().all(|c| c.is_ascii_digit() || c == '.') {
        let p = path.to_ascii_lowercase();
        let numeric_ok = [
            "price", "rent", "fee", "cost", "rate", "deposit", "amount", "bed", "bath", "sqft",
            "area", "min", "max", "discount", "percent", "month", "week", "unit", "avail",
            "rating", "score", "count", "total", "year",
        ]
        .iter()
        .any(|kw| p.contains(kw));
        if !numeric_ok {
            return true;
        }
    }
    false
}

fn extract_query_tokens(goal: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "the",
        "and",
        "for",
        "with",
        "that",
        "this",
        "from",
        "are",
        "was",
        "were",
        "have",
        "has",
        "had",
        "find",
        "get",
        "check",
        "look",
        "see",
        "what",
        "which",
        "any",
        "all",
        "page",
        "site",
        "website",
        "current",
        "currently",
        "available",
        "data",
        "info",
        "information",
        "details",
        "user",
        "visible",
        "hidden",
    ];
    goal.split(|c: char| !c.is_alphanumeric())
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| s.len() >= 3 && !STOP.contains(&s.as_str()))
        .collect()
}

fn score_fact_relevance(path: &str, value: &str, goal_tokens: &[String]) -> u8 {
    let p_low = path.to_ascii_lowercase();
    let v_low = value.to_ascii_lowercase();
    let mut score: u8 = 0;

    let mut goal_hits = 0u8;
    for tok in goal_tokens {
        if p_low.contains(tok.as_str()) || v_low.contains(tok.as_str()) {
            goal_hits = goal_hits.saturating_add(1);
        }
    }
    if goal_hits > 0 {
        score = score.saturating_add(4 + goal_hits.min(3));
    }

    const HIGH_SIGNAL_KEYS: &[&str] = &[
        "price",
        "rent",
        "fee",
        "cost",
        "rate",
        "deposit",
        "offer",
        "special",
        "promo",
        "concession",
        "discount",
        "deal",
        "coupon",
        "waived",
        "floorplan",
        "unit",
        "avail",
        "lease",
        "term",
        "plan",
        "tier",
        "pricing",
        "stock",
        "sku",
        "amenity",
        "pet",
        "parking",
        "utility",
        "utilities",
        "rating",
        "headline",
        "banner",
    ];
    if HIGH_SIGNAL_KEYS.iter().any(|k| p_low.contains(k)) {
        score = score.saturating_add(3);
    }

    if has_money_or_promo_signal(&v_low) {
        score = score.saturating_add(3);
    }

    score.min(10)
}

fn has_money_or_promo_signal(v_low: &str) -> bool {
    v_low.contains('$')
        || v_low.contains('€')
        || v_low.contains('£')
        || v_low.contains('%')
        || v_low.contains("free")
        || v_low.contains("off ")
        || v_low.ends_with(" off")
        || v_low.contains("waived")
        || v_low.contains("special")
        || v_low.contains("concession")
        || v_low.contains("discount")
        || v_low.contains("/mo")
        || v_low.contains("per month")
}

fn is_high_signal_visible_line(line: &str, goal_tokens: &[String]) -> bool {
    let low = line.to_ascii_lowercase();
    if has_money_or_promo_signal(&low) {
        return true;
    }
    goal_tokens
        .iter()
        .filter(|t| low.contains(t.as_str()))
        .count()
        >= 2
}

fn source_priority(source: &str) -> u8 {
    if source == "json_ld" {
        0
    } else if source == "__NEXT_DATA__" {
        1
    } else if source.starts_with("__") {
        2
    } else if source.starts_with("application_json") {
        3
    } else if source == "rsc" {
        4
    } else {
        5
    }
}

fn normalize_for_match(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = true;
    for ch in s.chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_alphanumeric() || matches!(c, '$' | '€' | '£' | '%') {
            out.push(c);
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_string()
}

fn value_present_in_visible(
    norm_val: &str,
    norm_visible: &str,
    compact_visible: &str,
    visible_tokens: &std::collections::HashSet<&str>,
) -> bool {
    if norm_visible.contains(norm_val) {
        return true;
    }
    // Currency/comma/decimal-tolerant numeric check (e.g. "2150", "2150.00", "$2,150.00" matching "$2,150").
    let stripped_dec = norm_val.strip_suffix(" 00").unwrap_or(norm_val);
    let compact_digits: String = stripped_dec
        .chars()
        .filter(|c| c.is_ascii_digit())
        .collect();
    let is_numeric_or_currency = stripped_dec
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, ' ' | '$' | '€' | '£'));
    if is_numeric_or_currency
        && compact_digits.len() >= 3
        && compact_visible.contains(&compact_digits)
    {
        return true;
    }
    // Token-overlap check for multi-word phrases (>= 4 significant tokens, >= 75% match).
    let words: Vec<&str> = norm_val
        .split_whitespace()
        .filter(|w| w.len() >= 3)
        .collect();
    if words.len() >= 4 {
        let hits = words.iter().filter(|w| visible_tokens.contains(*w)).count();
        if hits * 4 >= words.len() * 3 {
            return true;
        }
    }
    false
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
          <script id="pricing-island" type="application/json">{"applicationFee":"$75","waivedAdminFee":true}</script>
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
        assert_eq!(
            data.application_json
                .get("pricing-island")
                .and_then(|v| v["applicationFee"].as_str()),
            Some("$75")
        );
    }

    #[test]
    fn reconciles_embedded_json_against_visible_ui_with_strict_provenance() {
        let html = r#"<!doctype html>
        <html><head>
          <script type="application/ld+json">{"@type":"ApartmentComplex","name":"Sunset Lofts","offers":{"price":2150}}</script>
          <script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"concession":"1 Month Free","staleOffer":"$500 Off Holiday Special","buildId":"abcdef1234567890abcdef1234567890"}}}</script>
        </head><body></body></html>"#;
        let structured = extract_structured_from_html(html);
        let visible =
            "Sunset Lofts\n2BR starting at $2,150/mo\nLimited Time: Waived Application Fee!\n";
        let xhr = vec![(
            "https://example.com/api/units".to_string(),
            r#"{"units":[{"name":"Unit 402","rent":"$2,395","special":"6 Weeks Free"}]}"#
                .to_string(),
        )];

        let rec = reconcile_embedded_with_visible(
            &structured,
            &xhr,
            visible,
            Some("Find current rent pricing, specials, and application fees"),
            24,
        );

        // 2150 is in JSON-LD and corroborated by "$2,150/mo" in visible text.
        assert!(
            rec.verified_visible.iter().any(|f| f.value == "2150"),
            "expected 2150 in verified_visible, got {:?}",
            rec.verified_visible
        );
        // "1 Month Free" and "6 Weeks Free" are in embedded/XHR JSON only, NOT visible on screen.
        assert!(
            rec.embedded_only.iter().any(|f| f.value == "1 Month Free"),
            "expected 1 Month Free in embedded_only, got {:?}",
            rec.embedded_only
        );
        assert!(
            rec.embedded_only.iter().any(|f| f.value == "6 Weeks Free"),
            "expected 6 Weeks Free in embedded_only, got {:?}",
            rec.embedded_only
        );
        // "Waived Application Fee!" is only in the rendered visible UI.
        assert!(
            rec.visible_only_highlights
                .iter()
                .any(|h| h.contains("Waived Application Fee")),
            "expected Waived Application Fee in visible_only_highlights, got {:?}",
            rec.visible_only_highlights
        );
        // Prompt block clearly marks non-visible embedded data.
        let prompt = rec.to_prompt_block(2000);
        assert!(prompt.contains("# non_visible_embedded_data"));
        assert!(prompt.contains("1 Month Free"));
    }

    #[test]
    fn reconciliation_normalizes_trailing_zero_decimals() {
        let html = r#"<!doctype html>
        <html><head>
          <script type="application/ld+json">{"@type":"Offer","price":"2150.00","deposit":"$500.00","adminFee":"150.50"}</script>
        </head><body></body></html>"#;
        let structured = extract_structured_from_html(html);
        let visible = "2BR Apartment — $2,150/mo, Security Deposit $500, Admin Fee $150.50";
        let rec =
            reconcile_embedded_with_visible(&structured, &[], visible, Some("rent price"), 16);
        assert!(
            rec.verified_visible.iter().any(|f| f.value == "2150.00"),
            "expected 2150.00 to match $2,150, got {:?}",
            rec
        );
        assert!(
            rec.verified_visible.iter().any(|f| f.value == "$500.00"),
            "expected $500.00 to match $500, got {:?}",
            rec
        );
        assert!(
            rec.verified_visible.iter().any(|f| f.value == "150.50"),
            "expected 150.50 to match $150.50, got {:?}",
            rec
        );
    }
}
