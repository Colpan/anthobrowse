// SPDX-License-Identifier: Apache-2.0
// Adapted from the Cyclade project (https://github.com/cyclade-ai/cyclade),
// Copyright 2026 Cyclade Contributors. See THIRD_PARTY_NOTICES.md.
// Modifications: Rewritten in Rust for Anthobrowse's optional `perception`
// feature with reusable Viterbi DP scratch buffers to avoid per-word allocations.

//! SentencePiece Unigram Viterbi tokenizer supporting `potion101_vocab.json`
//! (`potion101-unigram-v1` compact `packed_tsv` format, derived from MIT-licensed
//! `minishlab/potion-multilingual-128M`). Falls back to FNV-1a hashing only when
//! no vocabulary pack is present.

use anyhow::{Context, Result};
use regex::Regex;
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use unicode_normalization::UnicodeNormalization;
use url::Url;

pub const TEXT_MAX_TOKENS: usize = 16;
pub const URL_MAX_TOKENS: usize = 8;

const DEFAULT_VOCAB_SIZE: usize = 32_768;
const DEFAULT_UNK_ID: i64 = 1;
const DEFAULT_UNK_SCORE_Q: i64 = -30_365;
const MAX_WORD_CACHE: usize = 16_384;
const MAX_STR_CACHE: usize = 4_096;

#[derive(Clone, Debug, Default)]
pub struct NodeTextInput {
    pub text: Option<String>,
    pub placeholder: Option<String>,
    pub aria_label: Option<String>,
    pub live_value: Option<String>,
    pub dom_name: Option<String>,
}

#[derive(Deserialize)]
struct CompactVocabJson {
    vocab_size: Option<usize>,
    unk_id: Option<i64>,
    unk_score_q: Option<i64>,
    packed_tsv: Option<String>,
}

fn ascii_punct_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r##"([!"#$%&'()*+,\-./:;<=>?@\[\\\]^_`{|}~])"##).unwrap())
}

fn token_split_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"[^\s/|_:\-.,;!?()\[\]{}"']+|[€$£¥%@#+\-×÷=<>→←↑↓✓✕★☆]"#).unwrap()
    })
}

fn url_slug_split_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"[^a-zA-Z0-9\u{00C0}-\u{024F}\u{3040}-\u{30FF}\u{4E00}-\u{9FFF}]+").unwrap()
    })
}

fn url_noise_seg_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:\d+|[0-9a-f]{6,}|html?|php|aspx?|jsp|cgi|www|en|fr|de|es|ja|jp|us|uk|com|org|net|index)$")
            .unwrap()
    })
}

/// FNV-1a 32-bit hash over UTF-16 code units.
pub fn fnv1a32(s: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for u in s.encode_utf16() {
        h ^= u as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// SentencePiece `nmt_nfkc` + ASCII punctuation spacing (preserves `U+FF5E`).
pub fn normalize_text(raw: &str) -> String {
    let trimmed = raw
        .chars()
        .take(2048)
        .collect::<String>()
        .trim()
        .to_lowercase();
    if trimmed.is_empty() {
        return String::new();
    }
    let nfkc = if trimmed.contains('\u{ff5e}') {
        trimmed
            .split('\u{ff5e}')
            .map(|part| part.nfkc().collect::<String>())
            .collect::<Vec<_>>()
            .join("\u{ff5e}")
    } else {
        trimmed.nfkc().collect::<String>()
    };

    let mut cleaned = String::with_capacity(nfkc.len());
    for ch in nfkc.chars() {
        let code = ch as u32;
        if code <= 0x08
            || code == 0x0b
            || code == 0x0c
            || (0x0e..=0x1f).contains(&code)
            || code == 0x7f
            || code == 0x8f
            || code == 0x9f
        {
            continue;
        }
        if (0x200b..=0x200f).contains(&code) || code == 0xfeff || code == 0x2581 || code == 0xfffd {
            cleaned.push(' ');
        } else {
            cleaned.push(ch);
        }
    }

    let spaced = ascii_punct_re().replace_all(&cleaned, " $1 ");
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Default)]
struct ViterbiScratch {
    byte_offsets: Vec<usize>,
    first_chars: Vec<char>,
    best_score: Vec<i64>,
    prev_idx: Vec<isize>,
    chosen_id: Vec<i64>,
    is_fallback: Vec<bool>,
    rev_ids: Vec<i64>,
    rev_fb: Vec<bool>,
}

impl ViterbiScratch {
    fn prepare(&mut self, text: &str) -> usize {
        self.byte_offsets.clear();
        self.first_chars.clear();
        for (off, ch) in text.char_indices() {
            self.byte_offsets.push(off);
            self.first_chars.push(ch);
        }
        self.byte_offsets.push(text.len());
        let m = self.first_chars.len();
        let need = m + 1;
        if self.best_score.len() < need {
            self.best_score.resize(need, 0);
            self.prev_idx.resize(need, -1);
            self.chosen_id.resize(need, 0);
            self.is_fallback.resize(need, false);
        }
        self.best_score[0] = 0;
        self.prev_idx[0] = -1;
        for i in 1..=m {
            self.best_score[i] = i64::MIN / 4;
            self.prev_idx[i] = -1;
            self.is_fallback[i] = false;
        }
        m
    }
}

#[derive(Default)]
struct TokenizerState {
    word_cache: HashMap<String, Vec<i64>>,
    str_cache: HashMap<String, Vec<i64>>,
    scratch: ViterbiScratch,
}

pub struct SubwordTokenizer {
    /// `piece -> packed 30-bit value`: `compact_id = packed & 0x7FFF`, `score_q = -((packed as u32) >> 15) as i64`.
    piece_table: HashMap<String, i32>,
    first_cp_max_len: HashMap<char, usize>,
    max_piece_cp_len: usize,
    can_split_by_metaspace: bool,
    unk_id: i64,
    unk_score_q: i64,
    vocab_size: usize,
    loaded_pack: bool,
    state: Mutex<TokenizerState>,
}

impl SubwordTokenizer {
    /// Construct a degraded FNV-1a fallback tokenizer with no vocabulary pack.
    pub fn fallback() -> Self {
        Self {
            piece_table: HashMap::new(),
            first_cp_max_len: HashMap::new(),
            max_piece_cp_len: 1,
            can_split_by_metaspace: false,
            unk_id: DEFAULT_UNK_ID,
            unk_score_q: DEFAULT_UNK_SCORE_Q,
            vocab_size: DEFAULT_VOCAB_SIZE,
            loaded_pack: false,
            state: Mutex::new(TokenizerState::default()),
        }
    }

    /// Load from a directory containing `potion101_vocab.json` or directly from the JSON file.
    pub fn load_from_path(path: &Path) -> Result<Self> {
        let vocab_file = if path.is_dir() {
            path.join("potion101_vocab.json")
        } else {
            path.to_path_buf()
        };
        let raw_bytes = fs::read(&vocab_file)
            .with_context(|| format!("failed to read vocabulary at {}", vocab_file.display()))?;
        let raw: CompactVocabJson = serde_json::from_slice(&raw_bytes).with_context(|| {
            format!(
                "failed to parse vocabulary JSON at {}",
                vocab_file.display()
            )
        })?;

        let vocab_size = raw.vocab_size.unwrap_or(DEFAULT_VOCAB_SIZE);
        let unk_id = raw.unk_id.unwrap_or(DEFAULT_UNK_ID);
        let unk_score_q = raw.unk_score_q.unwrap_or(DEFAULT_UNK_SCORE_Q);
        let tsv = raw.packed_tsv.unwrap_or_default();

        let mut piece_table = HashMap::with_capacity(65_536);
        let mut first_cp_max_len: HashMap<char, usize> = HashMap::with_capacity(4_096);
        let mut max_cp_len = 1usize;
        let mut has_internal_metaspace = false;

        for line in tsv.split('\n') {
            if let Some((piece, packed_str)) = line.split_once('\t') {
                if piece.is_empty() {
                    continue;
                }
                let Ok(packed) = packed_str.trim().parse::<i32>() else {
                    continue;
                };
                if !has_internal_metaspace {
                    let mut chars = piece.chars();
                    chars.next();
                    if chars.any(|c| c == '\u{2581}') {
                        has_internal_metaspace = true;
                    }
                }
                if let Some(cp0) = piece.chars().next() {
                    let upper_cp_len = piece.chars().count();
                    if upper_cp_len > max_cp_len {
                        max_cp_len = upper_cp_len;
                    }
                    let entry = first_cp_max_len.entry(cp0).or_insert(0);
                    if upper_cp_len > *entry {
                        *entry = upper_cp_len;
                    }
                }
                piece_table.insert(piece.to_string(), packed);
            }
        }

        let loaded_pack = piece_table.len() > 1_000;
        let can_split_by_metaspace =
            loaded_pack && !has_internal_metaspace && piece_table.contains_key("\u{2581}");

        Ok(Self {
            piece_table,
            first_cp_max_len,
            max_piece_cp_len: max_cp_len,
            can_split_by_metaspace,
            unk_id,
            unk_score_q,
            vocab_size,
            loaded_pack,
            state: Mutex::new(TokenizerState::default()),
        })
    }

    pub fn is_loaded(&self) -> bool {
        self.loaded_pack
    }

    pub fn vocab_size(&self) -> usize {
        self.vocab_size
    }

    pub fn piece_count(&self) -> usize {
        self.piece_table.len()
    }

    fn tokenize_chunk_with_scratch(&self, text: &str, sc: &mut ViterbiScratch) -> Vec<i64> {
        if text.is_empty() {
            return Vec::new();
        }
        let m = sc.prepare(text);

        for i in 0..m {
            let base = sc.best_score[i];
            if base <= i64::MIN / 8 {
                continue;
            }
            let start_b = sc.byte_offsets[i];
            let cp0 = sc.first_chars[i];
            let cap_len = self.first_cp_max_len.get(&cp0).copied().unwrap_or(0);
            let max_j = m.min(i + self.max_piece_cp_len.min(cap_len));
            let mut matched_single = false;

            for j in (i + 1)..=max_j {
                let slice = &text[start_b..sc.byte_offsets[j]];
                if let Some(&packed) = self.piece_table.get(slice) {
                    let cid = (packed & 0x7fff) as i64;
                    if cid == self.unk_id {
                        continue;
                    }
                    if j == i + 1 {
                        matched_single = true;
                    }
                    let sc_q = -(((packed as u32) >> 15) as i64);
                    let cand = base.saturating_add(sc_q);
                    if cand > sc.best_score[j] {
                        sc.best_score[j] = cand;
                        sc.prev_idx[j] = i as isize;
                        sc.chosen_id[j] = cid;
                        sc.is_fallback[j] = false;
                    }
                }
            }

            if !matched_single {
                let cand = base.saturating_add(self.unk_score_q);
                if cand > sc.best_score[i + 1] {
                    sc.best_score[i + 1] = cand;
                    sc.prev_idx[i + 1] = i as isize;
                    sc.chosen_id[i + 1] = self.unk_id;
                    sc.is_fallback[i + 1] = true;
                }
            }
        }

        sc.rev_ids.clear();
        sc.rev_fb.clear();
        let mut cur = m;
        while cur > 0 {
            let p = sc.prev_idx[cur];
            if p < 0 {
                break;
            }
            sc.rev_ids.push(sc.chosen_id[cur]);
            sc.rev_fb.push(sc.is_fallback[cur]);
            cur = p as usize;
        }

        let mut out = Vec::with_capacity(sc.rev_ids.len());
        let mut prev_was_fb = false;
        for k in (0..sc.rev_ids.len()).rev() {
            let fb = sc.rev_fb[k];
            if fb && prev_was_fb {
                continue;
            }
            let cid = sc.rev_ids[k];
            if cid > 0 {
                out.push(cid);
            }
            prev_was_fb = fb;
        }
        out
    }

    pub fn tokenize_str(&self, raw: &str, max_tokens: Option<usize>) -> Vec<i64> {
        if raw.is_empty() {
            return Vec::new();
        }
        if self.loaded_pack {
            let short_enough = raw.len() <= 160;
            if let Ok(mut st) = self.state.lock() {
                if short_enough {
                    if let Some(hit) = st.str_cache.get(raw) {
                        return match max_tokens {
                            Some(lim) if lim > 0 && hit.len() > lim => hit[..lim].to_vec(),
                            _ => hit.clone(),
                        };
                    }
                }

                let ns = normalize_text(raw);
                if ns.is_empty() {
                    if short_enough {
                        if st.str_cache.len() >= MAX_STR_CACHE {
                            st.str_cache.clear();
                        }
                        st.str_cache.insert(raw.to_string(), Vec::new());
                    }
                    return Vec::new();
                }

                let out = if self.can_split_by_metaspace {
                    let mut acc = Vec::new();
                    let limit = match (max_tokens, short_enough) {
                        (Some(lim), false) if lim > 0 => lim,
                        _ => usize::MAX,
                    };
                    for part in ns.split(' ') {
                        if part.is_empty() {
                            continue;
                        }
                        let mut word = String::with_capacity(part.len() + 3);
                        word.push('\u{2581}');
                        word.push_str(part);

                        if let Some(cached) = st.word_cache.get(&word) {
                            for &t in cached {
                                acc.push(t);
                                if acc.len() >= limit {
                                    break;
                                }
                            }
                        } else {
                            let toks = self.tokenize_chunk_with_scratch(&word, &mut st.scratch);
                            for &t in &toks {
                                acc.push(t);
                                if acc.len() >= limit {
                                    break;
                                }
                            }
                            if st.word_cache.len() >= MAX_WORD_CACHE {
                                st.word_cache.clear();
                            }
                            st.word_cache.insert(word, toks);
                        }
                        if acc.len() >= limit {
                            break;
                        }
                    }
                    acc
                } else {
                    let mut text = String::with_capacity(ns.len() + 16);
                    text.push('\u{2581}');
                    for ch in ns.chars() {
                        if ch == ' ' {
                            text.push('\u{2581}');
                        } else {
                            text.push(ch);
                        }
                    }
                    self.tokenize_chunk_with_scratch(&text, &mut st.scratch)
                };

                if short_enough {
                    if st.str_cache.len() >= MAX_STR_CACHE {
                        st.str_cache.clear();
                    }
                    st.str_cache.insert(raw.to_string(), out.clone());
                }
                return match max_tokens {
                    Some(lim) if lim > 0 && out.len() > lim => out[..lim].to_vec(),
                    _ => out,
                };
            }
        }

        // Degraded FNV-1a fallback mode (only used if vocab JSON is missing).
        let s = raw
            .chars()
            .take(240)
            .collect::<String>()
            .trim()
            .to_lowercase();
        if s.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let modulus = (self.vocab_size.saturating_sub(2)).max(1) as u32;
        for m in token_split_re().find_iter(&s) {
            let tok = m.as_str();
            let char_len = tok.chars().count();
            if char_len <= 6 {
                out.push((2 + (fnv1a32(tok) % modulus)) as i64);
            } else {
                let prefix: String = tok.chars().take(5).collect();
                let suffix: String = tok.chars().skip(char_len - 5).collect();
                out.push((2 + (fnv1a32(&prefix) % modulus)) as i64);
                out.push((2 + (fnv1a32(&suffix) % modulus)) as i64);
            }
            if let Some(lim) = max_tokens {
                if lim > 0 && out.len() >= lim {
                    out.truncate(lim);
                    break;
                }
            }
        }
        out
    }

    /// Encode node fields into flat `[N * 16]` `text_token_ids` and `text_slot_ids`:
    /// `1=text (10)`, `2=placeholder (4)`, `3=ariaLabel (4)`, `4=liveValue||domName (3)`.
    pub fn encode_nodes(&self, nodes: &[NodeTextInput]) -> (Vec<i64>, Vec<i64>) {
        let n = nodes.len();
        let mut tok_ids = vec![0i64; n * TEXT_MAX_TOKENS];
        let mut slot_ids = vec![0i64; n * TEXT_MAX_TOKENS];

        for (i, nd) in nodes.iter().enumerate() {
            let base = i * TEXT_MAX_TOKENS;
            let mut cursor = 0usize;

            let mut append_field = |val: Option<&str>, slot: i64, budget: usize| {
                if cursor >= TEXT_MAX_TOKENS {
                    return;
                }
                let Some(s) = val else { return };
                if s.is_empty() {
                    return;
                }
                let max_need = budget.min(TEXT_MAX_TOKENS - cursor);
                let toks = self.tokenize_str(s, Some(max_need));
                let take = toks.len().min(max_need);
                for &t in &toks[..take] {
                    tok_ids[base + cursor] = t;
                    slot_ids[base + cursor] = slot;
                    cursor += 1;
                }
            };

            append_field(nd.text.as_deref(), 1, 10);
            append_field(nd.placeholder.as_deref(), 2, 4);
            append_field(nd.aria_label.as_deref(), 3, 4);
            let slot4 = nd
                .live_value
                .as_deref()
                .filter(|s| !s.is_empty())
                .or(nd.dom_name.as_deref());
            append_field(slot4, 4, 3);
        }

        (tok_ids, slot_ids)
    }

    /// Encode domain-free structural URL pathname + query-key tokens (`[8]`).
    pub fn encode_url_path(&self, raw_url: &str) -> Vec<i64> {
        let mut ids = vec![0i64; URL_MAX_TOKENS];
        if raw_url.is_empty() {
            return ids;
        }
        let Ok(parsed) = Url::parse(raw_url) else {
            return ids;
        };
        let mut parts: Vec<String> = Vec::new();
        for raw_seg in url_slug_split_re().split(parsed.path()) {
            let seg = raw_seg.trim().to_lowercase();
            let char_len = seg.chars().count();
            if !(2..=28).contains(&char_len) || url_noise_seg_re().is_match(&seg) {
                continue;
            }
            parts.push(seg);
        }
        for (k, _) in parsed.query_pairs() {
            let kl = k.trim().to_lowercase();
            let char_len = kl.chars().count();
            if (2..=20).contains(&char_len)
                && !url_noise_seg_re().is_match(&kl)
                && !kl.starts_with("utm_")
            {
                parts.push(kl);
            }
        }
        if parts.is_empty() {
            return ids;
        }
        let joined = parts.iter().take(10).cloned().collect::<Vec<_>>().join(" ");
        let toks = self.tokenize_str(&joined, Some(URL_MAX_TOKENS));
        let take = toks.len().min(URL_MAX_TOKENS);
        ids[..take].copy_from_slice(&toks[..take]);
        ids
    }
}
