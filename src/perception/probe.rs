// SPDX-License-Identifier: Apache-2.0
// Adapted from the Cyclade project (https://github.com/cyclade-ai/cyclade),
// Copyright 2026 Cyclade Contributors. See THIRD_PARTY_NOTICES.md.
// Modifications: Rewritten for Anthobrowse's 0-FPS DOM probe, adding lightweight
// Rust structural/card/rating features and conditional foveal-crop heuristics.

//! Zero-mutation DOM/layout/optical/live-state probe, aligned 192-D node &
//! 32-D edge tensor builder, and `#0f172a`-letterboxed `32x32x3` RGB crop slicer.

use crate::perception::engine::{ActionKind, InferInput, EDGE_DIM, NODE_DIM};
use crate::perception::tokenizer::NodeTextInput;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use unicode_normalization::UnicodeNormalization;

pub const MAX_FOVEAL_CROPS: usize = 96;
pub const DEFAULT_MAX_NODES: usize = 256;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProbeAtom {
    pub idx_key: i32,
    pub doc_rect: [f32; 4],
    pub vp_rect: [f32; 4],
    pub tag: String,
    #[serde(default)]
    pub input_type: String,
    #[serde(default)]
    pub role_attr: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub placeholder: String,
    #[serde(default)]
    pub aria_label: String,
    #[serde(default)]
    pub live_value: String,
    #[serde(default)]
    pub dom_name: String,
    #[serde(default)]
    pub href: String,
    #[serde(default)]
    pub img_src: String,
    #[serde(default)]
    pub selector_hint: String,
    #[serde(default)]
    pub font_size: f32,
    #[serde(default)]
    pub font_weight: f32,
    #[serde(default)]
    pub italic: bool,
    #[serde(default)]
    pub strikethrough: bool,
    #[serde(default)]
    pub underline: bool,
    #[serde(default)]
    pub contrast: f32,
    #[serde(default)]
    pub bg_delta: f32,
    #[serde(default)]
    pub own_bg_alpha: f32,
    #[serde(default)]
    pub has_border: bool,
    #[serde(default)]
    pub has_shadow: bool,
    #[serde(default)]
    pub is_solid_fill: bool,
    #[serde(default)]
    pub border_radius: f32,
    #[serde(default)]
    pub opacity: f32,
    #[serde(default)]
    pub red_salience: f32,
    #[serde(default)]
    pub green_salience: f32,
    #[serde(default)]
    pub accent_salience: f32,
    #[serde(default)]
    pub z_plane: i32,
    #[serde(default)]
    pub fixed_or_sticky: bool,
    #[serde(default)]
    pub cursor_pointer: bool,
    #[serde(default)]
    pub is_clickable: bool,
    #[serde(default)]
    pub is_editable: bool,
    #[serde(default)]
    pub in_form: bool,
    #[serde(default)]
    pub form_idx: i32,
    #[serde(default)]
    pub is_submit: bool,
    #[serde(default)]
    pub is_invalid: bool,
    #[serde(default)]
    pub is_required: bool,
    #[serde(default)]
    pub is_disabled: bool,
    #[serde(default)]
    pub is_visually_disabled: bool,
    #[serde(default)]
    pub is_icon_only: bool,
    #[serde(default)]
    pub checked: Option<bool>,
    #[serde(default)]
    pub expanded: Option<bool>,
    #[serde(default)]
    pub selected: Option<bool>,
    #[serde(default)]
    pub has_popup: bool,
    #[serde(default)]
    pub is_prose_block: bool,
    #[serde(default)]
    pub in_shadow_open: bool,
    #[serde(default)]
    pub parent_box_key: i32,
    #[serde(default)]
    pub is_main_content: bool,
    #[serde(default)]
    pub f32: Vec<f32>,
}

impl ProbeAtom {
    /// Returns `true` for interactive form controls where validation states are meaningful.
    pub fn is_form_control(&self) -> bool {
        matches!(self.tag.as_str(), "INPUT" | "TEXTAREA" | "SELECT")
            || self.is_editable
            || matches!(
                self.role_attr.as_str(),
                "textbox"
                    | "searchbox"
                    | "combobox"
                    | "listbox"
                    | "checkbox"
                    | "radio"
                    | "switch"
                    | "slider"
                    | "spinbutton"
            )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProbeSnapshot {
    pub url: String,
    #[serde(default)]
    pub title: String,
    pub vw: f32,
    pub vh: f32,
    pub doc_height: f32,
    #[serde(default)]
    pub scroll_x: f32,
    #[serde(default)]
    pub scroll_y: f32,
    #[serde(default)]
    pub dark_mode: bool,
    #[serde(default)]
    pub atoms: Vec<ProbeAtom>,
    #[serde(default)]
    pub label_pairs: Vec<[i32; 2]>,
    #[serde(default)]
    pub error_pairs: Vec<[i32; 2]>,
}

/// Smart 0-FPS heuristic: only spend a single painted frame capturing RGB foveal crops
/// when the viewport actually contains controls whose semantics depend on pixel rendering
/// (icon-only buttons, visually-disabled controls, or image-backed interactive controls).
pub fn needs_foveal_crops(snap: &ProbeSnapshot) -> bool {
    snap.atoms.iter().any(|a| {
        a.is_icon_only
            || a.is_visually_disabled
            || (a.is_clickable && a.text.trim().is_empty() && !a.img_src.is_empty())
    })
}

/// Build the compact zero-mutation DOM + optical + live-state probe executed via `Runtime.evaluate`.
pub fn build_probe_js(max_nodes: usize) -> String {
    let scroller_helper = crate::visibility::DOMINANT_SCROLLER_HELPER_JS;
    format!(
        r#"(() => {{
  const MAX_NODES = {max_nodes};
  const clamp01 = (v) => (Number.isFinite(v) ? (v < 0 ? 0 : v > 1 ? 1 : v) : 0);
  const parseRgb = (s) => {{
    if (!s || typeof s !== 'string') return null;
    const m = s.match(/rgba?\(\s*(\d+(?:\.\d+)?)[,\s]+(\d+(?:\.\d+)?)[,\s]+(\d+(?:\.\d+)?)(?:[,\s/]+(\d+(?:\.\d+)?))?/i);
    if (!m) return null;
    return [Number(m[1]), Number(m[2]), Number(m[3]), m[4] !== undefined ? Number(m[4]) : 1];
  }};
  const relLum = (rgb) => {{
    const lin = (c) => {{ const x = c / 255; return x <= 0.03928 ? x / 12.92 : Math.pow((x + 0.055) / 1.055, 2.4); }};
    return 0.2126 * lin(rgb[0]) + 0.7152 * lin(rgb[1]) + 0.0722 * lin(rgb[2]);
  }};
  const contrastRatio = (fg, bg) => {{
    if (!fg || !bg) return 7;
    const l1 = relLum(fg), l2 = relLum(bg);
    return (Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05);
  }};
  const redScore = (rgb) => {{
    if (!rgb || rgb[3] < 0.15) return 0;
    const diff = rgb[0] - Math.max(rgb[1], rgb[2]);
    return rgb[0] >= 150 && diff >= 45 ? clamp01((diff - 45) / 140) : 0;
  }};
  const greenScore = (rgb) => {{
    if (!rgb || rgb[3] < 0.15) return 0;
    const diff = rgb[1] - Math.max(rgb[0], rgb[2]);
    return rgb[1] >= 120 && diff >= 30 ? clamp01((diff - 30) / 120) : 0;
  }};
  const accentScore = (rgb) => {{
    if (!rgb || rgb[3] < 0.15) return 0;
    const maxC = Math.max(rgb[0], rgb[1], rgb[2]);
    const minC = Math.min(rgb[0], rgb[1], rgb[2]);
    return maxC > 10 ? clamp01((maxC - minC) / maxC) : 0;
  }};
  const vw = Math.max(1, window.innerWidth || document.documentElement.clientWidth || 1920);
  const vh = Math.max(1, window.innerHeight || document.documentElement.clientHeight || 1080);
  {scroller_helper}
  const _domScroller = findDominantScroller();
  let sx = _domScroller ? (_domScroller.scrollLeft || 0) : (window.scrollX || 0);
  let sy = _domScroller ? (_domScroller.scrollTop || 0) : (window.scrollY || 0);
  let docHeight = _domScroller
    ? Math.max(vh, _domScroller.scrollHeight)
    : Math.max(vh, document.documentElement ? document.documentElement.scrollHeight : vh);
  const rawBodyBg = parseRgb(getComputedStyle(document.body || document.documentElement).backgroundColor);
  const rawHtmlBg = parseRgb(getComputedStyle(document.documentElement).backgroundColor);
  const bodyBg = (rawBodyBg && rawBodyBg[3] >= 0.4)
    ? rawBodyBg
    : ((rawHtmlBg && rawHtmlBg[3] >= 0.4) ? rawHtmlBg : [255, 255, 255, 1]);
  const bodyLum = relLum(bodyBg);
  const darkMode = bodyLum < 0.25;

  const effectiveBg = (el) => {{
    let cur = el;
    for (let d = 0; d < 8 && cur && cur.nodeType === 1; d++) {{
      const bg = parseRgb(getComputedStyle(cur).backgroundColor);
      if (bg && bg[3] >= 0.4) return bg;
      cur = cur.parentElement;
    }}
    return bodyBg;
  }};
  const effectiveOpacity = (el) => {{
    let op = 1, cur = el;
    for (let d = 0; d < 6 && cur && cur.nodeType === 1; d++) {{
      const o = parseFloat(getComputedStyle(cur).opacity);
      if (Number.isFinite(o)) op *= o;
      cur = cur.parentElement;
    }}
    return clamp01(op);
  }};
  const forms = Array.from(document.forms || []);
  const registerForm = (f) => {{
    if (!f) return -1;
    let idx = forms.indexOf(f);
    if (idx < 0) {{ idx = forms.length; forms.push(f); }}
    return idx;
  }};
  const resolveFormOf = (el) => {{
    const fAttr = el.getAttribute && el.getAttribute('form');
    if (fAttr) {{
      const rn = el.getRootNode ? el.getRootNode() : document;
      const byRoot = rn && typeof rn.getElementById === 'function' ? rn.getElementById(fAttr) : null;
      const byDoc = byRoot || document.getElementById(fAttr);
      if (byDoc && byDoc.tagName === 'FORM') return byDoc;
    }}
    return el.form || (el.closest ? el.closest('form') : null);
  }};
  const cssEsc = (v) => (window.CSS && typeof window.CSS.escape === 'function' ? window.CSS.escape(v) : String(v).replace(/[^a-zA-Z0-9_-]/g, '\\$&'));
  const isUniqueSel = (root, sel) => {{
    if (!sel || !root || typeof root.querySelectorAll !== 'function') return false;
    try {{ return root.querySelectorAll(sel).length === 1; }} catch {{ return false; }}
  }};
  const selectorFor = (el) => {{
    const root = el.getRootNode ? el.getRootNode() : document;
    if (el.id) {{
      const s = '#' + cssEsc(el.id);
      if (isUniqueSel(root, s)) return s;
    }}
    const name = el.getAttribute && el.getAttribute('name');
    if (name) {{
      const s = el.tagName.toLowerCase() + '[name="' + String(name).replace(/"/g, '\\"') + '"]';
      if (isUniqueSel(root, s)) return s;
    }}
    const dt = el.getAttribute && (el.getAttribute('data-testid') || el.getAttribute('data-test'));
    if (dt) {{
      const s = '[data-testid="' + String(dt).replace(/"/g, '\\"') + '"]';
      if (isUniqueSel(root, s)) return s;
    }}
    const al = el.getAttribute && el.getAttribute('aria-label');
    if (al && al.length <= 60) {{
      const s = el.tagName.toLowerCase() + '[aria-label="' + String(al).replace(/"/g, '\\"') + '"]';
      if (isUniqueSel(root, s)) return s;
    }}
    if (el.tagName && el.tagName.toUpperCase() === 'A') {{
      const h = el.getAttribute && el.getAttribute('href');
      if (h && h.length <= 160 && h !== '#' && !/^javascript:/i.test(h)) {{
        const s = 'a[href="' + String(h).replace(/"/g, '\\"') + '"]';
        if (isUniqueSel(root, s)) return s;
      }}
    }}
    const parts = [];
    let cur = el;
    for (let d = 0; d < 12 && cur && cur.nodeType === 1 && cur !== document.body; d++) {{
      let seg = cur.tagName.toLowerCase();
      if (cur.id) {{
        const idSeg = '#' + cssEsc(cur.id);
        parts.unshift(idSeg);
        const cand = parts.join(' > ');
        if (isUniqueSel(root, cand)) return cand;
        break;
      }}
      const parent = cur.parentElement;
      if (parent) {{
        const same = Array.from(parent.children).filter((c) => c.tagName === cur.tagName);
        if (same.length > 1) seg += ':nth-of-type(' + (same.indexOf(cur) + 1) + ')';
      }}
      parts.unshift(seg);
      const cand = parts.join(' > ');
      if (d >= 1 && isUniqueSel(root, cand)) return cand;
      cur = parent;
    }}
    return parts.join(' > ');
  }};

  const SKIP_TAGS = new Set(['SCRIPT','STYLE','NOSCRIPT','META','LINK','HEAD','HTML','TEMPLATE','BR','HR','SVG','PATH','CIRCLE','RECT','LINE','POLYGON','POLYLINE','ELLIPSE','G','DEFS','CLIPPATH','MASK','LINEARGRADIENT','RADIALGRADIENT','STOP','USE','TSPAN']);
  const INTERACTIVE_TAGS = new Set(['INPUT','TEXTAREA','SELECT','BUTTON','A','LABEL','SUMMARY','OPTION']);
  const CONTENT_TAGS = new Set(['H1','H2','H3','H4','H5','H6','P','LI','TH','TD','DT','DD','LEGEND','IMG','FIGCAPTION','BLOCKQUOTE','SPAN','DIV']);
  const INTERACTIVE_ROLES = /^(button|link|tab|menuitem|checkbox|radio|switch|combobox|listbox|slider|spinbutton|textbox|searchbox|option|alert|status|heading)$/;
  const NON_TEXT_DESC_TAGS = new Set(['SCRIPT','STYLE','NOSCRIPT','TEMPLATE']);

  const elToKey = new WeakMap();
  const boxMap = new WeakMap();
  const absorbedTextEls = new WeakSet();
  let nextBoxKey = 1;
  const atoms = [];

  const getBoxKey = (el) => {{
    const p = el.closest ? el.closest('article,section,li,tr,form,nav,header,footer,aside,[role="dialog"],dialog') : el.parentElement;
    if (!p) return -1;
    let k = boxMap.get(p);
    if (k === undefined) {{ k = nextBoxKey++; boxMap.set(p, k); }}
    return k;
  }};

  const directText = (el) => {{
    let out = '';
    for (const ch of el.childNodes) {{
      if (ch.nodeType === 3) out += ch.textContent || '';
    }}
    return out.replace(/\s+/g, ' ').trim();
  }};

  const cleanText = (el) => {{
    let out = '';
    let prevRight = null;
    let prevCy = null;
    const collect = (node) => {{
      for (const ch of node.childNodes) {{
        if (ch.nodeType === 3) {{
          const s = ch.textContent || '';
          if (s) {{
            if (prevRight !== null && /^\S/.test(s) && out && /\S$/.test(out)) {{
              // Text node directly following a spaced inline-block/span sibling.
              const rng = document.createRange ? document.createRange() : null;
              if (rng) {{
                try {{
                  rng.selectNodeContents(ch);
                  const cr = rng.getBoundingClientRect();
                  if (cr && cr.width > 0 && Math.abs((cr.top + cr.height * 0.5) - prevCy) <= 8 && (cr.left - prevRight) >= 3.5) {{
                    out += ' ';
                  }}
                }} catch {{}}
              }}
            }}
            out += s;
            prevRight = null;
            prevCy = null;
          }}
        }} else if (ch.nodeType === 1) {{
          const t = (ch.tagName || '').toUpperCase();
          if (NON_TEXT_DESC_TAGS.has(t) || t === 'SVG') continue;
          if (t === 'BR') {{ out += ' '; prevRight = null; prevCy = null; continue; }}
          const ccs = getComputedStyle(ch);
          if (ccs.display === 'none' || ccs.visibility === 'hidden') continue;
          const isBlock = /^(block|flex|grid|list-item|table|table-row|table-cell)$/.test(ccs.display)
            || t === 'DIV' || t === 'P' || t === 'LI' || t === 'TD' || t === 'TH' || /^H[1-6]$/.test(t);
          if (isBlock && out && /\S$/.test(out)) out += ' ';
          const cr = ch.getBoundingClientRect ? ch.getBoundingClientRect() : null;
          const cCy = cr && cr.height > 0 ? (cr.top + cr.height * 0.5) : null;
          if (!isBlock && cr && cr.width > 0 && prevRight !== null && prevCy !== null && cCy !== null && Math.abs(cCy - prevCy) <= 8 && (cr.left - prevRight) >= 3.5 && out && /\S$/.test(out)) {{
            out += ' ';
          }}
          collect(ch);
          if (isBlock && out && /\S$/.test(out)) {{
            out += ' ';
            prevRight = null;
            prevCy = null;
          }} else if (cr && cr.width > 0 && cCy !== null) {{
            prevRight = cr.right;
            prevCy = cCy;
          }}
        }}
      }}
    }};
    collect(el);
    return out.replace(/\s+/g, ' ').trim();
  }};

  const tryCoalesceSpan = (prev, tag, isInteractive, hasImg, r, sx, sy, textOut, fsPx, zPlane) => {{
    if (!prev || tag !== 'SPAN' || isInteractive || hasImg || !textOut) return false;
    if (prev.tag !== 'SPAN' || prev.is_clickable || prev.is_editable || prev.img_src || prev.href) return false;
    if (prev.z_plane !== zPlane || Math.abs(prev.font_size - fsPx) > 2.5) return false;
    if (prev.text.length + textOut.length > 80) return false;
    const pCy = prev.vp_rect[1] + prev.vp_rect[3] * 0.5;
    const cCy = r.top + r.height * 0.5;
    if (Math.abs(pCy - cCy) > 4.5) return false;
    const prevRight = prev.vp_rect[0] + prev.vp_rect[2];
    const gap = r.left - prevRight;
    if (gap < -5 || gap > 3.5) return false;
    // Merge touching glyph-run spans (e.g., Canva "$2" + "5.00" or "$3" + "9" + ".00").
    const x0 = Math.min(prev.vp_rect[0], Math.round(r.left));
    const y0 = Math.min(prev.vp_rect[1], Math.round(r.top));
    const x1 = Math.max(prev.vp_rect[0] + prev.vp_rect[2], Math.round(r.right));
    const y1 = Math.max(prev.vp_rect[1] + prev.vp_rect[3], Math.round(r.bottom));
    prev.vp_rect = [x0, y0, Math.max(1, x1 - x0), Math.max(1, y1 - y0)];
    prev.doc_rect = [Math.round(x0 + sx), Math.round(y0 + sy), prev.vp_rect[2], prev.vp_rect[3]];
    prev.text += textOut;
    return true;
  }};

  const isVisible = (el, cs) => {{
    if (cs.display === 'none' || cs.visibility === 'hidden' || cs.visibility === 'collapse') return false;
    if (el.getAttribute && el.getAttribute('aria-hidden') === 'true' && !el.querySelector('input,button,a,select,textarea')) return false;
    const op = parseFloat(cs.opacity);
    if (Number.isFinite(op) && op <= 0.02) return false;
    if (typeof el.checkVisibility === 'function') {{
      try {{
        if (!el.checkVisibility({{ contentVisibilityAuto: true, opacityProperty: true, visibilityProperty: true }})) return false;
      }} catch {{}}
    }}
    return true;
  }};

  const walk = (root, inShadowOpen) => {{
    if (!root || atoms.length >= MAX_NODES) return;
    const all = root.querySelectorAll ? root.querySelectorAll('*') : [];
    for (const el of all) {{
      if (atoms.length >= MAX_NODES) break;
      if (absorbedTextEls.has(el)) continue;
      const rawTag = el.tagName;
      if (!rawTag) continue;
      const tag = rawTag.toUpperCase();
      if (SKIP_TAGS.has(tag)) continue;
      const cs = getComputedStyle(el);
      if (!isVisible(el, cs)) continue;
      if (el.shadowRoot) walk(el.shadowRoot, true);

      const r = el.getBoundingClientRect();
      if (!r || r.width < 2 || r.height < 2) continue;
      if (r.bottom < -40 || r.top > vh + 120 || r.right < -20 || r.left > vw + 20) continue;

      const isIframe = tag === 'IFRAME';
      let iframeSrc = '';
      if (isIframe) {{
        iframeSrc = String(el.getAttribute('src') || el.src || '').trim();
        if (iframeSrc.startsWith('//')) iframeSrc = location.protocol + iframeSrc;
        if (!iframeSrc || /^(?:about:blank|javascript:)/i.test(iframeSrc) || r.width < 100 || r.height < 80) continue;
      }}
      const isEmbed = tag === 'EMBED';
      const isObject = tag === 'OBJECT';
      const isCanvas = tag === 'CANVAS';
      let nonDomSrc = '';
      let isNonDomSurface = false;
      if (isEmbed || isObject) {{
        nonDomSrc = String(el.getAttribute(isEmbed ? 'src' : 'data') || '').trim();
        if (nonDomSrc.startsWith('//')) nonDomSrc = location.protocol + nonDomSrc;
        if (!nonDomSrc || /^(?:about:blank|javascript:)/i.test(nonDomSrc) || r.width < 100 || r.height < 80) continue;
        isNonDomSurface = true;
      }} else if (isCanvas) {{
        if (r.width < 150 || r.height < 80) continue;
        isNonDomSurface = true;
      }}

      const roleAttr = String(el.getAttribute('role') || '').toLowerCase();
      const inputType = tag === 'INPUT' ? String(el.type || 'text').toLowerCase() : '';
      if (tag === 'INPUT' && inputType === 'hidden') continue;
      const isCtrl = tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT';
      const isInteractive = INTERACTIVE_TAGS.has(tag) || INTERACTIVE_ROLES.test(roleAttr) || cs.cursor === 'pointer' || el.isContentEditable;
      const dText = directText(el);
      const isSemanticText = tag !== 'DIV' && tag !== 'SPAN' && tag !== 'IMG' && CONTENT_TAGS.has(tag);
      const nonDomLabel = isCanvas
        ? (String(el.getAttribute('aria-label') || el.getAttribute('title') || '').replace(/\s+/g, ' ').trim() || ('canvas ' + Math.round(r.width) + 'x' + Math.round(r.height)))
        : (String(el.getAttribute('title') || el.getAttribute('aria-label') || '').replace(/\s+/g, ' ').trim() || (tag.toLowerCase() + ': ' + nonDomSrc.slice(0, 120)));
      const visText = isIframe
        ? String(el.getAttribute('title') || el.getAttribute('aria-label') || '').replace(/\s+/g, ' ').trim() || ('iframe: ' + iframeSrc.slice(0, 120))
        : (isNonDomSurface
          ? nonDomLabel
          : ((isInteractive || isSemanticText) ? cleanText(el) : dText));
      const hasImg = tag === 'IMG' || Boolean(cs.backgroundImage && cs.backgroundImage.includes('url('));
      const hasSvgOrIcon = Boolean(el.querySelector && el.querySelector('svg, i[class*="icon" i], span[class*="icon" i]'));

      if (!isIframe && !isNonDomSurface && !isInteractive && !hasImg && !((tag === 'DIV' || tag === 'SPAN') ? dText.length >= 1 : (CONTENT_TAGS.has(tag) && visText.length > 0))) continue;
      if (!isIframe && !isNonDomSurface && (tag === 'DIV' || tag === 'SPAN') && !isInteractive && !hasImg && visText.length > 400 && el.children.length > 3) continue;

      if (isSemanticText && !isInteractive && !hasImg && visText.length > 0
        && !el.querySelector('input,button,a,select,textarea,img,iframe,[role="button"],[role="link"]')) {{
        for (const desc of el.querySelectorAll('span,strong,em,b,i,small,u,s,mark,sup,sub,code')) {{
          absorbedTextEls.add(desc);
        }}
      }}

      const fgRgb = parseRgb(cs.color) || [0, 0, 0, 1];
      const ownBg = parseRgb(cs.backgroundColor);
      const effBg = effectiveBg(el);
      const rawCr = contrastRatio(fgRgb, effBg);
      const effOp = effectiveOpacity(el);
      const fsPx = parseFloat(cs.fontSize) || 14;
      const fw = parseFloat(cs.fontWeight) || 400;
      const bdrW = (parseFloat(cs.borderTopWidth) || 0) + (parseFloat(cs.borderBottomWidth) || 0) + (parseFloat(cs.borderLeftWidth) || 0) + (parseFloat(cs.borderRightWidth) || 0);
      const br = parseFloat(cs.borderRadius) || 0;
      const td = String(cs.textDecorationLine || cs.textDecoration || '');
      const ownBgAlpha = ownBg ? clamp01(ownBg[3]) : 0;
      const bgDelta = ownBg && ownBg[3] >= 0.25 ? Math.min(1, Math.abs(relLum(ownBg) - bodyLum) * 1.6) : 0;
      const inModal = Boolean(el.closest && el.closest('[role="dialog"], [role="alertdialog"], dialog[open], [aria-modal="true"]'));
      const pos = cs.position;
      let fixedOrSticky = pos === 'fixed' || pos === 'sticky';
      if (!fixedOrSticky) {{
        let anc = el.parentElement || (el.getRootNode && el.getRootNode().host) || null;
        for (let d = 0; d < 16 && anc; d++) {{
          if (anc.nodeType === 1) {{
            if (anc === document.body || anc === document.documentElement) break;
            const ap = getComputedStyle(anc).position;
            if (ap === 'fixed' || ap === 'sticky') {{
              fixedOrSticky = true;
              break;
            }}
          }}
          anc = anc.parentElement || (anc.getRootNode && anc.getRootNode().host) || null;
        }}
      }}
      const zPlane = inModal ? 2 : (fixedOrSticky && (parseInt(cs.zIndex, 10) || 0) >= 100 ? 1 : 0);

      const rawVal = isCtrl ? String(el.value || '') : (el.isContentEditable ? String(el.textContent || '').trim() : '');
      const isBtnInput = tag === 'INPUT' && (inputType === 'submit' || inputType === 'button' || inputType === 'reset' || inputType === 'image');
      const liveValue = isBtnInput ? '' : rawVal.slice(0, 120);
      const placeholder = String(el.getAttribute('placeholder') || '').slice(0, 100);
      const ariaLabel = String(el.getAttribute('aria-label') || el.getAttribute('title') || el.getAttribute('alt') || (isIframe ? 'Embedded frame' : '')).slice(0, 160);
      const domName = String(el.getAttribute('name') || '').slice(0, 64);

      const hasVal = (!isBtnInput && liveValue.trim().length > 0) ? 1 : 0;
      const valLenNorm = hasVal ? clamp01(Math.log1p(liveValue.trim().length) / 6) : 0;
      const valDiffPh = (hasVal && liveValue !== placeholder) ? 1 : 0;
      const isDirty = isCtrl && inputType !== 'checkbox' && inputType !== 'radio'
        ? (String(el.value || '') !== String(el.defaultValue || '') ? 1 : 0)
        : (tag === 'INPUT' && (inputType === 'checkbox' || inputType === 'radio') ? (el.checked !== el.defaultChecked ? 1 : 0) : 0);
      const isFocused = document.activeElement === el ? 1 : 0;
      const isRequired = (Boolean(el.required) || el.getAttribute('aria-required') === 'true') ? 1 : 0;
      const isReadOnly = (Boolean(el.readOnly) || el.getAttribute('aria-readonly') === 'true') ? 1 : 0;
      const isCE = el.isContentEditable ? 1 : 0;
      const hasValidity = Boolean(el.validity && typeof el.validity.valid === 'boolean');
      const vValid = hasValidity ? (el.validity.valid ? 1 : 0) : 0;
      const vMissing = hasValidity && el.validity.valueMissing ? 1 : 0;
      const vType = hasValidity && el.validity.typeMismatch ? 1 : 0;
      const vPattern = hasValidity && (el.validity.patternMismatch || el.validity.rangeOverflow || el.validity.rangeUnderflow || el.validity.tooShort || el.validity.tooLong || el.validity.customError) ? 1 : 0;
      const hasValMsg = Boolean(el.validationMessage && String(el.validationMessage).trim().length > 0) ? 1 : 0;
      const ariaInv = el.getAttribute('aria-invalid') === 'true' ? 1 : 0;
      const isDomDisabled = (Boolean(el.disabled) || el.getAttribute('aria-disabled') === 'true' || Boolean(el.closest && el.closest('fieldset[disabled]'))) ? 1 : 0;
      const peNone = cs.pointerEvents === 'none' ? 1 : 0;
      const curNotAllowed = cs.cursor === 'not-allowed' ? 1 : 0;
      const clsStr = typeof el.className === 'string' ? el.className : '';
      const hasDisabledClass = /(?:^|\s)(?:disabled|is-disabled|btn-disabled|mui-disabled|ant-btn-disabled)(?=\s|$)/i.test(clsStr);
      const isControlOrBtn = tag === 'BUTTON' || isCtrl || /^(button|tab|menuitem|checkbox|radio|switch|combobox|listbox|slider|spinbutton)$/.test(roleAttr);
      const isInputLike = isCtrl || /^(textbox|searchbox|combobox|listbox|spinbutton)$/.test(roleAttr) || el.isContentEditable;
      const isVisDisabled = (!isDomDisabled && isControlOrBtn && effOp > 0.05 && (peNone === 1 || curNotAllowed === 1 || hasDisabledClass || (effOp < 0.55 && cs.cursor !== 'pointer' && !isInputLike))) ? 1 : 0;
      const aspect = r.width / Math.max(1, r.height);
      const isIconOnly = (isInteractive && effOp > 0.08 && visText.length === 0 && r.width >= 12 && r.height >= 12 && r.width <= 96 && r.height <= 96 && aspect >= 0.35 && aspect <= 3.0 && (hasSvgOrIcon || tag === 'IMG')) ? 1 : 0;
      const hasSpinner = (el.getAttribute('aria-busy') === 'true' || Boolean(el.querySelector && el.querySelector('[role="progressbar"], [aria-busy="true"], [class*="spinner" i], [class*="loading" i]'))) ? 1 : 0;
      const isCheckedLive = (Boolean(el.checked) || el.getAttribute('aria-checked') === 'true') ? 1 : 0;
      const isExpandedAttr = el.getAttribute('aria-expanded');
      const isExpandedLive = (isExpandedAttr === 'true' || (tag === 'DETAILS' && el.open)) ? 1 : 0;
      const isSelectedLive = (el.getAttribute('aria-selected') === 'true' || (el.getAttribute('aria-current') && el.getAttribute('aria-current') !== 'false')) ? 1 : 0;
      const bdrTop = parseRgb(cs.borderTopColor), bdrBot = parseRgb(cs.borderBottomColor);
      const bdrRed = bdrW > 0.4 ? Math.max(redScore(bdrTop), redScore(bdrBot)) : 0;
      const bdrGreen = bdrW > 0.4 ? Math.max(greenScore(bdrTop), greenScore(bdrBot)) : 0;
      const bgRed = redScore(ownBg), bgGreen = greenScore(ownBg), txtRed = redScore(fgRgb);
      const crNorm = clamp01(Math.min(rawCr, 21) / 21);
      const isTextOrNumField = isInputLike && inputType !== 'checkbox' && inputType !== 'radio' && tag !== 'SELECT';
      let userInvalid = false;
      try {{ userInvalid = typeof el.matches === 'function' && el.matches(':user-invalid'); }} catch {{}}
      const isInvalid = Boolean(isInputLike && (ariaInv || userInvalid || (hasValidity && !el.validity.valid && ((isTextOrNumField && !el.validity.valueMissing && rawVal.trim().length > 0) || (isDirty === 1 && !el.validity.valueMissing))) || /(?:^|\s)(?:is-invalid|has-error|field-error|input-error)(?=\s|$)/i.test(clsStr) || (isTextOrNumField && bdrRed > 0.72 && (hasVal === 1 || isDirty === 1))));
      const fIdx = registerForm(resolveFormOf(el));
      const formAttr = el.getAttribute('form');
      const isSubmit = Boolean((tag === 'BUTTON' && (String(el.type || '').toLowerCase() === 'submit' || (!el.getAttribute('type') && (fIdx >= 0 || Boolean(formAttr))))) || (tag === 'INPUT' && inputType === 'submit'));
      const href = isIframe
        ? iframeSrc.slice(0, 400)
        : ((isEmbed || isObject)
          ? nonDomSrc.slice(0, 400)
          : (tag === 'A' ? String(el.getAttribute('href') || '').slice(0, 400) : ''));
      const imgSrc = tag === 'IMG' ? String(el.currentSrc || el.getAttribute('src') || '').slice(0, 200) : '';
      const textOut = (isBtnInput ? (el.value || visText) : (visText || '')).slice(0, 1000);

      if (atoms.length > 0 && tryCoalesceSpan(atoms[atoms.length - 1], tag, isInteractive, hasImg, r, sx, sy, textOut, fsPx, zPlane)) {{
        elToKey.set(el, atoms.length - 1);
        continue;
      }}

      const idxKey = atoms.length;
      elToKey.set(el, idxKey);
      const vpRect = [Math.round(r.left), Math.round(r.top), Math.round(r.width), Math.round(r.height)];
      const docRect = [Math.round(r.left + sx), Math.round(r.top + sy), Math.round(r.width), Math.round(r.height)];

      atoms.push({{
        idx_key: idxKey,
        doc_rect: docRect,
        vp_rect: vpRect,
        tag,
        input_type: inputType,
        role_attr: roleAttr,
        text: textOut,
        placeholder,
        aria_label: ariaLabel,
        live_value: liveValue,
        dom_name: domName,
        href,
        img_src: imgSrc,
        selector_hint: selectorFor(el),
        font_size: fsPx,
        font_weight: fw,
        italic: cs.fontStyle === 'italic',
        strikethrough: td.includes('line-through'),
        underline: td.includes('underline'),
        contrast: rawCr,
        bg_delta: bgDelta,
        own_bg_alpha: ownBgAlpha,
        has_border: bdrW > 0.5,
        has_shadow: Boolean(cs.boxShadow && cs.boxShadow !== 'none'),
        is_solid_fill: ownBgAlpha >= 0.75 && bgDelta >= 0.15,
        border_radius: br,
        opacity: effOp,
        red_salience: Math.max(bgRed, txtRed, bdrRed),
        green_salience: Math.max(bgGreen, greenScore(fgRgb), bdrGreen),
        accent_salience: Math.max(accentScore(ownBg), accentScore(fgRgb)),
        z_plane: zPlane,
        fixed_or_sticky: fixedOrSticky,
        cursor_pointer: cs.cursor === 'pointer',
        is_clickable: isInteractive && !isInputLike,
        is_editable: isInputLike,
        in_form: fIdx >= 0,
        form_idx: fIdx,
        is_submit: isSubmit,
        is_invalid: isInvalid,
        is_required: isRequired === 1,
        is_disabled: isDomDisabled === 1,
        is_visually_disabled: isVisDisabled === 1,
        is_icon_only: isIconOnly === 1,
        checked: (tag === 'INPUT' && (inputType === 'checkbox' || inputType === 'radio')) || el.hasAttribute('aria-checked') ? isCheckedLive === 1 : null,
        expanded: isExpandedAttr !== null ? isExpandedLive === 1 : (tag === 'DETAILS' ? Boolean(el.open) : null),
        selected: el.hasAttribute('aria-selected') || el.hasAttribute('aria-current') ? isSelectedLive === 1 : null,
        has_popup: el.hasAttribute('aria-haspopup') && el.getAttribute('aria-haspopup') !== 'false',
        is_prose_block: tag === 'P' && textOut.length >= 60,
        in_shadow_open: inShadowOpen,
        parent_box_key: getBoxKey(el),
        is_main_content: Boolean(el.closest && el.closest('main, [role="main"], article')),
        f32: [hasVal, valLenNorm, valDiffPh, isDirty, isFocused, isRequired, isReadOnly, isCE, hasValidity ? 1 : 0, vValid, vMissing, vType, vPattern, hasValMsg, ariaInv, isDomDisabled, isVisDisabled, effOp, peNone, curNotAllowed, crNorm, bdrRed, bdrGreen, bgRed, bgGreen, txtRed, isIconOnly, hasSpinner, isCheckedLive, isExpandedLive, isSelectedLive, inModal ? 1 : 0]
      }});
    }}
  }};
  walk(document, false);

  const label_pairs = [];
  const error_pairs = [];
  const pushPair = (arr, sEl, dEl, max) => {{
    if (!sEl || !dEl || sEl === dEl || arr.length >= max) return;
    const sk = elToKey.get(sEl), dk = elToKey.get(dEl);
    if (sk !== undefined && dk !== undefined && sk !== dk) arr.push([sk, dk]);
  }};
  for (const lbl of document.querySelectorAll('label')) {{
    const f = lbl.getAttribute('for');
    const ctrl = f ? document.getElementById(f) : lbl.querySelector('input:not([type="hidden"]), select, textarea');
    if (ctrl) pushPair(label_pairs, lbl, ctrl, 120);
  }}
  for (const ctrl of document.querySelectorAll('input, select, textarea, [role="textbox"], [role="combobox"], [role="checkbox"], [role="radio"]')) {{
    const lby = ctrl.getAttribute('aria-labelledby');
    if (lby) for (const id of lby.trim().split(/\s+/)) pushPair(label_pairs, document.getElementById(id), ctrl, 120);
    const errId = ctrl.getAttribute('aria-errormessage');
    if (errId) for (const id of errId.trim().split(/\s+/)) pushPair(error_pairs, document.getElementById(id), ctrl, 60);
  }}

  return {{
    url: location.href,
    title: document.title || '',
    vw,
    vh,
    doc_height: docHeight,
    scroll_x: sx,
    scroll_y: sy,
    dark_mode: darkMode,
    atoms,
    label_pairs,
    error_pairs,
  }};
}})()"#
    )
}

fn mini_embedding_text(texte: &str, out: &mut [f32], offset: usize) {
    let mut norm = String::new();
    for ch in texte.chars().take(96).nfd() {
        let code = ch as u32;
        if (0x0300..=0x036f).contains(&code) {
            continue;
        }
        norm.push(ch);
    }
    let norm = norm
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if norm.is_empty() {
        return;
    }

    let wrapped = format!("^{norm}$");
    let units: Vec<u16> = wrapped.encode_utf16().collect();
    for i in 0..units.len().saturating_sub(1) {
        let mut h2: u32 = 0x811c_9dc5;
        h2 = (h2 ^ units[i] as u32).wrapping_mul(0x0100_0193);
        h2 = (h2 ^ units[i + 1] as u32).wrapping_mul(0x0100_0193);
        let b2 = ((h2 >> 1) & 31) as usize;
        out[offset + b2] += if (h2 & 1) != 0 { 1.0 } else { -1.0 };

        if i + 2 < units.len() {
            let h3 = (h2 ^ units[i + 2] as u32).wrapping_mul(0x0100_0193);
            let b3 = ((h3 >> 1) & 31) as usize;
            out[offset + b3] += if (h3 & 1) != 0 { 1.2 } else { -1.2 };
        }
    }

    static WORD_RE: OnceLock<Regex> = OnceLock::new();
    let word_re = WORD_RE.get_or_init(|| {
        Regex::new(r"[^a-z0-9\u{0370}-\u{03ff}\u{0400}-\u{04ff}\u{0590}-\u{05ff}\u{0600}-\u{06ff}\u{0900}-\u{097f}\u{0e00}-\u{0e7f}\u{1100}-\u{11ff}\u{3040}-\u{30ff}\u{4e00}-\u{9fff}\u{ac00}-\u{d7af}€$£¥₹%°★×✕]+").unwrap()
    });
    for tok in word_re.split(&norm).filter(|s| !s.is_empty()).take(8) {
        let mut hw: u32 = 0x9e37_79b1;
        for u in tok.encode_utf16() {
            hw = (hw ^ u as u32).wrapping_mul(0x0100_0193);
        }
        let bw = ((hw >> 1) & 31) as usize;
        out[offset + bw] += if (hw & 1) != 0 { 1.6 } else { -1.6 };
    }

    let mut sq = 0.0f32;
    for d in 0..32 {
        let v = out[offset + d];
        sq += v * v;
    }
    if sq > 1e-8 {
        let inv = 1.0 / sq.sqrt();
        for d in 0..32 {
            out[offset + d] *= inv;
        }
    }
}

fn price_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:(?:€|\$|£|¥|CHF|EUR|USD|CAD|AUD|₹|₽|₩)\s*\d[\d\s\u{00a0}.,]*|\d[\d\s\u{00a0}.,]*\s*(?:€|\$|£|¥|CHF|EUR|USD|CAD|AUD|₹|₽|₩))").unwrap()
    })
}

fn rating_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:[★☆⭐]|\b[1-5](?:[.,]\d)?\s*/\s*5\b|\b\d+(?:[.,]\d)?\s*stars?\b)")
            .unwrap()
    })
}

fn unit_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"[€$£¥₹%°★☆µΩ]|\b(?:km|cm|mm|kg|m²|m2|kWh|V|mV|Hz|MHz|GHz|GB|Go|Mo|To)\b")
            .unwrap()
    })
}

fn pag_href_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:[?&](?:page|p|pg|pagenum|page_?num|offset|start|from|skip|paged)=\d+|/(?:page|pages|seite|pagina|pag)[/_-]\d+)").unwrap()
    })
}

#[inline]
fn clamp(v: f32, lo: f32, hi: f32) -> f32 {
    if !v.is_finite() {
        lo
    } else {
        v.clamp(lo, hi)
    }
}

/// Slice up to `MAX_FOVEAL_CROPS` aspect-preserving `32x32x3` CHW RGB crops on `#0f172a` letterbox.
pub fn slice_foveal_crops_rgb(
    rgb: &[u8],
    img_w: u32,
    img_h: u32,
    atoms: &[ProbeAtom],
    vw: f32,
    vh: f32,
) -> (Vec<f32>, usize, Vec<i64>) {
    let n = atoms.len();
    let mut node_to_crop_slot = vec![0i64; n];
    if rgb.len() < (img_w as usize) * (img_h as usize) * 3 || img_w == 0 || img_h == 0 || n == 0 {
        return (vec![0.0f32; 3 * 32 * 32], 0, node_to_crop_slot);
    }

    let mut candidates: Vec<(i32, usize)> = Vec::new();
    for (i, a) in atoms.iter().enumerate() {
        let [x, y, w, h] = a.vp_rect;
        if w < 10.0 || h < 10.0 || x + w <= 0.0 || y + h <= 0.0 || x >= vw || y >= vh {
            continue;
        }
        let prio = if a.is_icon_only {
            100
        } else if a.is_invalid || a.is_visually_disabled {
            85
        } else if a.is_submit {
            80
        } else if a.is_clickable || a.is_editable {
            50
        } else if !a.img_src.is_empty() {
            30
        } else {
            0
        };
        if prio > 0 {
            candidates.push((prio, i));
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    candidates.truncate(MAX_FOVEAL_CROPS);

    if candidates.is_empty() {
        return (vec![0.0f32; 3 * 32 * 32], 0, node_to_crop_slot);
    }

    let raw_sx = img_w as f32 / vw.max(1.0);
    let raw_sy = img_h as f32 / vh.max(1.0);
    let uniform = (raw_sx - raw_sy).abs() <= 0.06;
    let sx = if uniform {
        raw_sx
    } else {
        (raw_sx * 2.0).round().max(2.0) * 0.5
    };
    let sy = if uniform { raw_sy } else { sx };

    let m = candidates.len();
    let mut out = vec![0.0f32; m * 3 * 32 * 32];
    let inv255 = 1.0f32 / 255.0;
    let bg_r = 15.0 * inv255;
    let bg_g = 23.0 * inv255;
    let bg_b = 42.0 * inv255;

    for (slot, &(_, node_idx)) in candidates.iter().enumerate() {
        node_to_crop_slot[node_idx] = (slot + 1) as i64;
        let vp = atoms[node_idx].vp_rect;
        let raw_w = vp[2] * sx;
        let raw_h = vp[3] * sy;
        let capped_w = if raw_h > 0.0 && raw_w > raw_h * 3.0 {
            raw_h * 3.0
        } else {
            raw_w
        };
        let pad_x = 4.0 * sx;
        let pad_y = 4.0 * sy;
        let x0 = (vp[0] * sx - pad_x).round().clamp(0.0, (img_w - 1) as f32) as usize;
        let y0 = (vp[1] * sy - pad_y).round().clamp(0.0, (img_h - 1) as f32) as usize;
        let x1 = (vp[0] * sx + capped_w + pad_x)
            .round()
            .clamp((x0 + 1) as f32, img_w as f32) as usize;
        let y1 = (vp[1] * sy + raw_h + pad_y)
            .round()
            .clamp((y0 + 1) as f32, img_h as f32) as usize;

        let src_w = (x1 - x0).max(1);
        let src_h = (y1 - y0).max(1);
        let fit_scale = (32.0 / src_w as f32).min(32.0 / src_h as f32);
        let dst_w = (src_w as f32 * fit_scale).round().clamp(1.0, 32.0) as usize;
        let dst_h = (src_h as f32 * fit_scale).round().clamp(1.0, 32.0) as usize;
        let off_x = (32 - dst_w) / 2;
        let off_y = (32 - dst_h) / 2;

        let base_r = slot * 3072;
        let base_g = base_r + 1024;
        let base_b = base_g + 1024;

        for p in 0..1024 {
            out[base_r + p] = bg_r;
            out[base_g + p] = bg_g;
            out[base_b + p] = bg_b;
        }

        for dy in 0..dst_h {
            let sy_f = (dy as f32 + 0.5) * (src_h as f32 / dst_h as f32) - 0.5;
            let sy_i = (y0 as f32 + sy_f).round().clamp(y0 as f32, (y1 - 1) as f32) as usize;
            let dst_row = (off_y + dy) * 32 + off_x;
            for dx in 0..dst_w {
                let sx_f = (dx as f32 + 0.5) * (src_w as f32 / dst_w as f32) - 0.5;
                let sx_i = (x0 as f32 + sx_f).round().clamp(x0 as f32, (x1 - 1) as f32) as usize;
                let src_idx = (sy_i * img_w as usize + sx_i) * 3;
                out[base_r + dst_row + dx] = rgb[src_idx] as f32 * inv255;
                out[base_g + dst_row + dx] = rgb[src_idx + 1] as f32 * inv255;
                out[base_b + dst_row + dx] = rgb[src_idx + 2] as f32 * inv255;
            }
        }
    }

    (out, m, node_to_crop_slot)
}

/// Convert a `ProbeSnapshot` (+ optional decoded viewport RGB + temporal state) into `InferInput`.
pub fn build_infer_input(
    snap: &ProbeSnapshot,
    rgb_frame: Option<(&[u8], u32, u32)>,
    prev_h: Option<Vec<f32>>,
    prev_num_nodes: usize,
    prev_action_kind: ActionKind,
    prev_target_idx: i64,
) -> InferInput {
    let atoms = &snap.atoms;
    let n = atoms.len();
    let vw = snap.vw.max(1.0);
    let vh = snap.vh.max(1.0);
    let inv_vw = 1.0 / vw;
    let inv_vh = 1.0 / vh;
    let inv_vp_area = 1.0 / (vw * vh);
    let doc_h = snap.doc_height.max(vh);
    let inv_doc_h = 1.0 / doc_h;
    let header_band_y = (vh * 0.25).min(180.0);

    let mut nf = vec![0.0f32; n * NODE_DIM];

    let mut fonts: Vec<f32> = atoms.iter().map(|a| a.font_size.max(8.0)).collect();
    fonts.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median_font = if fonts.is_empty() {
        14.0
    } else {
        fonts[fonts.len() / 2].max(8.0)
    };

    // Lightweight structural pass: repeat counts, row/col density, and repeated card containers.
    let mut col_sig_counts: HashMap<(i32, i32, i32, &str), usize> = HashMap::new();
    let mut row_counts: HashMap<(i32, i32), usize> = HashMap::new();
    let mut style_sig_counts: HashMap<(&str, i32, i32, bool), usize> = HashMap::new();
    let mut box_members: HashMap<i32, Vec<usize>> = HashMap::new();
    let mut table_cell_count = 0usize;
    let mut form_ctrl_count = 0usize;
    let mut has_password = 0.0f32;
    let mut media_hero_count = 0usize;
    let mut prose_count = 0usize;

    for (i, a) in atoms.iter().enumerate() {
        let cs = (
            a.z_plane,
            (a.doc_rect[0] / 18.0).round() as i32,
            (a.font_size / 2.0).round() as i32,
            a.tag.as_str(),
        );
        *col_sig_counts.entry(cs).or_insert(0) += 1;
        let cy = a.doc_rect[1] + a.doc_rect[3] * 0.5;
        let rs = (a.z_plane, (cy / 14.0).round() as i32);
        *row_counts.entry(rs).or_insert(0) += 1;
        let ss = (
            a.tag.as_str(),
            (a.font_size / 2.0).round() as i32,
            (a.font_weight / 100.0).round() as i32,
            a.is_clickable,
        );
        *style_sig_counts.entry(ss).or_insert(0) += 1;
        if a.parent_box_key >= 0 {
            box_members.entry(a.parent_box_key).or_default().push(i);
        }
        if a.tag == "TH" || a.tag == "TD" || a.tag == "TR" {
            table_cell_count += 1;
        }
        if a.is_editable && a.input_type != "search" && a.role_attr != "searchbox" {
            form_ctrl_count += 1;
        }
        if a.input_type == "password" && !a.is_disabled {
            has_password = 1.0;
        }
        if !a.img_src.is_empty() && a.doc_rect[2] * a.doc_rect[3] >= 2500.0 {
            media_hero_count += 1;
        }
        if a.is_prose_block {
            prose_count += 1;
        }
    }

    // Identify repeated card-like containers (2+ distinct containers sharing similar shape/member count).
    let mut card_member_set: HashSet<usize> = HashSet::new();
    let mut card_title_set: HashSet<usize> = HashSet::new();
    let mut card_price_set: HashSet<usize> = HashSet::new();
    let mut card_action_set: HashSet<usize> = HashSet::new();
    let mut card_image_set: HashSet<usize> = HashSet::new();
    let mut box_sig_groups: HashMap<(bool, bool, bool), Vec<i32>> = HashMap::new();

    for (&bk, members) in &box_members {
        if members.len() < 2 || members.len() > 24 {
            continue;
        }
        let has_heading = members
            .iter()
            .any(|&idx| matches!(atoms[idx].tag.as_str(), "H1" | "H2" | "H3" | "H4"));
        let has_price = members
            .iter()
            .any(|&idx| price_re().is_match(atoms[idx].text.trim()));
        let has_action = members.iter().any(|&idx| atoms[idx].is_clickable);
        let has_media = members.iter().any(|&idx| !atoms[idx].img_src.is_empty());
        if (has_heading || has_media) && (has_price || has_action) {
            box_sig_groups
                .entry((has_heading, has_price, has_action))
                .or_default()
                .push(bk);
        }
    }

    let mut detected_card_boxes = 0usize;
    let mut min_card_y = f32::INFINITY;
    let mut max_card_y = 0.0f32;
    for keys in box_sig_groups.values() {
        if keys.len() >= 2 {
            detected_card_boxes += keys.len();
            for bk in keys {
                if let Some(members) = box_members.get(bk) {
                    for &idx in members {
                        card_member_set.insert(idx);
                        let a = &atoms[idx];
                        if a.doc_rect[1] < min_card_y {
                            min_card_y = a.doc_rect[1];
                        }
                        if a.doc_rect[1] + a.doc_rect[3] > max_card_y {
                            max_card_y = a.doc_rect[1] + a.doc_rect[3];
                        }
                        if matches!(a.tag.as_str(), "H1" | "H2" | "H3" | "H4") {
                            card_title_set.insert(idx);
                        }
                        if !a.strikethrough && price_re().is_match(a.text.trim()) {
                            card_price_set.insert(idx);
                        }
                        if a.is_clickable {
                            card_action_set.insert(idx);
                        }
                        if !a.img_src.is_empty() {
                            card_image_set.insert(idx);
                        }
                    }
                }
            }
        }
    }
    let has_cards_grid = detected_card_boxes >= 2;
    let page_card_count_norm = clamp(detected_card_boxes as f32 / 12.0, 0.0, 1.0);

    let inv_n = 1.0 / (n.max(1) as f32);
    let page_table_frac = clamp(table_cell_count as f32 * inv_n * 2.5, 0.0, 1.0);
    let page_form_frac = clamp(form_ctrl_count as f32 * inv_n * 8.0, 0.0, 1.0);
    let page_media_frac = clamp(media_hero_count as f32 * inv_n * 4.0, 0.0, 1.0);
    let page_prose_frac = clamp(prose_count as f32 * inv_n * 3.0, 0.0, 1.0);
    let dense_table_rows = row_counts.values().filter(|&&c| c >= 3).count();

    let mut key_to_idx: HashMap<i32, usize> = HashMap::with_capacity(n);
    for (i, a) in atoms.iter().enumerate() {
        key_to_idx.insert(a.idx_key, i);
    }
    let mut label_src_set: HashSet<usize> = HashSet::new();
    let mut error_src_set: HashSet<usize> = HashSet::new();
    let mut label_pair_set: HashSet<(usize, usize)> = HashSet::new();
    let mut error_pair_set: HashSet<(usize, usize)> = HashSet::new();
    for &[sk, dk] in &snap.label_pairs {
        if let (Some(&s), Some(&d)) = (key_to_idx.get(&sk), key_to_idx.get(&dk)) {
            label_src_set.insert(s);
            label_pair_set.insert((s, d));
        }
    }
    for &[sk, dk] in &snap.error_pairs {
        if let (Some(&s), Some(&d)) = (key_to_idx.get(&sk), key_to_idx.get(&dk)) {
            error_src_set.insert(s);
            error_pair_set.insert((s, d));
        }
    }

    for (i, a) in atoms.iter().enumerate() {
        let o = i * NODE_DIM;
        let dr = a.doc_rect;
        let vr = a.vp_rect;
        let cx = vr[0] + vr[2] * 0.5;
        let cy = vr[1] + vr[3] * 0.5;
        let area = dr[2] * dr[3];
        let txt = a.text.as_str();
        let trimmed = txt.trim();
        let len = txt.chars().count() as f32;
        let digits = txt.chars().filter(|c| c.is_ascii_digit()).count() as f32;
        let words = txt.split_whitespace().count() as f32;
        let is_native_input = a.tag == "INPUT" || a.tag == "TEXTAREA";
        let is_native_button = a.tag == "BUTTON";
        let is_native_link = a.tag == "A";
        let is_native_select = a.tag == "SELECT";
        let is_check_radio =
            a.tag == "INPUT" && (a.input_type == "checkbox" || a.input_type == "radio");
        let in_vp = vr[1] + vr[3] > 0.0 && vr[1] < vh && vr[0] + vr[2] > 0.0 && vr[0] < vw;
        let has_rating = !a.strikethrough && trimmed.len() <= 60 && rating_re().is_match(trimmed);

        let ss = (
            a.tag.as_str(),
            (a.font_size / 2.0).round() as i32,
            (a.font_weight / 100.0).round() as i32,
            a.is_clickable,
        );
        let repeat_cnt = style_sig_counts
            .get(&ss)
            .copied()
            .unwrap_or(1)
            .saturating_sub(1);

        // [0..10] 2D geometry
        nf[o] = clamp(cx * inv_vw, 0.0, 2.0);
        nf[o + 1] = clamp(cy * inv_vh, -1.0, 5.0);
        nf[o + 2] = clamp(dr[1].max(0.0).ln_1p() / 10.0, 0.0, 1.5);
        nf[o + 3] = clamp(dr[2] * inv_vw, 0.0, 1.0);
        nf[o + 4] = clamp(dr[3] * inv_vh, 0.0, 1.0);
        nf[o + 5] = clamp(((dr[2] + 1.0) / (dr[3] + 1.0)).log2() / 4.0, -1.0, 1.0);
        nf[o + 6] = (area * inv_vp_area).max(0.0).sqrt().min(1.0);
        nf[o + 7] = if in_vp { 1.0 } else { 0.0 };
        nf[o + 8] = if vr[1] >= vh { 1.0 } else { 0.0 };
        nf[o + 9] = ((cx * inv_vw - 0.5).abs() * 2.0).min(1.0);
        nf[o + 10] = if vr[0] * inv_vw < 0.28 && dr[2] * inv_vw < 0.35 {
            1.0
        } else {
            0.0
        };

        // [11..27] Optical physics
        nf[o + 11] = clamp((a.font_size - 10.0) / 28.0, 0.0, 1.0);
        nf[o + 12] = clamp((a.font_weight - 100.0) / 800.0, 0.0, 1.0);
        nf[o + 13] = if a.italic { 1.0 } else { 0.0 };
        nf[o + 14] = if a.strikethrough { 1.0 } else { 0.0 };
        nf[o + 15] = if a.underline { 1.0 } else { 0.0 };
        nf[o + 16] = clamp(a.contrast.max(1.0).log2() / 4.4, 0.0, 1.0);
        nf[o + 17] = clamp(a.bg_delta, 0.0, 1.0);
        nf[o + 18] = clamp(a.own_bg_alpha, 0.0, 1.0);
        nf[o + 19] = if a.has_border { 1.0 } else { 0.0 };
        nf[o + 20] = if a.has_shadow { 1.0 } else { 0.0 };
        nf[o + 21] = if a.is_solid_fill { 1.0 } else { 0.0 };
        nf[o + 22] = (a.border_radius / 24.0).clamp(0.0, 1.0);
        nf[o + 23] = clamp(a.red_salience, 0.0, 1.0);
        nf[o + 24] = clamp(a.green_salience, 0.0, 1.0);
        nf[o + 25] = clamp(a.accent_salience, 0.0, 1.0);
        nf[o + 26] = clamp(a.z_plane as f32 / 2.0, 0.0, 1.0);
        nf[o + 27] = if a.fixed_or_sticky { 1.0 } else { 0.0 };

        // [28..39] Interactivity
        nf[o + 30] = if a.cursor_pointer { 1.0 } else { 0.0 };
        nf[o + 31] = if a.is_clickable { 1.0 } else { 0.0 };
        nf[o + 33] = if is_native_input { 1.0 } else { 0.0 };
        nf[o + 34] = if is_native_button { 1.0 } else { 0.0 };
        nf[o + 35] = if is_native_link { 1.0 } else { 0.0 };
        nf[o + 36] = if is_native_select { 1.0 } else { 0.0 };
        nf[o + 37] = if is_check_radio { 1.0 } else { 0.0 };
        nf[o + 38] = if a.input_type == "search" || a.role_attr == "searchbox" {
            1.0
        } else if a.is_editable && !is_native_input {
            0.5
        } else {
            0.0
        };
        nf[o + 39] = if a.checked == Some(true) || a.selected == Some(true) {
            1.0
        } else {
            0.0
        };

        // [40..47] Text shape & repeat count
        nf[o + 40] = (len.ln_1p() / 5.5).min(1.0);
        nf[o + 41] = if len > 0.0 { digits / len } else { 0.0 };
        nf[o + 42] = if unit_re().is_match(txt) { 1.0 } else { 0.0 };
        nf[o + 43] = (words / 12.0).min(1.0);
        nf[o + 44] = (repeat_cnt as f32 / 8.0).min(1.0);
        nf[o + 45] = if a.parent_box_key >= 0 { 1.0 } else { 0.0 };
        nf[o + 46] = if a.is_disabled {
            1.0
        } else if a.is_invalid {
            -1.0
        } else if a.is_required {
            0.5
        } else {
            0.0
        };
        nf[o + 47] = match a.expanded {
            Some(true) => 1.0,
            Some(false) => -1.0,
            None => 0.0,
        };

        // [48..63] Structural invariants
        let cs = (
            a.z_plane,
            (dr[0] / 18.0).round() as i32,
            (a.font_size / 2.0).round() as i32,
            a.tag.as_str(),
        );
        let col_cnt = col_sig_counts.get(&cs).copied().unwrap_or(1) as f32;
        let rs = (a.z_plane, ((dr[1] + dr[3] * 0.5) / 14.0).round() as i32);
        let row_cnt = row_counts.get(&rs).copied().unwrap_or(1) as f32;

        nf[o + 48] = clamp((a.font_size / median_font) / 2.5, 0.0, 1.0);
        nf[o + 49] = clamp(dr[1] * inv_doc_h, 0.0, 1.0);
        nf[o + 50] = if vr[0] * inv_vw > 0.65 && dr[2] * inv_vw < 0.42 {
            1.0
        } else {
            0.0
        };
        nf[o + 51] = 0.5;
        nf[o + 52] = (col_cnt / 10.0).min(1.0);
        nf[o + 53] = (row_cnt / 8.0).min(1.0);
        nf[o + 55] = if has_rating { 1.0 } else { 0.0 };
        nf[o + 56] =
            if a.tag.len() == 2 && a.tag.starts_with('H') && a.tag.as_bytes()[1].is_ascii_digit() {
                1.0
            } else {
                0.0
            };
        nf[o + 57] = if a.tag == "LABEL"
            || a.tag == "LEGEND"
            || a.tag == "FIELDSET"
            || a.tag == "FORM"
            || is_native_input
            || is_native_select
            || is_check_radio
        {
            1.0
        } else {
            0.0
        };
        nf[o + 58] = if a.tag == "TH" || a.tag == "TD" || a.tag == "TR" {
            1.0
        } else {
            0.0
        };
        nf[o + 59] = if a.tag == "LI" || a.tag == "DT" || a.tag == "DD" {
            1.0
        } else {
            0.0
        };
        nf[o + 60] = if !a.href.is_empty() { 1.0 } else { 0.0 };
        nf[o + 61] = if !a.placeholder.is_empty() || !a.live_value.is_empty() {
            1.0
        } else {
            0.0
        };
        nf[o + 62] = if snap.dark_mode { 1.0 } else { 0.0 };

        // [64..95] Multilingual hashed char n-gram embedding
        let embed_src = if !txt.is_empty() {
            txt
        } else if !a.placeholder.is_empty() {
            &a.placeholder
        } else {
            &a.role_attr
        };
        if !embed_src.is_empty() {
            mini_embedding_text(embed_src, &mut nf, o + 64);
        }

        // [96..103] Document bands & card grid context
        nf[o + 96] = if dr[1] < header_band_y { 1.0 } else { 0.0 };
        nf[o + 97] = if doc_h > vh * 1.15 && dr[1] > doc_h * 0.84 {
            1.0
        } else {
            0.0
        };
        nf[o + 98] = if has_cards_grid && dr[1] < min_card_y {
            1.0
        } else {
            0.0
        };
        nf[o + 99] = if card_member_set.contains(&i) {
            1.0
        } else {
            0.0
        };
        nf[o + 100] = if has_cards_grid && dr[1] >= max_card_y - 40.0 {
            1.0
        } else {
            0.0
        };
        nf[o + 101] = if !a.href.is_empty()
            && !card_member_set.contains(&i)
            && pag_href_re().is_match(&a.href)
        {
            1.0
        } else {
            0.0
        };

        // [104..119] Media, prose, main content
        let has_img = !a.img_src.is_empty();
        nf[o + 104] = if has_img { 1.0 } else { 0.0 };
        nf[o + 105] = if has_img {
            clamp(dr[2].max(0.0).ln_1p() / 7.0, 0.0, 1.0)
        } else {
            0.0
        };
        nf[o + 106] = if has_img {
            clamp(dr[3].max(0.0).ln_1p() / 7.0, 0.0, 1.0)
        } else {
            0.0
        };
        nf[o + 107] = if has_img {
            clamp(((dr[2] + 1.0) / (dr[3] + 1.0)).log2() / 3.0, -1.0, 1.0)
        } else {
            0.0
        };
        nf[o + 111] = if has_img && a.tag != "IMG" { 1.0 } else { 0.0 };
        nf[o + 112] = if a.is_prose_block { 1.0 } else { 0.0 };
        nf[o + 114] = 1.0;
        nf[o + 116] = if a.is_main_content { 1.0 } else { 0.0 };
        nf[o + 117] = clamp(dr[3] / (a.font_size * 1.35).max(12.0) / 6.0, 0.0, 1.0);

        // [121..143] Affordances, card members, semantic shape
        nf[o + 121] = if a.has_popup { 1.0 } else { 0.0 };
        nf[o + 122] = if is_native_select || a.role_attr == "combobox" {
            1.0
        } else {
            0.0
        };
        nf[o + 124] = if a.role_attr == "tab" { 1.0 } else { 0.0 };
        nf[o + 125] = if card_image_set.contains(&i) {
            1.0
        } else {
            0.0
        };
        nf[o + 126] = if card_title_set.contains(&i) {
            1.0
        } else {
            0.0
        };
        nf[o + 130] = if card_price_set.contains(&i) {
            1.0
        } else {
            0.0
        };
        nf[o + 131] = if card_action_set.contains(&i) {
            1.0
        } else {
            0.0
        };
        nf[o + 132] = if has_rating { 1.0 } else { 0.0 };
        nf[o + 133] = if !a.strikethrough && trimmed.len() <= 45 && price_re().is_match(trimmed) {
            1.0
        } else {
            0.0
        };
        nf[o + 135] = if error_src_set.contains(&i)
            || a.role_attr == "alert"
            || a.role_attr == "status"
            || (a.red_salience > 0.45
                && !a.is_clickable
                && !a.is_editable
                && (4..=160).contains(&trimmed.len()))
        {
            1.0
        } else {
            0.0
        };
        nf[o + 136] = if (a.href.starts_with("http://")
            || a.href.starts_with("https://")
            || a.href.starts_with('/'))
            && !a.href.starts_with('#')
        {
            1.0
        } else {
            0.0
        };
        nf[o + 137] = if a.input_type == "submit"
            || (is_native_button && a.is_solid_fill && a.z_plane == 0)
        {
            1.0
        } else {
            0.0
        };
        nf[o + 138] = if a.input_type == "password" { 1.0 } else { 0.0 };
        nf[o + 140] = if dense_table_rows >= 6 && row_cnt >= 3.0 && a.z_plane == 0 {
            1.0
        } else {
            0.0
        };
        nf[o + 142] = if a.tag == "SUMMARY" || a.expanded.is_some() {
            1.0
        } else {
            0.0
        };
        nf[o + 143] = if card_member_set.contains(&i) && detected_card_boxes >= 3 {
            1.0
        } else {
            0.0
        };

        // [146..159] Shadow/Form/Label/Error/Global densities
        nf[o + 146] = if a.in_shadow_open { 1.0 } else { 0.0 };
        nf[o + 148] = if a.tag == "LABEL" || a.tag == "LEGEND" {
            1.0
        } else {
            0.0
        };
        nf[o + 149] = if a.is_submit || a.input_type == "submit" {
            1.0
        } else {
            0.0
        };
        nf[o + 150] = if label_src_set.contains(&i) { 1.0 } else { 0.0 };
        nf[o + 151] = if error_src_set.contains(&i) { 1.0 } else { 0.0 };
        nf[o + 152] = page_table_frac;
        nf[o + 153] = page_form_frac;
        nf[o + 154] = has_password;
        nf[o + 155] = page_media_frac;
        nf[o + 156] = page_prose_frac;
        nf[o + 157] = page_card_count_norm;
        nf[o + 159] = if a.in_form { 1.0 } else { 0.0 };

        // [160..191] Live DOM physics probe
        if a.f32.len() == 32 {
            for k in 0..32 {
                nf[o + 160 + k] = clamp(a.f32[k], 0.0, 1.0);
            }
            let is_btn_input = a.tag == "INPUT"
                && matches!(
                    a.input_type.as_str(),
                    "submit" | "button" | "reset" | "image"
                );
            if is_btn_input {
                for k in 0..4 {
                    nf[o + 160 + k] = 0.0;
                }
            }
        }
    }

    let mut edge_src: Vec<i32> = Vec::new();
    let mut edge_dst: Vec<i32> = Vec::new();
    let mut edge_feat: Vec<f32> = Vec::new();
    let mut seen_edges: HashSet<(usize, usize)> = HashSet::new();

    let mut push_edge = |s: usize, d: usize, edge_type: Option<usize>| {
        if s == d || !seen_edges.insert((s, d)) {
            return;
        }
        let a_s = &atoms[s];
        let a_d = &atoms[d];
        let sr = a_s.doc_rect;
        let dr = a_d.doc_rect;
        let s_cy = sr[1] + sr[3] * 0.5;
        let d_cy = dr[1] + dr[3] * 0.5;
        let dx = clamp(
            ((dr[0] + dr[2] * 0.5) - (sr[0] + sr[2] * 0.5)) * inv_vw,
            -1.0,
            1.0,
        );
        let dy = clamp((d_cy - s_cy) * inv_vh, -1.0, 1.0);
        let dir_idx = if dy.abs() >= dx.abs() {
            if dy >= 0.0 {
                1
            } else {
                0
            }
        } else if dx >= 0.0 {
            3
        } else {
            2
        };

        let mut ef = [0.0f32; EDGE_DIM];
        if let Some(t) = edge_type {
            if t < 10 {
                ef[t] = 1.0;
            }
        }
        ef[dir_idx] = 1.0;
        ef[10] = dx;
        ef[11] = dy;
        ef[12] = dx.hypot(dy).min(1.0);
        ef[13] = if a_s.parent_box_key >= 0 && a_s.parent_box_key == a_d.parent_box_key {
            1.0
        } else {
            0.0
        };
        ef[14] = if a_s.z_plane == a_d.z_plane { 1.0 } else { 0.0 };
        ef[15] = if (sr[0] - dr[0]).abs() <= 12.0 {
            1.0
        } else {
            0.0
        };
        ef[16] = if (s_cy - d_cy).abs() <= 12.0 {
            1.0
        } else {
            0.0
        };
        ef[17] = clamp((a_s.font_size - a_d.font_size) / 14.0, -1.0, 1.0);
        ef[18] = clamp((a_s.font_weight - a_d.font_weight) / 500.0, -1.0, 1.0);
        ef[19] = clamp(((sr[2] + 4.0) / (dr[2] + 4.0)).log2() / 3.0, -1.0, 1.0);
        ef[22] = if a_s.is_prose_block || a_d.is_prose_block {
            1.0
        } else {
            0.0
        };
        ef[23] = if !a_s.img_src.is_empty() || !a_d.img_src.is_empty() {
            1.0
        } else {
            0.0
        };
        ef[24] = if a_s.form_idx >= 0 && a_s.form_idx == a_d.form_idx {
            1.0
        } else {
            0.0
        };
        ef[25] = if a_s.z_plane >= 1 && a_s.z_plane == a_d.z_plane {
            1.0
        } else {
            0.0
        };
        ef[26] = if label_pair_set.contains(&(s, d)) {
            1.0
        } else {
            0.0
        };
        ef[27] = if error_pair_set.contains(&(s, d)) {
            1.0
        } else {
            0.0
        };
        ef[28] = if a_d.is_disabled || a_d.is_visually_disabled {
            1.0
        } else {
            0.0
        };
        ef[29] = if a_s.is_editable { 1.0 } else { 0.0 };
        ef[30] = if a_d.is_submit || a_d.input_type == "submit" {
            1.0
        } else {
            0.0
        };
        ef[31] = if a_d.is_invalid { 1.0 } else { 0.0 };

        edge_src.push(s as i32);
        edge_dst.push(d as i32);
        edge_feat.extend_from_slice(&ef);
    };

    for &(s, d) in &label_pair_set {
        push_edge(s, d, Some(1));
    }
    for &(s, d) in &error_pair_set {
        push_edge(s, d, Some(2));
    }

    for i in 0..n {
        let ai = &atoms[i];
        let cx_i = ai.doc_rect[0] + ai.doc_rect[2] * 0.5;
        let cy_i = ai.doc_rect[1] + ai.doc_rect[3] * 0.5;
        let mut dists: Vec<(f32, usize)> = Vec::with_capacity(n.saturating_sub(1));
        for (j, aj) in atoms.iter().enumerate() {
            if i == j {
                continue;
            }
            let cx_j = aj.doc_rect[0] + aj.doc_rect[2] * 0.5;
            let cy_j = aj.doc_rect[1] + aj.doc_rect[3] * 0.5;
            let d2 = (cx_i - cx_j).powi(2) + (cy_i - cy_j).powi(2);
            dists.push((d2, j));
        }
        dists.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        for &(_, j) in dists.iter().take(6) {
            push_edge(j, i, None);
        }
    }

    let nodes: Vec<NodeTextInput> = atoms
        .iter()
        .map(|a| NodeTextInput {
            text: (!a.text.is_empty()).then(|| a.text.clone()),
            placeholder: (!a.placeholder.is_empty()).then(|| a.placeholder.clone()),
            aria_label: (!a.aria_label.is_empty()).then(|| a.aria_label.clone()),
            live_value: (!a.live_value.is_empty()).then(|| a.live_value.clone()),
            dom_name: (!a.dom_name.is_empty()).then(|| a.dom_name.clone()),
        })
        .collect();

    let (crop_pixels, num_crops, node_to_crop_slot) = match rgb_frame {
        Some((rgb, w, h)) => slice_foveal_crops_rgb(rgb, w, h, atoms, vw, vh),
        None => (vec![0.0f32; 3 * 32 * 32], 0, vec![0i64; n]),
    };

    InferInput {
        num_nodes: n,
        node_features_192: nf,
        edge_src,
        edge_dst,
        edge_features_32: edge_feat,
        nodes,
        url: snap.url.clone(),
        num_crops,
        crop_pixels,
        node_to_crop_slot,
        prev_h,
        prev_num_nodes,
        prev_action_kind,
        prev_target_idx,
    }
}
