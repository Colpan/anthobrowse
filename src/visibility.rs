use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisibilityState {
    Visible,
    VisibleIfOverlayClosed,
    Occluded,
    Hidden,
    Missing,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BoundingRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ElementVisibility {
    pub selector: String,
    pub state: VisibilityState,
    pub reason: String,
    pub rect: Option<BoundingRect>,
    #[serde(default)]
    pub overlays: Vec<String>,
    pub text_preview: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VisibleTextBlock {
    pub tag: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
    pub rect: BoundingRect,
    pub under_overlay: bool,
    /// Set when this text block was extracted from a cross-origin `<iframe>` via CDP multi-frame
    /// inspection (e.g. embedded SightMap, RentCafe, or booking widgets).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_url: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VisibleLink {
    pub text: String,
    pub href: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VisibleOverlaySection {
    pub kind: String,
    pub selector_hint: String,
    pub rect: BoundingRect,
    pub text: String,
    #[serde(default)]
    pub links: Vec<VisibleLink>,
    /// Prominent visible image URLs (`<img>` or CSS `background-image`, >= 100x40px) inside this overlay.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_urls: Vec<String>,
    /// True when this overlay contains a prominent visible image with little or no text (e.g. an image-only promo banner/drawer).
    #[serde(default)]
    pub image_only: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VisibleExtractionStats {
    pub total_dom_elements: u64,
    pub hidden_elements_skipped: u64,
    pub occluded_elements_skipped: u64,
    pub main_blocks_count: usize,
    pub overlays_count: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VisiblePageExtraction {
    pub main_blocks: Vec<VisibleTextBlock>,
    pub overlays: Vec<VisibleOverlaySection>,
    pub stats: VisibleExtractionStats,
}

impl VisiblePageExtraction {
    /// True when at least one active overlay contains a prominent visible image with little or no text.
    pub fn has_image_only_overlay(&self) -> bool {
        self.overlays.iter().any(|ov| ov.image_only)
    }

    /// Renders visibility-filtered `main_blocks` and `overlays` into clean, token-efficient
    /// Markdown (headings, lists, links, blockquotes, code blocks, cross-origin iframe sections,
    /// and active overlay banners) with zero extra browser roundtrips.
    pub fn to_markdown(&self, title: Option<&str>, url: Option<&str>) -> String {
        render_visible_markdown(self, title, url)
    }
}

/// Converts a [`VisiblePageExtraction`] into clean, token-efficient Markdown for LLM/agent/MCP use.
pub fn render_visible_markdown(
    vp: &VisiblePageExtraction,
    title: Option<&str>,
    url: Option<&str>,
) -> String {
    let mut out = String::with_capacity(vp.main_blocks.len() * 48 + 256);
    let emitted_title = title.map(str::trim).filter(|s| !s.is_empty());
    if let Some(t) = emitted_title {
        out.push_str("# ");
        out.push_str(t);
        out.push('\n');
    }
    if let Some(u) = url.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str("Source: ");
        out.push_str(u);
        out.push_str("\n\n");
    } else if !out.is_empty() {
        out.push('\n');
    }

    let mut current_frame: Option<&str> = None;
    let mut prev_line = String::new();
    let mut first_block = true;

    for b in &vp.main_blocks {
        let raw = b.text.trim();
        if raw.is_empty() {
            continue;
        }
        let tag = b.tag.trim().to_ascii_lowercase();
        if first_block {
            first_block = false;
            if tag == "h1" && emitted_title.is_some_and(|t| t.eq_ignore_ascii_case(raw)) {
                continue;
            }
        }
        let frame = b
            .frame_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if frame != current_frame {
            current_frame = frame;
            if let Some(furl) = frame {
                if !out.ends_with("\n\n") && !out.is_empty() {
                    out.push('\n');
                }
                out.push_str("### Embedded Frame (");
                out.push_str(furl);
                out.push_str(")\n\n");
            }
        }

        let text = if let Some(href) = b.href.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if raw.contains("](") {
                raw.to_string()
            } else {
                format!("[{raw}]({href})")
            }
        } else {
            raw.to_string()
        };

        let formatted = match tag.as_str() {
            "h1" => format!("# {text}\n"),
            "h2" => format!("## {text}\n"),
            "h3" => format!("### {text}\n"),
            "h4" | "h5" | "h6" => format!("#### {text}\n"),
            "li" => format!("- {text}"),
            "blockquote" => format!("> {text}"),
            "pre" => format!("```\n{raw}\n```"),
            "code" => format!("`{raw}`"),
            "tr" => format!("| {text} |"),
            _ => text,
        };

        if formatted == prev_line {
            continue;
        }
        prev_line = formatted.clone();

        out.push_str(&formatted);
        if tag == "li" || tag == "tr" {
            out.push('\n');
        } else if !formatted.ends_with('\n') {
            out.push_str("\n\n");
        } else {
            out.push('\n');
        }
    }

    if !vp.overlays.is_empty() {
        if !out.ends_with("\n\n") && !out.is_empty() {
            out.push('\n');
        }
        out.push_str("## Overlays & Popups\n\n");
        for ov in &vp.overlays {
            let txt = ov.text.trim();
            if txt.is_empty() && ov.links.is_empty() && ov.image_urls.is_empty() {
                continue;
            }
            out.push_str("- **[");
            out.push_str(if ov.kind.is_empty() {
                "overlay"
            } else {
                &ov.kind
            });
            out.push_str("]** ");
            if !txt.is_empty() {
                out.push_str(txt);
            }
            if ov.image_only {
                if !txt.is_empty() {
                    out.push(' ');
                }
                out.push_str("[image-only overlay]");
            }
            for img in ov.image_urls.iter().take(4) {
                let iu = img.trim();
                if !iu.is_empty() {
                    out.push_str(&format!(" ![]({iu})"));
                }
            }
            for lk in &ov.links {
                let lt = lk.text.trim();
                let lh = lk.href.trim();
                if !lt.is_empty() && !lh.is_empty() {
                    out.push_str(&format!(" [{lt}]({lh})"));
                }
            }
            out.push('\n');
        }
    }

    out.trim_end().to_string()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VisibleExtractOptions {
    #[serde(default = "default_true")]
    pub include_under_overlay: bool,
    #[serde(default = "default_max_blocks")]
    pub max_blocks: usize,
    /// Traverse non-junk cross-origin `<iframe>` documents via CDP multi-frame evaluation
    /// (default `true`) so embedded floorplan/pricing widgets (e.g. SightMap, RentCafe) are
    /// extracted in a single crawl.
    #[serde(default = "default_true")]
    pub include_cross_origin_iframes: bool,
    /// Opt-in boilerplate filter: skip text inside `<nav>`, `<footer>`, `<aside>`, and
    /// `[role="navigation"|"contentinfo"|"complementary"]` containers (unless nested inside
    /// `<main>`, `<article>`, or `[role="main"]`). Active overlays/modals are always preserved.
    #[serde(default)]
    pub main_content_only: bool,
}

fn default_true() -> bool {
    true
}
fn default_max_blocks() -> usize {
    500
}

impl Default for VisibleExtractOptions {
    fn default() -> Self {
        Self {
            include_under_overlay: true,
            max_blocks: 500,
            include_cross_origin_iframes: true,
            main_content_only: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HtmlExtractOptions {
    /// Return full page DOM HTML (with optional Shadow DOM & same-origin iframe expansion).
    #[serde(default = "default_true")]
    pub include_html: bool,
    /// Return pruned visible-only structural HTML.
    #[serde(default)]
    pub include_visible_html: bool,
    /// Expand open `shadowRoot` trees as `<template shadowrootmode="open">...</template>`.
    #[serde(default = "default_true")]
    pub include_shadow_dom: bool,
    /// Inline accessible same-origin `<iframe>` documents inside `<template data-anthobrowse-frame="same-origin">`.
    #[serde(default = "default_true")]
    pub include_iframes: bool,
    /// Omit transient fixed/sticky cookie banners & modals from `visible_html` (default `false` so
    /// concession popovers and visible dialogs stay in `visible_html`, matching `visible_page`).
    #[serde(default)]
    pub strip_overlays_from_visible_html: bool,
    /// Keep visible content covered underneath transient overlays in `visible_html`.
    #[serde(default = "default_true")]
    pub include_under_overlay: bool,
    /// In `visible_html`, keep only structural/semantic attributes (`id`, `class`, `href`, `src`, `alt`, etc.).
    #[serde(default)]
    pub compact_attributes: bool,
}

impl Default for HtmlExtractOptions {
    fn default() -> Self {
        Self {
            include_html: true,
            include_visible_html: false,
            include_shadow_dom: true,
            include_iframes: true,
            strip_overlays_from_visible_html: false,
            include_under_overlay: true,
            compact_attributes: false,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HtmlExtractionResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_html: Option<String>,
}

/// Reusable JS helper that queries CSS selectors across light DOM, open Shadow DOM roots,
/// and accessible same-origin `<iframe>` documents.
pub const DEEP_QUERY_HELPERS_JS: &str = r#"
  function deepQuerySelectorAll(selector, rootDoc, limit) {
    const out = [];
    const seen = new Set();
    const visitRoot = (root) => {
      if (!root || (limit && out.length >= limit)) return;
      try {
        for (const match of root.querySelectorAll(selector)) {
          if (!seen.has(match)) {
            seen.add(match);
            out.push(match);
            if (limit && out.length >= limit) return;
          }
        }
      } catch (_) {}
      try {
        for (const el of root.querySelectorAll('*')) {
          if (el.shadowRoot) visitRoot(el.shadowRoot);
          if (el.tagName === 'IFRAME') {
            try {
              if (el.contentDocument) visitRoot(el.contentDocument);
            } catch (_) {}
          }
          if (limit && out.length >= limit) return;
        }
      } catch (_) {}
    };
    visitRoot(rootDoc || document);
    return out;
  }

  function deepQuerySelector(selector) {
    return deepQuerySelectorAll(selector, document, 1)[0] || null;
  }

  function getDocViewportOffset(doc) {
    let ox = 0, oy = 0;
    let curDoc = doc;
    while (curDoc && curDoc !== document) {
      const frameEl = curDoc.defaultView && curDoc.defaultView.frameElement;
      if (!frameEl) break;
      const fr = frameEl.getBoundingClientRect();
      const fs = (frameEl.ownerDocument.defaultView || window).getComputedStyle(frameEl);
      ox += fr.left + (parseFloat(fs.borderLeftWidth) || 0) + (parseFloat(fs.paddingLeft) || 0);
      oy += fr.top + (parseFloat(fs.borderTopWidth) || 0) + (parseFloat(fs.paddingTop) || 0);
      curDoc = frameEl.ownerDocument;
    }
    return { ox, oy };
  }

  function getViewportRect(el) {
    const r = el.getBoundingClientRect();
    const { ox, oy } = getDocViewportOffset(el.ownerDocument);
    return {
      left: r.left + ox,
      top: r.top + oy,
      right: r.right + ox,
      bottom: r.bottom + oy,
      width: r.width,
      height: r.height
    };
  }
"#;

const SHARED_VISIBILITY_HELPERS_JS: &str = r#"
  const vw = window.innerWidth || document.documentElement.clientWidth || 1920;
  const vh = window.innerHeight || document.documentElement.clientHeight || 1080;

  function round1(n) { return Math.round(n * 10) / 10; }

  const styleCache = new WeakMap();
  function getStyle(el) {
    let s = styleCache.get(el);
    if (!s) {
      const win = (el.ownerDocument && el.ownerDocument.defaultView) || window;
      s = win.getComputedStyle(el);
      styleCache.set(el, s);
    }
    return s;
  }

  function isTransparentBg(bg) {
    if (!bg || bg === 'transparent' || bg === 'none') return true;
    const m = bg.match(/rgba?\(\s*\d+\s*,\s*\d+\s*,\s*\d+\s*(?:,\s*([0-9.]+)\s*)?\)/i);
    return !!(m && m[1] !== undefined && parseFloat(m[1]) <= 0.02);
  }

  function intersectRect(a, b) {
    const left = Math.max(a.left, b.left);
    const top = Math.max(a.top, b.top);
    const right = Math.min(a.right, b.right);
    const bottom = Math.min(a.bottom, b.bottom);
    return { left, top, right, bottom, width: Math.max(0, right - left), height: Math.max(0, bottom - top) };
  }

  // Maps iframe Documents -> { host, ox, oy, clip } so visual parent walks cross Shadow DOM & iframes seamlessly
  const frameInfoMap = new Map();
  const PRUNE_SUBTREE_TAGS = new Set([
    'HEAD', 'SCRIPT', 'STYLE', 'NOSCRIPT', 'TEMPLATE', 'META', 'LINK', 'TITLE', 'BASE'
  ]);
  let hasShadowOrFrame = false;
  function collectDeepElements() {
    const list = [];
    const walkChildren = (parent, ox, oy) => {
      const children = parent && parent.children;
      if (!children) return;
      for (let i = 0; i < children.length; i++) {
        const el = children[i];
        const tag = el.tagName;
        if (PRUNE_SUBTREE_TAGS.has(tag)) continue;
        list.push(el);
        // SVG child shapes (<path>, <g>, <defs>, etc.) are never HTML text/disclosure/overlay roots.
        if (tag === 'svg' || tag === 'SVG') continue;
        if (el.shadowRoot) {
          hasShadowOrFrame = true;
          walkChildren(el.shadowRoot, ox, oy);
        }
        if (tag === 'IFRAME') {
          try {
            const idoc = el.contentDocument;
            if (idoc && idoc.documentElement) {
              hasShadowOrFrame = true;
              const ir = el.getBoundingClientRect();
              const is = getStyle(el);
              const nextOx = ox + ir.left + (parseFloat(is.borderLeftWidth) || 0) + (parseFloat(is.paddingLeft) || 0);
              const nextOy = oy + ir.top + (parseFloat(is.borderTopWidth) || 0) + (parseFloat(is.paddingTop) || 0);
              const frameClip = { left: ir.left + ox, top: ir.top + oy, right: ir.right + ox, bottom: ir.bottom + oy, width: ir.width, height: ir.height };
              frameInfoMap.set(idoc, { host: el, ox: nextOx, oy: nextOy, clip: frameClip });
              list.push(idoc.documentElement);
              walkChildren(idoc.documentElement, nextOx, nextOy);
            }
          } catch (_) {}
          continue;
        }
        if (el.children && el.children.length > 0) {
          walkChildren(el, ox, oy);
        }
      }
    };
    if (document.documentElement) {
      list.push(document.documentElement);
      walkChildren(document.documentElement, 0, 0);
    }
    return list;
  }

  function getDocOffset(doc) {
    const info = frameInfoMap.get(doc);
    return info ? { ox: info.ox, oy: info.oy } : { ox: 0, oy: 0 };
  }

  const rectCache = new WeakMap();
  function rectInViewport(el) {
    let cached = rectCache.get(el);
    if (cached) return cached;
    const r = el.getBoundingClientRect();
    const { ox, oy } = getDocOffset(el.ownerDocument);
    cached = { left: r.left + ox, top: r.top + oy, right: r.right + ox, bottom: r.bottom + oy, width: r.width, height: r.height };
    rectCache.set(el, cached);
    return cached;
  }

  function parentVisual(el) {
    if (!el) return null;
    if (el.assignedSlot) return el.assignedSlot;
    if (el.parentElement) return el.parentElement;
    const rn = el.getRootNode && el.getRootNode();
    if (rn && rn.host) return rn.host;
    const info = frameInfoMap.get(el.ownerDocument);
    return info ? info.host : null;
  }

  function visualContains(ancestor, desc) {
    if (!ancestor || !desc) return false;
    if (ancestor === desc) return true;
    if (!hasShadowOrFrame) {
      return typeof ancestor.contains === 'function' && ancestor.contains(desc);
    }
    if (ancestor.ownerDocument === desc.ownerDocument
      && ancestor.getRootNode && desc.getRootNode
      && ancestor.getRootNode() === desc.getRootNode()) {
      return typeof ancestor.contains === 'function' && ancestor.contains(desc);
    }
    let cur = parentVisual(desc);
    while (cur) {
      if (cur === ancestor) return true;
      cur = parentVisual(cur);
    }
    return false;
  }

  function deepElementFromPoint(px, py) {
    if (px < 0 || px > vw || py < 0 || py > vh) return null;
    let cur = document.elementFromPoint(px, py);
    let localX = px;
    let localY = py;
    for (let depth = 0; cur && depth < 12; depth++) {
      if (cur.shadowRoot && typeof cur.shadowRoot.elementFromPoint === 'function') {
        const inner = cur.shadowRoot.elementFromPoint(localX, localY);
        if (!inner || inner === cur) break;
        cur = inner;
        continue;
      }
      if (cur.tagName === 'IFRAME') {
        try {
          const idoc = cur.contentDocument;
          if (idoc && typeof idoc.elementFromPoint === 'function') {
            const ir = cur.getBoundingClientRect();
            const is = getStyle(cur);
            localX -= ir.left + (parseFloat(is.borderLeftWidth) || 0) + (parseFloat(is.paddingLeft) || 0);
            localY -= ir.top + (parseFloat(is.borderTopWidth) || 0) + (parseFloat(is.paddingTop) || 0);
            const inner = idoc.elementFromPoint(localX, localY);
            if (!inner || inner === cur) break;
            cur = inner;
            continue;
          }
        } catch (_) {}
      }
      break;
    }
    return cur;
  }

  const zOrderCache = new WeakMap();
  const EMPTY_Z = [];
  const ZERO_Z = [0];
  function effectiveZOrderRaw(el) {
    if (!el || el.nodeType !== 1) return EMPTY_Z;
    const cached = zOrderCache.get(el);
    if (cached) return cached;
    const parentZ = effectiveZOrderRaw(parentVisual(el));
    const s = getStyle(el);
    const pos = s.position;
    const zRaw = s.zIndex;
    const creates = (pos !== 'static' && zRaw !== 'auto')
      || pos === 'fixed'
      || pos === 'sticky'
      || parseFloat(s.opacity || '1') < 1
      || (s.transform && s.transform !== 'none')
      || s.isolation === 'isolate';
    let res = parentZ;
    if (creates) {
      const z = (zRaw && zRaw !== 'auto') ? parseInt(zRaw, 10) : 0;
      res = parentZ.concat(isNaN(z) ? 0 : z);
    }
    zOrderCache.set(el, res);
    return res;
  }

  function effectiveZOrder(el) {
    const res = effectiveZOrderRaw(el);
    return res.length ? res : ZERO_Z;
  }

  function compareStacking(a, b, domIndexMap) {
    const za = effectiveZOrder(a);
    const zb = effectiveZOrder(b);
    const len = Math.max(za.length, zb.length);
    for (let i = 0; i < len; i++) {
      const va = i < za.length ? za[i] : 0;
      const vb = i < zb.length ? zb[i] : 0;
      if (va !== vb) return va - vb;
    }
    return (domIndexMap.get(a) || 0) - (domIndexMap.get(b) || 0);
  }

  function isNavChromeNode(el, s, r, ariaModal, role) {
    if (ariaModal || role === 'dialog' || role === 'alertdialog') return false;
    if (el.tagName === 'HEADER' || el.tagName === 'NAV') return true;
    const pos = s.position;
    if ((pos === 'fixed' || pos === 'sticky') && r.top <= 12 && r.width >= vw * 0.7 && r.height <= 130) {
      if (el.querySelector('header, nav') !== null) return true;
      const links = el.querySelectorAll('a[href]').length;
      if (links >= 3 && !/(cookie|consent|gdpr|privacy|accept all|reject)/i.test(el.innerText || '')) {
        return true;
      }
    }
    return false;
  }

  function hasOverlayPaintOrContent(el, s) {
    if (['IFRAME', 'IMG', 'SVG', 'CANVAS', 'VIDEO'].includes(el.tagName)) return true;
    if (!isTransparentBg(s.backgroundColor)) return true;
    if (s.backgroundImage && s.backgroundImage !== 'none') return true;
    if (s.backdropFilter && s.backdropFilter !== 'none') return true;
    if ((el.innerText || '').trim().length > 0) return true;
    return el.querySelector('img, svg, iframe, button, input, video, canvas') !== null;
  }

  function classifyTransientOverlay(el, s, r) {
    const pos = s.position;
    const role = (el.getAttribute('role') || '').toLowerCase();
    const ariaModal = el.getAttribute('aria-modal') === 'true';
    if (isNavChromeNode(el, s, r, ariaModal, role)) return null;

    const onW = Math.max(0, Math.min(r.right, vw) - Math.max(r.left, 0));
    const onH = Math.max(0, Math.min(r.bottom, vh) - Math.max(r.top, 0));
    if (onW <= 20 || onH <= 20) return null;

    const isDialog = ariaModal || role === 'dialog' || role === 'alertdialog';
    if (isDialog) {
      return hasOverlayPaintOrContent(el, s) ? 'modal' : null;
    }

    if (pos !== 'fixed' && pos !== 'sticky') return null;
    if (!hasOverlayPaintOrContent(el, s)) return null;

    const z = parseInt(s.zIndex || '0', 10) || 0;
    const onAreaRatio = (onW * onH) / Math.max(1, vw * vh);
    const spansEdge = onW >= vw * 0.7 && onH >= 70 && onH <= 360 && (r.bottom >= vh - 30 || r.top <= 30);
    if (z >= 100 && (onAreaRatio >= 0.14 || onH >= vh * 0.85 || spansEdge)) {
      return 'banner';
    }
    if (pos === 'fixed' && onAreaRatio >= 0.85 && z >= 10) {
      return 'banner';
    }
    if (pos === 'fixed' && z >= 500 && onW >= 250 && onH >= 110) {
      return 'banner';
    }
    return null;
  }

  function isTransientOverlay(el, targetEl) {
    let cur = el;
    while (cur && cur.nodeType === 1) {
      if (cur === document.body || cur === document.documentElement) break;
      if (targetEl && visualContains(cur, targetEl)) return false;
      const s = getStyle(cur);
      const r = rectInViewport(cur);
      if (classifyTransientOverlay(cur, s, r)) return true;
      cur = parentVisual(cur);
    }
    return false;
  }

  function buildScene(skipTags, includeDisclosures) {
    const allElements = collectDeepElements();
    const domIndexMap = new Map();
    allElements.forEach((node, idx) => domIndexMap.set(node, idx));

    const opaqueBoxes = [];
    const opaqueBuckets = new Map();
    const tallOpaqueBoxes = [];
    const overlayRoots = [];
    const hasFixedDescendant = new Set();

    for (const node of allElements) {
      if (node.tagName === 'HTML' || node.tagName === 'BODY') continue;
      if (skipTags && skipTags.has(node.tagName)) continue;
      const s = getStyle(node);
      if (s.display === 'none' || s.visibility === 'hidden' || s.visibility === 'collapse') continue;
      if (parseFloat(s.opacity || '1') <= 0.02) continue;
      const r = rectInViewport(node);
      if (r.width <= 0 || r.height <= 0) continue;

      if (s.position === 'fixed' && r.width > 0.5 && r.height > 0.5) {
        let p = parentVisual(node);
        while (p && p.nodeType === 1 && p !== document.body && p !== document.documentElement) {
          if (hasFixedDescendant.has(p)) break;
          hasFixedDescendant.add(p);
          p = parentVisual(p);
        }
      }

      if (!isTransparentBg(s.backgroundColor)) {
        const box = { node, rect: r };
        opaqueBoxes.push(box);
        const b0 = Math.floor(Math.max(-10000, r.top) / 256);
        const b1 = Math.floor(Math.min(500000, r.bottom) / 256);
        if (b1 - b0 > 64) {
          tallOpaqueBoxes.push(box);
        } else {
          for (let b = b0; b <= b1; b++) {
            let bucket = opaqueBuckets.get(b);
            if (!bucket) {
              bucket = [];
              opaqueBuckets.set(b, bucket);
            }
            bucket.push(box);
          }
        }
      }

      const ovKind = classifyTransientOverlay(node, s, r);
      if (ovKind) {
        overlayRoots.push({
          node,
          kind: ovKind,
          rect: { x: round1(r.left), y: round1(r.top), w: round1(r.width), h: round1(r.height) }
        });
      }
    }

    const topOverlayRoots = overlayRoots.filter(cand =>
      !overlayRoots.some(other => other !== cand && visualContains(other.node, cand.node))
    );
    const overlayMap = new Map();
    for (const ov of topOverlayRoots) {
      const cls = (typeof ov.node.className === 'string' && ov.node.className.trim())
        ? '.' + ov.node.className.trim().split(/\s+/)[0]
        : '';
      const hint = ov.node.id ? ('#' + ov.node.id) : (ov.node.tagName.toLowerCase() + cls);
      overlayMap.set(ov.node, {
        kind: ov.kind,
        selector_hint: hint,
        rect: ov.rect,
        parts: [],
        linksMap: new Map()
      });
    }

    const partialScene = { allElements, domIndexMap, opaqueBoxes, opaqueBuckets, tallOpaqueBoxes, overlayMap, hasFixedDescendant, disclosureMap: null };
    if (includeDisclosures) {
      partialScene.disclosureMap = collectDisclosurePanels(partialScene);
    }
    return partialScene;
  }

  const disallowedScopeCacheFalse = new WeakMap();
  const disallowedScopeCacheTrue = new WeakMap();
  function isSingleNodeDisallowedDisclosureScope(cur, allowTabNav, skipModalCheck) {
    const tag = cur.tagName;
    const role = (cur.getAttribute('role') || '').toLowerCase();
    if (tag === 'HEADER' || role === 'navigation' || role === 'menu' || role === 'menubar') {
      return true;
    }
    if (!skipModalCheck) {
      if (role === 'dialog' || role === 'alertdialog' || cur.getAttribute('aria-modal') === 'true') {
        return true;
      }
      if (hasClassToken(cur, /(?:^|\s)(?:modal|offcanvas|drawer|flyout)(?=$|\s)/i)) {
        return true;
      }
    }
    if (hasClassToken(cur, /(?:^|\s)(?:megamenu|mega-menu|nav-dropdown|mobile-nav|mobile-menu)(?=$|\s)/i)) {
      return true;
    }
    if (tag === 'NAV') {
      if (!allowTabNav) return true;
      const navLabel = (cur.getAttribute('aria-label') || '').toLowerCase();
      if (/(?:main|primary|site|global|breadcrumb|footer)/i.test(navLabel)) return true;
      const hasTabs = role === 'tablist'
        || cur.querySelector('[role="tablist"], [role="tab"], [data-bs-toggle="tab"], [data-bs-toggle="pill"]') !== null;
      if (!hasTabs) return true;
    }
    return false;
  }

  function inDisallowedDisclosureScope(el, allowTabNav, allowModalRoot) {
    if (!el || el.nodeType !== 1 || el === document.body || el === document.documentElement) {
      return false;
    }
    if (allowModalRoot) {
      if (isSingleNodeDisallowedDisclosureScope(el, allowTabNav, true)) return true;
      return inDisallowedDisclosureScope(parentVisual(el), allowTabNav, false);
    }
    const cache = allowTabNav ? disallowedScopeCacheTrue : disallowedScopeCacheFalse;
    const cached = cache.get(el);
    if (cached !== undefined) return cached;
    const res = isSingleNodeDisallowedDisclosureScope(el, allowTabNav, false)
      || inDisallowedDisclosureScope(parentVisual(el), allowTabNav, false);
    cache.set(el, res);
    return res;
  }

  function isScrollRevealEl(el, s) {
    if (!el || el.nodeType !== 1 || el === document.body || el === document.documentElement) return false;
    if (s.display === 'none') return false;
    const visHidden = s.visibility === 'hidden' || s.visibility === 'collapse';
    const opZero = parseFloat(s.opacity || '1') <= 0.01;
    if (!visHidden && !opZero) return false;
    const hasRevealAttr = el.hasAttribute('data-aos')
      || el.hasAttribute('data-wow-delay')
      || el.hasAttribute('data-wow-duration')
      || el.hasAttribute('data-sal')
      || el.hasAttribute('data-scroll')
      || el.hasAttribute('data-animate');
    const hasAnimNone = visHidden && !!(el.style && el.style.animationName === 'none');
    const hasRevealCls = hasClassToken(
      el,
      /(?:^|\s)(?:wow|aos-init|animate|animated|sal-animate|scroll-reveal|scrollreveal|reveal-on-scroll|animate-on-scroll|fade-in-section|fadeIn|fadeInUp|fadeInDown|fadeInLeft|fadeInRight)(?=$|\s)/i
    );
    if (!(hasRevealAttr || hasAnimNone || hasRevealCls)) return false;
    if (inDisallowedDisclosureScope(el, true, false)) return false;
    const r = rectInViewport(el);
    return r.width > 1.5 && r.height > 1.5 && r.right > 0 && r.bottom > 0;
  }

  function isModalTarget(el) {
    if (!el || el.nodeType !== 1) return false;
    const role = (el.getAttribute('role') || '').toLowerCase();
    return role === 'dialog' || role === 'alertdialog' || el.getAttribute('aria-modal') === 'true'
      || hasClassToken(el, /(?:^|\s)modal(?=$|\s)/i);
  }

  function isNonFormInfoModal(el) {
    if (!isModalTarget(el)) return true;
    if (el.querySelector('form, input:not([type="hidden"]), textarea, select') !== null) return false;
    const txt = (el.textContent || '').replace(/\s+/g, ' ').trim();
    if (txt.length < 15) return false;
    const idCls = (el.id || '') + ' ' + (typeof el.className === 'string' ? el.className : '');
    if (/\b(?:cookie|consent|gdpr|privacy\s+preference|accept\s+all|reject\s+all|manage\s+preferences)\b/i.test(idCls + ' ' + txt.slice(0, 300))) {
      return false;
    }
    return true;
  }

  function resolveTargetInRoot(anchorEl, id) {
    if (!id) return null;
    const rn = anchorEl.getRootNode && anchorEl.getRootNode();
    if (rn && typeof rn.getElementById === 'function') {
      const hit = rn.getElementById(id);
      if (hit) return hit;
    }
    const doc = anchorEl.ownerDocument || document;
    return typeof doc.getElementById === 'function' ? doc.getElementById(id) : null;
  }

  function checkTriggerVisible(sceneLike, trig) {
    if (!trig || trig.nodeType !== 1) return null;
    const chain = [];
    let cur = trig;
    while (cur && cur.nodeType === 1 && cur !== document.body && cur !== document.documentElement) {
      chain.unshift(cur);
      cur = parentVisual(cur);
    }
    let clip = null;
    let slideVisHidden = false;
    for (const node of chain) {
      const s = getStyle(node);
      const reveal = isScrollRevealEl(node, s);
      if (isElementSelfHidden(node, s, false, { slideVisHidden }, reveal)) return null;
      if (reveal && (s.visibility === 'hidden' || s.visibility === 'collapse')) {
        slideVisHidden = true;
      }
      const ox = s.overflowX || s.overflow;
      const oy = s.overflowY || s.overflow;
      if (node.tagName === 'IFRAME' || ['hidden', 'clip', 'scroll', 'auto'].includes(ox) || ['hidden', 'clip', 'scroll', 'auto'].includes(oy)) {
        const cr = rectInViewport(node);
        clip = clip ? intersectRect(clip, cr) : cr;
        if (clip.width <= 1 || clip.height <= 1) return null;
      }
    }
    const r = rectInViewport(trig);
    if (r.width <= 1 || r.height <= 1 || r.right <= 0 || r.bottom <= 0) return null;
    const clipped = clip ? intersectRect(r, clip) : r;
    if (clipped.width <= 1 || clipped.height <= 1 || clipped.right <= 0 || clipped.bottom <= 0) return null;
    const occ = testPointOcclusion(sceneLike, trig, clipped.left + clipped.width * 0.5, clipped.top + clipped.height * 0.5, null);
    if (occ.permBlocked) return null;
    return { permBlocked: false, overlayBlocked: occ.overlayBlocked };
  }

  function isCollapsedEl(el) {
    const s = getStyle(el);
    if (s.display === 'none' || el.hasAttribute('hidden')) return true;
    if (s.visibility === 'hidden' || s.visibility === 'collapse') return true;
    if (parseFloat(s.opacity || '1') <= 0.01) return true;
    const oy = s.overflowY || s.overflow;
    return ['hidden', 'clip'].includes(oy) && rectInViewport(el).height <= 1.5;
  }

  function collectDisclosurePanels(scene) {
    const map = new Map();
    const READ_MORE_RE = /^(?:read\s+more|show\s+more|view\s+more|see\s+more|more\s+details|view\s+all)(?:\s*[»›>+.\u2026]+)?$/i;

    const addPanel = (panel, state, allowTabNav, trigEl, allowModalRoot) => {
      if (!panel || panel.nodeType !== 1 || !state) return;
      if (panel.tagName === 'BODY' || panel.tagName === 'HTML' || panel.tagName === 'HEADER') return;
      if (trigEl && panel.contains(trigEl)) return;
      if (isCarouselContainer(panel)) return;
      if (inDisallowedDisclosureScope(panel, allowTabNav, !!allowModalRoot)) return;
      if (allowModalRoot && !isNonFormInfoModal(panel)) return;
      const prev = map.get(panel);
      if (!prev) {
        map.set(panel, { permBlocked: false, overlayBlocked: !!state.overlayBlocked });
      } else if (!state.overlayBlocked) {
        prev.overlayBlocked = false;
      }
    };

    for (const el of scene.allElements) {
      const tag = el.tagName;
      if (tag === 'DETAILS' && !el.open) {
        let sum = null;
        for (let ch = el.firstElementChild; ch; ch = ch.nextElementSibling) {
          if (ch.tagName === 'SUMMARY') { sum = ch; break; }
        }
        if (sum && !inDisallowedDisclosureScope(sum, false, false)) {
          const st = checkTriggerVisible(scene, sum);
          if (st) addPanel(el, st, false, null, false);
        }
        continue;
      }

      const role = (el.getAttribute('role') || '').toLowerCase();
      const bsToggle = (el.getAttribute('data-bs-toggle') || el.getAttribute('data-toggle') || '').toLowerCase();
      const ariaExpanded = el.getAttribute('aria-expanded');
      const ariaPopup = (el.getAttribute('aria-haspopup') || '').toLowerCase();
      const isTab = role === 'tab' || bsToggle === 'tab' || bsToggle === 'pill';
      const isCollapseTrig = ariaExpanded !== null || bsToggle === 'collapse';
      const isInfoModalTrig = bsToggle === 'modal' || hasClassToken(el, /(?:^|\s)open-modal(?=$|\s)/i);

      if (isTab || isCollapseTrig || isInfoModalTrig) {
        if (['dropdown', 'tooltip', 'popover', 'offcanvas'].includes(bsToggle)) continue;
        if (ariaPopup === 'menu') continue;
        if (inDisallowedDisclosureScope(el, isTab, false)) continue;
        const st = checkTriggerVisible(scene, el);
        if (!st) continue;

        let resolvedAny = false;
        const targetIds = [];
        const ac = el.getAttribute('aria-controls');
        if (ac) {
          for (const tok of ac.trim().split(/\s+/)) {
            if (tok) targetIds.push(tok);
          }
        }
        for (const attr of ['data-bs-target', 'data-target', 'href']) {
          const v = el.getAttribute(attr);
          if (v && v.startsWith('#') && v.length > 1) targetIds.push(v.slice(1));
        }
        for (const tid of targetIds) {
          const tgt = resolveTargetInRoot(el, tid);
          if (tgt && tgt !== el) {
            const modalTgt = isInfoModalTrig || isModalTarget(tgt);
            addPanel(tgt, st, isTab, el, modalTgt);
            resolvedAny = true;
          }
        }

        if (!resolvedAny && isCollapseTrig) {
          let sib = el.nextElementSibling;
          if (!sib && el.parentElement && (/^H[1-6]$|^DT$/.test(el.parentElement.tagName) || el.parentElement.childElementCount === 1)) {
            sib = el.parentElement.nextElementSibling;
          }
          if (sib && !['BUTTON', 'A', 'INPUT', 'SELECT'].includes(sib.tagName)
            && !sib.hasAttribute('aria-expanded') && sib.getAttribute('role') !== 'tab'
            && isCollapsedEl(sib)) {
            addPanel(sib, st, false, el, false);
          }
        }
        continue;
      }

      if (tag === 'BUTTON' || tag === 'A' || role === 'button') {
        const href = tag === 'A' ? (el.getAttribute('href') || '').trim() : '';
        if (tag === 'A' && href && href !== '#' && !href.toLowerCase().startsWith('javascript:')) continue;
        if (inDisallowedDisclosureScope(el, false, false)) continue;
        const label = (el.innerText || el.getAttribute('aria-label') || '').replace(/\s+/g, ' ').trim();
        const isReadMore = !!label && READ_MORE_RE.test(label);
        const isCardToggleBtn = tag === 'BUTTON'
          && (el.getAttribute('type') || '').toLowerCase() !== 'submit'
          && !el.closest('form')
          && (
            el.hasAttribute('onclick')
            || hasClassToken(el, /(?:^|[\s_-])(?:more|toggle|expand|accordion|info|detail)(?:$|[\s_-])/i)
          );
        if (!isReadMore && !isCardToggleBtn) continue;
        const st = checkTriggerVisible(scene, el);
        if (!st) continue;
        const sib = el.nextElementSibling || (isReadMore && el.parentElement ? el.parentElement.nextElementSibling : null);
        if (sib && !['BUTTON', 'A', 'INPUT', 'SELECT'].includes(sib.tagName)
          && !sib.hasAttribute('aria-expanded') && sib.getAttribute('role') !== 'tab'
          && isCollapsedEl(sib)) {
          if (isReadMore || hasClassToken(sib, /(?:^|[\s_-])(?:description|details|accordion|collapse|panel|answer|more|extra|info)(?:$|[\s_-])/i)) {
            addPanel(sib, st, false, el, false);
          }
        } else if (isReadMore) {
          const targetSel = el.getAttribute('data-arg-target-selector') || el.getAttribute('data-target-selector');
          if (targetSel) {
            try {
              const rn = (el.getRootNode && el.getRootNode()) || document;
              for (const m of rn.querySelectorAll(targetSel)) {
                if (m !== el && isCollapsedEl(m)) addPanel(m, st, false, el, false);
              }
            } catch (_) {}
          }
          const prev = el.previousElementSibling;
          if (prev && (prev.tagName === 'UL' || prev.tagName === 'OL' || prev.childElementCount >= 2)) {
            for (let ch = prev.firstElementChild; ch; ch = ch.nextElementSibling) {
              if (isCollapsedEl(ch)) addPanel(ch, st, false, el, false);
            }
          }
        }
      }
    }

    // Also include [role="tabpanel"] / .tab-pane linked via aria-labelledby or inside a visible tablist widget
    for (const panel of scene.allElements) {
      if (map.has(panel)) continue;
      const role = (panel.getAttribute('role') || '').toLowerCase();
      const isPane = role === 'tabpanel' || hasClassToken(panel, /(?:^|\s)tab-pane(?=$|\s)/i);
      if (!isPane || inDisallowedDisclosureScope(panel, true, false) || isCarouselContainer(panel)) continue;
      const labelledBy = panel.getAttribute('aria-labelledby');
      if (labelledBy) {
        let matched = null;
        for (const lid of labelledBy.trim().split(/\s+/)) {
          const lbl = resolveTargetInRoot(panel, lid);
          if (lbl && !inDisallowedDisclosureScope(lbl, true, false)) {
            matched = checkTriggerVisible(scene, lbl);
            if (matched) break;
          }
        }
        if (matched) {
          addPanel(panel, matched, true, null, false);
          continue;
        }
      }
      let cur = panel.parentElement;
      for (let d = 0; cur && d < 4 && cur !== document.body && cur !== document.documentElement; d++, cur = cur.parentElement) {
        if (inDisallowedDisclosureScope(cur, true, false)) break;
        const tabs = cur.querySelectorAll('[role="tab"], [data-bs-toggle="tab"], [data-toggle="tab"], [data-bs-toggle="pill"], [data-toggle="pill"]');
        if (tabs.length > 0 && tabs.length <= 20) {
          let visTabState = null;
          for (const t of tabs) {
            if (!inDisallowedDisclosureScope(t, true, false)) {
              visTabState = checkTriggerVisible(scene, t);
              if (visTabState) break;
            }
          }
          if (visTabState) {
            addPanel(panel, visTabState, true, null, false);
            break;
          }
        }
      }
    }

    return map;
  }

  function testPointOcclusion(scene, targetEl, px, py, activeOverlayRoot) {
    let permBlocked = false;
    let overlayBlocked = false;
    const overlayHints = [];
    const hasOverlays = scene.overlayMap && scene.overlayMap.size > 0;

    const bucketKey = Math.floor(Math.max(-10000, Math.min(500000, py)) / 256);
    const localBucket = scene.opaqueBuckets && scene.opaqueBuckets.get(bucketKey);
    const tallBoxes = scene.tallOpaqueBoxes;
    const lists = [];
    if (localBucket && localBucket.length) lists.push(localBucket);
    if (tallBoxes && tallBoxes.length) lists.push(tallBoxes);

    outer: for (let li = 0; li < lists.length; li++) {
      const boxes = lists[li];
      for (let bi = 0; bi < boxes.length; bi++) {
        const cand = boxes[bi];
        const r = cand.rect;
        if (px < r.left || px > r.right || py < r.top || py > r.bottom) continue;
        const other = cand.node;
        if (other === targetEl || visualContains(targetEl, other) || visualContains(other, targetEl)) continue;
        if (compareStacking(other, targetEl, scene.domIndexMap) > 0) {
          if (hasOverlays && (!activeOverlayRoot || !visualContains(activeOverlayRoot, other)) && isTransientOverlay(other, targetEl)) {
            overlayBlocked = true;
            overlayHints.push(other.id ? ('#' + other.id) : other.tagName.toLowerCase());
          } else {
            permBlocked = true;
            break outer;
          }
        }
      }
    }

    if (!permBlocked && !overlayBlocked) {
      const hit = deepElementFromPoint(px, py);
      if (hit && hit !== targetEl && !visualContains(targetEl, hit) && !visualContains(hit, targetEl)) {
        const hs = getStyle(hit);
        const opaqueHit = !isTransparentBg(hs.backgroundColor)
          || ['IMG', 'CANVAS', 'VIDEO', 'IFRAME', 'SVG'].includes(hit.tagName);
        if (opaqueHit && compareStacking(hit, targetEl, scene.domIndexMap) >= 0) {
          if (hasOverlays && (!activeOverlayRoot || !visualContains(activeOverlayRoot, hit)) && isTransientOverlay(hit, targetEl)) {
            overlayBlocked = true;
            overlayHints.push(hit.id ? ('#' + hit.id) : hit.tagName.toLowerCase());
          } else {
            permBlocked = true;
          }
        }
      }
    }

    return { permBlocked, overlayBlocked, overlayHints };
  }

  function hasClassToken(el, pattern) {
    const cls = typeof el.className === 'string'
      ? el.className
      : (el.getAttribute && el.getAttribute('class')) || '';
    return !!cls && pattern.test(cls);
  }

  function isCarouselContainer(el) {
    if (!el || el.nodeType !== 1) return false;
    const tag = el.tagName;
    if (tag === 'AMP-CAROUSEL' || tag === 'AMP-BASE-CAROUSEL') return true;
    const roleDesc = (el.getAttribute('aria-roledescription') || '').toLowerCase();
    if (roleDesc === 'carousel') return true;
    return hasClassToken(
      el,
      /(?:^|[\s_-])(?:carousel|swiper|slick-slider|slick-list|splide|glide|flickity|owl-carousel|i-amphtml-slides-container)(?:$|[\s_-])/i
    );
  }

  function isCarouselSlideEl(el) {
    if (!el || el.nodeType !== 1) return false;
    const roleDesc = (el.getAttribute('aria-roledescription') || '').toLowerCase();
    if (roleDesc === 'slide') return true;
    return hasClassToken(
      el,
      /(?:^|[\s_-])(?:i-amphtml-slide-item|amp-carousel-slide|swiper-slide|slick-slide|splide__slide|glide__slide|carousel-item|owl-item)(?:$|[\s_-])/i
    );
  }

  function isElementSelfHidden(el, s, allowVisibilityOverride, carouselCtx, isDisclosureRoot, hasFixedDesc) {
    const isSlideWrapper = !!(carouselCtx && carouselCtx.carouselEl && isCarouselSlideEl(el));
    const allowSelfHidden = isSlideWrapper || !!isDisclosureRoot;
    const inCollapsedSlide = !!(carouselCtx && carouselCtx.collapsedSlide);

    if (s.display === 'none') {
      return !allowSelfHidden;
    }
    if (!allowVisibilityOverride && (s.visibility === 'hidden' || s.visibility === 'collapse')) {
      const inheritedFromSlide = !!(carouselCtx && carouselCtx.slideVisHidden && (!el.style || el.style.visibility !== 'hidden'));
      if (!(allowSelfHidden || inheritedFromSlide)) return true;
    }
    if (parseFloat(s.opacity || '1') <= 0.01) {
      if (!allowSelfHidden) return true;
    }
    if (hasFixedDesc) return false;
    if (s.clip === 'rect(0px, 0px, 0px, 0px)' || (s.clipPath && s.clipPath.includes('inset(50%)'))) return true;
    const ox = s.overflowX || s.overflow;
    const oy = s.overflowY || s.overflow;
    const clipsSelf = ['hidden', 'clip'].includes(ox) || ['hidden', 'clip'].includes(oy);
    if (inCollapsedSlide) {
      if (isDisclosureRoot) return false;
      const pxW = (s.width && s.width.endsWith('px')) ? parseFloat(s.width) : NaN;
      const pxH = (s.height && s.height.endsWith('px')) ? parseFloat(s.height) : NaN;
      if (clipsSelf && ((!Number.isNaN(pxW) && pxW <= 1.5) || (!Number.isNaN(pxH) && pxH <= 1.5))) return true;
      return false;
    }
    if (allowSelfHidden) return false;
    const r = rectInViewport(el);
    if (clipsSelf && (r.width <= 1.5 || r.height <= 1.5)) return true;
    const inHorizTrack = !!(carouselCtx && carouselCtx.horizTrack);
    if (inHorizTrack ? (r.bottom <= -50) : (r.right <= -50 || r.bottom <= -50)) return true;
    return false;
  }

  function createsFixedContainingBlock(s) {
    if (!s) return false;
    if (s.transform && s.transform !== 'none') return true;
    if (s.perspective && s.perspective !== 'none') return true;
    if (s.filter && s.filter !== 'none') return true;
    if (s.backdropFilter && s.backdropFilter !== 'none') return true;
    if (s.contain && /\b(?:paint|layout|strict|content)\b/.test(s.contain)) return true;
    return false;
  }

  const fixedEscapesCache = new WeakMap();
  function ancestorBlocksFixed(node) {
    if (!node || node.nodeType !== 1 || node === document.body || node === document.documentElement) {
      return false;
    }
    const cached = fixedEscapesCache.get(node);
    if (cached !== undefined) return cached;
    const res = createsFixedContainingBlock(getStyle(node))
      || ancestorBlocksFixed(parentVisual(node));
    fixedEscapesCache.set(node, res);
    return res;
  }

  function fixedEscapesToViewport(node) {
    return !ancestorBlocksFixed(parentVisual(node));
  }

  function advanceClipAndCarousel(scene, node, s, clipBox, carouselCtx, activeOverlayRoot) {
    const tag = node.tagName;
    let nextClip = (s.position === 'fixed' && fixedEscapesToViewport(node)) ? null : clipBox;
    let nextCtx = carouselCtx;
    const discEntry = scene.disclosureMap && scene.disclosureMap.get(node);
    if (discEntry) {
      const visHiddenPanel = s.visibility === 'hidden' || s.visibility === 'collapse';
      nextCtx = {
        carouselEl: carouselCtx ? carouselCtx.carouselEl : null,
        horizTrack: !!(carouselCtx && carouselCtx.horizTrack),
        trackRect: carouselCtx ? carouselCtx.trackRect : null,
        collapsedSlide: true,
        inactiveSlide: true,
        slideVisHidden: !!(carouselCtx && carouselCtx.slideVisHidden) || visHiddenPanel,
        permBlocked: !!(carouselCtx && carouselCtx.permBlocked) || !!discEntry.permBlocked,
        overlayBlocked: !!(carouselCtx && carouselCtx.overlayBlocked) || !!discEntry.overlayBlocked
      };
      return { nextClip, nextCtx };
    }
    if (scene.disclosureMap && isScrollRevealEl(node, s) && (s.visibility === 'hidden' || s.visibility === 'collapse')) {
      nextCtx = {
        carouselEl: carouselCtx ? carouselCtx.carouselEl : null,
        horizTrack: !!(carouselCtx && carouselCtx.horizTrack),
        trackRect: carouselCtx ? carouselCtx.trackRect : null,
        collapsedSlide: !!(carouselCtx && carouselCtx.collapsedSlide),
        inactiveSlide: !!(carouselCtx && carouselCtx.inactiveSlide),
        slideVisHidden: true,
        permBlocked: !!(carouselCtx && carouselCtx.permBlocked),
        overlayBlocked: !!(carouselCtx && carouselCtx.overlayBlocked)
      };
    }
    const ox = s.overflowX || s.overflow;
    const oy = s.overflowY || s.overflow;
    const nr = rectInViewport(node);
    const isHorizTrackNode = tag !== 'BODY' && tag !== 'HTML' && tag !== 'IFRAME'
      && !(carouselCtx && carouselCtx.collapsedSlide)
      && nr.width >= 80 && nr.height >= 24
      && (
        isCarouselContainer(node)
        || (['auto', 'scroll', 'hidden', 'clip'].includes(ox) && (node.scrollWidth || 0) > (node.clientWidth || 0) + 4 && node.childElementCount >= 2)
      );

    if (isHorizTrackNode) {
      const top = nextClip ? Math.max(nextClip.top, nr.top) : nr.top;
      const bottom = nextClip ? Math.min(nextClip.bottom, nr.bottom) : nr.bottom;
      const height = Math.max(0, bottom - top);
      if (height <= 1) return null;
      nextClip = { left: -1e9, right: 1e9, top, bottom, width: 2e9, height };
      let permBlocked = !!(carouselCtx && carouselCtx.permBlocked);
      let overlayBlocked = !!(carouselCtx && carouselCtx.overlayBlocked);
      if (!permBlocked && !overlayBlocked) {
        const cx = nr.left + nr.width * 0.5;
        const cy = nr.top + nr.height * 0.5;
        const occ = testPointOcclusion(scene, node, cx, cy, activeOverlayRoot);
        permBlocked = occ.permBlocked;
        overlayBlocked = occ.overlayBlocked;
      }
      const prevCarouselEl = carouselCtx && carouselCtx.carouselEl;
      nextCtx = {
        carouselEl: prevCarouselEl || (isCarouselContainer(node) ? node : null),
        horizTrack: true,
        trackRect: nr,
        collapsedSlide: !!(carouselCtx && carouselCtx.collapsedSlide),
        inactiveSlide: !!(carouselCtx && carouselCtx.inactiveSlide),
        slideVisHidden: !!(carouselCtx && carouselCtx.slideVisHidden),
        permBlocked,
        overlayBlocked
      };
      return { nextClip, nextCtx };
    }

    if (carouselCtx && carouselCtx.carouselEl && isCarouselSlideEl(node)) {
      const slideCollapsed = s.display === 'none' || nr.width <= 0.5 || nr.height <= 0.5;
      const slideVisHidden = s.visibility === 'hidden' || s.visibility === 'collapse';
      const slideInactive = slideCollapsed || slideVisHidden || parseFloat(s.opacity || '1') <= 0.01;
      nextCtx = {
        ...carouselCtx,
        collapsedSlide: carouselCtx.collapsedSlide || slideCollapsed,
        inactiveSlide: carouselCtx.inactiveSlide || slideInactive,
        slideVisHidden: carouselCtx.slideVisHidden || slideVisHidden
      };
      if (nextCtx.collapsedSlide) {
        return { nextClip, nextCtx };
      }
    }

    if (nextCtx && nextCtx.collapsedSlide) {
      return { nextClip, nextCtx };
    }

    if (tag !== 'BODY' && (tag === 'IFRAME' || ['hidden', 'clip', 'scroll', 'auto'].includes(ox) || ['hidden', 'clip', 'scroll', 'auto'].includes(oy))) {
      if (nextCtx && nextCtx.horizTrack && nextClip && nextClip.left <= -1e8) {
        const top = Math.max(nextClip.top, nr.top);
        const bottom = Math.min(nextClip.bottom, nr.bottom);
        const height = Math.max(0, bottom - top);
        if (height <= 1) {
          if (scene.hasFixedDescendant && scene.hasFixedDescendant.has(node)) {
            nextClip = { left: 0, right: 0, top: 0, bottom: 0, width: 0, height: 0 };
          } else {
            return null;
          }
        } else {
          nextClip = { left: -1e9, right: 1e9, top, bottom, width: 2e9, height };
        }
      } else {
        nextClip = nextClip ? intersectRect(nextClip, nr) : nr;
        if (nextClip.width <= 1 || nextClip.height <= 1) {
          if (scene.hasFixedDescendant && scene.hasFixedDescendant.has(node)) {
            nextClip = { left: 0, right: 0, top: 0, bottom: 0, width: 0, height: 0 };
          } else {
            return null;
          }
        }
      }
    }
    return { nextClip, nextCtx };
  }

  function checkElementOrTextVisibility(scene, targetEl, rawRect, clipBox, activeOverlayRoot, carouselCtx) {
    const inCollapsed = !!(carouselCtx && carouselCtx.collapsedSlide);
    const inInactiveSlide = !!(carouselCtx && carouselCtx.inactiveSlide);
    const inHoriz = !!(carouselCtx && carouselCtx.horizTrack);

    if (inCollapsed) {
      if (carouselCtx.permBlocked) return { visible: false, overlayBlocked: false, reason: 'occluded' };
      return { visible: true, overlayBlocked: !activeOverlayRoot && !!carouselCtx.overlayBlocked, reason: null };
    }

    if (rawRect.width <= 0.5 || rawRect.height <= 0.5 || rawRect.bottom <= 0) {
      return { visible: false, overlayBlocked: false, reason: 'hidden' };
    }
    if (!inHoriz && rawRect.right <= 0) {
      return { visible: false, overlayBlocked: false, reason: 'hidden' };
    }

    const clipped = clipBox ? intersectRect(rawRect, clipBox) : rawRect;
    if (clipped.width <= 1 || clipped.height <= 1) {
      return { visible: false, overlayBlocked: false, reason: 'hidden' };
    }

    const cx = clipped.left + clipped.width * 0.5;
    const cy = clipped.top + clipped.height * 0.5;
    const trk = carouselCtx && carouselCtx.trackRect;
    const offHorizTrack = inHoriz && trk && (cx < Math.max(0, trk.left) || cx > Math.min(vw, trk.right));
    if (inInactiveSlide || offHorizTrack) {
      if (carouselCtx.permBlocked) return { visible: false, overlayBlocked: false, reason: 'occluded' };
      return { visible: true, overlayBlocked: !activeOverlayRoot && !!carouselCtx.overlayBlocked, reason: null };
    }

    const occ = testPointOcclusion(scene, targetEl, cx, cy, activeOverlayRoot);
    if (occ.permBlocked) {
      return { visible: false, overlayBlocked: false, reason: 'occluded' };
    }
    return { visible: true, overlayBlocked: occ.overlayBlocked, reason: null };
  }
"#;

pub fn build_visibility_query_js(selectors: &[&str]) -> String {
    let selectors_json = json!(selectors).to_string();
    format!(
        r#"(() => {{
  const SELECTORS = {selectors_json};
  {DEEP_QUERY_HELPERS_JS}
  {SHARED_VISIBILITY_HELPERS_JS}

  const scene = buildScene(null, false);

  function scoreState(st) {{
    if (st === 'visible') return 4;
    if (st === 'visible_if_overlay_closed') return 3;
    if (st === 'occluded') return 2;
    if (st === 'hidden') return 1;
    return 0;
  }}

  function evalSingleNode(selector, el) {{
    const textPreview = (el.textContent || '').replace(/\s+/g, ' ').trim().slice(0, 120);

    let cur = el;
    while (cur && cur.nodeType === 1) {{
      const s = getStyle(cur);
      if (s.display === 'none') return {{ selector, state: 'hidden', reason: 'display:none', rect: null, overlays: [], text_preview: textPreview }};
      if (s.visibility === 'hidden' || s.visibility === 'collapse') return {{ selector, state: 'hidden', reason: 'visibility:hidden', rect: null, overlays: [], text_preview: textPreview }};
      if (parseFloat(s.opacity || '1') <= 0.01) return {{ selector, state: 'hidden', reason: 'opacity:0', rect: null, overlays: [], text_preview: textPreview }};
      cur = parentVisual(cur);
    }}

    const raw = rectInViewport(el);
    const outRect = {{ x: round1(raw.left), y: round1(raw.top), w: round1(raw.width), h: round1(raw.height) }};
    if (raw.width <= 0.5 || raw.height <= 0.5) {{
      return {{ selector, state: 'hidden', reason: 'zero_box', rect: outRect, overlays: [], text_preview: textPreview }};
    }}
    if (raw.right <= 0 || raw.bottom <= 0) {{
      return {{ selector, state: 'hidden', reason: 'offscreen', rect: outRect, overlays: [], text_preview: textPreview }};
    }}

    let clipped = {{ ...raw }};
    let escapedByFixed = getStyle(el).position === 'fixed';
    let parent = parentVisual(el);
    while (parent && parent.nodeType === 1 && parent !== document.body && parent !== document.documentElement) {{
      const ps = getStyle(parent);
      if (escapedByFixed) {{
        if (!createsFixedContainingBlock(ps)) {{
          parent = parentVisual(parent);
          continue;
        }}
        escapedByFixed = false;
      }}
      const ox = ps.overflowX || ps.overflow;
      const oy = ps.overflowY || ps.overflow;
      if (parent.tagName === 'IFRAME' || ['hidden', 'clip', 'scroll', 'auto'].includes(ox) || ['hidden', 'clip', 'scroll', 'auto'].includes(oy)) {{
        clipped = intersectRect(clipped, rectInViewport(parent));
        if (clipped.width <= 1 || clipped.height <= 1) {{
          return {{ selector, state: 'hidden', reason: 'clipped_by_ancestor', rect: outRect, overlays: [], text_preview: textPreview }};
        }}
      }}
      if (ps.position === 'fixed') escapedByFixed = true;
      parent = parentVisual(parent);
    }}

    const pts = [
      [clipped.left + clipped.width * 0.5, clipped.top + clipped.height * 0.5],
      [clipped.left + clipped.width * 0.25, clipped.top + clipped.height * 0.25],
      [clipped.left + clipped.width * 0.75, clipped.top + clipped.height * 0.25],
      [clipped.left + clipped.width * 0.25, clipped.top + clipped.height * 0.75],
      [clipped.left + clipped.width * 0.75, clipped.top + clipped.height * 0.75]
    ];

    let clearPts = 0;
    let clearIfOverlayClosedPts = 0;
    const overlays = new Set();

    for (const [px, py] of pts) {{
      const occ = testPointOcclusion(scene, el, px, py, null);
      for (const h of occ.overlayHints) overlays.add(h);
      if (!occ.permBlocked && !occ.overlayBlocked) {{
        clearPts++;
        clearIfOverlayClosedPts++;
      }} else if (!occ.permBlocked && occ.overlayBlocked) {{
        clearIfOverlayClosedPts++;
      }}
    }}

    if (clearPts > 0) {{
      return {{ selector, state: 'visible', reason: 'unobstructed', rect: outRect, overlays: [], text_preview: textPreview }};
    }}
    if (clearIfOverlayClosedPts > 0) {{
      return {{ selector, state: 'visible_if_overlay_closed', reason: 'covered_by_transient_overlay', rect: outRect, overlays: Array.from(overlays), text_preview: textPreview }};
    }}
    return {{ selector, state: 'occluded', reason: 'covered_by_local_element', rect: outRect, overlays: [], text_preview: textPreview }};
  }}

  return SELECTORS.map((selector) => {{
    const matches = deepQuerySelectorAll(selector, document, 8);
    if (!matches.length) {{
      return {{ selector, state: 'missing', reason: 'not_found', rect: null, overlays: [], text_preview: null }};
    }}
    let best = null;
    for (const m of matches) {{
      const res = evalSingleNode(selector, m);
      if (!best || scoreState(res.state) > scoreState(best.state)) {{
        best = res;
        if (best.state === 'visible') break;
      }}
    }}
    return best;
  }});
}})()"#
    )
}

pub fn build_visible_extract_js(opts: &VisibleExtractOptions) -> String {
    let include_under = opts.include_under_overlay;
    let max_blocks = opts.max_blocks;
    let main_only = opts.main_content_only;
    format!(
        r#"(() => {{
  const INCLUDE_UNDER_OVERLAY = {include_under};
  const MAX_BLOCKS = {max_blocks};
  const MAIN_CONTENT_ONLY = {main_only};
  {SHARED_VISIBILITY_HELPERS_JS}

  const BOILERPLATE_SEL = 'nav, footer, aside, [role="navigation"], [role="contentinfo"], [role="complementary"]';
  const MAIN_SEL = 'main, article, [role="main"]';
  function isBoilerplateContainer(el) {{
    if (!MAIN_CONTENT_ONLY || !el || !el.closest) return false;
    const bp = el.closest(BOILERPLATE_SEL);
    if (!bp) return false;
    const main = el.closest(MAIN_SEL);
    // If nested inside <main>/<article> that itself is inside the boilerplate (unlikely), keep;
    // otherwise if <main> is an ancestor of bp (e.g. a <nav> inside <main>), still skip nav boilerplate.
    return !main || bp.contains(main) === false;
  }}

  const SKIP_TAGS = new Set(['SCRIPT', 'STYLE', 'NOSCRIPT', 'TEMPLATE', 'SVG', 'svg', 'CANVAS', 'HEAD']);
  const BLOCK_TAGS = new Set([
    'H1', 'H2', 'H3', 'H4', 'H5', 'H6', 'P', 'LI', 'TD', 'TH', 'DT', 'DD',
    'BLOCKQUOTE', 'FIGCAPTION', 'CAPTION', 'LABEL', 'BUTTON', 'SUMMARY', 'A'
  ]);

  const scene = buildScene(SKIP_TAGS, true);
  const {{ allElements, overlayMap }} = scene;

  let hiddenSkipped = 0;
  let occludedSkipped = 0;
  const blockMap = new Map();
  const blockOrder = [];

  const semanticBlockCache = new WeakMap();
  function findSemanticBlock(el) {{
    const cached = semanticBlockCache.get(el);
    if (cached) return cached;
    let cur = el;
    let res = el;
    while (cur && cur.tagName !== 'BODY' && cur.tagName !== 'HTML') {{
      const hit = semanticBlockCache.get(cur);
      if (hit) {{
        res = hit;
        break;
      }}
      if (BLOCK_TAGS.has(cur.tagName)) {{
        res = cur;
        break;
      }}
      const s = getStyle(cur);
      if (s.display === 'block' || s.display === 'flex' || s.display === 'grid' || s.display === 'list-item') {{
        res = cur;
        break;
      }}
      cur = parentVisual(cur);
    }}
    semanticBlockCache.set(el, res);
    return res;
  }}

  const anchorHrefCache = new WeakMap();
  function findClosestAnchorHref(el) {{
    if (!el || el.tagName === 'BODY' || el.tagName === 'HTML') return null;
    if (anchorHrefCache.has(el)) return anchorHrefCache.get(el);
    const res = (el.tagName === 'A' && el.href)
      ? el.href
      : findClosestAnchorHref(parentVisual(el));
    anchorHrefCache.set(el, res);
    return res;
  }}

  function walk(node, clipBox, activeOverlayRoot, carouselCtx) {{
    if (!node) return;
    if (node.nodeType === 1) {{
      if (SKIP_TAGS.has(node.tagName)) return;
      const s = getStyle(node);
      if (isElementSelfHidden(node, s, false, carouselCtx, !!(scene.disclosureMap && (scene.disclosureMap.has(node) || isScrollRevealEl(node, s))), !!(scene.hasFixedDescendant && scene.hasFixedDescendant.has(node)))) {{
        hiddenSkipped++;
        return;
      }}
      const adv = advanceClipAndCarousel(scene, node, s, clipBox, carouselCtx, activeOverlayRoot);
      if (!adv) {{
        hiddenSkipped++;
        return;
      }}
      const nextClip = adv.nextClip;
      const nextCarouselCtx = adv.nextCtx;
      const nextOverlay = activeOverlayRoot || (overlayMap.has(node) ? node : null);

      if (node.tagName === 'SLOT' && typeof node.assignedNodes === 'function') {{
        const assigned = node.assignedNodes({{ flatten: true }});
        if (assigned.length > 0) {{
          for (const an of assigned) walk(an, nextClip, nextOverlay, nextCarouselCtx);
          return;
        }}
      }}

      if (node.shadowRoot) {{
        for (let sc = node.shadowRoot.firstChild; sc; sc = sc.nextSibling) {{
          walk(sc, nextClip, nextOverlay, nextCarouselCtx);
        }}
      }}

      if (node.tagName === 'IFRAME') {{
        try {{
          if (node.contentDocument && node.contentDocument.body) {{
            walk(node.contentDocument.body, nextClip, nextOverlay, nextCarouselCtx);
          }}
        }} catch (_) {{}}
      }}

      for (let child = node.firstChild; child; child = child.nextSibling) {{
        if (node.shadowRoot && child.assignedSlot) continue;
        walk(child, nextClip, nextOverlay, nextCarouselCtx);
      }}
      return;
    }}

    if (node.nodeType !== 3) return;
    const rawText = (node.nodeValue || '').replace(/\s+/g, ' ').trim();
    if (!rawText) return;

    const parent = node.parentElement;
    if (!parent) return;
    const ps = getStyle(parent);
    if (parseFloat(ps.fontSize || '14') <= 0.5) {{
      hiddenSkipped++;
      return;
    }}

    let vis;
    if (carouselCtx && carouselCtx.collapsedSlide) {{
      vis = checkElementOrTextVisibility(scene, parent, null, clipBox, activeOverlayRoot, carouselCtx);
    }} else if (parent.childNodes.length === 1) {{
      const pr = rectInViewport(parent);
      vis = checkElementOrTextVisibility(scene, parent, pr, clipBox, activeOverlayRoot, carouselCtx);
      if (ps.display !== 'inline' && (!vis.visible || vis.overlayBlocked)) {{
        const doc = node.ownerDocument || document;
        const range = doc.createRange();
        range.selectNodeContents(node);
        const rawRangeRect = range.getBoundingClientRect();
        const {{ ox, oy }} = getDocOffset(doc);
        const tr = {{
          left: rawRangeRect.left + ox,
          top: rawRangeRect.top + oy,
          right: rawRangeRect.right + ox,
          bottom: rawRangeRect.bottom + oy,
          width: rawRangeRect.width,
          height: rawRangeRect.height
        }};
        vis = checkElementOrTextVisibility(scene, parent, tr, clipBox, activeOverlayRoot, carouselCtx);
      }}
    }} else {{
      const doc = node.ownerDocument || document;
      const range = doc.createRange();
      range.selectNodeContents(node);
      const rawRangeRect = range.getBoundingClientRect();
      const {{ ox, oy }} = getDocOffset(doc);
      const tr = {{
        left: rawRangeRect.left + ox,
        top: rawRangeRect.top + oy,
        right: rawRangeRect.right + ox,
        bottom: rawRangeRect.bottom + oy,
        width: rawRangeRect.width,
        height: rawRangeRect.height
      }};
      vis = checkElementOrTextVisibility(scene, parent, tr, clipBox, activeOverlayRoot, carouselCtx);
    }}
    if (!vis.visible) {{
      if (vis.reason === 'occluded') occludedSkipped++;
      else hiddenSkipped++;
      return;
    }}
    const occ = {{ permBlocked: false, overlayBlocked: vis.overlayBlocked }};

    if (activeOverlayRoot) {{
      const ovEntry = overlayMap.get(activeOverlayRoot);
      if (ovEntry) {{
        ovEntry.parts.push(rawText);
        const href = findClosestAnchorHref(parent);
        if (href && !ovEntry.linksMap.has(href)) {{
          ovEntry.linksMap.set(href, rawText);
        }}
      }}
      return;
    }}

    if (occ.overlayBlocked && !INCLUDE_UNDER_OVERLAY) {{
      occludedSkipped++;
      return;
    }}

    if (MAIN_CONTENT_ONLY && isBoilerplateContainer(parent)) {{
      hiddenSkipped++;
      return;
    }}

    const blockEl = findSemanticBlock(parent);
    let entry = blockMap.get(blockEl);
    if (!entry) {{
      const br = rectInViewport(blockEl);
      entry = {{
        tag: blockEl.tagName.toLowerCase(),
        parts: [],
        href: findClosestAnchorHref(blockEl),
        rect: {{ x: round1(br.left), y: round1(br.top), w: round1(br.width), h: round1(br.height) }},
        under_overlay: occ.overlayBlocked
      }};
      blockMap.set(blockEl, entry);
      blockOrder.push(entry);
    }} else if (occ.overlayBlocked) {{
      entry.under_overlay = true;
    }}
    entry.parts.push(rawText);
  }}

  if (document.body) {{
    walk(document.body, null, null, null);
  }}

  const mainBlocks = [];
  for (const b of blockOrder) {{
    const text = b.parts.join(' ').replace(/\s+/g, ' ').trim();
    if (!text) continue;
    mainBlocks.push({{
      tag: b.tag,
      text,
      href: b.href,
      rect: b.rect,
      under_overlay: b.under_overlay
    }});
    if (MAX_BLOCKS > 0 && mainBlocks.length >= MAX_BLOCKS) break;
  }}

  const overlays = [];
  for (const [ovNode, ov] of overlayMap.entries()) {{
    const imageUrlsSet = new Set();
    try {{
      const imgs = ovNode.querySelectorAll ? ovNode.querySelectorAll('img') : [];
      for (const img of imgs) {{
        const ir = rectInViewport(img);
        if (ir.width < 100 || ir.height < 40) continue;
        const cs = getComputedStyle(img);
        if (cs.display === 'none' || cs.visibility === 'hidden' || parseFloat(cs.opacity) <= 0.02) continue;
        const src = (img.currentSrc || img.src || '').trim();
        if (src && !src.startsWith('data:image/gif;base64,R0lGOD') && imageUrlsSet.size < 6) {{
          imageUrlsSet.add(src);
        }}
        const alt = (img.alt || '').trim();
        if (alt && !ov.parts.includes(alt)) {{
          ov.parts.push(alt);
        }}
      }}
      const bgNodes = ovNode.querySelectorAll ? [ovNode, ...Array.from(ovNode.querySelectorAll('*')).slice(0, 64)] : [ovNode];
      for (const bn of bgNodes) {{
        if (imageUrlsSet.size >= 6) break;
        const cs = getComputedStyle(bn);
        const bg = cs && cs.backgroundImage;
        if (!bg || bg === 'none' || !bg.includes('url(')) continue;
        const br = rectInViewport(bn);
        if (br.width < 100 || br.height < 40) continue;
        const m = bg.match(/url\(["']?([^"')]+)["']?\)/);
        if (m && m[1] && !m[1].startsWith('data:image/gif;base64,R0lGOD')) {{
          imageUrlsSet.add(m[1]);
        }}
      }}
    }} catch (_e) {{}}
    const text = ov.parts.join(' ').replace(/\s+/g, ' ').trim();
    const image_urls = Array.from(imageUrlsSet);
    if (!text && image_urls.length === 0) continue;
    const alnumLen = text.replace(/[^a-zA-Z0-9]/g, '').length;
    const image_only = image_urls.length > 0 && alnumLen < 16;
    const links = Array.from(ov.linksMap.entries()).map(([href, ltext]) => ({{ text: ltext, href }}));
    overlays.push({{
      kind: ov.kind,
      selector_hint: ov.selector_hint,
      rect: ov.rect,
      text,
      links,
      image_urls,
      image_only
    }});
  }}

  return {{
    main_blocks: mainBlocks,
    overlays,
    stats: {{
      total_dom_elements: allElements.length,
      hidden_elements_skipped: hiddenSkipped,
      occluded_elements_skipped: occludedSkipped,
      main_blocks_count: mainBlocks.length,
      overlays_count: overlays.length
    }}
  }};
}})()"#
    )
}

/// Serializes full DOM HTML and/or visible-only structural HTML (including open Shadow DOM
/// and accessible same-origin `<iframe>` documents).
pub fn build_html_extract_js(opts: &HtmlExtractOptions) -> String {
    let include_html = opts.include_html;
    let include_visible = opts.include_visible_html;
    let include_shadow = opts.include_shadow_dom;
    let include_iframes = opts.include_iframes;
    let strip_overlays = opts.strip_overlays_from_visible_html;
    let include_under = opts.include_under_overlay;
    let compact_attrs = opts.compact_attributes;

    format!(
        r#"(() => {{
  const INCLUDE_HTML = {include_html};
  const INCLUDE_VISIBLE = {include_visible};
  const INCLUDE_SHADOW = {include_shadow};
  const INCLUDE_IFRAMES = {include_iframes};
  const STRIP_OVERLAYS = {strip_overlays};
  const INCLUDE_UNDER_OVERLAY = {include_under};
  const COMPACT_ATTRS = {compact_attrs};

  const VOID_TAGS = new Set([
    'AREA', 'BASE', 'BR', 'COL', 'EMBED', 'HR', 'IMG', 'INPUT',
    'LINK', 'META', 'PARAM', 'SOURCE', 'TRACK', 'WBR'
  ]);
  const COMPACT_ATTR_ALLOW = new Set([
    'id', 'class', 'href', 'src', 'alt', 'title', 'name', 'type', 'value',
    'placeholder', 'role', 'aria-label', 'data-testid', 'colspan', 'rowspan',
    'shadowrootmode', 'data-anthobrowse-frame'
  ]);

  function escText(s) {{
    return String(s).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
  }}
  function escAttr(s) {{
    return String(s).replace(/&/g, '&amp;').replace(/"/g, '&quot;').replace(/</g, '&lt;');
  }}
  function serializeAttrs(el, compact) {{
    if (!el.attributes || !el.attributes.length) return '';
    let out = '';
    for (const a of el.attributes) {{
      if (compact && !COMPACT_ATTR_ALLOW.has(a.name.toLowerCase())) continue;
      out += ' ' + a.name + '="' + escAttr(a.value) + '"';
    }}
    return out;
  }}

  function serializeFullNode(node, rawParentTag) {{
    if (!node) return '';
    if (node.nodeType === 3) {{
      if (rawParentTag === 'SCRIPT' || rawParentTag === 'STYLE') return node.nodeValue || '';
      return escText(node.nodeValue || '');
    }}
    if (node.nodeType !== 1) return '';
    const tag = node.tagName;
    const tagLower = tag.toLowerCase();
    const open = '<' + tagLower + serializeAttrs(node, false) + '>';
    if (VOID_TAGS.has(tag)) return open;

    let inner = '';
    if (INCLUDE_SHADOW && node.shadowRoot) {{
      inner += '<template shadowrootmode="open">';
      for (let sc = node.shadowRoot.firstChild; sc; sc = sc.nextSibling) {{
        inner += serializeFullNode(sc, 'TEMPLATE');
      }}
      inner += '</template>';
    }}
    if (INCLUDE_IFRAMES && tag === 'IFRAME') {{
      try {{
        const idoc = node.contentDocument;
        if (idoc && idoc.documentElement) {{
          inner += '<template data-anthobrowse-frame="same-origin">'
            + serializeFullNode(idoc.documentElement, 'TEMPLATE')
            + '</template>';
        }}
      }} catch (_) {{}}
    }}
    for (let ch = node.firstChild; ch; ch = ch.nextSibling) {{
      inner += serializeFullNode(ch, tag);
    }}
    return open + inner + '</' + tagLower + '>';
  }}

  let fullHtml = null;
  if (INCLUDE_HTML && document.documentElement) {{
    fullHtml = '<!DOCTYPE html>' + serializeFullNode(document.documentElement, null);
  }}

  let visibleHtml = null;
  if (INCLUDE_VISIBLE && document.body) {{
    {SHARED_VISIBILITY_HELPERS_JS}
    const VIS_SKIP_TAGS = new Set(['SCRIPT', 'STYLE', 'NOSCRIPT', 'TEMPLATE', 'SVG', 'svg', 'CANVAS', 'HEAD']);
    const LEAF_KEEP_TAGS = new Set(['IMG', 'BR', 'HR', 'INPUT', 'SELECT', 'TEXTAREA', 'VIDEO', 'AUDIO']);
    const scene = buildScene(VIS_SKIP_TAGS, true);

    function isNodePointVisible(el, clipBox, activeOverlayRoot, carouselCtx) {{
      const r = rectInViewport(el);
      const vis = checkElementOrTextVisibility(scene, el, r, clipBox, activeOverlayRoot, carouselCtx);
      if (!vis.visible) return false;
      if (vis.overlayBlocked && !INCLUDE_UNDER_OVERLAY) return false;
      return true;
    }}

    function serializeVisibleNode(node, clipBox, activeOverlayRoot, carouselCtx) {{
      if (!node) return '';
      if (node.nodeType === 3) {{
        const rawText = (node.nodeValue || '').replace(/\s+/g, ' ');
        if (!rawText.trim()) return '';
        const parent = node.parentElement;
        if (!parent) return '';
        const ps = getStyle(parent);
        if (ps.visibility === 'hidden' || ps.visibility === 'collapse') {{
          const inheritedFromSlide = !!(carouselCtx && carouselCtx.slideVisHidden && (!parent.style || parent.style.visibility !== 'hidden'));
          if (!inheritedFromSlide) return '';
        }}
        if (parseFloat(ps.fontSize || '14') <= 0.5) return '';
        let vis;
        if (carouselCtx && carouselCtx.collapsedSlide) {{
          vis = checkElementOrTextVisibility(scene, parent, null, clipBox, activeOverlayRoot, carouselCtx);
        }} else if (parent.childNodes.length === 1) {{
          const pr = rectInViewport(parent);
          vis = checkElementOrTextVisibility(scene, parent, pr, clipBox, activeOverlayRoot, carouselCtx);
          if (ps.display !== 'inline' && (!vis.visible || vis.overlayBlocked)) {{
            const doc = node.ownerDocument || document;
            const range = doc.createRange();
            range.selectNodeContents(node);
            const rr = range.getBoundingClientRect();
            const {{ ox, oy }} = getDocOffset(doc);
            const tr = {{ left: rr.left + ox, top: rr.top + oy, right: rr.right + ox, bottom: rr.bottom + oy, width: rr.width, height: rr.height }};
            vis = checkElementOrTextVisibility(scene, parent, tr, clipBox, activeOverlayRoot, carouselCtx);
          }}
        }} else {{
          const doc = node.ownerDocument || document;
          const range = doc.createRange();
          range.selectNodeContents(node);
          const rr = range.getBoundingClientRect();
          const {{ ox, oy }} = getDocOffset(doc);
          const tr = {{ left: rr.left + ox, top: rr.top + oy, right: rr.right + ox, bottom: rr.bottom + oy, width: rr.width, height: rr.height }};
          vis = checkElementOrTextVisibility(scene, parent, tr, clipBox, activeOverlayRoot, carouselCtx);
        }}
        if (!vis.visible) return '';
        if (vis.overlayBlocked && !INCLUDE_UNDER_OVERLAY) return '';
        return escText(rawText);
      }}
      if (node.nodeType !== 1) return '';
      const tag = node.tagName;
      if (VIS_SKIP_TAGS.has(tag)) return '';
      if (tag === 'INPUT' && (node.type || '').toLowerCase() === 'hidden') return '';
      const s = getStyle(node);
      if (isElementSelfHidden(node, s, true, carouselCtx, !!(scene.disclosureMap && (scene.disclosureMap.has(node) || isScrollRevealEl(node, s))), !!(scene.hasFixedDescendant && scene.hasFixedDescendant.has(node)))) return '';
      if (STRIP_OVERLAYS && scene.overlayMap.has(node)) return '';

      const adv = advanceClipAndCarousel(scene, node, s, clipBox, carouselCtx, activeOverlayRoot);
      if (!adv) return '';
      const nextClip = adv.nextClip;
      const nextCarouselCtx = adv.nextCtx;
      const nextOverlay = activeOverlayRoot || (scene.overlayMap.has(node) ? node : null);

      const tagLower = tag.toLowerCase();
      const open = '<' + tagLower + serializeAttrs(node, COMPACT_ATTRS) + '>';
      if (VOID_TAGS.has(tag)) {{
        return (tag === 'BR' || tag === 'HR' || isNodePointVisible(node, nextClip, nextOverlay, nextCarouselCtx)) ? open : '';
      }}

      let inner = '';
      if (tag === 'SLOT' && typeof node.assignedNodes === 'function') {{
        const assigned = node.assignedNodes({{ flatten: true }});
        if (assigned.length > 0) {{
          for (const an of assigned) inner += serializeVisibleNode(an, nextClip, nextOverlay, nextCarouselCtx);
          return inner ? (open + inner + '</' + tagLower + '>') : '';
        }}
      }}
      if (INCLUDE_SHADOW && node.shadowRoot) {{
        let shadowInner = '';
        for (let sc = node.shadowRoot.firstChild; sc; sc = sc.nextSibling) {{
          shadowInner += serializeVisibleNode(sc, nextClip, nextOverlay, nextCarouselCtx);
        }}
        if (shadowInner) inner += '<template shadowrootmode="open">' + shadowInner + '</template>';
      }}
      if (INCLUDE_IFRAMES && tag === 'IFRAME') {{
        try {{
          const idoc = node.contentDocument;
          if (idoc && idoc.body) {{
            const fBody = serializeVisibleNode(idoc.body, nextClip, nextOverlay, nextCarouselCtx);
            if (fBody) inner += '<template data-anthobrowse-frame="same-origin">' + fBody + '</template>';
          }}
        }} catch (_) {{}}
      }}
      for (let ch = node.firstChild; ch; ch = ch.nextSibling) {{
        if (node.shadowRoot && ch.assignedSlot) continue;
        inner += serializeVisibleNode(ch, nextClip, nextOverlay, nextCarouselCtx);
      }}

      if (!inner) {{
        if (LEAF_KEEP_TAGS.has(tag) && isNodePointVisible(node, nextClip, nextOverlay, nextCarouselCtx)) {{
          return open + '</' + tagLower + '>';
        }}
        return '';
      }}
      return open + inner + '</' + tagLower + '>';
    }}

    const visBody = serializeVisibleNode(document.body, null, null, null) || '<body></body>';
    const titleHtml = document.title ? ('<title>' + escText(document.title) + '</title>') : '';
    visibleHtml = '<!DOCTYPE html><html><head><meta charset="utf-8">' + titleHtml + '</head>' + visBody + '</html>';
  }}

  return {{ html: fullHtml, visible_html: visibleHtml }};
}})()"#
    )
}

pub const STRIP_TRANSIENT_OVERLAYS_JS: &str = r#"(() => {
  const vw = window.innerWidth || 1920;
  const vh = window.innerHeight || 1080;
  const toHide = new Set();

  const isTransparentColor = (c) => {
    if (!c || c === 'transparent') return true;
    const m = c.match(/^rgba?\(([^)]+)\)$/i);
    if (!m) return false;
    const parts = m[1].split(',').map((p) => p.trim());
    return parts.length === 4 && parseFloat(parts[3]) === 0;
  };

  const hasVisibleOrPaintedContent = (el, s) => {
    if (['IFRAME', 'IMG', 'SVG', 'CANVAS', 'VIDEO'].includes(el.tagName)) return true;
    if (!isTransparentColor(s.backgroundColor)) return true;
    if (s.backgroundImage && s.backgroundImage !== 'none') return true;
    if (s.backdropFilter && s.backdropFilter !== 'none') return true;
    if ((el.innerText || '').trim().length > 0) return true;
    return el.querySelector('img, svg, iframe, button, input, video, canvas') !== null;
  };

  const parentVisual = (node) => {
    if (!node) return null;
    if (node.parentElement) return node.parentElement;
    const root = node.getRootNode && node.getRootNode();
    return (root && root.host) ? root.host : null;
  };

  const isNavChromeNode = (el, pos, r, ariaModal, role) => {
    if (ariaModal || role === 'dialog' || role === 'alertdialog') return false;
    if (el.tagName === 'HEADER' || el.tagName === 'NAV') return true;
    if ((pos === 'fixed' || pos === 'sticky') && r.top <= 12 && r.width >= vw * 0.7 && r.height <= 130) {
      if (el.querySelector('header, nav') !== null) return true;
      const links = el.querySelectorAll('a[href]').length;
      if (links >= 3 && !/(cookie|consent|gdpr|privacy|accept all|reject)/i.test(el.innerText || '')) {
        return true;
      }
    }
    return false;
  };

  const scanRoot = (root) => {
    if (!root) return;
    for (const el of root.querySelectorAll('*')) {
      if (el.shadowRoot) scanRoot(el.shadowRoot);
      if (el.tagName === 'HTML' || el.tagName === 'BODY') continue;
      const win = (el.ownerDocument && el.ownerDocument.defaultView) || window;
      const s = win.getComputedStyle(el);
      if (s.display === 'none' || s.visibility === 'hidden' || s.visibility === 'collapse' || parseFloat(s.opacity || '1') <= 0.02) continue;
      const pos = s.position;
      const role = (el.getAttribute('role') || '').toLowerCase();
      const ariaModal = el.getAttribute('aria-modal') === 'true';
      const r = el.getBoundingClientRect();
      if (r.width <= 1 || r.height <= 1) continue;
      const onW = Math.max(0, Math.min(r.right, vw) - Math.max(r.left, 0));
      const onH = Math.max(0, Math.min(r.bottom, vh) - Math.max(r.top, 0));
      if (onW <= 20 || onH <= 20) continue;
      if (isNavChromeNode(el, pos, r, ariaModal, role)) continue;

      const onAreaRatio = (onW * onH) / Math.max(1, vw * vh);
      const z = parseInt(s.zIndex || '0', 10) || 0;

      if (ariaModal || role === 'dialog' || role === 'alertdialog') {
        if (!hasVisibleOrPaintedContent(el, s)) continue;
        let target = el;
        let p = parentVisual(el);
        while (p && p.tagName !== 'BODY' && p.tagName !== 'HTML') {
          if (p.tagName === 'HEADER' || p.tagName === 'NAV') break;
          const pWin = (p.ownerDocument && p.ownerDocument.defaultView) || window;
          const ps = pWin.getComputedStyle(p);
          const pz = parseInt(ps.zIndex || '0', 10) || 0;
          if ((ps.position === 'fixed' || ps.position === 'sticky') && pz >= 100) {
            target = p;
          }
          p = parentVisual(p);
        }
        toHide.add(target);
      } else if (
        (pos === 'fixed' || pos === 'sticky')
        && hasVisibleOrPaintedContent(el, s)
        && (
          (z >= 100 && (
            onAreaRatio >= 0.14
            || onH >= vh * 0.85
            || (onW >= vw * 0.7 && onH >= 70 && onH <= 360 && (r.bottom >= vh - 30 || r.top <= 30))
          ))
          || (pos === 'fixed' && z >= 500 && onW >= 250 && onH >= 110)
        )
      ) {
        toHide.add(el);
      }
    }
  };
  scanRoot(document);

  for (const el of toHide) {
    el.setAttribute('data-anthobrowse-stripped', el.style.display || '');
    const win = (el.ownerDocument && el.ownerDocument.defaultView) || window;
    if (win.getComputedStyle(el).position === 'fixed') {
      // A fixed element is out of flow, so hiding it in place paints the same page as removing
      // it. Removing it can hang the page: jQuery measures a `display: none` element by rewriting
      // its style, and a site script that measures on every style change then never returns.
      el.style.setProperty('visibility', 'hidden', 'important');
      el.style.setProperty('opacity', '0', 'important');
      el.style.setProperty('pointer-events', 'none', 'important');
    } else {
      el.style.setProperty('display', 'none', 'important');
    }
  }
  document.documentElement.style.setProperty('overflow', 'visible', 'important');
  if (document.body) document.body.style.setProperty('overflow', 'visible', 'important');
  return toHide.size;
})()"#;

/// Shared CSS selector for common scroll-reveal libraries (`WOW.js`, `AOS`, `SAL`, etc.).
pub const SCROLL_REVEAL_SELECTOR: &str =
    ".wow, [data-aos], [data-sal], [data-scroll], [data-animate], .aos-init, .scroll-reveal";

/// Injects an instant-duration stylesheet so CSS transitions and scroll-reveal animations
/// finish immediately during 0-FPS sweeps instead of remaining stuck mid-fade.
pub const INSTANT_CSS_TRANSITIONS_JS: &str = r#"(() => {
  if (!document.getElementById('__anthobrowse_instant_css')) {
    const st = document.createElement('style');
    st.id = '__anthobrowse_instant_css';
    st.textContent = '*, *::before, *::after { transition-duration: 0.001s !important; transition-delay: 0s !important; animation-duration: 0.001s !important; animation-delay: 0s !important; scroll-behavior: auto !important; }';
    (document.head || document.documentElement).appendChild(st);
  }
})()"#;

/// Reusable read-only JS helper that detects the dominant inner vertical scroll container
/// when `documentElement.scrollHeight` does not scroll (e.g., Canva embeds, Notion, dashboards).
pub const DOMINANT_SCROLLER_HELPER_JS: &str = r#"
  const findDominantScroller = () => {
    const vw = Math.max(1, window.innerWidth || document.documentElement.clientWidth || 1920);
    const vh = Math.max(1, window.innerHeight || document.documentElement.clientHeight || 1080);
    const winDh = Math.max(
      vh,
      document.documentElement ? document.documentElement.scrollHeight : vh,
      document.body ? document.body.scrollHeight : vh
    );
    if (winDh > vh + 40) return null;
    let bestEl = null, bestScore = 0;
    for (const el of document.querySelectorAll('div, main, section, article')) {
      const ch = el.clientHeight, sh = el.scrollHeight;
      if (ch < vh * 0.4 || el.clientWidth < vw * 0.3 || sh <= ch + 80) continue;
      const oy = getComputedStyle(el).overflowY;
      if (oy !== 'auto' && oy !== 'scroll' && oy !== 'overlay') continue;
      const score = sh * el.clientWidth;
      if (score > bestScore) { bestScore = score; bestEl = el; }
    }
    return bestEl;
  };
"#;

/// Build a zero-mutation JS snippet that checks a list of visible trigger selectors using
/// Anthobrowse's disclosure rules (`details`, tabs, `aria-controls`, `aria-expanded`,
/// `data-bs-target`, accordion siblings, non-form info modals) and reports compact metadata
/// (and optional capped text) for any collapsed/hidden panel already present in the DOM.
pub fn build_disclosure_hints_js(
    selectors: &[String],
    include_text: bool,
    max_panel_text: usize,
) -> String {
    let sels_json = serde_json::to_string(selectors).unwrap_or_else(|_| "[]".to_string());
    let inc = if include_text { "true" } else { "false" };
    format!(
        r#"(() => {{
  {DEEP_QUERY_HELPERS_JS}
  const SELECTORS = {sels_json};
  const INCLUDE_TEXT = {inc};
  const MAX_TEXT = {max_panel_text};
  const READ_MORE_RE = /^(?:read\s+more|show\s+more|view\s+more|see\s+more|more\s+details|view\s+all)(?:\s*[»›>+.\u2026]+)?$/i;
  const COOKIE_RE = /\b(?:cookie|consent|gdpr|privacy\s+preference|accept\s+all|reject\s+all|manage\s+preferences)\b/i;

  const isCollapsed = (el) => {{
    if (!el || el.nodeType !== 1) return false;
    const s = getComputedStyle(el);
    if (s.display === 'none' || el.hasAttribute('hidden')) return true;
    if (s.visibility === 'hidden' || s.visibility === 'collapse') return true;
    if (parseFloat(s.opacity || '1') <= 0.01) return true;
    const oy = s.overflowY || s.overflow;
    const r = el.getBoundingClientRect();
    return ['hidden', 'clip'].includes(oy) && r.height <= 1.5;
  }};

  const isNonFormModal = (el) => {{
    if (el.querySelector('form, input:not([type="hidden"]), textarea, select')) return false;
    const idCls = (el.id || '') + ' ' + (typeof el.className === 'string' ? el.className : '');
    const txt = (el.textContent || '').replace(/\s+/g, ' ').trim();
    if (txt.length < 15) return false;
    return !COOKIE_RE.test(idCls + ' ' + txt.slice(0, 300));
  }};

  const resolveById = (anchor, id) => {{
    if (!id) return null;
    const rn = anchor.getRootNode && anchor.getRootNode();
    if (rn && typeof rn.getElementById === 'function') {{
      const hit = rn.getElementById(id);
      if (hit) return hit;
    }}
    return document.getElementById(id);
  }};

  const cleanPanelText = (el) => {{
    let out = '';
    const collect = (node) => {{
      for (const ch of node.childNodes) {{
        if (ch.nodeType === 3) out += ch.textContent || '';
        else if (ch.nodeType === 1) {{
          const t = (ch.tagName || '').toUpperCase();
          if (t === 'SCRIPT' || t === 'STYLE' || t === 'NOSCRIPT' || t === 'SVG' || t === 'TEMPLATE') continue;
          if (t === 'BR') {{ out += ' '; continue; }}
          const isBlk = t === 'DIV' || t === 'P' || t === 'LI' || t === 'TD' || t === 'TH' || /^H[1-6]$/.test(t);
          if (isBlk && out && /\S$/.test(out)) out += ' ';
          collect(ch);
          if (isBlk && out && /\S$/.test(out)) out += ' ';
        }}
      }}
    }};
    collect(el);
    return out.replace(/\s+/g, ' ').trim();
  }};

  const out = [];
  for (const sel of SELECTORS) {{
    if (!sel) continue;
    const el = deepQuerySelector(sel);
    if (!el) continue;
    const tag = (el.tagName || '').toUpperCase();
    const role = String(el.getAttribute('role') || '').toLowerCase();
    const bsToggle = String(el.getAttribute('data-bs-toggle') || el.getAttribute('data-toggle') || '').toLowerCase();
    const ariaPopup = String(el.getAttribute('aria-haspopup') || '').toLowerCase();
    if (['dropdown', 'tooltip', 'popover', 'offcanvas'].includes(bsToggle) || ariaPopup === 'menu') continue;

    let panel = null;
    let kind = '';

    if (tag === 'SUMMARY' && el.parentElement && el.parentElement.tagName === 'DETAILS' && !el.parentElement.open) {{
      panel = el.parentElement;
      kind = 'details';
    }} else {{
      const isTab = role === 'tab' || bsToggle === 'tab' || bsToggle === 'pill';
      const isCollapse = el.hasAttribute('aria-expanded') || bsToggle === 'collapse';
      const isModalTrig = bsToggle === 'modal' || /\bopen-modal\b/i.test(String(el.className || ''));

      const ids = [];
      const ac = el.getAttribute('aria-controls');
      if (ac) for (const tok of ac.trim().split(/\s+/)) if (tok) ids.push(tok);
      for (const attr of ['data-bs-target', 'data-target', 'href']) {{
        const v = el.getAttribute(attr);
        if (v && v.startsWith('#') && v.length > 1) ids.push(v.slice(1));
      }}
      for (const tid of ids) {{
        const tgt = resolveById(el, tid);
        if (tgt && tgt !== el && !tgt.contains(el) && isCollapsed(tgt)) {{
          const mRole = String(tgt.getAttribute('role') || '').toLowerCase();
          const isModal = isModalTrig || mRole === 'dialog' || mRole === 'alertdialog' || tgt.getAttribute('aria-modal') === 'true' || /\bmodal\b/i.test(String(tgt.className || ''));
          if (isModal && !isNonFormModal(tgt)) continue;
          panel = tgt;
          kind = isModal ? 'modal' : (isTab ? 'tab' : 'collapse');
          break;
        }}
      }}
      if (!panel && (isCollapse || isTab)) {{
        let sib = el.nextElementSibling;
        if (!sib && el.parentElement && (/^H[1-6]$|^DT$/.test(el.parentElement.tagName) || el.parentElement.childElementCount === 1)) {{
          sib = el.parentElement.nextElementSibling;
        }}
        if (sib && !['BUTTON', 'A', 'INPUT', 'SELECT'].includes(sib.tagName) && isCollapsed(sib)) {{
          panel = sib;
          kind = isTab ? 'tab' : 'collapse';
        }}
      }}
      if (!panel && (tag === 'BUTTON' || tag === 'A' || role === 'button')) {{
        const label = (el.innerText || el.getAttribute('aria-label') || '').replace(/\s+/g, ' ').trim();
        if (label && READ_MORE_RE.test(label)) {{
          const sib = el.nextElementSibling || (el.parentElement ? el.parentElement.nextElementSibling : null);
          if (sib && !['BUTTON', 'A', 'INPUT', 'SELECT'].includes(sib.tagName) && isCollapsed(sib)) {{
            panel = sib;
            kind = 'collapse';
          }}
        }}
      }}
    }}

    if (!panel) continue;
    const rawText = kind === 'details'
      ? cleanPanelText(panel).replace(cleanPanelText(el), '').trim()
      : cleanPanelText(panel);
    if (rawText.length < 2) continue;
    const items = panel.querySelectorAll('li, tr, [role="option"], [role="listitem"], article').length;
    const entry = {{
      selector: sel,
      kind,
      panel_chars: rawText.length,
      panel_items: items,
    }};
    if (INCLUDE_TEXT) {{
      entry.panel_text = rawText.slice(0, MAX_TEXT);
    }}
    out.push(entry);
  }}
  return out;
}})()"#
    )
}
