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

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VisibleExtractOptions {
    #[serde(default = "default_true")]
    pub include_under_overlay: bool,
    #[serde(default = "default_max_blocks")]
    pub max_blocks: usize,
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

  function getStyle(el) {
    const win = (el.ownerDocument && el.ownerDocument.defaultView) || window;
    return win.getComputedStyle(el);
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
  function collectDeepElements() {
    const list = [];
    const walkRoot = (root, ox, oy) => {
      if (!root) return;
      for (const el of root.querySelectorAll('*')) {
        list.push(el);
        if (el.shadowRoot) {
          walkRoot(el.shadowRoot, ox, oy);
        }
        if (el.tagName === 'IFRAME') {
          try {
            const idoc = el.contentDocument;
            if (idoc) {
              const ir = el.getBoundingClientRect();
              const is = getStyle(el);
              const nextOx = ox + ir.left + (parseFloat(is.borderLeftWidth) || 0) + (parseFloat(is.paddingLeft) || 0);
              const nextOy = oy + ir.top + (parseFloat(is.borderTopWidth) || 0) + (parseFloat(is.paddingTop) || 0);
              const frameClip = { left: ir.left + ox, top: ir.top + oy, right: ir.right + ox, bottom: ir.bottom + oy, width: ir.width, height: ir.height };
              frameInfoMap.set(idoc, { host: el, ox: nextOx, oy: nextOy, clip: frameClip });
              walkRoot(idoc, nextOx, nextOy);
            }
          } catch (_) {}
        }
      }
    };
    walkRoot(document, 0, 0);
    return list;
  }

  function getDocOffset(doc) {
    const info = frameInfoMap.get(doc);
    return info ? { ox: info.ox, oy: info.oy } : { ox: 0, oy: 0 };
  }

  function rectInViewport(el) {
    const r = el.getBoundingClientRect();
    const { ox, oy } = getDocOffset(el.ownerDocument);
    return { left: r.left + ox, top: r.top + oy, right: r.right + ox, bottom: r.bottom + oy, width: r.width, height: r.height };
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
    let cur = desc;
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

  const zOrderCache = new Map();
  function effectiveZOrder(el) {
    const cached = zOrderCache.get(el);
    if (cached) return cached;
    const chain = [];
    let cur = el;
    while (cur && cur.nodeType === 1) {
      const s = getStyle(cur);
      const pos = s.position;
      const zRaw = s.zIndex;
      const z = (zRaw && zRaw !== 'auto') ? parseInt(zRaw, 10) : 0;
      const creates = (pos !== 'static' && zRaw !== 'auto')
        || pos === 'fixed'
        || pos === 'sticky'
        || parseFloat(s.opacity || '1') < 1
        || (s.transform && s.transform !== 'none')
        || s.isolation === 'isolate';
      if (creates) chain.unshift(isNaN(z) ? 0 : z);
      cur = parentVisual(cur);
    }
    const res = chain.length ? chain : [0];
    zOrderCache.set(el, res);
    return res;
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

  function buildScene(skipTags) {
    const allElements = collectDeepElements();
    const domIndexMap = new Map();
    allElements.forEach((node, idx) => domIndexMap.set(node, idx));

    const opaqueBoxes = [];
    const overlayRoots = [];

    for (const node of allElements) {
      if (node.tagName === 'HTML' || node.tagName === 'BODY') continue;
      if (skipTags && skipTags.has(node.tagName)) continue;
      const s = getStyle(node);
      if (s.display === 'none' || s.visibility === 'hidden' || s.visibility === 'collapse') continue;
      if (parseFloat(s.opacity || '1') <= 0.02) continue;
      const r = rectInViewport(node);
      if (r.width <= 0 || r.height <= 0) continue;

      if (!isTransparentBg(s.backgroundColor)) {
        opaqueBoxes.push({ node, rect: r });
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

    return { allElements, domIndexMap, opaqueBoxes, overlayMap };
  }

  function testPointOcclusion(scene, targetEl, px, py, activeOverlayRoot) {
    let permBlocked = false;
    let overlayBlocked = false;
    const overlayHints = [];

    for (const cand of scene.opaqueBoxes) {
      const other = cand.node;
      if (other === targetEl || visualContains(targetEl, other) || visualContains(other, targetEl)) continue;
      const r = cand.rect;
      if (px < r.left || px > r.right || py < r.top || py > r.bottom) continue;
      if (compareStacking(other, targetEl, scene.domIndexMap) > 0) {
        if (!activeOverlayRoot && isTransientOverlay(other, targetEl)) {
          overlayBlocked = true;
          overlayHints.push(other.id ? ('#' + other.id) : other.tagName.toLowerCase());
        } else {
          permBlocked = true;
          break;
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
          if (!activeOverlayRoot && isTransientOverlay(hit, targetEl)) {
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

  function isElementSelfHidden(el, s, allowVisibilityOverride) {
    if (s.display === 'none') return true;
    if (!allowVisibilityOverride && (s.visibility === 'hidden' || s.visibility === 'collapse')) return true;
    if (parseFloat(s.opacity || '1') <= 0.01) return true;
    if (s.clip === 'rect(0px, 0px, 0px, 0px)' || (s.clipPath && s.clipPath.includes('inset(50%)'))) return true;
    const ox = s.overflowX || s.overflow;
    const oy = s.overflowY || s.overflow;
    const clipsSelf = ['hidden', 'clip'].includes(ox) || ['hidden', 'clip'].includes(oy);
    const r = rectInViewport(el);
    if (clipsSelf && (r.width <= 1.5 || r.height <= 1.5)) return true;
    if (r.right <= -50 || r.bottom <= -50) return true;
    return false;
  }
"#;

pub fn build_visibility_query_js(selectors: &[&str]) -> String {
    let selectors_json = json!(selectors).to_string();
    format!(
        r#"(() => {{
  const SELECTORS = {selectors_json};
  {DEEP_QUERY_HELPERS_JS}
  {SHARED_VISIBILITY_HELPERS_JS}

  const scene = buildScene(null);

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
    let parent = parentVisual(el);
    while (parent && parent.nodeType === 1 && parent !== document.body && parent !== document.documentElement) {{
      const ps = getStyle(parent);
      const ox = ps.overflowX || ps.overflow;
      const oy = ps.overflowY || ps.overflow;
      if (parent.tagName === 'IFRAME' || ['hidden', 'clip', 'scroll', 'auto'].includes(ox) || ['hidden', 'clip', 'scroll', 'auto'].includes(oy)) {{
        clipped = intersectRect(clipped, rectInViewport(parent));
        if (clipped.width <= 1 || clipped.height <= 1) {{
          return {{ selector, state: 'hidden', reason: 'clipped_by_ancestor', rect: outRect, overlays: [], text_preview: textPreview }};
        }}
      }}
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
    format!(
        r#"(() => {{
  const INCLUDE_UNDER_OVERLAY = {include_under};
  const MAX_BLOCKS = {max_blocks};
  {SHARED_VISIBILITY_HELPERS_JS}

  const SKIP_TAGS = new Set(['SCRIPT', 'STYLE', 'NOSCRIPT', 'TEMPLATE', 'SVG', 'CANVAS', 'HEAD']);
  const BLOCK_TAGS = new Set([
    'H1', 'H2', 'H3', 'H4', 'H5', 'H6', 'P', 'LI', 'TD', 'TH', 'DT', 'DD',
    'BLOCKQUOTE', 'FIGCAPTION', 'CAPTION', 'LABEL', 'BUTTON', 'SUMMARY', 'A'
  ]);

  const scene = buildScene(SKIP_TAGS);
  const {{ allElements, overlayMap }} = scene;

  let hiddenSkipped = 0;
  let occludedSkipped = 0;
  const blockMap = new Map();
  const blockOrder = [];

  function findSemanticBlock(el) {{
    let cur = el;
    while (cur && cur.tagName !== 'BODY' && cur.tagName !== 'HTML') {{
      if (BLOCK_TAGS.has(cur.tagName)) return cur;
      const s = getStyle(cur);
      if (s.display === 'block' || s.display === 'flex' || s.display === 'grid' || s.display === 'list-item') {{
        return cur;
      }}
      cur = parentVisual(cur);
    }}
    return el;
  }}

  function findClosestAnchorHref(el) {{
    let cur = el;
    while (cur && cur.tagName !== 'BODY') {{
      if (cur.tagName === 'A' && cur.href) return cur.href;
      cur = parentVisual(cur);
    }}
    return null;
  }}

  function walk(node, clipBox, activeOverlayRoot) {{
    if (!node) return;
    if (node.nodeType === 1) {{
      if (SKIP_TAGS.has(node.tagName)) return;
      const s = getStyle(node);
      if (isElementSelfHidden(node, s, false)) {{
        hiddenSkipped++;
        return;
      }}
      let nextClip = clipBox;
      const ox = s.overflowX || s.overflow;
      const oy = s.overflowY || s.overflow;
      if (node.tagName !== 'BODY' && (node.tagName === 'IFRAME' || ['hidden', 'clip', 'scroll', 'auto'].includes(ox) || ['hidden', 'clip', 'scroll', 'auto'].includes(oy))) {{
        const nr = rectInViewport(node);
        nextClip = nextClip ? intersectRect(nextClip, nr) : nr;
        if (nextClip.width <= 1 || nextClip.height <= 1) {{
          hiddenSkipped++;
          return;
        }}
      }}
      const nextOverlay = activeOverlayRoot || (overlayMap.has(node) ? node : null);

      if (node.tagName === 'SLOT' && typeof node.assignedNodes === 'function') {{
        const assigned = node.assignedNodes({{ flatten: true }});
        if (assigned.length > 0) {{
          for (const an of assigned) walk(an, nextClip, nextOverlay);
          return;
        }}
      }}

      if (node.shadowRoot) {{
        for (let sc = node.shadowRoot.firstChild; sc; sc = sc.nextSibling) {{
          walk(sc, nextClip, nextOverlay);
        }}
      }}

      if (node.tagName === 'IFRAME') {{
        try {{
          if (node.contentDocument && node.contentDocument.body) {{
            walk(node.contentDocument.body, nextClip, nextOverlay);
          }}
        }} catch (_) {{}}
      }}

      for (let child = node.firstChild; child; child = child.nextSibling) {{
        if (node.shadowRoot && child.assignedSlot) continue;
        walk(child, nextClip, nextOverlay);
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
    if (tr.width <= 0.5 || tr.height <= 0.5 || tr.right <= 0 || tr.bottom <= 0) {{
      hiddenSkipped++;
      return;
    }}

    const clipped = clipBox ? intersectRect(tr, clipBox) : tr;
    if (clipped.width <= 1 || clipped.height <= 1) {{
      hiddenSkipped++;
      return;
    }}

    const cx = clipped.left + clipped.width * 0.5;
    const cy = clipped.top + clipped.height * 0.5;
    const occ = testPointOcclusion(scene, parent, cx, cy, activeOverlayRoot);

    if (occ.permBlocked) {{
      occludedSkipped++;
      return;
    }}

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
    walk(document.body, null, null);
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
  for (const ov of overlayMap.values()) {{
    const text = ov.parts.join(' ').replace(/\s+/g, ' ').trim();
    if (!text) continue;
    const links = Array.from(ov.linksMap.entries()).map(([href, ltext]) => ({{ text: ltext, href }}));
    overlays.push({{
      kind: ov.kind,
      selector_hint: ov.selector_hint,
      rect: ov.rect,
      text,
      links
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
    const VIS_SKIP_TAGS = new Set(['SCRIPT', 'STYLE', 'NOSCRIPT', 'TEMPLATE', 'SVG', 'CANVAS', 'HEAD']);
    const LEAF_KEEP_TAGS = new Set(['IMG', 'BR', 'HR', 'INPUT', 'SELECT', 'TEXTAREA', 'VIDEO', 'AUDIO']);
    const scene = buildScene(VIS_SKIP_TAGS);

    function isNodePointVisible(el, clipBox, activeOverlayRoot) {{
      const r = rectInViewport(el);
      if (r.width <= 0.5 || r.height <= 0.5 || r.right <= 0 || r.bottom <= 0) return false;
      const clipped = clipBox ? intersectRect(r, clipBox) : r;
      if (clipped.width <= 1 || clipped.height <= 1) return false;
      const occ = testPointOcclusion(scene, el, clipped.left + clipped.width * 0.5, clipped.top + clipped.height * 0.5, activeOverlayRoot);
      if (occ.permBlocked) return false;
      if (occ.overlayBlocked && !INCLUDE_UNDER_OVERLAY) return false;
      return true;
    }}

    function serializeVisibleNode(node, clipBox, activeOverlayRoot) {{
      if (!node) return '';
      if (node.nodeType === 3) {{
        const rawText = (node.nodeValue || '').replace(/\s+/g, ' ');
        if (!rawText.trim()) return '';
        const parent = node.parentElement;
        if (!parent) return '';
        const ps = getStyle(parent);
        if (ps.visibility === 'hidden' || ps.visibility === 'collapse') return '';
        if (parseFloat(ps.fontSize || '14') <= 0.5) return '';
        const doc = node.ownerDocument || document;
        const range = doc.createRange();
        range.selectNodeContents(node);
        const rr = range.getBoundingClientRect();
        const {{ ox, oy }} = getDocOffset(doc);
        const tr = {{ left: rr.left + ox, top: rr.top + oy, right: rr.right + ox, bottom: rr.bottom + oy, width: rr.width, height: rr.height }};
        if (tr.width <= 0.5 || tr.height <= 0.5 || tr.right <= 0 || tr.bottom <= 0) return '';
        const clipped = clipBox ? intersectRect(tr, clipBox) : tr;
        if (clipped.width <= 1 || clipped.height <= 1) return '';
        const occ = testPointOcclusion(scene, parent, clipped.left + clipped.width * 0.5, clipped.top + clipped.height * 0.5, activeOverlayRoot);
        if (occ.permBlocked) return '';
        if (occ.overlayBlocked && !INCLUDE_UNDER_OVERLAY) return '';
        return escText(rawText);
      }}
      if (node.nodeType !== 1) return '';
      const tag = node.tagName;
      if (VIS_SKIP_TAGS.has(tag)) return '';
      if (tag === 'INPUT' && (node.type || '').toLowerCase() === 'hidden') return '';
      const s = getStyle(node);
      if (isElementSelfHidden(node, s, true)) return '';
      if (STRIP_OVERLAYS && scene.overlayMap.has(node)) return '';

      let nextClip = clipBox;
      const ox = s.overflowX || s.overflow;
      const oy = s.overflowY || s.overflow;
      if (tag !== 'BODY' && (tag === 'IFRAME' || ['hidden', 'clip', 'scroll', 'auto'].includes(ox) || ['hidden', 'clip', 'scroll', 'auto'].includes(oy))) {{
        const nr = rectInViewport(node);
        nextClip = nextClip ? intersectRect(nextClip, nr) : nr;
        if (nextClip.width <= 1 || nextClip.height <= 1) return '';
      }}
      const nextOverlay = activeOverlayRoot || (scene.overlayMap.has(node) ? node : null);

      const tagLower = tag.toLowerCase();
      const open = '<' + tagLower + serializeAttrs(node, COMPACT_ATTRS) + '>';
      if (VOID_TAGS.has(tag)) {{
        return (tag === 'BR' || tag === 'HR' || isNodePointVisible(node, nextClip, nextOverlay)) ? open : '';
      }}

      let inner = '';
      if (tag === 'SLOT' && typeof node.assignedNodes === 'function') {{
        const assigned = node.assignedNodes({{ flatten: true }});
        if (assigned.length > 0) {{
          for (const an of assigned) inner += serializeVisibleNode(an, nextClip, nextOverlay);
          return inner ? (open + inner + '</' + tagLower + '>') : '';
        }}
      }}
      if (INCLUDE_SHADOW && node.shadowRoot) {{
        let shadowInner = '';
        for (let sc = node.shadowRoot.firstChild; sc; sc = sc.nextSibling) {{
          shadowInner += serializeVisibleNode(sc, nextClip, nextOverlay);
        }}
        if (shadowInner) inner += '<template shadowrootmode="open">' + shadowInner + '</template>';
      }}
      if (INCLUDE_IFRAMES && tag === 'IFRAME') {{
        try {{
          const idoc = node.contentDocument;
          if (idoc && idoc.body) {{
            const fBody = serializeVisibleNode(idoc.body, nextClip, nextOverlay);
            if (fBody) inner += '<template data-anthobrowse-frame="same-origin">' + fBody + '</template>';
          }}
        }} catch (_) {{}}
      }}
      for (let ch = node.firstChild; ch; ch = ch.nextSibling) {{
        if (node.shadowRoot && ch.assignedSlot) continue;
        inner += serializeVisibleNode(ch, nextClip, nextOverlay);
      }}

      if (!inner) {{
        if (LEAF_KEEP_TAGS.has(tag) && isNodePointVisible(node, nextClip, nextOverlay)) {{
          return open + '</' + tagLower + '>';
        }}
        return '';
      }}
      return open + inner + '</' + tagLower + '>';
    }}

    const visBody = serializeVisibleNode(document.body, null, null) || '<body></body>';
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
    el.style.setProperty('display', 'none', 'important');
  }
  document.documentElement.style.setProperty('overflow', 'visible', 'important');
  if (document.body) document.body.style.setProperty('overflow', 'visible', 'important');
  return toHide.size;
})()"#;
