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
    /// `true` if a transient modal/cookie banner currently sits above this block (`visible_if_overlay_closed`).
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
    /// Include main-page blocks currently covered by a transient modal/cookie overlay (`under_overlay: true`).
    #[serde(default = "default_true")]
    pub include_under_overlay: bool,
    /// Maximum number of main text blocks to return (`0` = unlimited).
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

/// Shared JS geometry, stacking-context, and transient-overlay helper definitions
/// used by both `query_visibility` and `extract_visible`.
const SHARED_VISIBILITY_HELPERS_JS: &str = r#"
  const vw = window.innerWidth || document.documentElement.clientWidth || 1920;
  const vh = window.innerHeight || document.documentElement.clientHeight || 1080;

  function round1(n) { return Math.round(n * 10) / 10; }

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

  const zOrderCache = new Map();
  function effectiveZOrder(el) {
    const cached = zOrderCache.get(el);
    if (cached) return cached;
    const chain = [];
    let cur = el;
    while (cur && cur.nodeType === 1) {
      const s = window.getComputedStyle(cur);
      const pos = s.position;
      const zRaw = s.zIndex;
      const z = (zRaw && zRaw !== 'auto') ? parseInt(zRaw, 10) : 0;
      const creates = (pos !== 'static' && zRaw !== 'auto') || pos === 'fixed' || pos === 'sticky' || parseFloat(s.opacity || '1') < 1;
      if (creates) chain.unshift(isNaN(z) ? 0 : z);
      cur = cur.parentElement;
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

  function isTransientOverlay(el, targetEl) {
    let cur = el;
    while (cur && cur.nodeType === 1 && cur !== document.body && cur !== document.documentElement) {
      if (targetEl && cur.contains(targetEl)) return false;
      const s = window.getComputedStyle(cur);
      const pos = s.position;
      const role = (cur.getAttribute('role') || '').toLowerCase();
      const ariaModal = cur.getAttribute('aria-modal') === 'true';
      const rect = cur.getBoundingClientRect();
      const areaRatio = (Math.max(0, rect.width) * Math.max(0, rect.height)) / Math.max(1, vw * vh);
      const spansEdge = rect.width >= vw * 0.85 || rect.height >= vh * 0.85;
      const z = parseInt(s.zIndex || '0', 10) || 0;

      if (ariaModal || role === 'dialog' || role === 'alertdialog') return true;
      if ((pos === 'fixed' || pos === 'sticky') && (areaRatio >= 0.12 || spansEdge || z >= 100)) return true;
      cur = cur.parentElement;
    }
    return false;
  }
"#;

/// Builds the in-page JS expression that evaluates intrinsic CSS visibility,
/// ancestor overflow clipping, local honeypot occlusion, and Virtual Overlay Piercing
/// for an arbitrary slice of CSS selectors—without painting a single pixel!
pub fn build_visibility_query_js(selectors: &[&str]) -> String {
    let selectors_json = json!(selectors).to_string();
    format!(
        r#"(() => {{
  const SELECTORS = {selectors_json};
  {SHARED_VISIBILITY_HELPERS_JS}

  const allElements = Array.from(document.querySelectorAll('*'));
  const domIndexMap = new Map();
  allElements.forEach((node, idx) => domIndexMap.set(node, idx));

  const opaqueBoxes = [];
  for (const node of allElements) {{
    if (node === document.documentElement || node === document.body) continue;
    const s = window.getComputedStyle(node);
    if (s.display === 'none' || s.visibility === 'hidden' || s.visibility === 'collapse') continue;
    if (parseFloat(s.opacity || '1') <= 0.02) continue;
    if (isTransparentBg(s.backgroundColor)) continue;
    const r = node.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0) continue;
    opaqueBoxes.push({{ node, rect: r }});
  }}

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
      const s = window.getComputedStyle(cur);
      if (s.display === 'none') return {{ selector, state: 'hidden', reason: 'display:none', rect: null, overlays: [], text_preview: textPreview }};
      if (s.visibility === 'hidden' || s.visibility === 'collapse') return {{ selector, state: 'hidden', reason: 'visibility:hidden', rect: null, overlays: [], text_preview: textPreview }};
      if (parseFloat(s.opacity || '1') <= 0.01) return {{ selector, state: 'hidden', reason: 'opacity:0', rect: null, overlays: [], text_preview: textPreview }};
      cur = cur.parentElement;
    }}

    const raw = el.getBoundingClientRect();
    const outRect = {{ x: round1(raw.left), y: round1(raw.top), w: round1(raw.width), h: round1(raw.height) }};
    if (raw.width <= 0.5 || raw.height <= 0.5) {{
      return {{ selector, state: 'hidden', reason: 'zero_box', rect: outRect, overlays: [], text_preview: textPreview }};
    }}
    if (raw.right <= 0 || raw.bottom <= 0) {{
      return {{ selector, state: 'hidden', reason: 'offscreen', rect: outRect, overlays: [], text_preview: textPreview }};
    }}

    let clipped = {{ left: raw.left, top: raw.top, right: raw.right, bottom: raw.bottom, width: raw.width, height: raw.height }};
    let parent = el.parentElement;
    while (parent && parent.nodeType === 1 && parent !== document.body && parent !== document.documentElement) {{
      const ps = window.getComputedStyle(parent);
      const ox = ps.overflowX || ps.overflow;
      const oy = ps.overflowY || ps.overflow;
      if (['hidden', 'clip', 'scroll', 'auto'].includes(ox) || ['hidden', 'clip', 'scroll', 'auto'].includes(oy)) {{
        clipped = intersectRect(clipped, parent.getBoundingClientRect());
        if (clipped.width <= 1 || clipped.height <= 1) {{
          return {{ selector, state: 'hidden', reason: 'clipped_by_ancestor', rect: outRect, overlays: [], text_preview: textPreview }};
        }}
      }}
      parent = parent.parentElement;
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
      let permBlocked = false;
      let overlayBlocked = false;
      for (const cand of opaqueBoxes) {{
        const other = cand.node;
        if (other === el || el.contains(other) || other.contains(el)) continue;
        const r = cand.rect;
        if (px < r.left || px > r.right || py < r.top || py > r.bottom) continue;
        if (compareStacking(other, el, domIndexMap) > 0) {{
          if (isTransientOverlay(other, el)) {{
            overlayBlocked = true;
            overlays.add(other.id ? ('#' + other.id) : other.tagName.toLowerCase());
          }} else {{
            permBlocked = true;
          }}
        }}
      }}
      if (!permBlocked && !overlayBlocked) {{
        clearPts++;
        clearIfOverlayClosedPts++;
      }} else if (!permBlocked && overlayBlocked) {{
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
    const matches = Array.from(document.querySelectorAll(selector)).slice(0, 8);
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

/// Builds a single-pass, subtree-pruned 0-FPS DOM extractor that returns ONLY visibly rendered
/// main-page text blocks (plus separated transient modal/banner overlay text), automatically
/// excluding `display: none`, `visibility: hidden`, `opacity: 0`, `0x0`, `sr-only`/`clip`,
/// offscreen `-9999px` traps, ancestor `overflow: hidden` clips, and locally occluded honeypots.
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

  const allElements = Array.from(document.querySelectorAll('*'));
  const domIndexMap = new Map();
  allElements.forEach((node, idx) => domIndexMap.set(node, idx));

  const opaqueBoxes = [];
  const overlayRoots = [];

  for (const node of allElements) {{
    if (node === document.documentElement || node === document.body) continue;
    if (SKIP_TAGS.has(node.tagName)) continue;
    const s = window.getComputedStyle(node);
    if (s.display === 'none' || s.visibility === 'hidden' || s.visibility === 'collapse') continue;
    if (parseFloat(s.opacity || '1') <= 0.02) continue;
    const r = node.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0) continue;

    if (!isTransparentBg(s.backgroundColor)) {{
      opaqueBoxes.push({{ node, rect: r }});
    }}

    // Identify top-level transient overlay containers (modals, dialogs, promo/cookie banners)
    const pos = s.position;
    const role = (node.getAttribute('role') || '').toLowerCase();
    const ariaModal = node.getAttribute('aria-modal') === 'true';
    const areaRatio = (r.width * r.height) / Math.max(1, vw * vh);
    const spansBottomOrTop = (pos === 'fixed' || pos === 'sticky') && r.width >= vw * 0.7 && r.height <= 320 && (r.bottom >= vh - 25 || r.top <= 25);
    const z = parseInt(s.zIndex || '0', 10) || 0;
    const isNavChrome = (node.tagName === 'HEADER' || node.tagName === 'NAV') && !ariaModal && role !== 'dialog' && role !== 'alertdialog';

    if (!isNavChrome && (ariaModal || role === 'dialog' || role === 'alertdialog' || ((pos === 'fixed' || pos === 'sticky') && (areaRatio >= 0.14 || spansBottomOrTop) && z >= 100))) {{
      overlayRoots.push({{
        node,
        kind: (ariaModal || role === 'dialog' || role === 'alertdialog') ? 'modal' : 'banner',
        rect: {{ x: round1(r.left), y: round1(r.top), w: round1(r.width), h: round1(r.height) }}
      }});
    }}
  }}

  // Keep outermost overlay roots so a backdrop + dialog isn't double-counted
  const topOverlayRoots = overlayRoots.filter(cand =>
    !overlayRoots.some(other => other !== cand && other.node.contains(cand.node))
  );
  const overlayMap = new Map();
  for (const ov of topOverlayRoots) {{
    const cls = (typeof ov.node.className === 'string' && ov.node.className.trim())
      ? '.' + ov.node.className.trim().split(/\s+/)[0]
      : '';
    const hint = ov.node.id ? ('#' + ov.node.id) : (ov.node.tagName.toLowerCase() + cls);
    overlayMap.set(ov.node, {{
      kind: ov.kind,
      selector_hint: hint,
      rect: ov.rect,
      parts: [],
      linksMap: new Map()
    }});
  }}

  let hiddenSkipped = 0;
  let occludedSkipped = 0;
  const blockMap = new Map();
  const blockOrder = [];
  const range = document.createRange();

  function isElementSelfHidden(el, s) {{
    if (s.display === 'none' || s.visibility === 'hidden' || s.visibility === 'collapse') return true;
    if (parseFloat(s.opacity || '1') <= 0.01) return true;
    // Detect classic `sr-only` / `visually-hidden` CSS traps
    if (s.clip === 'rect(0px, 0px, 0px, 0px)' || (s.clipPath && s.clipPath.includes('inset(50%)'))) return true;
    const ox = s.overflowX || s.overflow;
    const oy = s.overflowY || s.overflow;
    const clipsSelf = ['hidden', 'clip'].includes(ox) || ['hidden', 'clip'].includes(oy);
    const r = el.getBoundingClientRect();
    if (clipsSelf && (r.width <= 1.5 || r.height <= 1.5)) return true;
    // Completely off-screen left/top trap (e.g. left: -9999px)
    if (r.right <= -50 || r.bottom <= -50) return true;
    return false;
  }}

  function findSemanticBlock(el) {{
    let cur = el;
    while (cur && cur !== document.body && cur !== document.documentElement) {{
      if (BLOCK_TAGS.has(cur.tagName)) return cur;
      const s = window.getComputedStyle(cur);
      if (s.display === 'block' || s.display === 'flex' || s.display === 'grid' || s.display === 'list-item') {{
        return cur;
      }}
      cur = cur.parentElement;
    }}
    return el;
  }}

  function findClosestAnchorHref(el) {{
    let cur = el;
    while (cur && cur !== document.body) {{
      if (cur.tagName === 'A' && cur.href) return cur.href;
      cur = cur.parentElement;
    }}
    return null;
  }}

  function walk(node, clipBox, activeOverlayRoot) {{
    if (!node) return;
    if (node.nodeType === 1) {{
      if (SKIP_TAGS.has(node.tagName)) return;
      const s = window.getComputedStyle(node);
      if (isElementSelfHidden(node, s)) {{
        hiddenSkipped++;
        return;
      }}
      let nextClip = clipBox;
      const ox = s.overflowX || s.overflow;
      const oy = s.overflowY || s.overflow;
      if (node !== document.body && (['hidden', 'clip', 'scroll', 'auto'].includes(ox) || ['hidden', 'clip', 'scroll', 'auto'].includes(oy))) {{
        const nr = node.getBoundingClientRect();
        nextClip = nextClip ? intersectRect(nextClip, nr) : {{ left: nr.left, top: nr.top, right: nr.right, bottom: nr.bottom, width: nr.width, height: nr.height }};
        if (nextClip.width <= 1 || nextClip.height <= 1) {{
          hiddenSkipped++;
          return;
        }}
      }}
      const nextOverlay = activeOverlayRoot || (overlayMap.has(node) ? node : null);
      for (let child = node.firstChild; child; child = child.nextSibling) {{
        walk(child, nextClip, nextOverlay);
      }}
      return;
    }}

    if (node.nodeType !== 3) return;
    const rawText = (node.nodeValue || '').replace(/\s+/g, ' ').trim();
    if (!rawText) return;

    const parent = node.parentElement;
    if (!parent) return;
    const ps = window.getComputedStyle(parent);
    if (parseFloat(ps.fontSize || '14') <= 0.5) {{
      hiddenSkipped++;
      return;
    }}

    range.selectNodeContents(node);
    const tr = range.getBoundingClientRect();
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
    let permBlocked = false;
    let overlayBlocked = false;

    for (const cand of opaqueBoxes) {{
      const other = cand.node;
      if (other === parent || parent.contains(other) || other.contains(parent)) continue;
      const r = cand.rect;
      if (cx < r.left || cx > r.right || cy < r.top || cy > r.bottom) continue;
      if (compareStacking(other, parent, domIndexMap) > 0) {{
        if (!activeOverlayRoot && isTransientOverlay(other, parent)) {{
          overlayBlocked = true;
        }} else {{
          permBlocked = true;
          break;
        }}
      }}
    }}

    if (permBlocked) {{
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

    if (overlayBlocked && !INCLUDE_UNDER_OVERLAY) {{
      occludedSkipped++;
      return;
    }}

    const blockEl = findSemanticBlock(parent);
    let entry = blockMap.get(blockEl);
    if (!entry) {{
      const br = blockEl.getBoundingClientRect();
      entry = {{
        tag: blockEl.tagName.toLowerCase(),
        parts: [],
        href: findClosestAnchorHref(blockEl),
        rect: {{ x: round1(br.left), y: round1(br.top), w: round1(br.width), h: round1(br.height) }},
        under_overlay: overlayBlocked
      }};
      blockMap.set(blockEl, entry);
      blockOrder.push(entry);
    }} else if (overlayBlocked) {{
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

/// Virtually strips transient modal dialogs, cookie walls, and fixed consent backdrops in <1ms
/// without clicking close buttons—ideal right before taking an unobstructed on-demand screenshot.
pub const STRIP_TRANSIENT_OVERLAYS_JS: &str = r#"(() => {
  const vw = window.innerWidth || 1920;
  const vh = window.innerHeight || 1080;
  const toHide = new Set();

  for (const el of document.querySelectorAll('*')) {
    if (el === document.body || el === document.documentElement) continue;
    const s = window.getComputedStyle(el);
    if (s.display === 'none') continue;
    const pos = s.position;
    const role = (el.getAttribute('role') || '').toLowerCase();
    const ariaModal = el.getAttribute('aria-modal') === 'true';
    const r = el.getBoundingClientRect();
    const areaRatio = (Math.max(0, r.width) * Math.max(0, r.height)) / Math.max(1, vw * vh);
    const spansEdge = r.width >= vw * 0.85 || r.height >= vh * 0.85;
    const z = parseInt(s.zIndex || '0', 10) || 0;

    if (ariaModal || role === 'dialog' || role === 'alertdialog') {
      // Also hide any dedicated fixed/sticky backdrop wrapper wrapping this dialog
      let target = el;
      let p = el.parentElement;
      while (p && p !== document.body && p !== document.documentElement) {
        const ps = window.getComputedStyle(p);
        const pz = parseInt(ps.zIndex || '0', 10) || 0;
        if ((ps.position === 'fixed' || ps.position === 'sticky') && pz >= 100) {
          target = p;
        }
        p = p.parentElement;
      }
      toHide.add(target);
    } else if ((pos === 'fixed' || pos === 'sticky') && (areaRatio >= 0.12 || spansEdge) && z >= 100) {
      toHide.add(el);
    }
  }

  for (const el of toHide) {
    el.setAttribute('data-anthobrowse-stripped', el.style.display || '');
    el.style.setProperty('display', 'none', 'important');
  }
  document.documentElement.style.setProperty('overflow', 'visible', 'important');
  if (document.body) document.body.style.setProperty('overflow', 'visible', 'important');
  return toHide.size;
})()"#;
