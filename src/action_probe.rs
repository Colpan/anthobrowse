use crate::visibility::{build_disclosure_hints_js, DEEP_QUERY_HELPERS_JS};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Options controlling Anthobrowse's lightweight, zero-ONNX DOM action & view probe.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActionProbeOptions {
    /// Maximum number of actionable candidates (`@a001`..`@aNNN`) to emit.
    #[serde(default = "default_max_actions")]
    pub max_actions: usize,
    /// Maximum characters in the rendered compact `view`.
    #[serde(default = "default_max_view_chars")]
    pub max_view_chars: usize,
    /// Include sanitized preview text for collapsed DOM disclosures (tabs, accordions, details, info modals).
    #[serde(default = "default_true")]
    pub include_disclosures: bool,
    /// Maximum characters of hidden panel text captured per disclosure when `include_disclosures` is `true`.
    #[serde(default = "default_max_disclosure_text")]
    pub max_disclosure_text: usize,
    /// Maximum text length per single extracted block.
    #[serde(default = "default_max_block_chars")]
    pub max_block_chars: usize,
}

fn default_max_actions() -> usize {
    240
}
fn default_max_view_chars() -> usize {
    18_000
}
fn default_max_disclosure_text() -> usize {
    1_200
}
fn default_max_block_chars() -> usize {
    900
}
fn default_true() -> bool {
    true
}

impl Default for ActionProbeOptions {
    fn default() -> Self {
        Self {
            max_actions: default_max_actions(),
            max_view_chars: default_max_view_chars(),
            include_disclosures: true,
            max_disclosure_text: default_max_disclosure_text(),
            max_block_chars: default_max_block_chars(),
        }
    }
}

/// Kind of actionable DOM target surfaced by [`ActionSnapshot`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    Link,
    Button,
    Disclosure,
    Iframe,
    Embed,
    Input,
    Select,
    Canvas,
}

impl ActionKind {
    pub fn short_tag(&self) -> &'static str {
        match self {
            Self::Link => "LNK",
            Self::Button => "BTN",
            Self::Disclosure => "DSC",
            Self::Iframe => "IFR",
            Self::Embed => "EMB",
            Self::Input => "INP",
            Self::Select => "SEL",
            Self::Canvas => "CVS",
        }
    }
}

/// A single actionable DOM element with a stable per-snapshot handle (`@a001`..).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActionItem {
    /// Short handle referenced directly in `view` and decision model choices (`a_001`).
    pub id: String,
    pub kind: ActionKind,
    pub tag: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector_hint: Option<String>,
    #[serde(default)]
    pub requires_confirmation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disclosure_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_panel_chars: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_panel_items: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_panel_text: Option<String>,
}

/// Lightweight single-pass snapshot combining compact visible text, actionable targets,
/// embeds, and collapsed DOM disclosure hints — with zero ONNX or pixel-painting overhead.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActionSnapshot {
    pub url: String,
    pub title: String,
    pub scroll_y: f64,
    pub scroll_height: f64,
    pub viewport_height: f64,
    pub uses_inner_scroller: bool,
    pub at_bottom: bool,
    pub stripped_invisible_chars: usize,
    pub truncated_view: bool,
    pub probe_ms: f64,
    /// Compact deduplicated view referencing actionable elements inline (`@a001`, ...).
    pub view: String,
    pub actions: Vec<ActionItem>,
    /// Extracted visible text (excluding navigation action IDs) suitable as final audit evidence.
    pub text_evidence: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RawProbePayload {
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub scroll_y: f64,
    #[serde(default)]
    pub scroll_height: f64,
    #[serde(default)]
    pub viewport_height: f64,
    #[serde(default)]
    pub uses_inner_scroller: bool,
    #[serde(default)]
    pub items: Vec<RawProbeItem>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RawProbeItem {
    pub item_type: String,
    pub tag: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub selector: String,
    #[serde(default)]
    pub input_type: String,
    #[serde(default)]
    pub is_submit: bool,
    #[serde(default)]
    pub is_overlay_dismiss: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RawDisclosureEntry {
    pub selector: String,
    pub kind: String,
    #[serde(default)]
    pub panel_chars: usize,
    #[serde(default)]
    pub panel_items: usize,
    #[serde(default)]
    pub panel_text: Option<String>,
}

/// Strip invisible / bidi-spoofing Unicode characters commonly used in prompt injection.
pub fn sanitize_invisible_unicode(input: &str) -> (String, usize) {
    let mut out = String::with_capacity(input.len());
    let mut stripped = 0usize;
    for ch in input.chars() {
        let is_bad = matches!(
            ch,
            '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{FEFF}'
                | '\u{00AD}'
                | '\u{034F}'
                | '\u{061C}'
                | '\u{180E}'
        );
        if is_bad {
            stripped += 1;
        } else {
            out.push(ch);
        }
    }
    (out, stripped)
}

/// Remove tracking query params and shorten long URLs while preserving path and meaningful params.
pub fn compact_url_for_view(raw: &str, max_chars: usize) -> String {
    let trimmed = normalize_url(raw);
    if trimmed.is_empty() {
        return String::new();
    }
    let cleaned = match trimmed.split_once('?') {
        Some((base, query)) => {
            let kept: Vec<&str> = query
                .split('&')
                .filter(|pair| {
                    let key = pair.split('=').next().unwrap_or("").to_ascii_lowercase();
                    !key.is_empty()
                        && !key.starts_with("utm_")
                        && !key.starts_with("__hs")
                        && !matches!(
                            key.as_str(),
                            "fbclid" | "gclid" | "msclkid" | "mc_cid" | "mc_eid"
                        )
                })
                .collect();
            if kept.is_empty() {
                base.to_string()
            } else {
                format!("{base}?{}", kept.join("&"))
            }
        }
        None => trimmed,
    };
    truncate_chars(&cleaned, max_chars)
}

pub fn normalize_url(raw: &str) -> String {
    let t = raw.trim();
    if t.starts_with("//") {
        format!("https:{t}")
    } else {
        t.to_string()
    }
}

/// Deterministic safety guard preventing autonomous clicks on destructive, payment, or submit actions.
///
/// Cookie/consent dismissal buttons are explicitly exempted unless they match a destructive keyword.
pub fn requires_confirmation_action(
    kind: &ActionKind,
    label: &str,
    is_submit: bool,
    is_overlay_dismiss: bool,
) -> bool {
    if !matches!(kind, ActionKind::Button | ActionKind::Link) {
        return false;
    }
    let lower = label.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return is_submit && !is_overlay_dismiss;
    }

    const DESTRUCTIVE_TERMS: &[&str] = &[
        "delete",
        "remove account",
        "cancel subscription",
        "pay now",
        "place order",
        "complete purchase",
        "confirm payment",
        "wire transfer",
        "checkout",
        "apply now",
        "submit application",
        "sign lease",
        "book now",
        "reserve now",
    ];
    if DESTRUCTIVE_TERMS.iter().any(|t| lower.contains(t)) {
        return true;
    }

    if is_overlay_dismiss {
        return false;
    }
    const CONSENT_LABELS: &[&str] = &[
        "accept",
        "accept all",
        "accept cookies",
        "allow all",
        "reject all",
        "decline",
        "got it",
        "i understand",
        "dismiss",
        "close",
        "continue",
        "ok",
    ];
    if CONSENT_LABELS.contains(&lower.as_str()) {
        return false;
    }

    is_submit
        && matches!(
            lower.as_str(),
            "submit" | "send" | "confirm" | "pay" | "buy"
        )
}

pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    s.chars().take(max_chars).collect()
}

/// Build the single-pass zero-ONNX DOM probe JS snippet.
///
/// Captures visible text blocks (coalescing touching inline spans so split prices like `$25.00`
/// stay whole), interactive controls, non-DOM embeds (`<iframe>`, `<embed>`, `<object>`, large
/// `<canvas>`), Shadow DOM hosts, and unique CSS selectors.
pub(crate) fn build_action_probe_js(opts: &ActionProbeOptions) -> String {
    let max_block = opts.max_block_chars.max(120);
    let scroller_helper = crate::visibility::DOMINANT_SCROLLER_HELPER_JS;
    format!(
        r#"(() => {{
  {DEEP_QUERY_HELPERS_JS}
  {scroller_helper}

  const MAX_BLOCK = {max_block};
  const SKIP_TAGS = new Set([
    'SCRIPT', 'STYLE', 'NOSCRIPT', 'TEMPLATE', 'META', 'LINK', 'HEAD', 'TITLE',
    'SVG', 'PATH', 'CIRCLE', 'RECT', 'LINE', 'POLYGON', 'POLYLINE', 'ELLIPSE', 'G', 'DEFS', 'SYMBOL', 'USE'
  ]);
  const INTERACTIVE_TAGS = new Set(['A', 'BUTTON', 'INPUT', 'SELECT', 'TEXTAREA', 'SUMMARY']);
  const EMBED_TAGS = new Set(['IFRAME', 'EMBED', 'OBJECT']);
  const TEXT_CONTAINER_TAGS = new Set(['H1', 'H2', 'H3', 'H4', 'H5', 'H6', 'P', 'LI', 'TH', 'TD', 'DT', 'DD', 'BLOCKQUOTE', 'FIGCAPTION', 'LEGEND', 'LABEL']);
  const CONSENT_ID_RE = /(onetrust|cookie|consent|gdpr|usercentrics|didomi|cookiebot|privacy-banner)/i;
  const CONSENT_TXT_RE = /^(accept(\s+all|\s+cookies)?|allow\s+all|reject\s+all|got\s+it|dismiss|close|ok)$/i;

  const isVisible = (el) => {{
    if (!el || el.nodeType !== 1) return false;
    const s = getComputedStyle(el);
    if (s.display === 'none' || s.visibility === 'hidden' || s.visibility === 'collapse') return false;
    if (parseFloat(s.opacity || '1') <= 0.01) return false;
    const r = el.getBoundingClientRect();
    return r.width > 1 && r.height > 1;
  }};

  const normUrl = (raw) => {{
    if (!raw) return '';
    const t = String(raw).trim();
    if (!t || t.startsWith('javascript:') || t === '#') return '';
    if (t.startsWith('//')) return 'https:' + t;
    return t;
  }};

  const cssEscape = (v) => (window.CSS && CSS.escape)
    ? CSS.escape(v)
    : String(v).replace(/[^a-zA-Z0-9_-]/g, '\\$&');

  const isUnique = (sel) => {{
    try {{ return document.querySelectorAll(sel).length === 1; }} catch (_) {{ return false; }}
  }};

  const selectorFor = (el) => {{
    if (el.id) {{
      const s = '#' + cssEscape(el.id);
      if (isUnique(s)) return s;
    }}
    if (el.tagName === 'A') {{
      const rawHref = el.getAttribute('href') || '';
      if (rawHref && rawHref.length < 180 && !rawHref.includes('"')) {{
        const s = 'a[href="' + rawHref + '"]';
        if (isUnique(s)) return s;
      }}
    }}
    const parts = [];
    let cur = el;
    for (let d = 0; cur && cur.nodeType === 1 && d < 8; d++) {{
      let part = cur.tagName.toLowerCase();
      if (cur.id) {{
        const idSel = '#' + cssEscape(cur.id);
        parts.unshift(idSel);
        const joined = parts.join(' > ');
        if (isUnique(joined)) return joined;
        break;
      }}
      const p = cur.parentElement;
      if (p) {{
        const sibs = Array.from(p.children).filter(c => c.tagName === cur.tagName);
        if (sibs.length > 1) part += ':nth-of-type(' + (sibs.indexOf(cur) + 1) + ')';
      }}
      parts.unshift(part);
      const joined = parts.join(' > ');
      if (isUnique(joined)) return joined;
      cur = p;
    }}
    return parts.join(' > ');
  }};

  // Geometry-aware text extraction: avoids gluing separate adjacent inline boxes
  // while preserving touching split spans like "$" + "25" + ".00".
  const cleanText = (el) => {{
    const parts = [];
    const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT, null);
    let prevRight = null;
    let prevTop = null;
    let node;
    while ((node = walker.nextNode())) {{
      const parent = node.parentElement;
      if (!parent || SKIP_TAGS.has(parent.tagName.toUpperCase())) continue;
      const ps = getComputedStyle(parent);
      if (ps.display === 'none' || ps.visibility === 'hidden' || parseFloat(ps.opacity || '1') <= 0.01) continue;
      const txt = node.nodeValue.replace(/\s+/g, ' ');
      if (!txt.trim()) continue;
      let needSpace = false;
      try {{
        const range = document.createRange();
        range.selectNodeContents(node);
        const rect = range.getBoundingClientRect();
        if (rect.width > 0 && rect.height > 0) {{
          if (prevRight !== null && prevTop !== null) {{
            const sameLine = Math.abs(rect.top - prevTop) < Math.max(rect.height, 12) * 0.6;
            const gap = rect.left - prevRight;
            if (!sameLine || gap >= 3.5) needSpace = true;
          }}
          prevRight = rect.right;
          prevTop = rect.top;
        }}
      }} catch (_) {{
        needSpace = parts.length > 0;
      }}
      if (needSpace && parts.length > 0 && !parts[parts.length - 1].endsWith(' ') && !txt.startsWith(' ')) {{
        parts.push(' ');
      }}
      parts.push(txt);
    }}
    return parts.join('').replace(/\s+/g, ' ').trim().slice(0, MAX_BLOCK);
  }};

  const items = [];
  const absorbed = new WeakSet();
  const seenText = new Set();
  const seenAction = new Set();

  const markDescendants = (root) => {{
    for (const d of root.querySelectorAll('*')) {{
      absorbed.add(d);
    }}
  }};

  const hasInteractiveChild = (el) => {{
    return Boolean(el.querySelector('a[href], button, input, select, textarea, summary, iframe, embed, object'));
  }};

  const isInsideConsent = (el) => {{
    let cur = el;
    for (let i = 0; cur && i < 6; i++) {{
      const s = (cur.id || '') + ' ' + (typeof cur.className === 'string' ? cur.className : '');
      if (CONSENT_ID_RE.test(s)) return true;
      cur = cur.parentElement;
    }}
    return false;
  }};

  const all = deepQuerySelectorAll('*', document, 4500);
  for (const el of all) {{
    if (items.length >= 900) break;
    const tag = el.tagName.toUpperCase();
    if (SKIP_TAGS.has(tag)) continue;

    // Surface embeds even if small or lazily styled
    if (EMBED_TAGS.has(tag)) {{
      const r = el.getBoundingClientRect();
      if (r.width === 0 && r.height === 0 && !el.getAttribute('src') && !el.getAttribute('data')) continue;
      const url = normUrl(el.getAttribute('src') || el.getAttribute('data') || '');
      if (!url) continue;
      const label = (el.getAttribute('title') || el.getAttribute('aria-label') || el.getAttribute('name') || tag.toLowerCase())
        .replace(/\s+/g, ' ').trim().slice(0, 140);
      const key = 'E|' + tag + '|' + url;
      if (seenAction.has(key)) continue;
      seenAction.add(key);
      items.push({{ item_type: 'embed', tag, text: label, url, selector: selectorFor(el) }});
      continue;
    }}

    if (tag === 'CANVAS') {{
      const r = el.getBoundingClientRect();
      if (r.width >= 250 && r.height >= 150 && isVisible(el)) {{
        const label = (el.getAttribute('aria-label') || el.getAttribute('title') || 'canvas ' + Math.round(r.width) + 'x' + Math.round(r.height))
          .replace(/\s+/g, ' ').trim().slice(0, 100);
        items.push({{ item_type: 'canvas', tag, text: label, url: '', selector: selectorFor(el) }});
      }}
      continue;
    }}

    if (!isVisible(el)) continue;

    const role = String(el.getAttribute('role') || '').toLowerCase();
    const isInteractive = INTERACTIVE_TAGS.has(tag)
      || role === 'button' || role === 'tab' || role === 'menuitem' || role === 'link'
      || el.hasAttribute('aria-controls') || el.hasAttribute('aria-expanded') || el.hasAttribute('data-bs-target');

    if (isInteractive) {{
      const rawHref = tag === 'A' ? normUrl(el.getAttribute('href') || '') : '';
      let label = cleanText(el)
        || (el.getAttribute('aria-label') || el.getAttribute('title') || el.getAttribute('placeholder') || el.getAttribute('name') || '').replace(/\s+/g, ' ').trim();
      if (tag === 'INPUT') {{
        const it = String(el.getAttribute('type') || 'text').toLowerCase();
        if (it === 'hidden') continue;
        if (['submit', 'button', 'reset'].includes(it)) {{
          label = label || el.value || it;
        }} else {{
          const ph = el.getAttribute('placeholder') || '';
          label = label || ph || it;
        }}
        const key = 'I|' + tag + '|' + label + '|' + it;
        if (seenAction.has(key)) continue;
        seenAction.add(key);
        items.push({{
          item_type: ['submit', 'button'].includes(it) ? 'button' : 'input',
          tag, text: label.slice(0, 120), url: '', selector: selectorFor(el),
          input_type: it,
          is_submit: it === 'submit',
          is_overlay_dismiss: isInsideConsent(el) || CONSENT_TXT_RE.test(label)
        }});
        markDescendants(el);
        continue;
      }}
      if (tag === 'SELECT') {{
        const opts = Array.from(el.options || []).slice(0, 8).map(o => o.text.trim()).filter(Boolean).join(', ');
        label = (label ? label + ': ' : '') + (opts || 'select');
        items.push({{ item_type: 'select', tag, text: label.slice(0, 160), url: '', selector: selectorFor(el) }});
        markDescendants(el);
        continue;
      }}
      if (!label && !rawHref) continue;
      const isSubmit = tag === 'BUTTON' && String(el.getAttribute('type') || '').toLowerCase() === 'submit';
      const itemType = (tag === 'A' && rawHref) ? 'link' : 'button';
      const key = itemType + '|' + label.slice(0, 80) + '|' + rawHref;
      if (seenAction.has(key)) continue;
      seenAction.add(key);
      items.push({{
        item_type: itemType,
        tag,
        text: label.slice(0, 160),
        url: rawHref,
        selector: selectorFor(el),
        is_submit: isSubmit,
        is_overlay_dismiss: isInsideConsent(el) && CONSENT_TXT_RE.test(label)
      }});
      markDescendants(el);
      continue;
    }}

    if (absorbed.has(el)) continue;

    if (TEXT_CONTAINER_TAGS.has(tag) && !hasInteractiveChild(el)) {{
      const txt = cleanText(el);
      if (txt.length >= 2) {{
        const dedup = txt.slice(0, 120);
        if (!seenText.has(dedup)) {{
          seenText.add(dedup);
          items.push({{ item_type: 'text', tag, text: txt, url: '', selector: '' }});
        }}
        markDescendants(el);
      }}
      continue;
    }}

    // Fallback: direct text nodes inside DIV/SPAN (catches Canva/React/custom pricing layouts)
    let ownText = '';
    for (const c of el.childNodes) {{
      if (c.nodeType === 3) ownText += c.nodeValue;
    }}
    ownText = ownText.replace(/\s+/g, ' ').trim();
    if (ownText.length >= 1 && (tag === 'DIV' || tag === 'SPAN' || tag === 'SECTION' || tag === 'ARTICLE' || tag === 'MAIN')) {{
      const fullTxt = el.children.length === 0 ? cleanText(el) : ownText;
      if (fullTxt.length >= 1 && !(fullTxt.length === 1 && !/[$€£¥%0-9]/.test(fullTxt))) {{
        const dedup = fullTxt.slice(0, 120);
        if (!seenText.has(dedup)) {{
          seenText.add(dedup);
          items.push({{ item_type: 'text', tag, text: fullTxt.slice(0, MAX_BLOCK), url: '', selector: '' }});
        }}
      }}
    }}
  }}

  const sc = findDominantScroller();
  const vh = Math.max(1, window.innerHeight || document.documentElement.clientHeight || 1080);
  const sy = sc ? (sc.scrollTop || 0) : (window.scrollY || 0);
  const sh = sc
    ? Math.max(vh, sc.scrollHeight)
    : Math.max(
        vh,
        document.documentElement ? document.documentElement.scrollHeight : vh,
        document.body ? document.body.scrollHeight : vh
      );

  return {{
    url: location.href,
    title: document.title || '',
    scroll_y: sy,
    scroll_height: sh,
    viewport_height: vh,
    uses_inner_scroller: Boolean(sc),
    items
  }};
}})()"#
    )
}

/// Build the disclosure hint JS snippet for a set of candidate trigger selectors.
pub(crate) fn build_probe_disclosures_js(
    selectors: &[String],
    include_text: bool,
    max_text: usize,
) -> String {
    build_disclosure_hints_js(selectors, include_text, max_text)
}

/// Assemble raw DOM probe items + disclosure hints into a compact, sanitized [`ActionSnapshot`].
pub(crate) fn assemble_action_snapshot(
    raw: RawProbePayload,
    disclosures: Vec<RawDisclosureEntry>,
    opts: &ActionProbeOptions,
    probe_ms: f64,
) -> ActionSnapshot {
    let mut disc_by_sel: HashMap<String, RawDisclosureEntry> = HashMap::new();
    for d in disclosures {
        if d.panel_chars > 0 {
            disc_by_sel.insert(d.selector.clone(), d);
        }
    }

    let mut stripped_total = 0usize;
    let (clean_title, s_title) = sanitize_invisible_unicode(&raw.title);
    stripped_total += s_title;

    let mut actions = Vec::new();
    let mut view_lines = Vec::new();
    let mut text_lines = Vec::new();
    let mut seen_urls = HashSet::new();

    view_lines.push(format!("# title: {}", truncate_chars(&clean_title, 120)));
    view_lines.push(format!("# url: {}", compact_url_for_view(&raw.url, 180)));

    let at_bottom = raw.scroll_y + raw.viewport_height >= raw.scroll_height - 24.0;
    if raw.scroll_height > raw.viewport_height + 40.0 {
        let pct = ((raw.scroll_y + raw.viewport_height) / raw.scroll_height * 100.0)
            .clamp(0.0, 100.0)
            .round() as u32;
        view_lines.push(format!(
            "# scroll: {pct}% ({}px / {}px{})",
            raw.scroll_y.round() as i64,
            raw.scroll_height.round() as i64,
            if raw.uses_inner_scroller {
                ", inner-scroller"
            } else {
                ""
            }
        ));
    }

    for item in raw.items {
        let (clean_txt, s_txt) = sanitize_invisible_unicode(&item.text);
        stripped_total += s_txt;
        let text = clean_txt.split_whitespace().collect::<Vec<_>>().join(" ");

        if item.item_type == "text" {
            if text.is_empty() {
                continue;
            }
            let tag = item.tag.to_ascii_uppercase();
            view_lines.push(format!("[{tag}] {text}"));
            text_lines.push(text);
            continue;
        }

        if actions.len() >= opts.max_actions {
            if !text.is_empty() {
                view_lines.push(format!("[{}] {text}", item.tag.to_ascii_uppercase()));
                text_lines.push(text);
            }
            continue;
        }

        let norm_u = normalize_url(&item.url);
        let disc = if !item.selector.is_empty() {
            disc_by_sel.remove(&item.selector)
        } else {
            None
        };

        let kind = if disc.is_some() {
            ActionKind::Disclosure
        } else {
            match item.item_type.as_str() {
                "link" => ActionKind::Link,
                "embed" => {
                    if item.tag.eq_ignore_ascii_case("IFRAME") {
                        ActionKind::Iframe
                    } else {
                        ActionKind::Embed
                    }
                }
                "input" => ActionKind::Input,
                "select" => ActionKind::Select,
                "canvas" => ActionKind::Canvas,
                _ => ActionKind::Button,
            }
        };

        if matches!(
            kind,
            ActionKind::Link | ActionKind::Iframe | ActionKind::Embed
        ) && !norm_u.is_empty()
            && !seen_urls.insert(norm_u.clone())
        {
            continue;
        }

        let id = format!("a_{:03}", actions.len() + 1);
        let requires_confirm =
            requires_confirmation_action(&kind, &text, item.is_submit, item.is_overlay_dismiss);

        let (disc_kind, hidden_chars, hidden_items, hidden_text) = if let Some(d) = disc {
            let clean_panel = d.panel_text.map(|pt| {
                let (ct, st) = sanitize_invisible_unicode(&pt);
                stripped_total += st;
                truncate_chars(&ct, opts.max_disclosure_text)
            });
            (
                Some(d.kind),
                Some(d.panel_chars),
                Some(d.panel_items),
                clean_panel,
            )
        } else {
            (None, None, None, None)
        };

        let compact_u = if norm_u.is_empty() {
            String::new()
        } else {
            compact_url_for_view(&norm_u, 150)
        };

        let line = match kind {
            ActionKind::Disclosure => {
                let dk = disc_kind.as_deref().unwrap_or("panel");
                let ch = hidden_chars.unwrap_or(0);
                format!("@{id} [DSC:{dk} ~{ch}ch] {}", truncate_chars(&text, 90))
            }
            ActionKind::Iframe | ActionKind::Embed => {
                format!(
                    "@{id} [{}] {} ({compact_u})",
                    kind.short_tag(),
                    truncate_chars(&text, 80)
                )
            }
            ActionKind::Link => {
                let cflag = if requires_confirm { " [CONFIRM]" } else { "" };
                format!(
                    "@{id} [LNK]{cflag} {} ({compact_u})",
                    truncate_chars(&text, 90)
                )
            }
            ActionKind::Button => {
                let cflag = if requires_confirm { " [CONFIRM]" } else { "" };
                format!("@{id} [BTN]{cflag} {}", truncate_chars(&text, 90))
            }
            ActionKind::Input if !item.input_type.is_empty() => {
                format!(
                    "@{id} [INP:{}] {}",
                    item.input_type,
                    truncate_chars(&text, 100)
                )
            }
            _ => {
                format!(
                    "@{id} [{}] {}",
                    kind.short_tag(),
                    truncate_chars(&text, 100)
                )
            }
        };
        view_lines.push(line);

        if let Some(ref ptxt) = hidden_text {
            if !ptxt.is_empty() {
                text_lines.push(format!("[disclosure:{text}] {ptxt}"));
                view_lines.push(format!("  -> {}", truncate_chars(ptxt, 280)));
            }
        }

        actions.push(ActionItem {
            id,
            kind,
            tag: item.tag.to_ascii_uppercase(),
            label: truncate_chars(&text, 120),
            url: if norm_u.is_empty() {
                None
            } else {
                Some(norm_u)
            },
            selector_hint: if item.selector.is_empty() {
                None
            } else {
                Some(item.selector)
            },
            requires_confirmation: requires_confirm,
            disclosure_kind: disc_kind,
            hidden_panel_chars: hidden_chars,
            hidden_panel_items: hidden_items,
            hidden_panel_text: hidden_text,
        });
    }

    let joined_view = view_lines.join("\n");
    let total_view_chars = joined_view.chars().count();
    let truncated_view = total_view_chars > opts.max_view_chars;
    let view = if truncated_view {
        let head = truncate_chars(&joined_view, opts.max_view_chars);
        format!("{head}\n# ... truncated ({total_view_chars} total chars)")
    } else {
        joined_view
    };

    let text_evidence = truncate_chars(&text_lines.join("\n"), 24_000);

    ActionSnapshot {
        url: raw.url,
        title: clean_title,
        scroll_y: raw.scroll_y,
        scroll_height: raw.scroll_height,
        viewport_height: raw.viewport_height,
        uses_inner_scroller: raw.uses_inner_scroller,
        at_bottom,
        stripped_invisible_chars: stripped_total,
        truncated_view,
        probe_ms,
        view,
        actions,
        text_evidence,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compacts_tracking_params_and_normalizes_protocol_relative_urls() {
        let raw = "//cdn.example.com/fees?utm_source=ads&__hstc=123&floor=2&fbclid=xyz";
        assert_eq!(
            compact_url_for_view(raw, 200),
            "https://cdn.example.com/fees?floor=2"
        );
    }

    #[test]
    fn commit_guard_protects_destructive_and_exempts_consent() {
        assert!(requires_confirmation_action(
            &ActionKind::Button,
            "Pay Now",
            false,
            false
        ));
        assert!(requires_confirmation_action(
            &ActionKind::Button,
            "Submit",
            true,
            false
        ));
        assert!(!requires_confirmation_action(
            &ActionKind::Button,
            "Accept All",
            true,
            true
        ));
        assert!(!requires_confirmation_action(
            &ActionKind::Button,
            "Accept cookies",
            false,
            false
        ));
        assert!(!requires_confirmation_action(
            &ActionKind::Link,
            "Expected Fees",
            false,
            false
        ));
    }

    #[test]
    fn strips_invisible_unicode_and_assembles_inline_view() {
        let raw = RawProbePayload {
            url: "https://example.com/".into(),
            title: "Home\u{200B} Page".into(),
            scroll_y: 0.0,
            scroll_height: 1080.0,
            viewport_height: 1080.0,
            uses_inner_scroller: false,
            items: vec![
                RawProbeItem {
                    item_type: "text".into(),
                    tag: "H1".into(),
                    text: "Luxury\u{200D} Lofts".into(),
                    url: String::new(),
                    selector: String::new(),
                    input_type: String::new(),
                    is_submit: false,
                    is_overlay_dismiss: false,
                },
                RawProbeItem {
                    item_type: "embed".into(),
                    tag: "IFRAME".into(),
                    text: "Fee Guide".into(),
                    url: "//canva.com/embed/abc?utm_campaign=x".into(),
                    selector: "iframe:nth-of-type(1)".into(),
                    input_type: String::new(),
                    is_submit: false,
                    is_overlay_dismiss: false,
                },
                RawProbeItem {
                    item_type: "button".into(),
                    tag: "BUTTON".into(),
                    text: "Amenities".into(),
                    url: String::new(),
                    selector: "#amenities-btn".into(),
                    input_type: String::new(),
                    is_submit: false,
                    is_overlay_dismiss: false,
                },
            ],
        };
        let disc = vec![RawDisclosureEntry {
            selector: "#amenities-btn".into(),
            kind: "collapse".into(),
            panel_chars: 180,
            panel_items: 4,
            panel_text: Some("Pool, Gym, Sauna".into()),
        }];
        let snap = assemble_action_snapshot(raw, disc, &ActionProbeOptions::default(), 21.5);
        assert_eq!(snap.stripped_invisible_chars, 2);
        assert_eq!(snap.title, "Home Page");
        assert!(snap.view.contains("[H1] Luxury Lofts"));
        assert!(snap
            .view
            .contains("@a_001 [IFR] Fee Guide (https://canva.com/embed/abc)"));
        assert!(snap.view.contains("@a_002 [DSC:collapse ~180ch] Amenities"));
        assert!(snap.text_evidence.contains("Pool, Gym, Sauna"));
        assert_eq!(snap.actions.len(), 2);
        assert_eq!(snap.actions[1].kind, ActionKind::Disclosure);
    }
}
