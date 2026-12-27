use crate::visibility::{build_disclosure_hints_js, DEEP_QUERY_HELPERS_JS};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Options controlling Anthobrowse's lightweight, zero-ONNX DOM action & view probe.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActionProbeOptions {
    /// Maximum number of actionable candidates (`@a_001`..`@a_NNN`) to emit.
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
    /// Omit known ad, analytics, captcha, chat-widget, and background-video `<iframe>` URLs.
    #[serde(default = "default_true")]
    pub filter_junk_embeds: bool,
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
            filter_junk_embeds: true,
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
    SelectOption,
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
            Self::SelectOption => "OPT",
            Self::Input => "INP",
            Self::Select => "SEL",
            Self::Canvas => "CVS",
        }
    }
}

/// A single actionable DOM element with a stable per-snapshot handle (`@a_001`..).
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
    /// Option value to apply when `kind == ActionKind::SelectOption`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub select_value: Option<String>,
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

/// Zero-LLM deterministic signals extracted from visible page text and links.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedSignals {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub currency_amounts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub percentages: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub promo_snippets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pdf_urls: Vec<String>,
}

impl ExtractedSignals {
    pub fn is_empty(&self) -> bool {
        self.currency_amounts.is_empty()
            && self.percentages.is_empty()
            && self.promo_snippets.is_empty()
            && self.pdf_urls.is_empty()
    }
}

/// Lightweight single-pass snapshot combining compact visible text, actionable targets,
/// embeds, and collapsed DOM disclosure hints — with zero ONNX or pixel-painting overhead.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActionSnapshot {
    pub url: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub content_type: String,
    pub scroll_y: f64,
    pub scroll_height: f64,
    pub viewport_height: f64,
    pub uses_inner_scroller: bool,
    pub at_bottom: bool,
    pub visible_text_chars: usize,
    pub unlabeled_promo_images: usize,
    pub canvas_count: usize,
    pub stripped_invisible_chars: usize,
    #[serde(default)]
    pub redacted_hidden_elements: usize,
    pub truncated_view: bool,
    pub probe_ms: f64,
    /// Compact deduplicated view referencing actionable elements inline (`@a_001`, ...).
    pub view: String,
    pub actions: Vec<ActionItem>,
    /// Extracted visible text (excluding navigation action IDs) suitable as prose audit evidence.
    pub text_evidence: String,
    /// Fast deterministic currency/percentage/promo/PDF signals spotted on this snapshot.
    #[serde(default)]
    pub signals: ExtractedSignals,
}

impl ActionSnapshot {
    /// True when the DOM likely hides visual-only content (large `<canvas>`, sparse text, or
    /// large banner images missing descriptive `alt` text) where a 1-frame low-res screenshot helps.
    pub fn has_visual_blindspot(&self) -> bool {
        self.canvas_count > 0 || self.visible_text_chars < 220 || self.unlabeled_promo_images > 0
    }

    /// True when the document itself is a native PDF response (`document.contentType == "application/pdf"`).
    pub fn is_pdf_document(&self) -> bool {
        self.content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .eq_ignore_ascii_case("application/pdf")
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct RawProbePayload {
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub content_type: String,
    #[serde(default)]
    pub scroll_y: f64,
    #[serde(default)]
    pub scroll_height: f64,
    #[serde(default)]
    pub viewport_height: f64,
    #[serde(default)]
    pub uses_inner_scroller: bool,
    #[serde(default)]
    pub unlabeled_promo_images: usize,
    #[serde(default)]
    pub redacted_hidden_elements: usize,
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
    pub select_value: String,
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

/// Detect known non-content ad, analytics, captcha, chat-widget, and background-video embed URLs.
pub fn is_junk_embed_url(raw_url: &str) -> bool {
    let lower = raw_url.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "about:blank" || lower.starts_with("javascript:") {
        return true;
    }
    const JUNK_SUBSTRINGS: &[&str] = &[
        "googletagmanager.com",
        "googlesyndication.com",
        "doubleclick.net",
        "google-analytics.com",
        "google.com/recaptcha",
        "gstatic.com/recaptcha",
        "recaptcha.net",
        "hcaptcha.com",
        "challenges.cloudflare.com",
        "connect.facebook.net",
        "facebook.com/tr",
        "facebook.com/plugins",
        "bat.bing.com",
        "hotjar.com",
        "clarity.ms",
        "intercom.io",
        "intercomcdn.com",
        "js.driftt.com",
        "drift.com",
        "crisp.chat",
        "tawk.to",
        "zdassets.com",
        "zendesk.com",
        "livechatinc.com",
        "webchat.omni.cafe",
        "birdeye.com",
        "podium.com",
        "knockrentals.com/doorway",
        "hy.ly",
        "betterbot.com",
        " EliseAI",
        "meetelise.com",
        "stripe.com/v3",
        "js.stripe.com",
    ];
    if JUNK_SUBSTRINGS
        .iter()
        .any(|pat| lower.contains(&pat.trim().to_ascii_lowercase()))
    {
        return true;
    }
    // Background hero loop videos (`autoplay=1` with `controls=0` or `background=1`) hold no data.
    if (lower.contains("youtube.com/embed")
        || lower.contains("youtube-nocookie.com/embed")
        || lower.contains("player.vimeo.com"))
        && (lower.contains("background=1")
            || (lower.contains("autoplay=1") && lower.contains("controls=0")))
    {
        return true;
    }
    false
}

/// True when a URL points to a PDF document (`.pdf` path extension or common PDF query param).
pub fn is_pdf_url(raw_url: &str) -> bool {
    let lower = raw_url.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    let without_frag = lower.split('#').next().unwrap_or(&lower);
    let (path, query) = match without_frag.split_once('?') {
        Some((p, q)) => (p, q),
        None => (without_frag, ""),
    };
    path.ends_with(".pdf")
        || query.contains(".pdf")
        || query.contains("format=pdf")
        || query.contains("mime=application/pdf")
}

/// Extract fast, zero-LLM currency (`$`, `€`, `£`), percentage, commercial/promo, and PDF signals from text.
pub fn extract_deterministic_signals(text: &str, urls: &[String]) -> ExtractedSignals {
    let mut signals = ExtractedSignals::default();
    let mut seen_curr = HashSet::new();
    let mut seen_pct = HashSet::new();
    let mut seen_promo = HashSet::new();
    let mut seen_pdf = HashSet::new();

    for u in urls {
        if is_pdf_url(u) && seen_pdf.insert(u.clone()) && signals.pdf_urls.len() < 20 {
            signals.pdf_urls.push(u.clone());
        }
    }

    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        let cur_ch = text[i..].chars().next().unwrap_or('\0');
        let sym_len = cur_ch.len_utf8();
        if matches!(cur_ch, '$' | '€' | '£')
            && i + sym_len < len
            && bytes[i + sym_len].is_ascii_digit()
        {
            let start = i;
            i += sym_len;
            while i < len && (bytes[i].is_ascii_digit() || bytes[i] == b',' || bytes[i] == b'.') {
                i += 1;
            }
            // Optional range suffix: ` - $1,500.00` / ` - £19.99`
            let mut end = i;
            let mut j = i;
            while j < len && bytes[j] == b' ' {
                j += 1;
            }
            if j < len && bytes[j] == b'-' {
                j += 1;
                while j < len && bytes[j] == b' ' {
                    j += 1;
                }
                if j < len {
                    let next_ch = text[j..].chars().next().unwrap_or('\0');
                    if matches!(next_ch, '$' | '€' | '£') {
                        j += next_ch.len_utf8();
                    }
                }
                let num_start = j;
                while j < len && (bytes[j].is_ascii_digit() || bytes[j] == b',' || bytes[j] == b'.')
                {
                    j += 1;
                }
                if j > num_start {
                    end = j;
                    i = j;
                }
            }
            let token = text[start..end].trim_end_matches(['.', ',']);
            if token.chars().count() >= 2
                && seen_curr.insert(token.to_string())
                && signals.currency_amounts.len() < 60
            {
                signals.currency_amounts.push(token.to_string());
            }
            continue;
        }

        if bytes[i].is_ascii_digit() {
            let start = i;
            let mut has_dot = false;
            while i < len && (bytes[i].is_ascii_digit() || (!has_dot && bytes[i] == b'.')) {
                if bytes[i] == b'.' {
                    has_dot = true;
                }
                i += 1;
            }
            if i < len && bytes[i] == b'%' && i > start && (i - start) <= 6 {
                let pct = &text[start..=i];
                if seen_pct.insert(pct.to_string()) && signals.percentages.len() < 30 {
                    signals.percentages.push(pct.to_string());
                }
                i += 1;
                continue;
            }
            continue;
        }
        i += sym_len.max(1);
    }

    const PROMO_TERMS: &[&str] = &[
        // Universal SaaS / commerce / finance / public fee & offer cues
        "free trial",
        "free tier",
        "free plan",
        "free shipping",
        "money-back",
        "% off",
        "discount",
        "billed annually",
        "annual billing",
        "per month",
        "/month",
        "/mo",
        "per year",
        "/year",
        "/yr",
        "starting at",
        "service fee",
        "processing fee",
        "tuition",
        "limited time offer",
        "special offer",
        "gift card",
        "waived",
        // Real estate / hospitality cues
        "week free",
        "weeks free",
        "month free",
        "months free",
        "free rent",
        "move-in special",
        "move in special",
        "look & lease",
        "look and lease",
        "concession",
        "off first",
        "off move-in",
    ];
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.len() < 6 || trimmed.starts_with("# ") {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if PROMO_TERMS.iter().any(|t| lower.contains(t)) {
            let snippet = truncate_chars(trimmed, 180);
            if seen_promo.insert(snippet.clone()) && signals.promo_snippets.len() < 15 {
                signals.promo_snippets.push(snippet);
            }
        }
    }

    signals
}

/// Strip invisible, bidi-spoofing, and Unicode Tags (`U+E0000..U+E007F`) characters commonly used
/// for ASCII-smuggling indirect prompt injection on untrusted webpages.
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
                | '\u{E0000}'..='\u{E007F}'
        );
        if is_bad {
            stripped += 1;
        } else {
            out.push(ch);
        }
    }
    (out, stripped)
}

fn is_tracking_query_key(key: &str) -> bool {
    key.starts_with("utm_")
        || key.starts_with("__hs")
        || matches!(
            key,
            "fbclid"
                | "gclid"
                | "msclkid"
                | "mc_cid"
                | "mc_eid"
                | "_gl"
                | "_ga"
                | "mkt_tok"
                | "igshid"
                | "yclid"
        )
}

/// Canonicalize a URL for deduplicating visited pages and frontier entries:
/// - normalizes protocol-relative `//...` to `https://...`
/// - strips tracking query parameters (`utm_*`, `__hs*`, `fbclid`, `gclid`, etc.)
/// - strips non-route `#anchor` fragments while preserving SPA hash routes (`#/pricing`, `#!/plans`)
/// - normalizes bare origin URLs (`https://example.com` -> `https://example.com/`)
pub fn canonicalize_visit_url(raw: &str) -> String {
    let trimmed = normalize_url(raw);
    if trimmed.is_empty() {
        return String::new();
    }
    let (before_frag, frag_opt) = match trimmed.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (trimmed.as_str(), None),
    };
    let kept_frag = frag_opt
        .filter(|f| (f.starts_with('/') && f.len() > 1) || (f.starts_with("!/") && f.len() > 2));

    let (raw_base, query_opt) = match before_frag.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (before_frag, None),
    };
    let base = if let Some((scheme, rest)) = raw_base.split_once("://") {
        if !rest.is_empty() && !rest.contains('/') {
            format!("{scheme}://{rest}/")
        } else {
            raw_base.to_string()
        }
    } else {
        raw_base.to_string()
    };

    let mut out = match query_opt {
        Some(query) => {
            let kept: Vec<&str> = query
                .split('&')
                .filter(|pair| {
                    let key = pair.split('=').next().unwrap_or("").to_ascii_lowercase();
                    !key.is_empty() && !is_tracking_query_key(&key)
                })
                .collect();
            if kept.is_empty() {
                base
            } else {
                format!("{base}?{}", kept.join("&"))
            }
        }
        None => base,
    };
    if let Some(f) = kept_frag {
        out.push('#');
        out.push_str(f);
    }
    out
}

/// Remove tracking query params and shorten long URLs while preserving path and meaningful params.
pub fn compact_url_for_view(raw: &str, max_chars: usize) -> String {
    let cleaned = canonicalize_visit_url(raw);
    if cleaned.is_empty() {
        return String::new();
    }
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
        "deactivate",
        "unsubscribe",
        "terminate",
        "revoke",
        "cancel subscription",
        "pay now",
        "buy now",
        "place order",
        "complete purchase",
        "confirm payment",
        "wire transfer",
        "transfer funds",
        "start paid",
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
            "submit" | "send" | "confirm" | "pay" | "buy" | "order"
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
/// stay whole), interactive controls, selectable `<select>` dropdown options, non-DOM embeds
/// (`<iframe>`, `<embed>`, `<object>`, large `<canvas>`), unlabeled promo banner counts,
/// Shadow DOM hosts, and unique CSS selectors, while filtering CSS-hidden indirect prompt injection.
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
  let redactedHiddenElements = 0;

  const parseRgba = (str) => {{
    if (!str) return null;
    const m = str.match(/rgba?\(\s*([\d.]+)[,\s]+([\d.]+)[,\s]+([\d.]+)(?:[,/\s]+([\d.]+))?\s*\)/i);
    if (!m) return null;
    return [parseFloat(m[1]), parseFloat(m[2]), parseFloat(m[3]), m[4] !== undefined ? parseFloat(m[4]) : 1];
  }};

  const isCssPromptInjectionHidden = (el, s, r) => {{
    const fs = parseFloat(s.fontSize);
    if (!Number.isNaN(fs) && fs < 2) return true;
    if (r.right < -2000 || r.bottom < -2000 || r.left > 25000) return true;
    if (s.clip === 'rect(0px, 0px, 0px, 0px)') return true;
    const cp = String(s.clipPath || '');
    if (cp && (cp.includes('inset(100%') || cp.includes('inset(50%') || cp.startsWith('circle(0px'))) return true;
    const ov = (s.overflow || '') + ' ' + (s.overflowX || '') + ' ' + (s.overflowY || '');
    if ((r.width <= 2 || r.height <= 2) && /(hidden|clip)/.test(ov)) return true;
    const bgClip = String(s.webkitBackgroundClip || s.backgroundClip || '');
    if (bgClip !== 'text') {{
      const fg = parseRgba(s.color);
      if (fg && fg[3] <= 0.02) return true;
      const bg = parseRgba(s.backgroundColor);
      if (fg && bg && bg[3] >= 0.5 && (Math.abs(fg[0] - bg[0]) + Math.abs(fg[1] - bg[1]) + Math.abs(fg[2] - bg[2])) <= 6) {{
        return true;
      }}
    }}
    return false;
  }};

  const isVisible = (el) => {{
    if (!el || el.nodeType !== 1) return false;
    const s = getComputedStyle(el);
    if (s.display === 'none' || s.visibility === 'hidden' || s.visibility === 'collapse') return false;
    if (parseFloat(s.opacity || '1') <= 0.01) return false;
    const r = el.getBoundingClientRect();
    if (isCssPromptInjectionHidden(el, s, r)) {{
      if ((el.textContent || '').trim().length >= 4) redactedHiddenElements += 1;
      return false;
    }}
    return r.width > 1 && r.height > 1;
  }};

  const normUrl = (raw) => {{
    if (!raw) return '';
    const t = String(raw).trim();
    if (!t || t === '#' || /^(javascript:|mailto:|tel:|sms:|data:|blob:|vbscript:|about:)/i.test(t)) return '';
    try {{
      const resolved = new URL(t, location.href).href;
      if (!/^https?:\/\//i.test(resolved)) return '';
      return resolved;
    }} catch (_) {{
      return t.startsWith('//') ? ('https:' + t) : '';
    }}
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
      if (isCssPromptInjectionHidden(parent, ps, parent.getBoundingClientRect())) {{
        if (txt.trim().length >= 4) redactedHiddenElements += 1;
        continue;
      }}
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
  let unlabeledPromoImages = 0;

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

    if (tag === 'IMG') {{
      if (isVisible(el)) {{
        const r = el.getBoundingClientRect();
        const alt = (el.getAttribute('alt') || el.getAttribute('aria-label') || el.getAttribute('title') || '').replace(/\s+/g, ' ').trim();
        if (r.width >= 240 && r.height >= 80 && alt.length < 4) {{
          unlabeledPromoImages += 1;
        }} else if (alt.length >= 6 && r.width >= 120 && r.height >= 40 && !absorbed.has(el)) {{
          const dedup = 'ALT|' + alt.slice(0, 120);
          if (!seenText.has(dedup)) {{
            seenText.add(dedup);
            items.push({{ item_type: 'text', tag: 'IMG', text: alt.slice(0, 220), url: '', selector: '' }});
          }}
        }}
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
        const selCss = selectorFor(el);
        const selName = (el.getAttribute('aria-label') || el.getAttribute('name') || el.id || 'Select').replace(/\s+/g, ' ').trim().slice(0, 50);
        const rawOpts = Array.from(el.options || []).filter(o => !o.disabled && String(o.value || o.text || '').trim() !== '');
        if (rawOpts.length > 0 && rawOpts.length <= 60) {{
          for (const o of rawOpts) {{
            const oText = (o.text || o.value || '').replace(/\s+/g, ' ').trim();
            if (!oText || /^(select|choose|--)/i.test(oText)) continue;
            if (o.selected) {{
              items.push({{ item_type: 'text', tag: 'SELECT', text: selName + ' (selected): ' + oText, url: '', selector: '' }});
              continue;
            }}
            const optKey = 'SO|' + selCss + '|' + o.value;
            if (seenAction.has(optKey)) continue;
            seenAction.add(optKey);
            items.push({{
              item_type: 'select_option',
              tag: 'OPTION',
              text: (selName + ' -> ' + oText).slice(0, 140),
              url: '',
              selector: selCss,
              select_value: String(o.value)
            }});
          }}
        }} else {{
          const opts = rawOpts.slice(0, 8).map(o => o.text.trim()).filter(Boolean).join(', ');
          label = (selName ? selName + ': ' : '') + (opts || 'select');
          items.push({{ item_type: 'select', tag, text: label.slice(0, 160), url: '', selector: selCss }});
        }}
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
  const hasPdfViewerEmbed = Boolean(document.querySelector('embed[type="application/pdf"]'));
  const docContentType = hasPdfViewerEmbed ? 'application/pdf' : String(document.contentType || '');

  return {{
    url: location.href,
    title: document.title || '',
    content_type: docContentType,
    scroll_y: sy,
    scroll_height: sh,
    viewport_height: vh,
    uses_inner_scroller: Boolean(sc),
    unlabeled_promo_images: unlabeledPromoImages,
    redacted_hidden_elements: redactedHiddenElements,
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
    let mut all_urls = Vec::new();
    let mut seen_urls = HashSet::new();
    let mut visible_text_chars = 0usize;
    let mut canvas_count = 0usize;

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
            visible_text_chars += text.chars().count();
            let tag = item.tag.to_ascii_uppercase();
            view_lines.push(format!("[{tag}] {text}"));
            text_lines.push(text);
            continue;
        }

        if item.item_type == "canvas" {
            canvas_count += 1;
        }

        let norm_u = normalize_url(&item.url);
        if item.item_type == "embed" && opts.filter_junk_embeds && is_junk_embed_url(&norm_u) {
            continue;
        }

        if actions.len() >= opts.max_actions {
            if !text.is_empty() {
                visible_text_chars += text.chars().count();
                view_lines.push(format!("[{}] {text}", item.tag.to_ascii_uppercase()));
                text_lines.push(text);
            }
            continue;
        }

        let disc = if !item.selector.is_empty() && item.item_type != "select_option" {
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
                "select_option" => ActionKind::SelectOption,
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
            && !seen_urls.insert(canonicalize_visit_url(&norm_u))
        {
            continue;
        }
        if !norm_u.is_empty() {
            all_urls.push(norm_u.clone());
        }
        visible_text_chars += text.chars().count();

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
                let pdf_flag = if is_pdf_url(&norm_u) { " [PDF]" } else { "" };
                format!(
                    "@{id} [LNK]{pdf_flag}{cflag} {} ({compact_u})",
                    truncate_chars(&text, 90)
                )
            }
            ActionKind::Button => {
                let cflag = if requires_confirm { " [CONFIRM]" } else { "" };
                format!("@{id} [BTN]{cflag} {}", truncate_chars(&text, 90))
            }
            ActionKind::SelectOption => {
                format!("@{id} [OPT] {}", truncate_chars(&text, 100))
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
            select_value: if item.select_value.is_empty() {
                None
            } else {
                Some(item.select_value)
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
    let signals = extract_deterministic_signals(&view, &all_urls);

    ActionSnapshot {
        url: raw.url,
        title: clean_title,
        content_type: raw.content_type,
        scroll_y: raw.scroll_y,
        scroll_height: raw.scroll_height,
        viewport_height: raw.viewport_height,
        uses_inner_scroller: raw.uses_inner_scroller,
        at_bottom,
        visible_text_chars,
        unlabeled_promo_images: raw.unlabeled_promo_images,
        canvas_count,
        stripped_invisible_chars: stripped_total,
        redacted_hidden_elements: raw.redacted_hidden_elements,
        truncated_view,
        probe_ms,
        view,
        actions,
        text_evidence,
        signals,
    }
}

/// Merge multiple band views from a virtualized or long scroll sweep while preserving line order
/// and eliminating duplicate sticky headers/repeated rows.
pub fn merge_scrolled_views(band_views: &[String], max_chars: usize) -> String {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for (idx, bv) in band_views.iter().enumerate() {
        for line in bv.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if idx > 0
                && (trimmed.starts_with("# title:")
                    || trimmed.starts_with("# url:")
                    || trimmed.starts_with("# scroll:"))
            {
                continue;
            }
            // Deduplicate ignoring `@a_NNN ` handle prefix so shifted handles across scroll bands don't repeat.
            let key = if let Some(rest) = trimmed.strip_prefix("@a_") {
                rest.split_once(' ')
                    .map(|(_, tail)| tail)
                    .unwrap_or(trimmed)
            } else {
                trimmed
            };
            if seen.insert(key.to_string()) {
                out.push(trimmed.to_string());
            }
        }
    }
    truncate_chars(&out.join("\n"), max_chars)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compacts_tracking_params_and_canonicalizes_urls() {
        let raw = "//cdn.example.com/fees?utm_source=ads&__hstc=123&floor=2&fbclid=xyz#section-2";
        assert_eq!(
            compact_url_for_view(raw, 200),
            "https://cdn.example.com/fees?floor=2"
        );
        // Bare origin trailing slash normalization & hash-route preservation
        assert_eq!(
            canonicalize_visit_url("https://example.com#"),
            "https://example.com/"
        );
        assert_eq!(
            canonicalize_visit_url("https://example.com/app?gclid=123#/pricing"),
            "https://example.com/app#/pricing"
        );
    }

    #[test]
    fn filters_junk_embeds_and_detects_pdfs() {
        assert!(is_junk_embed_url(
            "https://webchat.omni.cafe/app/?property=123"
        ));
        assert!(is_junk_embed_url(
            "https://www.googletagmanager.com/ns.html?id=GTM-123"
        ));
        assert!(is_junk_embed_url(
            "https://www.youtube.com/embed/xyz?autoplay=1&controls=0&loop=1"
        ));
        assert!(!is_junk_embed_url(
            "https://www.canva.com/design/DAHCJwCH0a8/view?embed"
        ));
        assert!(!is_junk_embed_url("https://sightmap.com/embed/5evedx0qwqo"));

        assert!(is_pdf_url("https://example.com/docs/fee-schedule.PDF?v=2"));
        assert!(is_pdf_url("https://example.com/download?format=pdf&id=9"));
        assert!(!is_pdf_url("https://example.com/expected-fees"));
    }

    #[test]
    fn extracts_multi_currency_percent_universal_promo_and_pdf_signals() {
        let text = "[H2] Pro Plan: $29.00/mo billed annually (14-day free trial)\n[P] Book price £51.77, EU tier €20.00 - €39.00, processing fee waived, 20% off.";
        let urls = vec![
            "https://example.com/pricing-guide.pdf".to_string(),
            "https://example.com/about".to_string(),
        ];
        let sig = extract_deterministic_signals(text, &urls);
        assert_eq!(
            sig.currency_amounts,
            vec!["$29.00", "£51.77", "€20.00 - €39.00"]
        );
        assert_eq!(sig.percentages, vec!["20%"]);
        assert_eq!(sig.pdf_urls, vec!["https://example.com/pricing-guide.pdf"]);
        assert_eq!(sig.promo_snippets.len(), 2);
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
            "Unsubscribe",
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
    fn strips_invisible_unicode_and_tags_filters_junk_iframes_and_emits_select_options() {
        let raw = RawProbePayload {
            url: "https://example.com/".into(),
            title: "Home\u{200B}\u{E0041} Page".into(),
            content_type: "text/html".into(),
            scroll_y: 0.0,
            scroll_height: 1080.0,
            viewport_height: 1080.0,
            uses_inner_scroller: false,
            unlabeled_promo_images: 1,
            redacted_hidden_elements: 2,
            items: vec![
                RawProbeItem {
                    item_type: "text".into(),
                    tag: "H1".into(),
                    text: "Cloud\u{200D} Platform".into(),
                    url: String::new(),
                    selector: String::new(),
                    select_value: String::new(),
                    input_type: String::new(),
                    is_submit: false,
                    is_overlay_dismiss: false,
                },
                RawProbeItem {
                    item_type: "embed".into(),
                    tag: "IFRAME".into(),
                    text: "RCC Webchat".into(),
                    url: "//webchat.omni.cafe/app/?property=99".into(),
                    selector: "iframe#chat".into(),
                    select_value: String::new(),
                    input_type: String::new(),
                    is_submit: false,
                    is_overlay_dismiss: false,
                },
                RawProbeItem {
                    item_type: "embed".into(),
                    tag: "IFRAME".into(),
                    text: "Pricing Calculator".into(),
                    url: "//canva.com/embed/abc?utm_campaign=x".into(),
                    selector: "iframe:nth-of-type(2)".into(),
                    select_value: String::new(),
                    input_type: String::new(),
                    is_submit: false,
                    is_overlay_dismiss: false,
                },
                RawProbeItem {
                    item_type: "select_option".into(),
                    tag: "OPTION".into(),
                    text: "Billing Cycle -> Annual".into(),
                    url: String::new(),
                    selector: "#billing-cycle".into(),
                    select_value: "annual".into(),
                    input_type: String::new(),
                    is_submit: false,
                    is_overlay_dismiss: false,
                },
                RawProbeItem {
                    item_type: "button".into(),
                    tag: "BUTTON".into(),
                    text: "Plan Limits".into(),
                    url: String::new(),
                    selector: "#limits-btn".into(),
                    select_value: String::new(),
                    input_type: String::new(),
                    is_submit: false,
                    is_overlay_dismiss: false,
                },
            ],
        };
        let disc = vec![RawDisclosureEntry {
            selector: "#limits-btn".into(),
            kind: "collapse".into(),
            panel_chars: 180,
            panel_items: 4,
            panel_text: Some("100k requests/mo, 99.9% SLA".into()),
        }];
        let snap = assemble_action_snapshot(raw, disc, &ActionProbeOptions::default(), 21.5);
        assert_eq!(snap.stripped_invisible_chars, 3);
        assert_eq!(snap.redacted_hidden_elements, 2);
        assert_eq!(snap.title, "Home Page");
        assert!(!snap.is_pdf_document());
        assert!(snap.has_visual_blindspot());
        assert!(!snap.view.contains("webchat.omni.cafe"));
        assert!(snap
            .view
            .contains("@a_001 [IFR] Pricing Calculator (https://canva.com/embed/abc)"));
        assert!(snap.view.contains("@a_002 [OPT] Billing Cycle -> Annual"));
        assert!(snap
            .view
            .contains("@a_003 [DSC:collapse ~180ch] Plan Limits"));
        assert_eq!(snap.actions.len(), 3);
        assert_eq!(snap.actions[1].select_value.as_deref(), Some("annual"));
    }

    #[test]
    fn merges_scrolled_views_without_duplicate_rows_or_shifted_handles() {
        let b1 =
            "# title: Plans\n# url: https://example.com\n@a_001 [BTN] Tier Pro $49\n[DIV] Row A"
                .to_string();
        let b2 = "# title: Plans\n# url: https://example.com\n@a_005 [BTN] Tier Pro $49\n@a_006 [BTN] Tier Enterprise $199\n[DIV] Row B".to_string();
        let merged = merge_scrolled_views(&[b1, b2], 10_000);
        assert_eq!(merged.matches("Tier Pro $49").count(), 1);
        assert!(merged.contains("Tier Enterprise $199"));
        assert!(merged.contains("[DIV] Row B"));
    }
}
