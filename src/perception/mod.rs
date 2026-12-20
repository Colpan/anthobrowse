//! Anthobrowse-native local CPU web perception layer.
//!
//! Combines Anthobrowse's 0-FPS headless browser engine, proxy tunneling, stealth
//! alignment, and warm context pool with an optional local ONNX perception model
//! (compatible with Apache-2.0 `cyclade-1-int8.onnx` v1.0.0 weights; see
//! `THIRD_PARTY_NOTICES.md`).

pub mod engine;
pub mod probe;
pub mod safety;
pub mod tokenizer;
pub mod workflow;

pub use engine::{
    build_dense_neighbors, cosine_similarity, default_model_dir, ActionKind, InferInput,
    PerceptionBackend, PerceptionConfig, PerceptionEngine, RawPerception, ANCHOR_DIM,
    CAUSAL8_NAMES, DEFAULT_MODEL_FILENAME, DEFAULT_MODEL_SHA256, DEFAULT_VOCAB_SHA256,
    DELTA8_NAMES, D_MODEL, EDGE10_NAMES, EDGE_DIM, ICON_DIM, LOCAL_K, NODE_DIM, REGION8_NAMES,
    ROLE40_NAMES, SCENE12_NAMES, STATE12_NAMES,
};
pub use probe::{
    build_infer_input, build_probe_js, needs_foveal_crops, slice_foveal_crops_rgb, ProbeAtom,
    ProbeSnapshot, DEFAULT_MAX_NODES,
};
pub use safety::{
    audit_optical_contrast_rgb, sanitize_atoms_unicode_and_dom, sanitize_invisible_unicode,
};
pub use tokenizer::{fnv1a32, normalize_text, NodeTextInput, SubwordTokenizer};
pub use workflow::{
    render_template, WorkflowRunResult, WorkflowSpec, WorkflowStep, WorkflowStepResult,
    WORKFLOW_SCHEMA_VERSION,
};

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::OnceLock;

/// Controls whether `observe_page` captures a single 0-FPS viewport frame for foveal RGB crops.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FovealCropMode {
    /// Stay at true 0 FPS unless the viewport contains icon-only or visually-disabled controls.
    #[default]
    Auto,
    /// Always capture one viewport frame and slice `32x32x3` foveal RGB crops.
    Always,
    /// Never capture pixels (pure DOM/geometry/text inference at strict 0 FPS).
    Never,
}

/// Per-observation configuration for `CrawlSession::observe_page` / `CrawlStep::ObservePage`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ObserveOptions {
    /// Maximum number of DOM atoms sent to the perception backend (default `256`).
    #[serde(default = "default_max_nodes")]
    pub max_nodes: usize,
    /// Foveal RGB crop capture policy (default `auto` — preserves 0 FPS when unnecessary).
    #[serde(default)]
    pub foveal_crops: FovealCropMode,
    /// Include L2-normalized 128-D `anchor128` embeddings in serialized node JSON (default `false`).
    #[serde(default)]
    pub include_anchors: bool,
    /// Optional explicit directory containing the ONNX model and `potion101_32k/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_dir: Option<PathBuf>,
    /// Minimum cosine similarity for `icon_prototypes.json` matching (default `0.35`).
    #[serde(default = "default_icon_min_score")]
    pub icon_min_score: f32,
    /// Enable Layer 1B rendered-pixel contrast audit whenever a viewport RGB frame is captured (default `true`).
    #[serde(default = "default_true_bool")]
    pub optical_anti_ipi: bool,
    /// Attach sanitized hidden-panel text (from `visibility.rs` disclosure rules) to triggers in `nodes` and `view_1d` (default `false`; trigger metadata `[hidden tab: ...]` is always surfaced).
    #[serde(default)]
    pub include_disclosures: bool,
}

fn default_max_nodes() -> usize {
    DEFAULT_MAX_NODES
}
fn default_icon_min_score() -> f32 {
    0.35
}

impl Default for ObserveOptions {
    fn default() -> Self {
        Self {
            max_nodes: DEFAULT_MAX_NODES,
            foveal_crops: FovealCropMode::Auto,
            include_anchors: false,
            model_dir: None,
            icon_min_score: 0.35,
            optical_anti_ipi: true,
            include_disclosures: false,
        }
    }
}

/// Flexible element target usable by `ClickNode`, `FillNode`, and `SelectNode`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NodeTarget {
    /// Reference a handle from the latest `ObservePage` call (e.g. `"@n5"`).
    Handle { id: String },
    /// Standard CSS selector (delegates through Anthobrowse's deep shadow query helper).
    Selector { selector: String },
    /// Self-healing lookup via cosine similarity against the latest perceived `anchor128` vectors.
    Anchor {
        embedding: Vec<f32>,
        #[serde(default = "default_anchor_min_score")]
        min_score: f32,
        #[serde(default = "default_anchor_min_margin")]
        min_margin: f32,
    },
}

fn default_anchor_min_score() -> f32 {
    0.55
}
fn default_anchor_min_margin() -> f32 {
    0.05
}

/// Controls multi-band paintless viewport sweeping for full-page semantic perception.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FullPageObserveOptions {
    #[serde(flatten)]
    pub observe: ObserveOptions,
    /// Maximum number of viewport bands to scan (safety cap against infinite scroll, default `8`).
    #[serde(default = "default_max_bands")]
    pub max_bands: usize,
    /// Vertical pixel overlap between adjacent viewport bands (default `120.0`).
    #[serde(default = "default_overlap_px")]
    pub overlap_px: f64,
    /// Minimum `anchor128` cosine similarity for cross-band sticky/overlap deduplication (default `0.90`).
    #[serde(default = "default_dedup_anchor_score")]
    pub dedup_anchor_score: f32,
    /// Restore the initial `(scroll_x, scroll_y)` after the sweep completes (default `true`).
    #[serde(default = "default_true_bool")]
    pub restore_scroll: bool,
}

fn default_max_bands() -> usize {
    8
}
fn default_overlap_px() -> f64 {
    120.0
}
fn default_dedup_anchor_score() -> f32 {
    0.90
}
fn default_true_bool() -> bool {
    true
}

impl Default for FullPageObserveOptions {
    fn default() -> Self {
        Self {
            observe: ObserveOptions::default(),
            max_bands: default_max_bands(),
            overlap_px: default_overlap_px(),
            dedup_anchor_score: default_dedup_anchor_score(),
            restore_scroll: true,
        }
    }
}

/// Summary metadata for one scanned viewport band.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PageBandSummary {
    pub band_index: usize,
    pub scroll_y: f32,
    pub viewport_height: f32,
    pub scene: String,
    pub scene_confidence: f32,
    pub num_nodes: usize,
    pub num_unique_added: usize,
    pub num_crops: usize,
    pub probe_ms: f64,
    pub infer_ms: f64,
}

/// Merged multi-band semantic perception covering an entire document.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FullPagePerception {
    pub url: String,
    pub title: String,
    pub dominant_scene: String,
    pub doc_height: f32,
    pub viewport_height: f32,
    pub total_bands: usize,
    pub num_unique_nodes: usize,
    pub total_probe_ms: f64,
    pub total_infer_ms: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_status_code: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_by: Option<String>,
    pub bands: Vec<PageBandSummary>,
    pub view_1d: String,
    pub nodes: Vec<PerceivedNode>,
}

/// A single semantically perceived DOM node with actionable grounding fields.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PerceivedNode {
    pub id: String,
    pub index: usize,
    pub tag: String,
    pub role: String,
    pub role_confidence: f32,
    pub region: String,
    pub causal_effect: String,
    pub delta: String,
    pub reading_score: f32,
    pub parent_index: i32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub states: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub value: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub placeholder: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub aria_label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub href: String,
    /// Bounding box in CSS viewport pixels `[x, y, w, h]`.
    pub vp_rect: [f32; 4],
    /// Bounding box in CSS document pixels `[x, y, w, h]`.
    pub doc_rect: [f32; 4],
    /// Whether this node is fixed/sticky (used to deduplicate persistent headers/footers across bands).
    #[serde(default)]
    pub fixed_or_sticky: bool,
    /// Whether this node lives inside an open ShadowRoot (prevents `#id` dedup collisions across sibling web components).
    #[serde(default)]
    pub in_shadow_open: bool,
    /// Best-effort CSS selector for driving this element directly via Anthobrowse.
    pub selector_hint: String,
    /// Deterministic safety flag when clicking this node looks irreversible (pay/delete/submit).
    #[serde(default)]
    pub requires_confirmation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_match: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_score: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor128: Option<Vec<f32>>,
    /// If this visible trigger controls a collapsed/hidden DOM panel (tab, accordion, details, modal),
    /// populated from `visibility.rs`'s shared disclosure rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_panel_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_panel_chars: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_panel_items: Option<usize>,
    /// Sanitized hidden-panel text (only populated when `ObserveOptions::include_disclosures` is `true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_panel_text: Option<String>,
}

/// High-level semantic perception output for a page viewport.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PagePerception {
    pub url: String,
    pub title: String,
    pub scene: String,
    pub scene_confidence: f32,
    pub num_nodes: usize,
    pub num_edges: usize,
    pub num_crops: usize,
    pub crops_mode: FovealCropMode,
    pub temporal_mode: bool,
    pub vocab_loaded: bool,
    pub probe_ms: f64,
    pub infer_ms: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_status_code: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_by: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub stripped_invisible_chars: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub redacted_hidden_nodes: usize,
    /// Compact text representation ordered by reading salience (~110 tokens for typical pages).
    pub view_1d: String,
    pub nodes: Vec<PerceivedNode>,
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

/// Cached metadata for a single node from the most recent observation.
#[derive(Clone, Debug)]
pub struct RememberedNode {
    pub selector_hint: String,
    pub role: String,
    pub causal_effect: String,
    pub text: String,
    pub is_submit: bool,
    pub requires_confirmation: bool,
    pub anchor128: Vec<f32>,
}

/// Temporal memory carried across observations inside one warm `CrawlSession`.
#[derive(Clone, Debug, Default)]
pub struct TemporalMemory {
    pub prev_h: Option<Vec<f32>>,
    pub prev_num_nodes: usize,
    pub prev_action_kind: ActionKind,
    pub prev_target_idx: i64,
    pub last_nodes: Vec<RememberedNode>,
}

impl TemporalMemory {
    pub fn record_observation(
        &mut self,
        raw: &RawPerception,
        atoms: &[ProbeAtom],
        perceived: &[PerceivedNode],
    ) {
        self.prev_h = Some(raw.h_temporal.clone());
        self.prev_num_nodes = raw.num_nodes;
        self.prev_action_kind = ActionKind::None;
        self.prev_target_idx = -1;
        self.last_nodes = perceived
            .iter()
            .enumerate()
            .map(|(i, p)| RememberedNode {
                selector_hint: p.selector_hint.clone(),
                role: p.role.clone(),
                causal_effect: p.causal_effect.clone(),
                text: p.text.clone(),
                is_submit: atoms.get(i).map(|a| a.is_submit).unwrap_or(false),
                requires_confirmation: p.requires_confirmation,
                anchor128: raw.anchor128[i * ANCHOR_DIM..(i + 1) * ANCHOR_DIM].to_vec(),
            })
            .collect();
    }

    pub fn record_full_page(&mut self, nodes: &[RememberedNode]) {
        // Clear temporal hidden state because merged nodes span multiple viewport bands.
        self.prev_h = None;
        self.prev_num_nodes = 0;
        self.prev_action_kind = ActionKind::None;
        self.prev_target_idx = -1;
        self.last_nodes = nodes.to_vec();
    }

    pub fn record_action(&mut self, kind: ActionKind, selector_or_handle: &str) {
        self.prev_action_kind = kind;
        if let Some(idx) = selector_or_handle
            .strip_prefix("@n")
            .and_then(|s| s.parse::<usize>().ok())
        {
            if idx < self.last_nodes.len() {
                self.prev_target_idx = idx as i64;
                return;
            }
        }
        self.prev_target_idx = self
            .last_nodes
            .iter()
            .position(|n| n.selector_hint == selector_or_handle)
            .map(|i| i as i64)
            .unwrap_or(-1);
    }

    /// Resolve an `anchor128` embedding with both minimum score and top-1 vs top-2 margin checks.
    pub fn find_anchor_match(
        &self,
        target_anchor: &[f32],
        min_score: f32,
        min_margin: f32,
    ) -> Option<(usize, f32)> {
        if self.last_nodes.is_empty() || target_anchor.len() != ANCHOR_DIM {
            return None;
        }
        let mut best: Option<(usize, f32)> = None;
        let mut second = f32::NEG_INFINITY;
        for (i, cand) in self.last_nodes.iter().enumerate() {
            let s = cosine_similarity(target_anchor, &cand.anchor128);
            if best.map(|(_, bs)| s > bs).unwrap_or(true) {
                if let Some((_, prev_bs)) = best {
                    second = prev_bs;
                }
                best = Some((i, s));
            } else if s > second {
                second = s;
            }
        }
        let (idx, score) = best?;
        if score < min_score {
            return None;
        }
        if self.last_nodes.len() > 1 && (score - second) < min_margin {
            return None;
        }
        Some((idx, score))
    }
}

fn destructive_label_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:delete|remove|destroy|erase|cancel\s+(?:plan|subscription|order|account)|pay(?:\s+now)?|purchase|buy\s+now|place\s+order|checkout|submit\s+payment|confirm\s+(?:payment|order|delete|transfer)|transfer|wire|send\s+money|supprimer|payer|commander|ach[eè]ter|l[öo]schen|bezahlen|eliminar|pagar|削除|購入|支払い)\b").unwrap()
    })
}

fn consent_banner_label_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^\s*(?:accept(?:\s+all)?(?:\s+cookies?)?|allow(?:\s+all)?(?:\s+cookies?)?|reject(?:\s+all)?(?:\s+cookies?)?|decline(?:\s+all)?(?:\s+cookies?)?|manage\s+cookies?|cookie\s+(?:settings|preferences)|i\s+agree|got\s+it|ok(?:ay)?|dismiss|close\s+(?:alert|banner|chat))\s*$").unwrap()
    })
}

/// Deterministic safety check combining neural heads (`role40`, `causal8`) with
/// form-submit metadata and multilingual irreversible-action labels.
pub fn evaluate_commit_guard(
    role: &str,
    causal_effect: &str,
    label: &str,
    is_submit: bool,
) -> bool {
    if !is_submit
        && matches!(
            role,
            "PROSE_BLOCK"
                | "HEADING_MAIN"
                | "HEADING_SECTION"
                | "NOISE"
                | "PRICE_VALUE"
                | "METRIC_VALUE"
                | "TABLE_CELL"
                | "TABLE_HEADER"
                | "RESULT_COUNTER"
                | "MEDIA_ASSET"
        )
    {
        return false;
    }
    if destructive_label_re().is_match(label) {
        return true;
    }
    if (!is_submit || causal_effect == "DISMISS_OVERLAY")
        && consent_banner_label_re().is_match(label)
    {
        return false;
    }
    if role == "COMMIT_CTA" {
        return true;
    }
    if causal_effect == "COMMIT_ACTION" && is_submit {
        return true;
    }
    false
}

/// Reconcile neural `valid`/`invalid` probabilities against live DOM validity metadata,
/// ensuring a form control never emits mutually contradictory `[VALID · INVALID]` tags.
pub fn reconcile_validity_flags(
    valid_prob: f32,
    invalid_prob: f32,
    atom: &ProbeAtom,
) -> (bool, bool) {
    let has_validity = atom.f32.get(8).copied().unwrap_or(0.0) >= 0.5;
    let dom_valid = atom.f32.get(9).copied().unwrap_or(0.0) >= 0.5;
    if atom.is_invalid {
        return (false, true);
    }
    if has_validity {
        return if dom_valid {
            (true, false)
        } else {
            // Only flag invalid when filled/dirty so untouched required inputs stay clean.
            let filled_or_dirty = atom.f32.first().copied().unwrap_or(0.0) >= 0.5
                || atom.f32.get(3).copied().unwrap_or(0.0) >= 0.5;
            (false, filled_or_dirty)
        };
    }
    let neural_valid = valid_prob >= 0.5;
    let neural_invalid = invalid_prob >= 0.5;
    if neural_valid && neural_invalid {
        if valid_prob >= invalid_prob {
            (true, false)
        } else {
            (false, true)
        }
    } else {
        (neural_valid, neural_invalid)
    }
}

fn argmax_prob(slice: &[f32]) -> (usize, f32) {
    let mut best_i = 0usize;
    let mut best_v = f32::NEG_INFINITY;
    for (i, &v) in slice.iter().enumerate() {
        if v > best_v {
            best_v = v;
            best_i = i;
        }
    }
    (best_i, best_v)
}

/// Runtime telemetry bundled for [`assemble_perception`].
#[derive(Clone, Debug, Default)]
pub struct PerceptionMeta {
    pub num_crops: usize,
    pub probe_ms: f64,
    pub main_status_code: Option<u16>,
    pub blocked_by: Option<String>,
}

/// Convert raw ONNX outputs + probe snapshot + Anthobrowse telemetry into `PagePerception`.
pub fn assemble_perception(
    backend: &dyn PerceptionBackend,
    snap: &ProbeSnapshot,
    raw: &RawPerception,
    meta: PerceptionMeta,
    opts: &ObserveOptions,
) -> PagePerception {
    let (scene_idx, scene_conf) = argmax_prob(&raw.scene12_probs);
    let scene = SCENE12_NAMES[scene_idx].to_string();

    let mut nodes = Vec::with_capacity(raw.num_nodes);
    for (i, a) in snap.atoms.iter().enumerate().take(raw.num_nodes) {
        let (r_idx, r_conf) = argmax_prob(&raw.role40_probs[i * 40..(i + 1) * 40]);
        let (reg_idx, _) = argmax_prob(&raw.region8_probs[i * 8..(i + 1) * 8]);
        let (c_idx, _) = argmax_prob(&raw.causal8_probs[i * 8..(i + 1) * 8]);
        let (d_idx, _) = argmax_prob(&raw.delta8_probs[i * 8..(i + 1) * 8]);

        let role = ROLE40_NAMES[r_idx];
        let causal_effect = CAUSAL8_NAMES[c_idx];
        let is_ctrl = a.is_form_control();
        let (is_valid, is_invalid) = if is_ctrl {
            reconcile_validity_flags(
                raw.state12_probs[i * 12 + 2],
                raw.state12_probs[i * 12 + 3],
                a,
            )
        } else {
            (false, false)
        };

        // Gate form-validation states (`filled`, `dirty`, `valid`, `invalid`, `required`)
        // to actual form controls so headings/links/prose don't emit noisy `[VALID]` tags.
        let mut states = Vec::new();
        for (k, name) in STATE12_NAMES.iter().enumerate() {
            let active = match k {
                0 | 1 | 10 => is_ctrl && raw.state12_probs[i * 12 + k] >= 0.5,
                2 => is_valid,
                3 => is_invalid,
                _ => raw.state12_probs[i * 12 + k] >= 0.5,
            };
            if active {
                states.push((*name).to_string());
            }
        }

        let label_for_guard = if !a.text.is_empty() {
            a.text.as_str()
        } else {
            a.aria_label.as_str()
        };
        let is_actionable = a.is_clickable
            || a.is_submit
            || matches!(a.tag.as_str(), "A" | "BUTTON" | "INPUT" | "SUMMARY")
            || matches!(
                a.role_attr.as_str(),
                "button" | "link" | "menuitem" | "tab" | "option" | "switch" | "checkbox" | "radio"
            );
        let requires_confirmation = if is_actionable {
            evaluate_commit_guard(role, causal_effect, label_for_guard, a.is_submit)
        } else {
            false
        };

        let (icon_match, icon_score) = if a.is_icon_only {
            match backend.best_icon_match(
                &raw.icon_align256[i * ICON_DIM..(i + 1) * ICON_DIM],
                opts.icon_min_score,
            ) {
                Some((m, s)) => (Some(m), Some((s * 1000.0).round() / 1000.0)),
                None => (None, None),
            }
        } else {
            (None, None)
        };

        let anchor128 = if opts.include_anchors {
            Some(raw.anchor128[i * ANCHOR_DIM..(i + 1) * ANCHOR_DIM].to_vec())
        } else {
            None
        };

        nodes.push(PerceivedNode {
            id: format!("@n{i}"),
            index: i,
            tag: a.tag.clone(),
            role: role.to_string(),
            role_confidence: (r_conf * 1000.0).round() / 1000.0,
            region: REGION8_NAMES[reg_idx].to_string(),
            causal_effect: causal_effect.to_string(),
            delta: DELTA8_NAMES[d_idx].to_string(),
            reading_score: (raw.reading_score[i] * 1000.0).round() / 1000.0,
            parent_index: raw.parent2d_pred[i],
            states,
            text: a.text.clone(),
            value: a.live_value.clone(),
            placeholder: a.placeholder.clone(),
            aria_label: a.aria_label.clone(),
            href: a.href.clone(),
            vp_rect: a.vp_rect,
            doc_rect: a.doc_rect,
            fixed_or_sticky: a.fixed_or_sticky,
            in_shadow_open: a.in_shadow_open,
            selector_hint: a.selector_hint.clone(),
            requires_confirmation,
            icon_match,
            icon_score,
            anchor128,
            hidden_panel_kind: None,
            hidden_panel_chars: None,
            hidden_panel_items: None,
            hidden_panel_text: None,
        });
    }

    let view_1d = render_view_1d(
        &snap.url,
        &scene,
        raw.temporal_mode,
        meta.main_status_code,
        &meta.blocked_by,
        &nodes,
    );

    PagePerception {
        url: snap.url.clone(),
        title: snap.title.clone(),
        scene,
        scene_confidence: (scene_conf * 1000.0).round() / 1000.0,
        num_nodes: raw.num_nodes,
        num_edges: raw.num_edges,
        num_crops: meta.num_crops,
        crops_mode: opts.foveal_crops,
        temporal_mode: raw.temporal_mode,
        vocab_loaded: backend.vocab_loaded(),
        probe_ms: (meta.probe_ms * 100.0).round() / 100.0,
        infer_ms: raw.infer_ms,
        main_status_code: meta.main_status_code,
        blocked_by: meta.blocked_by,
        stripped_invisible_chars: 0,
        redacted_hidden_nodes: 0,
        view_1d,
        nodes,
    }
}

/// One captured viewport band passed into [`merge_band_perceptions`].
pub struct BandCapture {
    pub scroll_y: f32,
    pub viewport_height: f32,
    pub doc_height: f32,
    pub perception: PagePerception,
    pub anchors: Vec<Vec<f32>>,
    pub is_submit_flags: Vec<bool>,
}

fn rects_close_for_dedup(a: [f32; 4], b: [f32; 4]) -> bool {
    let ax_c = a[0] + a[2] * 0.5;
    let ay_c = a[1] + a[3] * 0.5;
    let bx_c = b[0] + b[2] * 0.5;
    let by_c = b[1] + b[3] * 0.5;
    (ax_c - bx_c).abs() <= 24.0 && (ay_c - by_c).abs() <= 24.0
}

/// Merge multiple overlapping viewport bands into a single deduplicated `FullPagePerception`.
/// Also returns the merged `RememberedNode` table so downstream `ClickNode`/`FillNode`/`Anchor`
/// actions work across the whole document using global `@n<idx>` handles.
pub fn merge_band_perceptions(
    bands_in: Vec<BandCapture>,
    dedup_anchor_score: f32,
) -> (FullPagePerception, Vec<RememberedNode>) {
    if bands_in.is_empty() {
        return (
            FullPagePerception {
                url: String::new(),
                title: String::new(),
                dominant_scene: "HOME_PORTAL".to_string(),
                doc_height: 0.0,
                viewport_height: 0.0,
                total_bands: 0,
                num_unique_nodes: 0,
                total_probe_ms: 0.0,
                total_infer_ms: 0.0,
                main_status_code: None,
                blocked_by: None,
                bands: Vec::new(),
                view_1d: String::new(),
                nodes: Vec::new(),
            },
            Vec::new(),
        );
    }

    let url = bands_in[0].perception.url.clone();
    let title = bands_in[0].perception.title.clone();
    let viewport_height = bands_in[0].viewport_height;
    let main_status_code = bands_in[0].perception.main_status_code;
    let blocked_by = bands_in
        .iter()
        .find_map(|b| b.perception.blocked_by.clone());
    let doc_height = bands_in.iter().map(|b| b.doc_height).fold(0.0f32, f32::max);

    let mut merged_nodes: Vec<PerceivedNode> = Vec::new();
    let mut remembered: Vec<RememberedNode> = Vec::new();
    let mut band_summaries: Vec<PageBandSummary> = Vec::with_capacity(bands_in.len());
    let mut scene_weights: std::collections::HashMap<String, f32> =
        std::collections::HashMap::new();
    let mut total_probe_ms = 0.0;
    let mut total_infer_ms = 0.0;
    let mut band_node_ranges: Vec<(f32, std::ops::Range<usize>)> =
        Vec::with_capacity(bands_in.len());

    for (band_idx, band) in bands_in.into_iter().enumerate() {
        total_probe_ms += band.perception.probe_ms;
        total_infer_ms += band.perception.infer_ms;
        *scene_weights
            .entry(band.perception.scene.clone())
            .or_insert(0.0) +=
            band.perception.scene_confidence.max(0.1) * (band.perception.num_nodes.max(1) as f32);

        let start_len = merged_nodes.len();
        let num_band_nodes = band.perception.nodes.len();

        for (i, mut node) in band.perception.nodes.into_iter().enumerate() {
            let anchor = band.anchors.get(i).cloned().unwrap_or_default();
            let is_submit = band.is_submit_flags.get(i).copied().unwrap_or(false);

            let is_dup = merged_nodes.iter().enumerate().any(|(ei, existing)| {
                let sticky_pair = node.fixed_or_sticky || existing.fixed_or_sticky;
                let same_sel =
                    !node.selector_hint.is_empty() && node.selector_hint == existing.selector_hint;
                let close_rect = rects_close_for_dedup(node.doc_rect, existing.doc_rect);
                let unique_sel_shape = node.selector_hint.contains('#')
                    || node.selector_hint.contains(":nth-of-type")
                    || node.selector_hint.contains("[name=")
                    || node.selector_hint.contains("[data-testid=")
                    || node.selector_hint.contains("[aria-label=")
                    || node.selector_hint.contains("[href=");
                let same_identity = same_sel
                    && !node.in_shadow_open
                    && !existing.in_shadow_open
                    && unique_sel_shape
                    && node.tag == existing.tag
                    && node.text == existing.text
                    && node.href == existing.href;
                if same_sel && (sticky_pair || close_rect || same_identity) {
                    return true;
                }
                if !anchor.is_empty() && anchor.len() == ANCHOR_DIM {
                    let sim = cosine_similarity(&anchor, &remembered[ei].anchor128);
                    if sim >= dedup_anchor_score
                        && ((sticky_pair && node.tag == existing.tag && node.text == existing.text)
                            || (close_rect && node.tag == existing.tag))
                    {
                        return true;
                    }
                }
                false
            });

            if is_dup {
                continue;
            }

            let global_idx = merged_nodes.len();
            node.id = format!("@n{global_idx}");
            node.index = global_idx;
            node.parent_index = -1;

            remembered.push(RememberedNode {
                selector_hint: node.selector_hint.clone(),
                role: node.role.clone(),
                causal_effect: node.causal_effect.clone(),
                text: node.text.clone(),
                is_submit,
                requires_confirmation: node.requires_confirmation,
                anchor128: anchor,
            });
            merged_nodes.push(node);
        }

        let end_len = merged_nodes.len();
        let added = end_len - start_len;
        band_node_ranges.push((band.scroll_y, start_len..end_len));
        band_summaries.push(PageBandSummary {
            band_index: band_idx,
            scroll_y: band.scroll_y,
            viewport_height: band.viewport_height,
            scene: band.perception.scene,
            scene_confidence: band.perception.scene_confidence,
            num_nodes: num_band_nodes,
            num_unique_added: added,
            num_crops: band.perception.num_crops,
            probe_ms: band.perception.probe_ms,
            infer_ms: band.perception.infer_ms,
        });
    }

    let dominant_scene = scene_weights
        .into_iter()
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(s, _)| s)
        .unwrap_or_else(|| "HOME_PORTAL".to_string());

    let view_1d = render_full_page_view_1d(
        &url,
        &dominant_scene,
        main_status_code,
        &blocked_by,
        &band_node_ranges,
        &merged_nodes,
    );

    let full = FullPagePerception {
        url,
        title,
        dominant_scene,
        doc_height,
        viewport_height,
        total_bands: band_summaries.len(),
        num_unique_nodes: merged_nodes.len(),
        total_probe_ms: (total_probe_ms * 100.0).round() / 100.0,
        total_infer_ms: (total_infer_ms * 100.0).round() / 100.0,
        main_status_code,
        blocked_by,
        bands: band_summaries,
        view_1d,
        nodes: merged_nodes,
    };
    (full, remembered)
}

fn compact_href_for_view(raw: &str) -> Option<String> {
    let h = raw.trim();
    if h.is_empty() || h == "#" || h.starts_with("javascript:") || h.starts_with("data:") {
        return None;
    }
    // Strip verbose tracking parameters (e.g. HubSpot __hstc/__hssc/__hsfp, utm_*)
    let cleaned = if let Some((base, q)) = h.split_once('?') {
        let kept: Vec<&str> = q
            .split('&')
            .filter(|kv| {
                let k = kv.split('=').next().unwrap_or("");
                !(k.starts_with("__hs") || k.starts_with("utm_") || k == "fbclid" || k == "gclid")
            })
            .collect();
        if kept.is_empty() {
            base.to_string()
        } else {
            format!("{base}?{}", kept.join("&"))
        }
    } else {
        h.to_string()
    };
    let clipped: String = cleaned.chars().take(80).collect();
    Some(clipped)
}

fn format_node_line_1d(n: &PerceivedNode) -> String {
    let label = if !n.text.is_empty() {
        n.text.chars().take(160).collect::<String>()
    } else if !n.aria_label.is_empty() {
        n.aria_label.chars().take(160).collect::<String>()
    } else if let Some(icon) = &n.icon_match {
        format!("[icon:{icon}]")
    } else {
        n.placeholder.chars().take(160).collect::<String>()
    };
    if n.tag == "IFRAME" && !n.href.is_empty() {
        return format!("{} iframe \"{}\" -> {}", n.id, label, n.href);
    }
    if matches!(n.tag.as_str(), "EMBED" | "OBJECT") && !n.href.is_empty() {
        return format!(
            "{} {} \"{}\" -> {}",
            n.id,
            n.tag.to_lowercase(),
            label,
            n.href
        );
    }
    if n.tag == "CANVAS" {
        return format!(
            "{} canvas \"{}\" [non-dom: {:.0}x{:.0}]",
            n.id, label, n.vp_rect[2], n.vp_rect[3]
        );
    }
    let mut line = format!("{} {} \"{}\"", n.id, n.role.to_lowercase(), label);
    if !n.value.is_empty() {
        line.push_str(&format!(
            " = \"{}\"",
            n.value.chars().take(48).collect::<String>()
        ));
    }
    if n.tag == "A"
        && matches!(
            n.role.as_str(),
            "CARD_LINK" | "NAV_LINK" | "PRIMARY_CTA" | "INLINE_LINK"
        )
    {
        if let Some(href) = compact_href_for_view(&n.href) {
            line.push_str(&format!(" ({href})"));
        }
    }
    if !n.states.is_empty() {
        line.push_str(&format!(" [{}]", n.states.join(" · ").to_uppercase()));
    }
    if n.requires_confirmation {
        line.push_str(" [CONFIRM]");
    }
    if let (Some(kind), Some(chars)) = (&n.hidden_panel_kind, n.hidden_panel_chars) {
        if chars > 0 {
            if let Some(items) = n.hidden_panel_items.filter(|&k| k > 0) {
                line.push_str(&format!(" [hidden {kind}: {chars}ch, {items} items]"));
            } else {
                line.push_str(&format!(" [hidden {kind}: {chars}ch]"));
            }
        }
    }
    if n.causal_effect != "NO_EFFECT"
        && matches!(
            n.role.as_str(),
            "PRIMARY_CTA"
                | "COMMIT_CTA"
                | "ACTION_BUTTON"
                | "ICON_BUTTON"
                | "DISCLOSURE_TOGGLE"
                | "OBSTACLE_EXIT"
                | "NAV_LINK"
                | "CARD_LINK"
                | "TAB"
                | "PAGINATION"
        )
    {
        line.push_str(&format!(" -> {}", n.causal_effect));
    }
    line
}

fn node_label_norm(n: &PerceivedNode) -> String {
    let raw = if !n.text.is_empty() {
        n.text.as_str()
    } else if !n.aria_label.is_empty() {
        n.aria_label.as_str()
    } else {
        n.placeholder.as_str()
    };
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn is_non_dom_surface(n: &PerceivedNode) -> bool {
    (matches!(n.tag.as_str(), "IFRAME" | "EMBED" | "OBJECT") && !n.href.is_empty())
        || n.tag == "CANVAS"
}

fn is_meaningful_for_view_1d(n: &PerceivedNode) -> bool {
    if is_non_dom_surface(n) {
        return true;
    }
    let has_label = !n.text.trim().is_empty()
        || !n.aria_label.trim().is_empty()
        || !n.placeholder.trim().is_empty()
        || !n.value.trim().is_empty()
        || n.icon_match.is_some();
    if has_label {
        return true;
    }
    matches!(n.tag.as_str(), "INPUT" | "TEXTAREA" | "SELECT") || n.requires_confirmation
}

fn rects_overlap_or_close(a: [f32; 4], b: [f32; 4]) -> bool {
    if rects_close_for_dedup(a, b) {
        return true;
    }
    let ax1 = a[0] + a[2];
    let ay1 = a[1] + a[3];
    let bx1 = b[0] + b[2];
    let by1 = b[1] + b[3];
    let a_cx = a[0] + a[2] * 0.5;
    let a_cy = a[1] + a[3] * 0.5;
    let b_cx = b[0] + b[2] * 0.5;
    let b_cy = b[1] + b[3] * 0.5;
    let b_contains_a =
        a_cx >= b[0] - 8.0 && a_cx <= bx1 + 8.0 && a_cy >= b[1] - 8.0 && a_cy <= by1 + 8.0;
    let a_contains_b =
        b_cx >= a[0] - 8.0 && b_cx <= ax1 + 8.0 && b_cy >= a[1] - 8.0 && b_cy <= ay1 + 8.0;
    b_contains_a || a_contains_b
}

fn node_priority_for_dedup(n: &PerceivedNode) -> (u8, u8, i32) {
    let surface_tier = u8::from(is_non_dom_surface(n));
    let role_tier = match n.role.as_str() {
        "NOISE" => 0,
        "MEDIA_ASSET" => 1,
        "PROSE_BLOCK" => 2,
        "INLINE_LINK" | "NAV_LINK" | "CARD_LINK" => 3,
        _ => 4,
    };
    let score = (n.reading_score * 1000.0) as i32;
    (surface_tier, role_tier, score)
}

/// Filter out empty chrome, overlapping exact-text duplicates, and redundant `NOISE`
/// fragments whose text is already contained inside a higher-priority overlapping node.
fn denoise_nodes_for_view_1d<'a>(nodes: &[&'a PerceivedNode]) -> Vec<&'a PerceivedNode> {
    let meaningful: Vec<(&'a PerceivedNode, String)> = nodes
        .iter()
        .copied()
        .filter(|n| is_meaningful_for_view_1d(n))
        .map(|n| (n, node_label_norm(n)))
        .collect();

    let mut dropped = vec![false; meaningful.len()];
    for i in 0..meaningful.len() {
        if dropped[i] {
            continue;
        }
        let (ni, ref li) = meaningful[i];
        if li.is_empty() || is_non_dom_surface(ni) {
            continue;
        }
        for j in 0..meaningful.len() {
            if i == j || dropped[j] {
                continue;
            }
            let (nj, ref lj) = meaningful[j];
            if lj.is_empty() {
                continue;
            }
            if !rects_overlap_or_close(ni.doc_rect, nj.doc_rect) {
                continue;
            }
            // Exact duplicate text at overlapping/close rect -> keep the higher-priority node.
            if li == lj {
                let pi = node_priority_for_dedup(ni);
                let pj = node_priority_for_dedup(nj);
                if pj > pi || (pj == pi && nj.index < ni.index) {
                    dropped[i] = true;
                    break;
                }
            } else if ni.role == "NOISE"
                && !ni.requires_confirmation
                && ni.href.is_empty()
                && lj.len() > li.len()
                && lj.contains(li.as_str())
            {
                dropped[i] = true;
                break;
            }
        }
    }

    meaningful
        .into_iter()
        .enumerate()
        .filter_map(|(i, (n, _))| (!dropped[i]).then_some(n))
        .collect()
}

/// Render a compact, token-efficient 1D viewport description ordered by `reading_score`.
pub fn render_view_1d(
    url: &str,
    scene: &str,
    temporal_mode: bool,
    main_status_code: Option<u16>,
    blocked_by: &Option<String>,
    nodes: &[PerceivedNode],
) -> String {
    let mut lines = Vec::new();
    match main_status_code {
        Some(code) => lines.push(format!("@scene {scene} ({code}) · {url}")),
        None => lines.push(format!("@scene {scene} · {url}")),
    }
    if let Some(blocker) = blocked_by {
        lines.push(format!("# blocked: {blocker}"));
    }

    if temporal_mode {
        let deltas: Vec<String> = nodes
            .iter()
            .filter(|n| n.delta != "UNCHANGED")
            .take(12)
            .map(|n| format!("{}:{}", n.delta.to_lowercase(), n.id))
            .collect();
        if !deltas.is_empty() {
            lines.push(format!("Δ[{}]", deltas.join(", ")));
        }
    }

    let refs: Vec<&PerceivedNode> = nodes.iter().collect();
    let mut ranked = denoise_nodes_for_view_1d(&refs);
    ranked.sort_by(|a, b| {
        b.reading_score
            .partial_cmp(&a.reading_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.index.cmp(&b.index))
    });

    const MAX_VIEWPORT_LINES: usize = 80;
    let total_ranked = ranked.len();
    for n in ranked.into_iter().take(MAX_VIEWPORT_LINES) {
        lines.push(format_node_line_1d(n));
    }
    if total_ranked > MAX_VIEWPORT_LINES {
        lines.push(format!(
            "# ... truncated ({} more nodes in nodes JSON)",
            total_ranked - MAX_VIEWPORT_LINES
        ));
    }

    append_disclosure_section(&mut lines, nodes);
    lines.join("\n")
}

/// Compact disclosure metadata returned by `crate::visibility::build_disclosure_hints_js`.
#[derive(Clone, Debug, Deserialize)]
pub struct DisclosureHint {
    pub selector: String,
    pub kind: String,
    pub panel_chars: usize,
    #[serde(default)]
    pub panel_items: usize,
    #[serde(default)]
    pub panel_text: Option<String>,
}

/// Attach `visibility.rs` disclosure hints onto matching `PerceivedNode` triggers,
/// sanitizing any included hidden-panel text via Layer 1A invisible-Unicode stripping.
/// Returns the number of triggers annotated and invisible characters stripped.
pub fn apply_disclosure_hints(
    nodes: &mut [PerceivedNode],
    hints: Vec<DisclosureHint>,
) -> (usize, usize) {
    let mut annotated = 0usize;
    let mut stripped = 0usize;
    for h in hints {
        if h.panel_chars == 0 || h.selector.is_empty() {
            continue;
        }
        if let Some(node) = nodes.iter_mut().find(|n| n.selector_hint == h.selector) {
            node.hidden_panel_kind = Some(h.kind);
            node.hidden_panel_chars = Some(h.panel_chars);
            node.hidden_panel_items = (h.panel_items > 0).then_some(h.panel_items);
            if let Some(raw_txt) = h.panel_text {
                let (clean, n_strip) = sanitize_invisible_unicode(&raw_txt);
                stripped += n_strip;
                if !clean.trim().is_empty() {
                    node.hidden_panel_text = Some(clean);
                }
            }
            annotated += 1;
        }
    }
    (annotated, stripped)
}

fn append_disclosure_section(lines: &mut Vec<String>, nodes: &[PerceivedNode]) {
    let with_text: Vec<&PerceivedNode> = nodes
        .iter()
        .filter(|n| {
            n.hidden_panel_text
                .as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
        })
        .take(24)
        .collect();
    if with_text.is_empty() {
        return;
    }
    lines.push("# disclosures (collapsed DOM panels):".to_string());
    for n in with_text {
        let kind = n.hidden_panel_kind.as_deref().unwrap_or("panel");
        let txt = n.hidden_panel_text.as_deref().unwrap_or("");
        lines.push(format!("  {} [{kind}] {}", n.id, txt));
    }
}

/// Render a compact multi-band full-page 1D view grouped by scroll band.
pub fn render_full_page_view_1d(
    url: &str,
    dominant_scene: &str,
    main_status_code: Option<u16>,
    blocked_by: &Option<String>,
    band_ranges: &[(f32, std::ops::Range<usize>)],
    nodes: &[PerceivedNode],
) -> String {
    let mut lines = Vec::new();
    let bands_cnt = band_ranges.len();
    match main_status_code {
        Some(code) => lines.push(format!(
            "@fullpage {dominant_scene} ({code}, {bands_cnt} bands, {} nodes) · {url}",
            nodes.len()
        )),
        None => lines.push(format!(
            "@fullpage {dominant_scene} ({bands_cnt} bands, {} nodes) · {url}",
            nodes.len()
        )),
    }
    if let Some(blocker) = blocked_by {
        lines.push(format!("# blocked: {blocker}"));
    }

    let all_refs: Vec<&PerceivedNode> = nodes.iter().collect();
    let keep_ids: std::collections::HashSet<usize> = denoise_nodes_for_view_1d(&all_refs)
        .into_iter()
        .map(|n| n.index)
        .collect();

    const MAX_FULL_PAGE_LINES: usize = 260;
    let total_kept = keep_ids.len();
    let mut emitted = 0usize;
    for (bi, (sy, range)) in band_ranges.iter().enumerate() {
        if range.is_empty() || emitted >= MAX_FULL_PAGE_LINES {
            continue;
        }
        let band_nodes: Vec<&PerceivedNode> = nodes[range.clone()]
            .iter()
            .filter(|n| keep_ids.contains(&n.index))
            .collect();
        if band_nodes.is_empty() {
            continue;
        }
        lines.push(format!("--- band {bi} (y={:.0}) ---", sy));
        for n in band_nodes {
            lines.push(format_node_line_1d(n));
            emitted += 1;
            if emitted >= MAX_FULL_PAGE_LINES {
                break;
            }
        }
    }
    if total_kept > emitted {
        lines.push(format!(
            "# ... truncated ({} more nodes in nodes JSON)",
            total_kept - emitted
        ));
    }

    append_disclosure_section(&mut lines, nodes);
    lines.join("\n")
}
