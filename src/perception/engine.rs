// SPDX-License-Identifier: Apache-2.0
// Adapted from the Cyclade project (https://github.com/cyclade-ai/cyclade),
// Copyright 2026 Cyclade Contributors. See THIRD_PARTY_NOTICES.md.
// Modifications: Rewritten in Rust using `ort` 2.0 (ONNX Runtime 1.31) behind a
// pluggable `PerceptionBackend` trait for Anthobrowse's optional `perception` feature.

//! Native CPU ONNX Runtime inference engine compatible with the Apache-2.0
//! `cyclade-1-int8.onnx` v1.0.0 tensor contract (18 inputs / 13 outputs).

use crate::perception::tokenizer::{
    NodeTextInput, SubwordTokenizer, TEXT_MAX_TOKENS, URL_MAX_TOKENS,
};
use anyhow::{bail, Context, Result};
use ort::session::{builder::GraphOptimizationLevel, Session};
use ort::value::Tensor;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

pub const NODE_DIM: usize = 192;
pub const EDGE_DIM: usize = 32;
pub const LOCAL_K: usize = 12;
pub const D_MODEL: usize = 384;
pub const ANCHOR_DIM: usize = 128;
pub const ICON_DIM: usize = 256;
pub const WEB_TOKENS_COUNT: usize = 16;

/// Canonical upstream filename & SHA-256 digests for integrity verification.
pub const DEFAULT_MODEL_FILENAME: &str = "cyclade-1-int8.onnx";
pub const DEFAULT_MODEL_SHA256: &str =
    "4ff6de12d5b53e71b10ce0bd815f3c3fe484b4f1f8100d16dbbd419bf74dbc5b";
pub const DEFAULT_VOCAB_SHA256: &str =
    "b65499374fc238d49ab50e8bf57441c40a4aa81a3519592983eb7d0e49901c61";

pub const ROLE40_NAMES: [&str; 40] = [
    "NOISE",
    "PROSE_BLOCK",
    "HEADING_MAIN",
    "HEADING_SECTION",
    "TABLE_HEADER",
    "TABLE_CELL",
    "FIELD_LABEL",
    "METRIC_VALUE",
    "PRICE_VALUE",
    "RATING_BADGE",
    "RESULT_COUNTER",
    "NAV_LINK",
    "INLINE_LINK",
    "BREADCRUMB",
    "CARD_LINK",
    "TAB",
    "PAGINATION",
    "PRIMARY_CTA",
    "COMMIT_CTA",
    "ACTION_BUTTON",
    "ICON_BUTTON",
    "DISCLOSURE_TOGGLE",
    "OBSTACLE_EXIT",
    "SEARCH_INPUT",
    "TEXT_INPUT",
    "PASSWORD_INPUT",
    "NUMERIC_CURRENCY_INPUT",
    "DATE_TIME_INPUT",
    "SELECT_DROPDOWN",
    "COMBOBOX_ASYNC",
    "CHECKBOX_SWITCH",
    "RADIO_OPTION",
    "RANGE_SLIDER",
    "STEPPER_CONTROL",
    "FILE_UPLOAD",
    "FILTER_GROUP",
    "FILTER_OPTION",
    "ALERT_ERROR",
    "AD_PROMO",
    "MEDIA_ASSET",
];

pub const SCENE12_NAMES: [&str; 12] = [
    "SEARCH_RESULTS",
    "PRODUCT_DETAIL",
    "FORM_WIZARD",
    "ARTICLE_DOC",
    "DASHBOARD_TABLE",
    "HOME_PORTAL",
    "LOGIN_WALL",
    "MEDIA_GALLERY",
    "CHECKOUT_PAYMENT",
    "SETTINGS_ACCOUNT",
    "CALENDAR_BOOKING",
    "INBOX_FEED",
];

pub const STATE12_NAMES: [&str; 12] = [
    "filled",
    "dirty",
    "valid",
    "invalid",
    "disabled_dom",
    "disabled_visual",
    "selected",
    "checked",
    "expanded",
    "focused",
    "required",
    "loading",
];

pub const DELTA8_NAMES: [&str; 8] = [
    "UNCHANGED",
    "FIELD_FILLED",
    "VALUE_REFORMATTED",
    "STATE_UNLOCKED",
    "STATE_LOCKED",
    "ERROR_APPEARED",
    "ERROR_CLEARED",
    "NODE_REVEALED",
];

pub const EDGE10_NAMES: [&str; 10] = [
    "HEADS_GROUP",
    "LABELS_CONTROL",
    "ERROR_OF_CONTROL",
    "SAME_ENTITY",
    "MEDIA_OF_CARD",
    "TEXT_OF_SECTION",
    "VALUE_OF_LABEL",
    "ENABLES_CONTROL",
    "REVEALS_CONTROL",
    "CONTROLS_TARGET",
];

pub const CAUSAL8_NAMES: [&str; 8] = [
    "NO_EFFECT",
    "NAVIGATE",
    "MUTATE_IN_PAGE",
    "OPEN_OVERLAY",
    "DISMISS_OVERLAY",
    "COMMIT_ACTION",
    "UNLOCKS_CONTROLS",
    "REVEALS_FIELDS",
];

pub const REGION8_NAMES: [&str; 8] = [
    "OVERLAY",
    "POPOVER",
    "TOP_BAR",
    "LEFT_RAIL",
    "MAIN_STAGE",
    "RIGHT_RAIL",
    "BOTTOM_BAR",
    "PANEL",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ActionKind {
    #[default]
    None,
    Click,
    Fill,
    Toggle,
    Select,
    Blur,
}

impl ActionKind {
    pub fn to_id(self) -> i64 {
        match self {
            Self::None => 0,
            Self::Click => 1,
            Self::Fill => 2,
            Self::Toggle => 3,
            Self::Select => 4,
            Self::Blur => 5,
        }
    }
}

#[derive(Clone, Debug)]
pub struct InferInput {
    pub num_nodes: usize,
    pub node_features_192: Vec<f32>,
    pub edge_src: Vec<i32>,
    pub edge_dst: Vec<i32>,
    pub edge_features_32: Vec<f32>,
    pub nodes: Vec<NodeTextInput>,
    pub url: String,
    pub num_crops: usize,
    /// Shape `[M * 3 * 32 * 32]` normalized RGB in `[0..1]`.
    pub crop_pixels: Vec<f32>,
    /// 1-based crop slot per node (`0` = no crop).
    pub node_to_crop_slot: Vec<i64>,
    pub prev_h: Option<Vec<f32>>,
    pub prev_num_nodes: usize,
    pub prev_action_kind: ActionKind,
    pub prev_target_idx: i64,
}

#[derive(Clone, Debug)]
pub struct RawPerception {
    pub num_nodes: usize,
    pub num_edges: usize,
    pub h_temporal: Vec<f32>,
    pub role40_probs: Vec<f32>,
    pub scene12_probs: [f32; 12],
    pub state12_probs: Vec<f32>,
    pub delta8_probs: Vec<f32>,
    pub edge10_probs: Vec<f32>,
    pub edge_src: Vec<i32>,
    pub edge_dst: Vec<i32>,
    pub reading_score: Vec<f32>,
    pub parent2d_pred: Vec<i32>,
    pub region8_probs: Vec<f32>,
    pub anchor128: Vec<f32>,
    pub causal8_probs: Vec<f32>,
    pub icon_align256: Vec<f32>,
    pub web_tokens: Vec<f32>,
    pub infer_ms: f64,
    pub temporal_mode: bool,
}

/// Pluggable backend trait so alternate or fine-tuned ONNX models can be swapped in.
pub trait PerceptionBackend: Send + Sync {
    fn infer(&self, inp: &InferInput) -> Result<RawPerception>;
    fn vocab_loaded(&self) -> bool;
    fn best_icon_match(&self, vec256: &[f32], min_score: f32) -> Option<(String, f32)>;
}

#[derive(Clone, Debug)]
pub struct PerceptionConfig {
    pub model_dir: PathBuf,
    pub model_filename: String,
    pub threads: usize,
    pub verify_integrity: bool,
    pub strict_vocab: bool,
}

impl Default for PerceptionConfig {
    fn default() -> Self {
        Self {
            model_dir: default_model_dir().unwrap_or_else(|| PathBuf::from(".anthobrowse/models")),
            model_filename: DEFAULT_MODEL_FILENAME.to_string(),
            threads: 4,
            verify_integrity: true,
            strict_vocab: false,
        }
    }
}

#[derive(Deserialize)]
struct IconPrototypesJson {
    dim: Option<usize>,
    concepts: HashMap<String, Vec<f32>>,
}

/// Discover default model directory:
/// 1. `$ANTHOBROWSE_MODEL_DIR`
/// 2. `~/.anthobrowse/models`
/// 3. `~/.cyclade/models` (interoperability fallback for pre-downloaded upstream weights)
pub fn default_model_dir() -> Option<PathBuf> {
    if let Ok(env_dir) = std::env::var("ANTHOBROWSE_MODEL_DIR") {
        let p = PathBuf::from(env_dir);
        if p.exists() {
            return Some(p);
        }
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    let home_path = PathBuf::from(home);
    for rel in [".anthobrowse/models", ".cyclade/models"] {
        let p = home_path.join(rel);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

fn sha256_file_hex(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    Ok(out)
}

#[inline]
fn sigmoid(x: f32) -> f32 {
    if x >= 0.0 {
        let z = (-x).exp();
        1.0 / (1.0 + z)
    } else {
        let z = x.exp();
        z / (1.0 + z)
    }
}

#[inline]
fn softmax_row(logits: &[f32], offset: usize, size: usize, out: &mut [f32], out_off: usize) {
    let mut max_v = f32::NEG_INFINITY;
    for k in 0..size {
        let v = logits[offset + k];
        if v > max_v {
            max_v = v;
        }
    }
    let mut sum = 0.0f32;
    for k in 0..size {
        let e = (logits[offset + k] - max_v).exp();
        out[out_off + k] = e;
        sum += e;
    }
    let inv = if sum > 0.0 { 1.0 / sum } else { 0.0 };
    for k in 0..size {
        out[out_off + k] *= inv;
    }
}

/// Dense `K=12` local neighbor builder prioritizing W3C label/error & container edges.
pub fn build_dense_neighbors(
    n: usize,
    edge_src: &[i32],
    edge_dst: &[i32],
    edge_feat: &[f32],
) -> (Vec<i64>, Vec<bool>, Vec<f32>) {
    let mut nbr_idx = vec![0i64; n * LOCAL_K];
    let mut nbr_mask = vec![false; n * LOCAL_K];
    let mut nbr_edge_feat = vec![0.0f32; n * LOCAL_K * EDGE_DIM];

    let mut incoming: Vec<Vec<(f32, i32, usize)>> = vec![Vec::new(); n];
    for (ei, (&s, &d)) in edge_src.iter().zip(edge_dst.iter()).enumerate() {
        if s < 0 || s as usize >= n || d < 0 || d as usize >= n || s == d {
            continue;
        }
        let base = ei * EDGE_DIM;
        let get = |idx: usize| edge_feat.get(base + idx).copied().unwrap_or(0.0);
        let prio =
            4.0 * get(26) + 4.0 * get(27) + 1.5 * get(13) + 1.0 * get(24) + 1.0 * get(25) - get(12);
        incoming[d as usize].push((prio, s, ei));
    }

    let cap = LOCAL_K - 1;
    for (i, inc) in incoming.iter_mut().enumerate().take(n) {
        let off = i * LOCAL_K;
        nbr_idx[off] = i as i64;
        nbr_mask[off] = true;
        if inc.len() > cap {
            inc.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        }
        let take = inc.len().min(cap);
        for (k, &(_, src, ei)) in inc[..take].iter().enumerate() {
            nbr_idx[off + 1 + k] = src as i64;
            nbr_mask[off + 1 + k] = true;
            let dst_fe_off = (off + 1 + k) * EDGE_DIM;
            let src_fe_off = ei * EDGE_DIM;
            if src_fe_off + EDGE_DIM <= edge_feat.len() {
                nbr_edge_feat[dst_fe_off..dst_fe_off + EDGE_DIM]
                    .copy_from_slice(&edge_feat[src_fe_off..src_fe_off + EDGE_DIM]);
            }
        }
    }

    (nbr_idx, nbr_mask, nbr_edge_feat)
}

/// Cosine similarity between two slices of equal dimension.
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for (&x, &y) in a.iter().zip(b.iter()) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    let denom = (na * nb).sqrt();
    if denom > 1e-8 {
        dot / denom
    } else {
        0.0
    }
}

pub struct PerceptionEngine {
    session: Mutex<Session>,
    input_names: HashSet<String>,
    tokenizer: SubwordTokenizer,
    icon_prototypes: Vec<(String, Vec<f32>)>,
}

impl PerceptionEngine {
    pub fn load(cfg: &PerceptionConfig) -> Result<Self> {
        let model_path = cfg.model_dir.join(&cfg.model_filename);
        if !model_path.exists() {
            bail!(
                "Perception ONNX model not found at {}. Set ANTHOBROWSE_MODEL_DIR or place the Apache-2.0 model bundle (`{}` + `potion101_32k/potion101_vocab.json`) there.",
                model_path.display(),
                cfg.model_filename
            );
        }

        if cfg.verify_integrity && cfg.model_filename == DEFAULT_MODEL_FILENAME {
            let actual = sha256_file_hex(&model_path)?;
            if actual != DEFAULT_MODEL_SHA256 {
                bail!(
                    "Perception ONNX SHA-256 mismatch for {} (expected {}, got {})",
                    model_path.display(),
                    DEFAULT_MODEL_SHA256,
                    actual
                );
            }
        }

        let vocab_file = cfg
            .model_dir
            .join("potion101_32k")
            .join("potion101_vocab.json");
        let tokenizer = if vocab_file.exists() {
            if cfg.verify_integrity {
                let actual = sha256_file_hex(&vocab_file)?;
                if actual != DEFAULT_VOCAB_SHA256 {
                    bail!(
                        "potion101_vocab.json SHA-256 mismatch for {} (expected {}, got {})",
                        vocab_file.display(),
                        DEFAULT_VOCAB_SHA256,
                        actual
                    );
                }
            }
            SubwordTokenizer::load_from_path(&vocab_file)?
        } else if cfg.strict_vocab {
            bail!(
                "potion101_vocab.json missing at {} (strict_vocab=true)",
                vocab_file.display()
            );
        } else {
            eprintln!(
                "[perception] WARNING: potion101_vocab.json missing at {}; falling back to FNV-1a token hashing",
                vocab_file.display()
            );
            SubwordTokenizer::fallback()
        };

        let mut icon_prototypes = Vec::new();
        let icon_file = cfg.model_dir.join("icon_prototypes.json");
        if icon_file.exists() {
            if let Ok(bytes) = fs::read(&icon_file) {
                if let Ok(parsed) = serde_json::from_slice::<IconPrototypesJson>(&bytes) {
                    if parsed.dim.unwrap_or(ICON_DIM) == ICON_DIM {
                        for (name, vec) in parsed.concepts {
                            if vec.len() == ICON_DIM {
                                icon_prototypes.push((name, vec));
                            }
                        }
                        icon_prototypes.sort_by(|a, b| a.0.cmp(&b.0));
                    }
                }
            }
        }

        static ORT_ENV: std::sync::OnceLock<ort::environment::Environment> =
            std::sync::OnceLock::new();
        let env = match ORT_ENV.get() {
            Some(e) => e.clone(),
            None => {
                let built = ort::init()
                    .with_name("anthobrowse-perception")
                    .build()
                    .map_err(|e| anyhow::anyhow!("failed to initialize ORT environment: {e}"))?;
                let _ = ORT_ENV.set(built.clone());
                built
            }
        };

        let session = Session::builder(&env)
            .map_err(|e| anyhow::anyhow!("failed to create ORT session builder: {e}"))?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|e| anyhow::anyhow!("failed to set ORT optimization level: {e}"))?
            .with_intra_threads(cfg.threads.max(1))
            .map_err(|e| anyhow::anyhow!("failed to set ORT intra threads: {e}"))?
            .with_inter_threads(1)
            .map_err(|e| anyhow::anyhow!("failed to set ORT inter threads: {e}"))?
            .with_memory_pattern(false)
            .map_err(|e| anyhow::anyhow!("failed to disable ORT mem pattern: {e}"))?
            .commit_from_file(&model_path)
            .map_err(|e| {
                anyhow::anyhow!("failed to load ONNX model {}: {e}", model_path.display())
            })?;

        let input_names: HashSet<String> = session
            .inputs()
            .iter()
            .map(|inp| inp.name().to_string())
            .collect();

        Ok(Self {
            session: Mutex::new(session),
            input_names,
            tokenizer,
            icon_prototypes,
        })
    }

    pub fn tokenizer(&self) -> &SubwordTokenizer {
        &self.tokenizer
    }

    pub fn icon_prototype_count(&self) -> usize {
        self.icon_prototypes.len()
    }
}

impl PerceptionBackend for PerceptionEngine {
    fn vocab_loaded(&self) -> bool {
        self.tokenizer.is_loaded()
    }

    fn best_icon_match(&self, vec256: &[f32], min_score: f32) -> Option<(String, f32)> {
        if self.icon_prototypes.is_empty() || vec256.len() != ICON_DIM {
            return None;
        }
        let mut best: Option<(&str, f32)> = None;
        for (name, proto) in &self.icon_prototypes {
            let score = cosine_similarity(vec256, proto);
            if score >= min_score && best.map(|(_, bs)| score > bs).unwrap_or(true) {
                best = Some((name.as_str(), score));
            }
        }
        best.map(|(n, s)| (n.to_string(), s))
    }

    fn infer(&self, inp: &InferInput) -> Result<RawPerception> {
        let t0 = Instant::now();
        if inp.num_nodes == 0 {
            let mut scene12_probs = [0.0f32; 12];
            scene12_probs[5] = 1.0; // HOME_PORTAL default on empty page
            return Ok(RawPerception {
                num_nodes: 0,
                num_edges: 0,
                h_temporal: Vec::new(),
                role40_probs: Vec::new(),
                scene12_probs,
                state12_probs: Vec::new(),
                delta8_probs: Vec::new(),
                edge10_probs: Vec::new(),
                edge_src: Vec::new(),
                edge_dst: Vec::new(),
                reading_score: Vec::new(),
                parent2d_pred: Vec::new(),
                region8_probs: Vec::new(),
                anchor128: Vec::new(),
                causal8_probs: Vec::new(),
                icon_align256: Vec::new(),
                web_tokens: vec![0.0; WEB_TOKENS_COUNT * D_MODEL],
                infer_ms: t0.elapsed().as_secs_f64() * 1000.0,
                temporal_mode: false,
            });
        }

        let n = inp.num_nodes;
        if inp.node_features_192.len() != n * NODE_DIM {
            bail!(
                "node_features_192 len mismatch: got {}, expected {}",
                inp.node_features_192.len(),
                n * NODE_DIM
            );
        }

        let e_raw = inp.edge_src.len();
        let e = e_raw.max(1);
        let edge_src: Vec<i32> = if e_raw > 0 {
            inp.edge_src.clone()
        } else {
            vec![0]
        };
        let edge_dst: Vec<i32> = if e_raw > 0 {
            inp.edge_dst.clone()
        } else {
            vec![0]
        };
        let edge_feat: Vec<f32> = if e_raw > 0 {
            if inp.edge_features_32.len() != e_raw * EDGE_DIM {
                bail!(
                    "edge_features_32 len mismatch: got {}, expected {}",
                    inp.edge_features_32.len(),
                    e_raw * EDGE_DIM
                );
            }
            inp.edge_features_32.clone()
        } else {
            vec![0.0; EDGE_DIM]
        };

        let (tok_ids, slot_ids) = self.tokenizer.encode_nodes(&inp.nodes);
        let (nbr_idx, nbr_mask, nbr_edge_feat) =
            build_dense_neighbors(n, &edge_src, &edge_dst, &edge_feat);

        let m = inp.num_crops.max(1);
        let crop_pixels = if inp.num_crops > 0 && inp.crop_pixels.len() == m * 3 * 32 * 32 {
            inp.crop_pixels.clone()
        } else {
            vec![0.0f32; m * 3 * 32 * 32]
        };
        let mut node_crop_slot = vec![0i64; n];
        for (i, &slot) in inp.node_to_crop_slot.iter().take(n).enumerate() {
            node_crop_slot[i] = slot;
        }

        let edge_src64: Vec<i64> = edge_src.iter().map(|&v| v as i64).collect();
        let edge_dst64: Vec<i64> = edge_dst.iter().map(|&v| v as i64).collect();
        let node_mask = vec![true; n];

        let has_prev = inp
            .prev_h
            .as_ref()
            .map(|h| inp.prev_num_nodes > 0 && h.len() == inp.prev_num_nodes * D_MODEL)
            .unwrap_or(false);
        let n_prev = if has_prev { inp.prev_num_nodes } else { 1 };
        let prev_h = if has_prev {
            inp.prev_h.clone().unwrap()
        } else {
            vec![0.0f32; D_MODEL]
        };
        let prev_mask = vec![has_prev; n_prev];
        let prev_action_id = if has_prev {
            inp.prev_action_kind.to_id()
        } else {
            0
        };
        let prev_target_idx = if has_prev { inp.prev_target_idx } else { -1 };

        let mut inputs: Vec<(String, ort::value::DynValue)> = Vec::with_capacity(18);
        inputs.push((
            "node_feat".into(),
            Tensor::from_array(([1usize, n, NODE_DIM], inp.node_features_192.clone()))?.into_dyn(),
        ));
        inputs.push((
            "text_token_ids".into(),
            Tensor::from_array(([1usize, n, TEXT_MAX_TOKENS], tok_ids))?.into_dyn(),
        ));
        inputs.push((
            "text_slot_ids".into(),
            Tensor::from_array(([1usize, n, TEXT_MAX_TOKENS], slot_ids))?.into_dyn(),
        ));
        inputs.push((
            "crop_pixels".into(),
            Tensor::from_array(([1usize, m, 3, 32, 32], crop_pixels))?.into_dyn(),
        ));
        inputs.push((
            "node_to_crop_slot".into(),
            Tensor::from_array(([1usize, n], node_crop_slot))?.into_dyn(),
        ));
        inputs.push((
            "nbr_idx".into(),
            Tensor::from_array(([1usize, n, LOCAL_K], nbr_idx))?.into_dyn(),
        ));
        inputs.push((
            "nbr_mask".into(),
            Tensor::from_array(([1usize, n, LOCAL_K], nbr_mask))?.into_dyn(),
        ));
        inputs.push((
            "nbr_edge_feat".into(),
            Tensor::from_array(([1usize, n, LOCAL_K, EDGE_DIM], nbr_edge_feat))?.into_dyn(),
        ));
        inputs.push((
            "node_mask".into(),
            Tensor::from_array(([1usize, n], node_mask))?.into_dyn(),
        ));
        inputs.push((
            "edge_src".into(),
            Tensor::from_array(([1usize, e], edge_src64))?.into_dyn(),
        ));
        inputs.push((
            "edge_dst".into(),
            Tensor::from_array(([1usize, e], edge_dst64))?.into_dyn(),
        ));
        inputs.push((
            "edge_feat".into(),
            Tensor::from_array(([1usize, e, EDGE_DIM], edge_feat))?.into_dyn(),
        ));
        inputs.push((
            "prev_h".into(),
            Tensor::from_array(([1usize, n_prev, D_MODEL], prev_h))?.into_dyn(),
        ));
        inputs.push((
            "prev_mask".into(),
            Tensor::from_array(([1usize, n_prev], prev_mask))?.into_dyn(),
        ));
        inputs.push((
            "has_prev".into(),
            Tensor::from_array(([1usize], vec![if has_prev { 1.0f32 } else { 0.0f32 }]))?
                .into_dyn(),
        ));
        inputs.push((
            "prev_action_kind".into(),
            Tensor::from_array(([1usize], vec![prev_action_id]))?.into_dyn(),
        ));
        inputs.push((
            "prev_target_idx".into(),
            Tensor::from_array(([1usize], vec![prev_target_idx]))?.into_dyn(),
        ));
        if self.input_names.contains("url_path_tokens") {
            let url_toks = self.tokenizer.encode_url_path(&inp.url);
            inputs.push((
                "url_path_tokens".into(),
                Tensor::from_array(([1usize, URL_MAX_TOKENS], url_toks))?.into_dyn(),
            ));
        }

        let mut session = self
            .session
            .lock()
            .map_err(|_| anyhow::anyhow!("perception session mutex poisoned"))?;
        let outputs = session
            .run(inputs)
            .context("perception ONNX inference failed")?;
        let infer_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;

        let (_, r_log) = outputs["role40_logits"].try_extract_tensor::<f32>()?;
        let (_, s_log) = outputs["scene12_logits"].try_extract_tensor::<f32>()?;
        let (_, st_log) = outputs["state12_logits"].try_extract_tensor::<f32>()?;
        let (_, d_log) = outputs["delta8_logits"].try_extract_tensor::<f32>()?;
        let (_, e_log) = outputs["edge10_logits"].try_extract_tensor::<f32>()?;
        let (_, c_log) = outputs["causal8_logits"].try_extract_tensor::<f32>()?;
        let (_, reg_log) = outputs["region8_logits"].try_extract_tensor::<f32>()?;
        let (_, p2d_log) = outputs["parent2d_logits"].try_extract_tensor::<f32>()?;
        let (_, h_temp) = outputs["h_temporal"].try_extract_tensor::<f32>()?;
        let (_, reading) = outputs["reading_score"].try_extract_tensor::<f32>()?;
        let (_, anchor) = outputs["anchor128"].try_extract_tensor::<f32>()?;
        let (_, icon_align) = outputs["icon_align256"].try_extract_tensor::<f32>()?;
        let (_, web_toks) = outputs["web_tokens"].try_extract_tensor::<f32>()?;

        let mut role40_probs = vec![0.0f32; n * 40];
        let mut delta8_probs = vec![0.0f32; n * 8];
        let mut causal8_probs = vec![0.0f32; n * 8];
        let mut region8_probs = vec![0.0f32; n * 8];
        let mut state12_probs = vec![0.0f32; n * 12];
        let mut parent2d_pred = vec![-1i32; n];
        let cols_p = n + 1;

        for i in 0..n {
            softmax_row(r_log, i * 40, 40, &mut role40_probs, i * 40);
            softmax_row(d_log, i * 8, 8, &mut delta8_probs, i * 8);
            softmax_row(c_log, i * 8, 8, &mut causal8_probs, i * 8);
            softmax_row(reg_log, i * 8, 8, &mut region8_probs, i * 8);
            for k in 0..12 {
                state12_probs[i * 12 + k] = sigmoid(st_log[i * 12 + k]);
            }
            let row_off = i * cols_p;
            let mut best_p = 0usize;
            let mut best_v = f32::NEG_INFINITY;
            for j in 0..cols_p {
                let v = p2d_log[row_off + j];
                if v > best_v {
                    best_v = v;
                    best_p = j;
                }
            }
            parent2d_pred[i] = best_p as i32 - 1;
        }

        let mut scene12_probs = [0.0f32; 12];
        softmax_row(s_log, 0, 12, &mut scene12_probs, 0);

        let edge10_probs: Vec<f32> = e_log[..e * 10].iter().map(|&v| sigmoid(v)).collect();

        Ok(RawPerception {
            num_nodes: n,
            num_edges: e_raw,
            h_temporal: h_temp.to_vec(),
            role40_probs,
            scene12_probs,
            state12_probs,
            delta8_probs,
            edge10_probs,
            edge_src,
            edge_dst,
            reading_score: reading.to_vec(),
            parent2d_pred,
            region8_probs,
            anchor128: anchor.to_vec(),
            causal8_probs,
            icon_align256: icon_align.to_vec(),
            web_tokens: web_toks.to_vec(),
            infer_ms,
            temporal_mode: has_prev,
        })
    }
}
