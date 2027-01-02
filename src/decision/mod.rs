pub mod gemini;
pub mod openai_compat;

pub use gemini::{
    estimate_cost_usd, estimate_extraction_cost_usd, DecisionsClient, GeminiDecisionClient,
    DEFAULT_DECISIONS_ENDPOINT, DEFAULT_DECISION_MODEL, DEFAULT_EXTRACTION_MODEL,
    DEFAULT_GENERATE_BASE_URL,
};
pub use openai_compat::{
    OpenAiCompatDecisionClient, DEFAULT_OPENAI_BASE_URL, DEFAULT_OPENAI_MODEL,
};

use crate::action_probe::{
    canonicalize_visit_url, extract_deterministic_signals, is_junk_embed_url, is_pdf_url,
    truncate_chars, ActionItem, ActionKind, ActionProbeOptions, ActionSnapshot, ExtractedSignals,
};
use crate::engine::AnthoEngine;
use crate::session::{
    CapturedNetworkResponse, CrawlSession, DynamicLoadOptions, ImageFormat, ScreenshotOptions,
    SessionOptions,
};
use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::future::Future;
use std::io::Read as _;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Mutex as AsyncMutex, Semaphore};

pub const DEFAULT_DECISION_PROVIDER: &str = "gemini";
pub const MAX_CHOICE_OPTIONS: usize = 255;
const MAX_PDF_BYTES: usize = 12 * 1024 * 1024;
const MAX_PDF_REDIRECTS: usize = 5;
const DEFAULT_PDF_FETCH_TIMEOUT: Duration = Duration::from_secs(30);

const DEFAULT_XHR_CAPTURE_PATTERNS: &[&str] = &[
    "*api*",
    "*graphql*",
    "*price*",
    "*pricing*",
    "*plan*",
    "*tier*",
    "*fee*",
    "*rate*",
    "*schedule*",
    "*product*",
    "*catalog*",
    "*inventory*",
    "*stock*",
    "*spec*",
    "*release*",
    "*version*",
    "*search*",
    "*query*",
    "*unit*",
    "*avail*",
    "*floorplan*",
    "*floor-plan*",
    "*special*",
    "*concession*",
    "*offer*",
    "*discount*",
    "*promo*",
    "*amenity*",
    "*lease*",
    "*rent*",
    "*sightmap*",
];

/// Boxed `Send` future used by [`DecisionBackend`] so backends support both static generics
/// (`&MyBackend`) and dynamic dispatch (`&dyn DecisionBackend` / `Arc<dyn DecisionBackend>`).
pub type DecisionFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// Capabilities advertised by a [`DecisionBackend`] so the browser driver adapts automatically
/// (for example, skipping screenshot/PDF payloads on text-only models or capping choice lists).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionCapabilities {
    /// Backend accepts [`DecisionContentBlock::Image`] payloads for visual fallback steps.
    pub supports_images: bool,
    /// Backend accepts [`DecisionContentBlock::Document`] (`application/pdf`) payloads.
    pub supports_pdfs: bool,
    /// Backend implements [`DecisionBackend::extract_structured`].
    pub supports_extraction: bool,
    /// Maximum number of options allowed in a single `next_action` choice question.
    pub max_choice_options: usize,
}

impl Default for DecisionCapabilities {
    fn default() -> Self {
        Self {
            supports_images: false,
            supports_pdfs: false,
            supports_extraction: false,
            max_choice_options: MAX_CHOICE_OPTIONS,
        }
    }
}

/// Pluggable decision-model abstraction driving Anthobrowse investigations.
///
/// Implement this trait to plug any decision model (cloud API, local vLLM/Ollama router,
/// logprob classifier, or custom ensemble) into [`investigate_url`] and [`investigate_batch`].
/// [`GeminiDecisionClient`] (`provider_name() == "gemini"`) is the built-in default implementation.
pub trait DecisionBackend: Send + Sync {
    /// Short provider identifier (e.g. `"gemini"`, `"openai"`, `"local"`).
    fn provider_name(&self) -> &str;

    /// Active model identifier recorded in [`InvestigationReport::model`].
    fn model_name(&self) -> &str;

    /// Modalities and limits supported by this backend.
    fn capabilities(&self) -> DecisionCapabilities {
        DecisionCapabilities::default()
    }

    /// Evaluate a batch of typed [`DecisionQuestion`]s against the current page snapshot or
    /// multimodal evidence blocks.
    fn decide<'a>(
        &'a self,
        input: DecisionInput,
        questions: BTreeMap<String, DecisionQuestion>,
    ) -> DecisionFuture<'a, TimedDecisionResponse>;

    /// Estimate cost in USD for a single decision step from its reported token usage.
    fn estimate_cost_usd(&self, _usage: &DecisionUsage) -> f64 {
        0.0
    }

    /// Optional final structured-JSON extraction pass over the winning [`EvidencePage`]s.
    fn extract_structured<'a>(
        &'a self,
        _spec: &'a ExtractionSpec,
        _goal: &'a str,
        _evidence: &'a [EvidencePage],
    ) -> DecisionFuture<'a, ExtractionResult> {
        let provider = self.provider_name().to_string();
        Box::pin(async move {
            bail!("decision backend '{provider}' does not implement structured JSON extraction")
        })
    }
}

impl<T: DecisionBackend + ?Sized> DecisionBackend for &T {
    fn provider_name(&self) -> &str {
        (**self).provider_name()
    }
    fn model_name(&self) -> &str {
        (**self).model_name()
    }
    fn capabilities(&self) -> DecisionCapabilities {
        (**self).capabilities()
    }
    fn decide<'a>(
        &'a self,
        input: DecisionInput,
        questions: BTreeMap<String, DecisionQuestion>,
    ) -> DecisionFuture<'a, TimedDecisionResponse> {
        (**self).decide(input, questions)
    }
    fn estimate_cost_usd(&self, usage: &DecisionUsage) -> f64 {
        (**self).estimate_cost_usd(usage)
    }
    fn extract_structured<'a>(
        &'a self,
        spec: &'a ExtractionSpec,
        goal: &'a str,
        evidence: &'a [EvidencePage],
    ) -> DecisionFuture<'a, ExtractionResult> {
        (**self).extract_structured(spec, goal, evidence)
    }
}

impl<T: DecisionBackend + ?Sized> DecisionBackend for Arc<T> {
    fn provider_name(&self) -> &str {
        (**self).provider_name()
    }
    fn model_name(&self) -> &str {
        (**self).model_name()
    }
    fn capabilities(&self) -> DecisionCapabilities {
        (**self).capabilities()
    }
    fn decide<'a>(
        &'a self,
        input: DecisionInput,
        questions: BTreeMap<String, DecisionQuestion>,
    ) -> DecisionFuture<'a, TimedDecisionResponse> {
        (**self).decide(input, questions)
    }
    fn estimate_cost_usd(&self, usage: &DecisionUsage) -> f64 {
        (**self).estimate_cost_usd(usage)
    }
    fn extract_structured<'a>(
        &'a self,
        spec: &'a ExtractionSpec,
        goal: &'a str,
        evidence: &'a [EvidencePage],
    ) -> DecisionFuture<'a, ExtractionResult> {
        (**self).extract_structured(spec, goal, evidence)
    }
}

impl<T: DecisionBackend + ?Sized> DecisionBackend for Box<T> {
    fn provider_name(&self) -> &str {
        (**self).provider_name()
    }
    fn model_name(&self) -> &str {
        (**self).model_name()
    }
    fn capabilities(&self) -> DecisionCapabilities {
        (**self).capabilities()
    }
    fn decide<'a>(
        &'a self,
        input: DecisionInput,
        questions: BTreeMap<String, DecisionQuestion>,
    ) -> DecisionFuture<'a, TimedDecisionResponse> {
        (**self).decide(input, questions)
    }
    fn estimate_cost_usd(&self, usage: &DecisionUsage) -> f64 {
        (**self).estimate_cost_usd(usage)
    }
    fn extract_structured<'a>(
        &'a self,
        spec: &'a ExtractionSpec,
        goal: &'a str,
        evidence: &'a [EvidencePage],
    ) -> DecisionFuture<'a, ExtractionResult> {
        (**self).extract_structured(spec, goal, evidence)
    }
}

/// Construct a built-in [`DecisionBackend`] by provider name from environment configuration.
/// Defaults to `"gemini"` ([`GeminiDecisionClient`]).
pub fn build_backend_from_env(
    provider: Option<&str>,
    model: Option<&str>,
    rpm: Option<u32>,
    tpm: Option<u64>,
) -> Result<Arc<dyn DecisionBackend>> {
    let prov = provider
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_DECISION_PROVIDER);
    match prov.to_ascii_lowercase().as_str() {
        "gemini" | "gemini-decision" => {
            let mut client = GeminiDecisionClient::from_env()?;
            if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
                client = client.with_model(m);
            }
            if rpm.is_some() || tpm.is_some() {
                client = client.with_rate_limits(rpm, tpm);
            }
            Ok(Arc::new(client))
        }
        "openai" | "openai-compat" | "ollama" | "vllm" | "litellm" => {
            let mut client = OpenAiCompatDecisionClient::from_env()?;
            if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
                client = client.with_model(m);
            }
            if rpm.is_some() || tpm.is_some() {
                client = client.with_rate_limits(rpm, tpm);
            }
            Ok(Arc::new(client))
        }
        other => bail!(
            "unknown decision provider '{other}'; built-in providers: [gemini, openai-compat]. For custom models, implement `anthobrowse::DecisionBackend` in Rust."
        ),
    }
}

/// Shared sliding-window RPM / TPM rate-limit governor preventing thundering-herd 429 bursts
/// across dozens of concurrent investigations.
#[derive(Debug)]
struct GovernorWindow {
    rpm_limit: Option<u32>,
    tpm_limit: Option<u64>,
    entries: VecDeque<(Instant, u64)>,
}

#[derive(Clone, Debug)]
pub struct RateLimitGovernor {
    inner: Arc<AsyncMutex<GovernorWindow>>,
}

impl Default for RateLimitGovernor {
    fn default() -> Self {
        Self::new(None, None)
    }
}

impl RateLimitGovernor {
    pub fn new(rpm_limit: Option<u32>, tpm_limit: Option<u64>) -> Self {
        Self {
            inner: Arc::new(AsyncMutex::new(GovernorWindow {
                rpm_limit: rpm_limit.filter(|&v| v > 0),
                tpm_limit: tpm_limit.filter(|&v| v > 0),
                entries: VecDeque::new(),
            })),
        }
    }

    pub async fn acquire(&self, estimated_tokens: u64) {
        let est = estimated_tokens.max(1);
        loop {
            let sleep_for = {
                let mut g = self.inner.lock().await;
                if g.rpm_limit.is_none() && g.tpm_limit.is_none() {
                    return;
                }
                let now = Instant::now();
                let window = Duration::from_secs(60);
                while let Some(&(ts, _)) = g.entries.front() {
                    if now.saturating_duration_since(ts) >= window {
                        g.entries.pop_front();
                    } else {
                        break;
                    }
                }

                let cur_reqs = g.entries.len() as u32;
                let cur_toks: u64 = g.entries.iter().map(|(_, t)| *t).sum();

                let rpm_blocked = g.rpm_limit.map(|lim| cur_reqs >= lim).unwrap_or(false);
                // Allow a single oversized request through an empty window so it never deadlocks.
                let tpm_blocked = g
                    .tpm_limit
                    .map(|lim| !g.entries.is_empty() && cur_toks.saturating_add(est) > lim)
                    .unwrap_or(false);

                if !rpm_blocked && !tpm_blocked {
                    g.entries.push_back((now, est));
                    None
                } else if let Some(&(oldest_ts, _)) = g.entries.front() {
                    let elapsed = now.saturating_duration_since(oldest_ts);
                    Some(
                        window
                            .saturating_sub(elapsed)
                            .saturating_add(Duration::from_millis(50))
                            .min(Duration::from_secs(15)),
                    )
                } else {
                    None
                }
            };

            match sleep_for {
                Some(dur) => tokio::time::sleep(dur).await,
                None => return,
            }
        }
    }

    /// Reconcile actual billed tokens when higher than the pre-flight estimate.
    pub async fn record_extra_tokens(&self, estimated: u64, actual: u64) {
        if actual <= estimated {
            return;
        }
        let mut g = self.inner.lock().await;
        if g.rpm_limit.is_none() && g.tpm_limit.is_none() {
            return;
        }
        g.entries
            .push_back((Instant::now(), actual.saturating_sub(estimated)));
    }

    /// Adaptively learn a TPM ceiling from a provider 429 error body (e.g. Free Tier 50,000 TPM).
    pub async fn learn_from_429(&self, err_msg: &str) {
        if let Some(parsed_tpm) = parse_tpm_limit_from_429(err_msg) {
            let safe_tpm = ((parsed_tpm as f64) * 0.88) as u64;
            let mut g = self.inner.lock().await;
            let should_set = match g.tpm_limit {
                Some(cur) => safe_tpm > 0 && safe_tpm < cur,
                None => safe_tpm > 0,
            };
            if should_set {
                g.tpm_limit = Some(safe_tpm);
            }
        }
    }
}

pub(crate) fn make_ureq_agent(
    timeout: Duration,
    proxy_url: Option<&str>,
    max_redirects: u32,
) -> Result<ureq::Agent> {
    let mut builder = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .max_redirects(max_redirects)
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::Rustls)
                .root_certs(ureq::tls::RootCerts::WebPki)
                .build(),
        );
    if let Some(p) = proxy_url {
        let proxy = ureq::Proxy::new(p).with_context(|| format!("invalid proxy URL: {p}"))?;
        builder = builder.proxy(Some(proxy));
    }
    Ok(builder.build().into())
}

/// Fetch raw PDF bytes through the session's optional local proxy bridge (capped at `MAX_PDF_BYTES`),
/// validating every redirect hop against scheme and private-network SSRF rules.
async fn fetch_pdf_bytes(
    url: &str,
    local_proxy: Option<String>,
    allow_private_network: bool,
) -> Result<Vec<u8>> {
    let initial_url = url.to_string();
    tokio::task::spawn_blocking(move || {
        let resolve_dns = local_proxy.is_none();
        let agent = make_ureq_agent(DEFAULT_PDF_FETCH_TIMEOUT, local_proxy.as_deref(), 0)?;
        let mut current = initial_url;
        for hop in 0..=MAX_PDF_REDIRECTS {
            crate::security::validate_navigation_url_sync(
                &current,
                allow_private_network,
                resolve_dns,
            )?;
            let mut resp = agent
                .get(&current)
                .header(
                    "Accept",
                    "application/pdf,application/octet-stream;q=0.9,*/*;q=0.8",
                )
                .call()
                .with_context(|| format!("PDF GET failed for {current}"))?;
            let status = resp.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if hop >= MAX_PDF_REDIRECTS {
                    bail!("PDF GET exceeded {MAX_PDF_REDIRECTS} redirect hops from {current}");
                }
                let loc = resp
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .context("PDF redirect missing Location header")?;
                current = crate::security::resolve_http_redirect_url(&current, loc)?;
                continue;
            }
            if !(200..300).contains(&status) {
                bail!("PDF GET returned HTTP {status} for {current}");
            }
            let mut buf = Vec::new();
            resp.body_mut()
                .as_reader()
                .take((MAX_PDF_BYTES + 1) as u64)
                .read_to_end(&mut buf)?;
            if buf.len() > MAX_PDF_BYTES {
                bail!("PDF exceeds {} MiB limit", MAX_PDF_BYTES / (1024 * 1024));
            }
            if !buf.starts_with(b"%PDF") {
                bail!("Response from {current} is not a valid PDF document");
            }
            return Ok(buf);
        }
        bail!("PDF GET redirect loop")
    })
    .await
    .context("PDF fetch task panicked")?
}

/// Multimodal input envelope for [`DecisionBackend::decide`] (`string | Content[]`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DecisionInput {
    Text(String),
    Blocks(Vec<DecisionContentBlock>),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DecisionContentBlock {
    Text {
        text: String,
    },
    Image {
        data: String,
        mime_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolution: Option<String>,
    },
    Document {
        data: String,
        mime_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolution: Option<String>,
    },
}

pub(crate) fn estimate_request_tokens(
    input: &DecisionInput,
    questions: &BTreeMap<String, DecisionQuestion>,
) -> u64 {
    let input_toks: u64 = match input {
        DecisionInput::Text(s) => (s.len() as u64) / 3 + 16,
        DecisionInput::Blocks(blocks) => blocks
            .iter()
            .map(|b| match b {
                DecisionContentBlock::Text { text } => (text.len() as u64) / 3 + 12,
                DecisionContentBlock::Image { .. } => 280,
                DecisionContentBlock::Document { .. } => 1_200,
            })
            .sum(),
    };
    let q_toks = (questions.len() as u64) * 45;
    input_toks + q_toks
}

pub(crate) fn is_rate_limited(err: &anyhow::Error) -> bool {
    err.to_string().contains("HTTP 429")
}

pub(crate) fn parse_retry_after_secs(err: &anyhow::Error) -> Option<u64> {
    let msg = err.to_string();
    let idx = msg.find("retry in ")?;
    let rest = &msg[idx + "retry in ".len()..];
    let digits: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    digits.parse::<f64>().ok().map(|v| (v.ceil() as u64) + 1)
}

pub(crate) fn parse_tpm_limit_from_429(msg: &str) -> Option<u64> {
    let idx = msg.find("limit: ")?;
    let rest = &msg[idx + "limit: ".len()..];
    if !rest.contains("tokens per minute") {
        return None;
    }
    let digits: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == ',')
        .filter(|c| c.is_ascii_digit())
        .collect();
    digits.parse::<u64>().ok()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NoulCriteria {
    pub true_description: String,
    pub false_description: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DecisionQuestion {
    Noul {
        instructions: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        criteria: Option<NoulCriteria>,
    },
    Choice {
        instructions: String,
        criteria: BTreeMap<String, String>,
    },
    Score {
        instructions: String,
        criteria: Vec<String>,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TimedDecisionResponse {
    pub response: DecisionResponse,
    pub latency_ms: f64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DecisionResponse {
    pub answers: BTreeMap<String, DecisionAnswer>,
    pub usage: DecisionUsage,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DecisionAnswer {
    Noul {
        noul: f64,
        confidence: f64,
    },
    Choice {
        choice: String,
        probabilities: BTreeMap<String, f64>,
        confidence: f64,
    },
    Score {
        score: f64,
        legend: BTreeMap<String, String>,
        probabilities: BTreeMap<String, f64>,
        confidence: f64,
    },
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct DecisionUsage {
    #[serde(default)]
    pub total_input_tokens: u64,
    #[serde(default)]
    pub total_output_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub input_tokens_by_modality: Vec<ModalityTokenUsage>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ModalityTokenUsage {
    pub modality: String,
    pub tokens: u64,
}

/// A single structured audit rule evaluated in parallel alongside navigation decisions.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AuditCheck {
    /// Unique identifier for this audit check (e.g. `"concession_disclosed"`, `"admin_fee_present"`).
    pub id: String,
    #[serde(flatten)]
    pub question: DecisionQuestion,
    /// Threshold required to mark this check resolved on a visited page (default `0.78`).
    #[serde(default = "default_check_threshold")]
    pub resolve_threshold: f64,
    /// For `noul` / `score`: keep searching other pages until a positive match is found
    /// (`noul >= resolve_threshold`), rather than stopping on the first page where it is absent.
    #[serde(default = "default_true")]
    pub require_positive_match: bool,
}

fn default_check_threshold() -> f64 {
    0.78
}
fn default_true() -> bool {
    true
}

impl AuditCheck {
    pub fn yes_no(id: impl Into<String>, instructions: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            question: DecisionQuestion::Noul {
                instructions: instructions.into(),
                criteria: None,
            },
            resolve_threshold: default_check_threshold(),
            require_positive_match: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AuditCheckResult {
    pub id: String,
    pub resolved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<DecisionAnswer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<usize>,
}

/// Optional final generative structured-JSON extraction pass run once over winning evidence.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExtractionSpec {
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_schema: Option<Value>,
    #[serde(default = "default_extraction_model")]
    pub model: String,
}

fn default_extraction_model() -> String {
    DEFAULT_EXTRACTION_MODEL.to_string()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExtractionResult {
    pub model: String,
    pub data: Value,
    pub prompt_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cost_usd: f64,
    pub latency_ms: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CapturedApiEvidence {
    pub url: String,
    pub status: u16,
    pub snippet: String,
}

/// Build the ultra-compact single-pass decision question batch for an [`ActionSnapshot`],
/// combining navigation, overlay/embed checks, and any still-open [`AuditCheck`] items.
pub fn build_compact_step_questions(
    goal: &str,
    snapshot: &ActionSnapshot,
    visited_keys: &HashSet<String>,
) -> BTreeMap<String, DecisionQuestion> {
    build_step_questions_full(goal, snapshot, visited_keys, &[], &BTreeMap::new())
}

pub fn build_step_questions_with_checks(
    goal: &str,
    snapshot: &ActionSnapshot,
    visited_keys: &HashSet<String>,
    open_checks: &[&AuditCheck],
) -> BTreeMap<String, DecisionQuestion> {
    build_step_questions_full(goal, snapshot, visited_keys, open_checks, &BTreeMap::new())
}

pub fn build_step_questions_full(
    goal: &str,
    snapshot: &ActionSnapshot,
    visited_keys: &HashSet<String>,
    open_checks: &[&AuditCheck],
    form_inputs: &BTreeMap<String, String>,
) -> BTreeMap<String, DecisionQuestion> {
    build_step_questions_with_limit(
        goal,
        snapshot,
        visited_keys,
        open_checks,
        form_inputs,
        MAX_CHOICE_OPTIONS,
    )
}

pub fn build_step_questions_with_limit(
    goal: &str,
    snapshot: &ActionSnapshot,
    visited_keys: &HashSet<String>,
    open_checks: &[&AuditCheck],
    form_inputs: &BTreeMap<String, String>,
    max_choice_options: usize,
) -> BTreeMap<String, DecisionQuestion> {
    let choice_limit = max_choice_options.clamp(4, MAX_CHOICE_OPTIONS);
    let mut qs = BTreeMap::new();

    qs.insert(
        "has_target_data".to_string(),
        DecisionQuestion::Noul {
            instructions: format!(
                "Are concrete values/text for this goal directly visible here: {goal}?"
            ),
            criteria: Some(NoulCriteria {
                true_description: "Actual target data is already present in the page text or image."
                    .to_string(),
                false_description:
                    "Only links, teasers, embeds, or unrelated text appear; more navigation is needed."
                        .to_string(),
            }),
        },
    );

    qs.insert(
        "has_relevant_embed".to_string(),
        DecisionQuestion::Noul {
            instructions: format!(
                "Does an unvisited [IFR], [EMB], or [PDF] handle likely contain: {goal}?"
            ),
            criteria: None,
        },
    );

    qs.insert(
        "has_blocking_overlay".to_string(),
        DecisionQuestion::Noul {
            instructions:
                "Is a modal, splash gate, or popup obstructing main page content or controls?"
                    .to_string(),
            criteria: None,
        },
    );

    qs.insert(
        "page_relevance".to_string(),
        DecisionQuestion::Score {
            instructions: format!("How close is this page to answering: {goal}?"),
            criteria: vec![
                "Irrelevant or blocked.".to_string(),
                "Weak clue only.".to_string(),
                "Strong lead (link, disclosure, select filter, input, or embed).".to_string(),
                "Direct hit (concrete target data visible).".to_string(),
            ],
        },
    );

    for chk in open_checks {
        qs.insert(format!("chk__{}", chk.id), chk.question.clone());
    }

    let mut choices = BTreeMap::new();
    choices.insert(
        "z_done".to_string(),
        "Stop on this branch: concrete target data is already directly visible.".to_string(),
    );
    if !snapshot.at_bottom {
        choices.insert(
            "z_scroll".to_string(),
            "Scroll down to reveal more content on this page.".to_string(),
        );
    }
    choices.insert(
        "z_stop".to_string(),
        "Abandon this branch: no remaining action here looks relevant.".to_string(),
    );

    for a in &snapshot.actions {
        if choices.len() >= choice_limit {
            break;
        }
        if a.requires_confirmation {
            continue;
        }
        if a.kind == ActionKind::Input {
            if !form_inputs.is_empty() && a.selector_hint.is_some() {
                for (k, v) in form_inputs.iter().take(6) {
                    if choices.len() >= choice_limit {
                        break;
                    }
                    if visited_keys.contains(&fill_visit_key(&snapshot.url, a, v)) {
                        continue;
                    }
                    let cid = format!("f__{}__{}", a.id, k);
                    let desc = format!(
                        "fill_input: enter {:?} into @{} ({})",
                        truncate_chars(v, 48),
                        a.id,
                        truncate_chars(&a.label, 36)
                    );
                    choices.insert(cid, desc);
                }
            }
            continue;
        }
        if matches!(a.kind, ActionKind::Select | ActionKind::Canvas) {
            continue;
        }
        if visited_keys.contains(&action_visit_key(&snapshot.url, a)) {
            continue;
        }
        let hint = match a.kind {
            ActionKind::Iframe | ActionKind::Embed => "embed",
            ActionKind::Disclosure => "disclosure",
            ActionKind::SelectOption => "select_option",
            ActionKind::Link if a.url.as_deref().map(is_pdf_url).unwrap_or(false) => "pdf",
            _ => "",
        };
        choices.insert(a.id.clone(), hint.to_string());
    }

    qs.insert(
        "next_action".to_string(),
        DecisionQuestion::Choice {
            instructions: format!(
                "Pick the single best @a_NNN (or f__a_NNN__<key> input fill, z_done, z_scroll, z_stop) to advance: {goal}"
            ),
            criteria: choices,
        },
    );

    qs
}

fn action_visit_key(page_url: &str, item: &ActionItem) -> String {
    let canon_page = canonicalize_visit_url(page_url);
    if let Some(ref u) = item.url {
        format!("url:{}", canonicalize_visit_url(u))
    } else if let (Some(ref sel), Some(ref val)) = (&item.selector_hint, &item.select_value) {
        format!("opt:{canon_page}#{sel}={val}")
    } else if let Some(ref sel) = item.selector_hint {
        format!("sel:{canon_page}#{sel}")
    } else {
        format!("lbl:{canon_page}#{}", item.label)
    }
}

fn fill_visit_key(page_url: &str, item: &ActionItem, value: &str) -> String {
    let canon_page = canonicalize_visit_url(page_url);
    let target = item.selector_hint.as_deref().unwrap_or(&item.label);
    format!("fill:{canon_page}#{target}={value}")
}

fn parse_fill_choice_id(choice: &str) -> Option<(&str, &str)> {
    choice.strip_prefix("f__")?.split_once("__")
}

/// Configuration for an autonomous decision-driven investigation.
#[derive(Clone, Debug)]
pub struct InvestigationOptions {
    pub max_steps: usize,
    /// Follow high-confidence embeds/PDFs even if partial target data already appears on the host page.
    pub follow_relevant_embeds: bool,
    pub embed_threshold: f64,
    pub done_threshold: f64,
    pub min_confidence: f64,
    /// Enable priority frontier backtracking when a branch hits a dead-end or unresolved checks remain.
    pub enable_backtracking: bool,
    /// Automatically strip transient modals/banners when `has_blocking_overlay >= 0.80`.
    pub auto_dismiss_overlays: bool,
    /// Sweep virtualized/scrollable containers across bands when harvesting `EvidencePage` text.
    pub harvest_full_scroll: bool,
    pub max_harvest_bands: usize,
    /// Snap 1 low-res JPEG frame (`resolution: "low"`, ~256 tokens) on pages with `<canvas>`,
    /// sparse DOM text, or unlabeled promo banner images, and directly score `.pdf` links.
    pub multimodal_fallback: bool,
    pub max_visual_frames: usize,
    /// Opportunistically attach high-signal XHR/Fetch JSON API payloads to evidence pages.
    pub capture_xhr_json: bool,
    /// Extract embedded page JSON (`JSON-LD`, `__NEXT_DATA__`, hydration globals, `application/json`,
    /// RSC chunks) in parallel and cross-check it against the visibility pass (`verified_visible` vs.
    /// `embedded_only` vs. `visible_only`). Default `true`.
    pub reconcile_embedded_json: bool,
    /// Run Anthobrowse's occlusion-aware `VisiblePageExtraction` pass (including cross-origin iframes
    /// and active overlays) alongside `action_probe` to enrich evidence and visibility cross-checks.
    /// Default `true`.
    pub use_visibility_pass: bool,
    /// Allow navigations, redirects, and PDF fetches targeting loopback/private/LAN hosts
    /// (`localhost`, `127.0.0.0/8`, RFC1918, `169.254.0.0/16`). Default `false` (SSRF-hardened).
    pub allow_private_network: bool,
    /// Optional parameterized input values (`key -> value`) exposed as finite zero-output-token
    /// `f__a_NNN__<key>` choices whenever `<input>` / search fields appear on a page.
    pub form_inputs: BTreeMap<String, String>,
    /// Optional hard cap on cumulative Decisions API input tokens for this investigation.
    pub max_input_tokens: Option<u64>,
    /// Optional hard cap on wall-clock duration (milliseconds) for this investigation.
    pub max_wall_time_ms: Option<u64>,
    /// Pre-evaluate open `AuditCheck`s against deterministic signals (`promo_snippets`,
    /// `currency_amounts`, `percentages`, XHR JSON) before escalating unresolved checks to the LLM.
    pub hybrid_deterministic_first: bool,
    /// When > 1, scout up to `parallel_branches - 1` high-value frontier links concurrently in
    /// parallel browser tabs to resolve multi-page checklists faster. Default `1` (sequential).
    pub parallel_branches: usize,
    /// Optional structured audit checklist evaluated in parallel on every step.
    pub checks: Vec<AuditCheck>,
    /// Optional single final generative pass extracting structured JSON from collected evidence.
    pub extract: Option<ExtractionSpec>,
    pub probe: ActionProbeOptions,
    pub dynamic_load: DynamicLoadOptions,
    pub session: SessionOptions,
}

impl Default for InvestigationOptions {
    fn default() -> Self {
        Self {
            max_steps: 6,
            follow_relevant_embeds: true,
            embed_threshold: 0.72,
            done_threshold: 0.85,
            min_confidence: 0.55,
            enable_backtracking: true,
            auto_dismiss_overlays: true,
            harvest_full_scroll: true,
            max_harvest_bands: 4,
            multimodal_fallback: true,
            max_visual_frames: 2,
            capture_xhr_json: true,
            reconcile_embedded_json: true,
            use_visibility_pass: true,
            allow_private_network: false,
            form_inputs: BTreeMap::new(),
            max_input_tokens: None,
            max_wall_time_ms: None,
            hybrid_deterministic_first: true,
            parallel_branches: 1,
            checks: Vec::new(),
            extract: None,
            probe: ActionProbeOptions::default(),
            dynamic_load: DynamicLoadOptions::default(),
            session: SessionOptions::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvestigationStatus {
    Found,
    Partial,
    NotFound,
    MaxSteps,
    BudgetExceeded,
    BlockedConfirm,
    Error,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StepDecisionRecord {
    pub step: usize,
    pub url: String,
    pub modality: String,
    pub capture_ms: f64,
    pub api_ms: f64,
    pub input_tokens: u64,
    pub cost_usd: f64,
    pub has_target_data: f64,
    pub has_relevant_embed: f64,
    pub has_blocking_overlay: f64,
    pub page_relevance: f64,
    pub chosen_action: String,
    pub chosen_confidence: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chosen_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_url: Option<String>,
    pub executed: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvidencePage {
    pub url: String,
    pub title: String,
    pub reason: String,
    pub modality: String,
    pub has_target_data: f64,
    pub page_relevance: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub embeds_found: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub captured_apis: Vec<CapturedApiEvidence>,
    #[serde(default)]
    pub signals: ExtractedSignals,
    /// Cross-check diff between non-visible embedded/XHR JSON and the rendered visible UI pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconciliation: Option<crate::structured::VisibilityReconciliation>,
    pub text: String,
    #[serde(skip_serializing, skip_deserializing)]
    pub(crate) media_mime_type: Option<String>,
    #[serde(skip_serializing, skip_deserializing)]
    pub(crate) media_base64: Option<String>,
}

impl EvidencePage {
    /// MIME type of any captured binary media (`image/jpeg` or `application/pdf`) attached for extraction.
    pub fn media_mime_type(&self) -> Option<&str> {
        self.media_mime_type.as_deref()
    }

    /// Base64-encoded payload of any captured binary media attached for extraction.
    pub fn media_base64(&self) -> Option<&str> {
        self.media_base64.as_deref()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InvestigationReport {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    pub goal: String,
    pub start_url: String,
    pub final_url: String,
    pub status: InvestigationStatus,
    pub steps_taken: usize,
    pub visual_frames_used: usize,
    pub pdfs_inspected: usize,
    pub backtracks_used: usize,
    pub total_input_tokens: u64,
    pub total_cost_usd: f64,
    pub total_capture_ms: f64,
    pub total_api_ms: f64,
    pub total_wall_ms: f64,
    /// True when confidence was low or when free-form extraction should run on `evidence`.
    pub needs_llm_extraction: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub check_results: Vec<AuditCheckResult>,
    #[serde(default)]
    pub aggregated_signals: ExtractedSignals,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extraction: Option<ExtractionResult>,
    pub evidence: Vec<EvidencePage>,
    pub trace: Vec<StepDecisionRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
struct FrontierEntry {
    url: String,
    label: String,
    score: f64,
}

fn push_or_boost_frontier(
    frontier: &mut Vec<FrontierEntry>,
    visited_urls: &HashSet<String>,
    raw_url: String,
    label: String,
    score: f64,
    allow_private_network: bool,
) {
    let url = canonicalize_visit_url(&raw_url);
    if url.is_empty()
        || visited_urls.contains(&url)
        || is_junk_embed_url(&url)
        || crate::security::validate_navigation_url_sync(&url, allow_private_network, false)
            .is_err()
    {
        return;
    }
    if let Some(existing) = frontier.iter_mut().find(|f| f.url == url) {
        if score > existing.score {
            existing.score = score;
        }
        return;
    }
    if frontier.len() < 48 {
        frontier.push(FrontierEntry { url, label, score });
    }
}

fn pop_best_frontier(
    frontier: &mut Vec<FrontierEntry>,
    visited_urls: &HashSet<String>,
    min_score: f64,
) -> Option<FrontierEntry> {
    frontier.retain(|f| !visited_urls.contains(&f.url));
    let (best_idx, _) = frontier
        .iter()
        .enumerate()
        .filter(|(_, f)| f.score >= min_score)
        .max_by(|(_, a), (_, b)| {
            a.score
                .partial_cmp(&b.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        })?;
    Some(frontier.swap_remove(best_idx))
}

fn evaluate_check_resolution(chk: &AuditCheck, ans: &DecisionAnswer) -> (bool, f64) {
    match ans {
        DecisionAnswer::Noul { noul, confidence } => {
            if chk.require_positive_match {
                (*noul >= chk.resolve_threshold, *noul)
            } else {
                (*confidence >= chk.resolve_threshold, *confidence)
            }
        }
        DecisionAnswer::Choice {
            choice, confidence, ..
        } => {
            let is_fallback = matches!(
                choice.as_str(),
                "not_visible_here" | "unknown" | "none" | "not_found" | "other"
            );
            if chk.require_positive_match && is_fallback {
                (false, *confidence * 0.25)
            } else {
                (*confidence >= chk.resolve_threshold, *confidence)
            }
        }
        DecisionAnswer::Score {
            score,
            legend,
            confidence,
            ..
        } => {
            let max_idx = legend.len().saturating_sub(1).max(1) as f64;
            let norm = (*score / max_idx).clamp(0.0, 1.0);
            if chk.require_positive_match {
                (norm >= chk.resolve_threshold && *confidence >= 0.5, norm)
            } else {
                (*confidence >= chk.resolve_threshold, *confidence)
            }
        }
    }
}

/// Deterministic-first pre-evaluator for open [`AuditCheck`]s.
/// Resolves high-confidence `Noul` checks directly from extracted signals (`promo_snippets`,
/// `currency_amounts`, `percentages`, `pdf_urls`) and visible/XHR text before burning LLM tokens.
/// Returns the number of checks newly resolved on this page.
#[allow(clippy::too_many_arguments)]
pub fn try_resolve_checks_deterministically(
    checks: &[AuditCheck],
    check_results: &mut [AuditCheckResult],
    best_scores: &mut [f64],
    signals: &ExtractedSignals,
    text_evidence: &str,
    captured_apis: &[CapturedApiEvidence],
    source_url: &str,
    step_idx: usize,
) -> usize {
    if checks.is_empty() {
        return 0;
    }
    let mut combined_lower = text_evidence.to_ascii_lowercase();
    for api in captured_apis.iter().take(3) {
        combined_lower.push(' ');
        combined_lower.push_str(&api.snippet.to_ascii_lowercase());
    }

    let mut newly_resolved = 0usize;
    for (idx, chk) in checks.iter().enumerate() {
        if check_results.get(idx).is_none_or(|r| r.resolved) {
            continue;
        }
        let DecisionQuestion::Noul { instructions, .. } = &chk.question else {
            continue;
        };
        let q = format!("{} {}", chk.id, instructions).to_ascii_lowercase();

        let promo_query = [
            "promo",
            "concession",
            "special",
            "discount",
            "free month",
            "weeks free",
            "months free",
            "waived",
            "move-in",
            "offer",
        ]
        .iter()
        .any(|k| q.contains(k));

        let fee_query = [
            "fee",
            "deposit",
            "pet rent",
            "parking",
            "admin",
            "application",
            "utility",
            "trash",
        ]
        .iter()
        .any(|k| q.contains(k));

        let price_query = ["price", "rent", "pricing", "rate", "cost", "starting at"]
            .iter()
            .any(|k| q.contains(k));

        let pdf_query = q.contains("pdf") || q.contains("brochure") || q.contains("flyer");

        let matched = (promo_query && !signals.promo_snippets.is_empty())
            || (fee_query
                && !signals.currency_amounts.is_empty()
                && [
                    "fee",
                    "deposit",
                    "pet rent",
                    "parking",
                    "admin",
                    "application",
                    "trash",
                    "utility",
                ]
                .iter()
                .any(|k| q.contains(k) && combined_lower.contains(k)))
            || (price_query && !signals.currency_amounts.is_empty() && !fee_query)
            || (pdf_query && !signals.pdf_urls.is_empty());

        if matched {
            let score = 0.92_f64.max(chk.resolve_threshold);
            let ans = DecisionAnswer::Noul {
                noul: score,
                confidence: score,
            };
            check_results[idx].resolved = true;
            check_results[idx].answer = Some(ans);
            check_results[idx].source_url = Some(source_url.to_string());
            check_results[idx].step = Some(step_idx);
            if let Some(slot) = best_scores.get_mut(idx) {
                *slot = (*slot).max(score);
            }
            newly_resolved += 1;
        }
    }
    newly_resolved
}

fn filter_captured_apis(raw: Vec<CapturedNetworkResponse>) -> Vec<CapturedApiEvidence> {
    const NOISE_HOSTS: &[&str] = &[
        "google-analytics.com",
        "googletagmanager.com",
        "doubleclick.net",
        "facebook.com",
        "clarity.ms",
        "hotjar.com",
        "onetrust.com",
        "cookielaw.org",
        "cookiebot.com",
        "sentry.io",
        "datadoghq.com",
        "hubspot.com",
        "hsforms.com",
        "bing.com",
        "segment.io",
        "segment.com",
        "mixpanel.com",
        "amplitude.com",
        "fullstory.com",
        "launchdarkly.com",
        "optimizely.com",
        "intercom.io",
        "cloudflareinsights.com",
    ];
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for r in raw {
        if !(200..300).contains(&r.status) {
            continue;
        }
        let lower = r.url.to_ascii_lowercase();
        if NOISE_HOSTS.iter().any(|h| lower.contains(h)) {
            continue;
        }
        if !seen.insert(r.url.clone()) {
            continue;
        }
        let snippet = if let Some(ref j) = r.json {
            let s = serde_json::to_string(j).unwrap_or_default();
            if s.len() < 16 {
                continue;
            }
            truncate_chars(&s, 5_000)
        } else if let Some(ref t) = r.body_text {
            let trimmed = t.trim();
            if trimmed.len() < 16
                || trimmed.starts_with("<!DOCTYPE")
                || trimmed.starts_with("<html")
            {
                continue;
            }
            truncate_chars(trimmed, 4_000)
        } else {
            continue;
        };
        out.push(CapturedApiEvidence {
            url: r.url,
            status: r.status,
            snippet,
        });
        if out.len() >= 5 {
            break;
        }
    }
    out
}

fn merge_unique_capped(dst: &mut Vec<String>, src: &[String], cap: usize) {
    for item in src {
        if dst.len() >= cap {
            break;
        }
        if !dst.contains(item) {
            dst.push(item.clone());
        }
    }
}

fn merge_signals(dst: &mut ExtractedSignals, src: &ExtractedSignals) {
    merge_unique_capped(&mut dst.currency_amounts, &src.currency_amounts, 120);
    merge_unique_capped(&mut dst.percentages, &src.percentages, 60);
    merge_unique_capped(&mut dst.promo_snippets, &src.promo_snippets, 30);
    merge_unique_capped(&mut dst.pdf_urls, &src.pdf_urls, 30);
}

/// Resolve the effective audit goal string from an explicit `goal` or fallback `checks`.
/// Shared by [`investigate_url`] and CLI `--resume` key matching so both stay in sync.
pub fn resolve_effective_goal(goal: &str, checks: &[AuditCheck]) -> String {
    if !goal.trim().is_empty() {
        goal.trim().to_string()
    } else if !checks.is_empty() {
        let ids: Vec<&str> = checks.iter().map(|c| c.id.as_str()).collect();
        format!("Verify audit checks: {}", ids.join(", "))
    } else {
        "Find key page information".to_string()
    }
}

fn answer_noul(answers: &BTreeMap<String, DecisionAnswer>, key: &str) -> f64 {
    match answers.get(key) {
        Some(DecisionAnswer::Noul { noul, .. }) => *noul,
        _ => 0.0,
    }
}

fn answer_score(answers: &BTreeMap<String, DecisionAnswer>, key: &str) -> f64 {
    match answers.get(key) {
        Some(DecisionAnswer::Score { score, .. }) => *score,
        _ => 0.0,
    }
}

/// Apply Decisions API `chk__<id>` answers to open audit checks, returning `true` if any
/// previously-open check resolved on this step.
fn apply_check_answers(
    checks: &[AuditCheck],
    answers: &BTreeMap<String, DecisionAnswer>,
    check_results: &mut [AuditCheckResult],
    best_scores: &mut [f64],
    source_url: &str,
    step_idx: usize,
) -> bool {
    let mut any_resolved = false;
    for (idx, chk) in checks.iter().enumerate() {
        if check_results[idx].resolved {
            continue;
        }
        if let Some(ans) = answers.get(&format!("chk__{}", chk.id)) {
            let (resolved, score) = evaluate_check_resolution(chk, ans);
            if resolved {
                any_resolved = true;
            }
            if resolved || score > best_scores[idx] {
                best_scores[idx] = score;
                check_results[idx].answer = Some(ans.clone());
                check_results[idx].source_url = Some(source_url.to_string());
                check_results[idx].step = Some(step_idx);
                check_results[idx].resolved = resolved;
            }
        }
    }
    any_resolved
}

fn infer_terminal_status(
    opts: &InvestigationOptions,
    check_results: &[AuditCheckResult],
    evidence: &[EvidencePage],
    default_if_empty: InvestigationStatus,
) -> InvestigationStatus {
    let all_checks_done = !opts.checks.is_empty() && check_results.iter().all(|c| c.resolved);
    if all_checks_done
        || (opts.checks.is_empty()
            && evidence
                .iter()
                .any(|e| e.has_target_data >= opts.done_threshold))
    {
        InvestigationStatus::Found
    } else if !evidence.is_empty() || check_results.iter().any(|c| c.resolved) {
        InvestigationStatus::Partial
    } else {
        default_if_empty
    }
}

/// Return `raw_url` directly when already absolute `http(s)://`, avoiding a CDP round-trip.
async fn resolve_action_url(session: &CrawlSession, raw_url: &str) -> String {
    if raw_url.starts_with("http://") || raw_url.starts_with("https://") {
        raw_url.to_string()
    } else {
        session
            .resolve_href(raw_url)
            .await
            .unwrap_or_else(|_| raw_url.to_string())
    }
}

enum NavOutcome {
    LoadedHtml,
    QueuedPdf { url: String, via_mime: bool },
    Failed(String),
}

/// Navigate to `url` or route it straight to multimodal PDF scoring (either by URL pattern or
/// main-frame `Content-Type: application/pdf`), running `force_dynamic_load` on HTML pages.
async fn navigate_or_queue_pdf(
    session: &CrawlSession,
    url: &str,
    opts: &InvestigationOptions,
    visited_urls: &mut HashSet<String>,
    pending_pdf_url: &mut Option<String>,
) -> NavOutcome {
    if is_pdf_url(url) {
        *pending_pdf_url = Some(url.to_string());
        return NavOutcome::QueuedPdf {
            url: url.to_string(),
            via_mime: false,
        };
    }
    match session.goto(url, None).await {
        Ok(()) => {
            if session.is_current_document_pdf() {
                let actual = session
                    .telemetry()
                    .final_url
                    .unwrap_or_else(|| url.to_string());
                *pending_pdf_url = Some(actual.clone());
                NavOutcome::QueuedPdf {
                    url: actual,
                    via_mime: true,
                }
            } else {
                let _ = session.force_dynamic_load(&opts.dynamic_load).await;
                visited_urls.insert(canonicalize_visit_url(url));
                NavOutcome::LoadedHtml
            }
        }
        Err(err) => NavOutcome::Failed(format!("{err:#}")),
    }
}

/// Pop the highest-scored unvisited frontier branch, navigate/queue it, and return a trace tag.
async fn try_backtrack_frontier(
    session: &CrawlSession,
    frontier: &mut Vec<FrontierEntry>,
    visited_urls: &mut HashSet<String>,
    pending_pdf_url: &mut Option<String>,
    opts: &InvestigationOptions,
    backtracks_used: &mut usize,
) -> Option<String> {
    let next_f = pop_best_frontier(frontier, visited_urls, 0.08)?;
    *backtracks_used += 1;
    let tag = format!(
        "backtrack:{} [{}] ({:.2})",
        next_f.url, next_f.label, next_f.score
    );
    let _ = navigate_or_queue_pdf(session, &next_f.url, opts, visited_urls, pending_pdf_url).await;
    Some(tag)
}

/// Drive a single Anthobrowse session autonomously using any [`DecisionBackend`] (default:
/// [`GeminiDecisionClient`]) with frontier backtracking, multi-check audit resolution,
/// capability-aware PDF/screenshot multimodal fallbacks, XHR JSON harvesting, parameterized
/// form inputs, and optional final structured-JSON extraction.
pub async fn investigate_url<B: DecisionBackend + ?Sized>(
    engine: &Arc<AnthoEngine>,
    backend: &B,
    start_url: &str,
    goal: &str,
    opts: &InvestigationOptions,
) -> InvestigationReport {
    let wall_start = Instant::now();
    let max_steps = opts.max_steps.max(1);
    let effective_goal = resolve_effective_goal(goal, &opts.checks);
    let caps = backend.capabilities();

    let mut check_results: Vec<AuditCheckResult> = opts
        .checks
        .iter()
        .map(|c| AuditCheckResult {
            id: c.id.clone(),
            resolved: false,
            answer: None,
            source_url: None,
            step: None,
        })
        .collect();
    let mut best_check_scores: Vec<f64> = vec![-1.0; opts.checks.len()];

    let mut report = InvestigationReport {
        provider: backend.provider_name().to_string(),
        model: backend.model_name().to_string(),
        goal: effective_goal.clone(),
        start_url: start_url.to_string(),
        final_url: start_url.to_string(),
        status: InvestigationStatus::MaxSteps,
        steps_taken: 0,
        visual_frames_used: 0,
        pdfs_inspected: 0,
        backtracks_used: 0,
        total_input_tokens: 0,
        total_cost_usd: 0.0,
        total_capture_ms: 0.0,
        total_api_ms: 0.0,
        total_wall_ms: 0.0,
        needs_llm_extraction: false,
        check_results: Vec::new(),
        aggregated_signals: ExtractedSignals::default(),
        extraction: None,
        evidence: Vec::new(),
        trace: Vec::new(),
        error: None,
    };

    if let Err(err) = crate::security::validate_navigation_url_async(
        start_url,
        opts.allow_private_network,
        opts.session.proxy.is_none(),
    )
    .await
    {
        report.status = InvestigationStatus::Error;
        report.error = Some(format!("security policy blocked URL: {err:#}"));
        report.check_results = check_results;
        report.total_wall_ms = wall_start.elapsed().as_secs_f64() * 1000.0;
        return report;
    }

    let mut sess_opts = opts.session.clone();
    sess_opts.block_private_network = !opts.allow_private_network;
    if opts.capture_xhr_json && sess_opts.capture_url_patterns.is_empty() {
        sess_opts.capture_url_patterns = DEFAULT_XHR_CAPTURE_PATTERNS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
    }

    let session = match engine.new_session(sess_opts).await {
        Ok(s) => s,
        Err(err) => {
            report.status = InvestigationStatus::Error;
            report.error = Some(format!("{err:#}"));
            report.check_results = check_results;
            report.total_wall_ms = wall_start.elapsed().as_secs_f64() * 1000.0;
            return report;
        }
    };
    let _ = session.install_popup_trap().await;
    let local_proxy = session.local_proxy_url();

    let mut visited_urls: HashSet<String> = HashSet::new();
    let mut visited_keys: HashSet<String> = HashSet::new();
    let mut stripped_overlay_urls: HashSet<String> = HashSet::new();
    let mut captured_evidence_urls: HashSet<String> = HashSet::new();
    let mut frontier: Vec<FrontierEntry> = Vec::new();
    let mut pending_pdf_url: Option<String> = None;

    if let NavOutcome::Failed(err) = navigate_or_queue_pdf(
        &session,
        start_url,
        opts,
        &mut visited_urls,
        &mut pending_pdf_url,
    )
    .await
    {
        let _ = session.close().await;
        report.status = InvestigationStatus::Error;
        report.error = Some(format!("goto failed: {err}"));
        report.check_results = check_results;
        report.total_wall_ms = wall_start.elapsed().as_secs_f64() * 1000.0;
        return report;
    }
    visited_urls.insert(canonicalize_visit_url(start_url));

    let mut saw_low_confidence = false;

    for step_idx in 1..=max_steps {
        let wall_exceeded = opts
            .max_wall_time_ms
            .is_some_and(|max_ms| wall_start.elapsed().as_millis() as u64 >= max_ms);
        let tok_exceeded = opts
            .max_input_tokens
            .is_some_and(|max_toks| report.total_input_tokens >= max_toks);
        if wall_exceeded || tok_exceeded {
            report.status = if !report.evidence.is_empty() {
                InvestigationStatus::Partial
            } else {
                InvestigationStatus::BudgetExceeded
            };
            break;
        }

        // Branch A: Direct multimodal PDF evaluation when target is a PDF document.
        if let Some(pdf_url) = pending_pdf_url.take() {
            let canon_pdf = canonicalize_visit_url(&pdf_url);
            visited_urls.insert(canon_pdf.clone());
            report.final_url = pdf_url.clone();
            merge_unique_capped(
                &mut report.aggregated_signals.pdf_urls,
                std::slice::from_ref(&pdf_url),
                30,
            );
            if !caps.supports_pdfs {
                if opts.enable_backtracking
                    && try_backtrack_frontier(
                        &session,
                        &mut frontier,
                        &mut visited_urls,
                        &mut pending_pdf_url,
                        opts,
                        &mut report.backtracks_used,
                    )
                    .await
                    .is_some()
                {
                    continue;
                }
                report.status = infer_terminal_status(
                    opts,
                    &check_results,
                    &report.evidence,
                    InvestigationStatus::NotFound,
                );
                break;
            }
            let t_pdf = Instant::now();
            match fetch_pdf_bytes(&pdf_url, local_proxy.clone(), opts.allow_private_network).await {
                Ok(pdf_bytes) => {
                    let cap_ms = t_pdf.elapsed().as_secs_f64() * 1000.0;
                    report.total_capture_ms += cap_ms;
                    report.pdfs_inspected += 1;
                    let pdf_b64 = B64.encode(&pdf_bytes);

                    let dummy_snap = ActionSnapshot {
                        url: pdf_url.clone(),
                        title: "PDF Document".to_string(),
                        content_type: "application/pdf".to_string(),
                        scroll_y: 0.0,
                        scroll_height: 1080.0,
                        viewport_height: 1080.0,
                        uses_inner_scroller: false,
                        at_bottom: true,
                        visible_text_chars: 0,
                        unlabeled_promo_images: 0,
                        canvas_count: 0,
                        stripped_invisible_chars: 0,
                        redacted_hidden_elements: 0,
                        truncated_view: false,
                        probe_ms: cap_ms,
                        view: format!("# pdf_url: {pdf_url}"),
                        actions: Vec::new(),
                        text_evidence: String::new(),
                        signals: ExtractedSignals {
                            pdf_urls: vec![pdf_url.clone()],
                            ..Default::default()
                        },
                    };
                    let open_checks: Vec<&AuditCheck> = opts
                        .checks
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| !check_results[*i].resolved)
                        .map(|(_, c)| c)
                        .collect();
                    let qs = build_step_questions_with_limit(
                        &effective_goal,
                        &dummy_snap,
                        &visited_keys,
                        &open_checks,
                        &BTreeMap::new(),
                        caps.max_choice_options,
                    );
                    let input = DecisionInput::Blocks(vec![
                        DecisionContentBlock::Text {
                            text: format!("# pdf_url: {pdf_url}\n"),
                        },
                        DecisionContentBlock::Document {
                            data: pdf_b64.clone(),
                            mime_type: "application/pdf".to_string(),
                            resolution: Some("low".to_string()),
                        },
                    ]);

                    if let Ok(timed) = backend.decide(input, qs).await {
                        let u = &timed.response.usage;
                        let step_cost = backend.estimate_cost_usd(u);
                        report.steps_taken += 1;
                        report.total_input_tokens += u.total_input_tokens;
                        report.total_cost_usd += step_cost;
                        report.total_api_ms += timed.latency_ms;

                        let has_target = answer_noul(&timed.response.answers, "has_target_data");
                        let relevance = answer_score(&timed.response.answers, "page_relevance");
                        let any_pdf_check_resolved = apply_check_answers(
                            &opts.checks,
                            &timed.response.answers,
                            &mut check_results,
                            &mut best_check_scores,
                            &pdf_url,
                            step_idx,
                        );

                        merge_signals(&mut report.aggregated_signals, &dummy_snap.signals);
                        if (has_target >= 0.40 || relevance >= 2.0 || any_pdf_check_resolved)
                            && captured_evidence_urls.insert(canon_pdf)
                        {
                            report.evidence.push(EvidencePage {
                                url: pdf_url.clone(),
                                title: "PDF Document".to_string(),
                                reason: "pdf_document_scored".to_string(),
                                modality: "pdf".to_string(),
                                has_target_data: has_target,
                                page_relevance: relevance,
                                embeds_found: Vec::new(),
                                captured_apis: Vec::new(),
                                signals: dummy_snap.signals,
                                reconciliation: None,
                                text: format!(
                                    "[PDF document {} ({} bytes)]",
                                    pdf_url,
                                    pdf_bytes.len()
                                ),
                                media_mime_type: opts
                                    .extract
                                    .is_some()
                                    .then(|| "application/pdf".to_string()),
                                media_base64: opts.extract.is_some().then_some(pdf_b64),
                            });
                        }

                        let all_checks_done =
                            opts.checks.is_empty() || check_results.iter().all(|c| c.resolved);
                        let (executed, done) =
                            if has_target >= opts.done_threshold && all_checks_done {
                                report.status = InvestigationStatus::Found;
                                ("done_found_pdf".to_string(), true)
                            } else if opts.enable_backtracking {
                                if let Some(bt_tag) = try_backtrack_frontier(
                                    &session,
                                    &mut frontier,
                                    &mut visited_urls,
                                    &mut pending_pdf_url,
                                    opts,
                                    &mut report.backtracks_used,
                                )
                                .await
                                {
                                    (bt_tag, false)
                                } else {
                                    report.status = infer_terminal_status(
                                        opts,
                                        &check_results,
                                        &report.evidence,
                                        InvestigationStatus::NotFound,
                                    );
                                    ("scored_pdf".to_string(), true)
                                }
                            } else {
                                report.status = infer_terminal_status(
                                    opts,
                                    &check_results,
                                    &report.evidence,
                                    InvestigationStatus::NotFound,
                                );
                                ("scored_pdf".to_string(), true)
                            };

                        report.trace.push(StepDecisionRecord {
                            step: step_idx,
                            url: pdf_url,
                            modality: "pdf".to_string(),
                            capture_ms: cap_ms,
                            api_ms: timed.latency_ms,
                            input_tokens: u.total_input_tokens,
                            cost_usd: step_cost,
                            has_target_data: has_target,
                            has_relevant_embed: 0.0,
                            has_blocking_overlay: 0.0,
                            page_relevance: relevance,
                            chosen_action: "z_done".to_string(),
                            chosen_confidence: has_target,
                            chosen_label: Some("PDF Document".to_string()),
                            target_url: None,
                            executed,
                        });
                        if done {
                            break;
                        }
                        continue;
                    }
                }
                Err(err) => {
                    if opts.enable_backtracking
                        && try_backtrack_frontier(
                            &session,
                            &mut frontier,
                            &mut visited_urls,
                            &mut pending_pdf_url,
                            opts,
                            &mut report.backtracks_used,
                        )
                        .await
                        .is_some()
                    {
                        continue;
                    }
                    report.error = Some(format!("PDF fetch failed: {err:#}"));
                    report.status = if !report.evidence.is_empty() {
                        InvestigationStatus::Partial
                    } else {
                        InvestigationStatus::Error
                    };
                    break;
                }
            }
        }

        // Branch B: Standard 0-FPS DOM probe (+ optional 1-frame low-res visual fallback).
        let snap = match session.probe_actions(&opts.probe).await {
            Ok(s) => s,
            Err(err) => {
                report.status = InvestigationStatus::Error;
                report.error = Some(format!("probe failed: {err:#}"));
                break;
            }
        };
        let canon_snap_url = canonicalize_visit_url(&snap.url);
        report.final_url = snap.url.clone();
        let mut step_capture_ms = snap.probe_ms;
        visited_urls.insert(canon_snap_url.clone());

        let (captured_apis, step_structured, step_visible_md) = tokio::join!(
            async {
                if opts.capture_xhr_json {
                    session
                        .take_captured_responses()
                        .await
                        .map(filter_captured_apis)
                        .unwrap_or_default()
                } else {
                    Vec::new()
                }
            },
            async {
                if opts.reconcile_embedded_json {
                    session.extract_structured().await.ok()
                } else {
                    None
                }
            },
            async {
                if opts.use_visibility_pass {
                    session
                        .extract_visible(crate::visibility::VisibleExtractOptions::default())
                        .await
                        .ok()
                        .map(|vp| vp.to_markdown(Some(&snap.title), Some(&snap.url)))
                } else {
                    None
                }
            }
        );

        let visible_for_reconcile = step_visible_md
            .as_deref()
            .filter(|m| m.len() >= snap.text_evidence.len().min(200))
            .unwrap_or(&snap.text_evidence);

        let step_reconciliation = if opts.reconcile_embedded_json {
            let structured_ref = step_structured.as_ref().cloned().unwrap_or_default();
            let xhr_pairs: Vec<(String, String)> = captured_apis
                .iter()
                .map(|a| (a.url.clone(), a.snippet.clone()))
                .collect();
            if !structured_ref.is_empty() || !xhr_pairs.is_empty() {
                let rec = crate::structured::reconcile_embedded_with_visible(
                    &structured_ref,
                    &xhr_pairs,
                    visible_for_reconcile,
                    Some(&effective_goal),
                    20,
                );
                (!rec.is_empty()).then_some(rec)
            } else {
                None
            }
        } else {
            None
        };

        let use_visual = opts.multimodal_fallback
            && caps.supports_images
            && report.visual_frames_used < opts.max_visual_frames
            && (snap.canvas_count > 0
                || snap.visible_text_chars < 220
                || (step_idx == 1 && snap.unlabeled_promo_images > 0));

        let mut frame_b64: Option<String> = None;
        if use_visual {
            let t_shot = Instant::now();
            if let Ok(jpeg_bytes) = session
                .capture_screenshot(ScreenshotOptions {
                    format: ImageFormat::Jpeg(72),
                    strip_overlays: true,
                    hydrate_blocked_images: true,
                    output_width: Some(1024),
                    ..Default::default()
                })
                .await
            {
                if !jpeg_bytes.is_empty() {
                    step_capture_ms += t_shot.elapsed().as_secs_f64() * 1000.0;
                    report.visual_frames_used += 1;
                    frame_b64 = Some(B64.encode(&jpeg_bytes));
                }
            }
        }
        report.total_capture_ms += step_capture_ms;

        if opts.hybrid_deterministic_first && !opts.checks.is_empty() {
            let det_resolved = try_resolve_checks_deterministically(
                &opts.checks,
                &mut check_results,
                &mut best_check_scores,
                &snap.signals,
                visible_for_reconcile,
                &captured_apis,
                &snap.url,
                step_idx,
            );
            if det_resolved > 0 && check_results.iter().all(|c| c.resolved) {
                merge_signals(&mut report.aggregated_signals, &snap.signals);
                if captured_evidence_urls.insert(canon_snap_url.clone()) {
                    let ev_text = step_visible_md
                        .as_deref()
                        .filter(|m| m.len() > snap.view.len())
                        .unwrap_or(&snap.view);
                    report.evidence.push(EvidencePage {
                        url: snap.url.clone(),
                        title: snap.title.clone(),
                        reason: "deterministic_checks_resolved".to_string(),
                        modality: "deterministic".to_string(),
                        has_target_data: 0.92,
                        page_relevance: 3.0,
                        embeds_found: Vec::new(),
                        captured_apis,
                        signals: snap.signals.clone(),
                        reconciliation: step_reconciliation.clone(),
                        text: truncate_chars(ev_text, 22_000),
                        media_mime_type: None,
                        media_base64: None,
                    });
                }
                report.steps_taken += 1;
                report.status = InvestigationStatus::Found;
                report.trace.push(StepDecisionRecord {
                    step: step_idx,
                    url: snap.url.clone(),
                    modality: "deterministic".to_string(),
                    capture_ms: step_capture_ms,
                    api_ms: 0.0,
                    input_tokens: 0,
                    cost_usd: 0.0,
                    has_target_data: 0.92,
                    has_relevant_embed: 0.0,
                    has_blocking_overlay: 0.0,
                    page_relevance: 3.0,
                    chosen_action: "z_done_found".to_string(),
                    chosen_confidence: 0.92,
                    chosen_label: None,
                    target_url: None,
                    executed: "deterministic_short_circuit".to_string(),
                });
                break;
            }
        }

        let open_checks: Vec<&AuditCheck> = opts
            .checks
            .iter()
            .enumerate()
            .filter(|(i, _)| !check_results[*i].resolved)
            .map(|(_, c)| c)
            .collect();
        let questions = build_step_questions_with_limit(
            &effective_goal,
            &snap,
            &visited_keys,
            &open_checks,
            &opts.form_inputs,
            caps.max_choice_options,
        );

        let mut view_with_apis = snap.view.clone();
        if step_idx > 1 {
            let mem = build_evidence_memory_block(
                &report.evidence,
                &check_results,
                &report.aggregated_signals,
            );
            if !mem.is_empty() {
                view_with_apis.push('\n');
                view_with_apis.push_str(&mem);
            }
        }
        if let Some(ref rec) = step_reconciliation {
            let block = rec.to_prompt_block(1800);
            if !block.is_empty() {
                view_with_apis.push('\n');
                view_with_apis.push_str(&block);
            }
        }
        if !captured_apis.is_empty() {
            view_with_apis.push_str("\n# captured_xhr_json (non-visible API payload):");
            for api in captured_apis.iter().take(2) {
                view_with_apis.push_str(&format!(
                    "\n[XHR {}] {}",
                    truncate_chars(&api.url, 100),
                    truncate_chars(&api.snippet, 900)
                ));
            }
        }

        let modality = if frame_b64.is_some() {
            "text+image".to_string()
        } else {
            "text".to_string()
        };
        let decision_input = match frame_b64 {
            Some(ref b64) => DecisionInput::Blocks(vec![
                DecisionContentBlock::Text {
                    text: format!("{view_with_apis}\n"),
                },
                DecisionContentBlock::Image {
                    data: b64.clone(),
                    mime_type: "image/jpeg".to_string(),
                    resolution: Some("low".to_string()),
                },
            ]),
            None => DecisionInput::Text(view_with_apis),
        };

        let timed = match backend.decide(decision_input, questions).await {
            Ok(t) => t,
            Err(err) => {
                report.status = InvestigationStatus::Error;
                report.error = Some(format!("decision API failed: {err:#}"));
                break;
            }
        };

        let u = &timed.response.usage;
        let step_cost = backend.estimate_cost_usd(u);
        report.steps_taken += 1;
        report.total_input_tokens += u.total_input_tokens;
        report.total_cost_usd += step_cost;
        report.total_api_ms += timed.latency_ms;

        let has_target = answer_noul(&timed.response.answers, "has_target_data");
        let has_embed = answer_noul(&timed.response.answers, "has_relevant_embed");
        let has_overlay = answer_noul(&timed.response.answers, "has_blocking_overlay");
        let relevance = answer_score(&timed.response.answers, "page_relevance");
        let (chosen, confidence, choice_probs) = match timed.response.answers.get("next_action") {
            Some(DecisionAnswer::Choice {
                choice,
                confidence,
                probabilities,
            }) => (choice.clone(), *confidence, probabilities.clone()),
            _ => ("z_stop".to_string(), 0.0, BTreeMap::new()),
        };
        if confidence < opts.min_confidence {
            saw_low_confidence = true;
        }

        if opts.auto_dismiss_overlays
            && has_overlay >= 0.80
            && stripped_overlay_urls.insert(canon_snap_url.clone())
        {
            let _ = session.strip_transient_overlays().await;
            let _ = session.tick_paintless(1).await;
        }

        let any_check_resolved_here = apply_check_answers(
            &opts.checks,
            &timed.response.answers,
            &mut check_results,
            &mut best_check_scores,
            &snap.url,
            step_idx,
        );

        // Seed runner-up navigable branches into the priority frontier without serial CDP round-trips
        // when URLs are already absolute (resolved in-browser during `probe_actions`).
        if opts.enable_backtracking {
            for a in &snap.actions {
                if a.requires_confirmation
                    || !matches!(
                        a.kind,
                        ActionKind::Link | ActionKind::Iframe | ActionKind::Embed
                    )
                {
                    continue;
                }
                let Some(ref raw_u) = a.url else { continue };
                let prob = choice_probs.get(&a.id).copied().unwrap_or(0.0);
                let is_emb = matches!(a.kind, ActionKind::Iframe | ActionKind::Embed);
                let score =
                    prob + if is_emb && has_embed >= 0.55 {
                        0.25 * has_embed
                    } else {
                        0.0
                    } + 0.04 * relevance;
                if prob >= 0.06 || (is_emb && has_embed >= 0.65) {
                    let resolved = resolve_action_url(&session, raw_u).await;
                    push_or_boost_frontier(
                        &mut frontier,
                        &visited_urls,
                        resolved,
                        a.label.clone(),
                        score,
                        opts.allow_private_network,
                    );
                }
            }
        }

        // Optional parallel multi-tab frontier scouting: concurrently probe up to
        // `(parallel_branches - 1).min(3)` high-value frontier links in sibling tabs.
        if opts.parallel_branches > 1
            && step_idx < max_steps
            && (!check_results.iter().all(|c| c.resolved) || has_target < opts.done_threshold)
            && frontier.len() >= 2
        {
            let scout_budget = (opts.parallel_branches - 1)
                .min(3)
                .min(max_steps.saturating_sub(step_idx));
            let mut batch_urls: Vec<FrontierEntry> = Vec::with_capacity(scout_budget);
            while batch_urls.len() < scout_budget {
                let Some(entry) = pop_best_frontier(&mut frontier, &visited_urls, 0.10) else {
                    break;
                };
                if is_pdf_url(&entry.url) {
                    frontier.push(entry);
                    break;
                }
                visited_urls.insert(entry.url.clone());
                batch_urls.push(entry);
            }
            if !batch_urls.is_empty() {
                let futs = batch_urls.into_iter().map(|entry| {
                    let probe_opts = opts.probe.clone();
                    let mut tab_opts = opts.session.clone();
                    tab_opts.block_private_network = !opts.allow_private_network;
                    let capture_xhr = opts.capture_xhr_json;
                    async move {
                        let Ok(tab) = engine.new_session(tab_opts).await else {
                            return None;
                        };
                        let res = if tab.goto(&entry.url, None).await.is_ok() {
                            match tab.probe_actions(&probe_opts).await {
                                Ok(s) => {
                                    let apis = if capture_xhr {
                                        tab.take_captured_responses()
                                            .await
                                            .map(filter_captured_apis)
                                            .unwrap_or_default()
                                    } else {
                                        Vec::new()
                                    };
                                    Some((entry, s, apis))
                                }
                                Err(_) => None,
                            }
                        } else {
                            None
                        };
                        let _ = tab.close().await;
                        res
                    }
                });
                let scouted = futures_util::future::join_all(futs).await;
                for item in scouted.into_iter().flatten() {
                    let (_entry, branch_snap, branch_apis) = item;
                    let canon_b = canonicalize_visit_url(&branch_snap.url);
                    visited_urls.insert(canon_b.clone());
                    merge_signals(&mut report.aggregated_signals, &branch_snap.signals);
                    let det_hits = if opts.hybrid_deterministic_first && !opts.checks.is_empty() {
                        try_resolve_checks_deterministically(
                            &opts.checks,
                            &mut check_results,
                            &mut best_check_scores,
                            &branch_snap.signals,
                            &branch_snap.text_evidence,
                            &branch_apis,
                            &branch_snap.url,
                            step_idx,
                        )
                    } else {
                        0
                    };
                    if (det_hits > 0
                        || !branch_snap.signals.promo_snippets.is_empty()
                        || !branch_snap.signals.currency_amounts.is_empty())
                        && captured_evidence_urls.insert(canon_b)
                    {
                        report.evidence.push(EvidencePage {
                            url: branch_snap.url.clone(),
                            title: branch_snap.title.clone(),
                            reason: if det_hits > 0 {
                                "parallel_branch_check_resolved".to_string()
                            } else {
                                "parallel_branch_scout".to_string()
                            },
                            modality: "parallel_branch".to_string(),
                            has_target_data: if det_hits > 0 { 0.9 } else { 0.5 },
                            page_relevance: 2.5,
                            embeds_found: Vec::new(),
                            captured_apis: branch_apis,
                            signals: branch_snap.signals,
                            reconciliation: None,
                            text: truncate_chars(&branch_snap.view, 18_000),
                            media_mime_type: None,
                            media_base64: None,
                        });
                    }
                }
            }
        }

        let embeds_found: Vec<String> = snap
            .actions
            .iter()
            .filter(|a| matches!(a.kind, ActionKind::Iframe | ActionKind::Embed))
            .filter_map(|a| a.url.clone())
            .collect();

        // Save evidence whenever the page looks relevant, holds target data, or resolves an audit check.
        if (has_target >= 0.45 || relevance >= 2.2 || any_check_resolved_here)
            && captured_evidence_urls.insert(canon_snap_url.clone())
        {
            let mut full_text = if opts.harvest_full_scroll
                && snap.scroll_height > snap.viewport_height * 1.35
                && (has_target >= 0.55 || any_check_resolved_here)
            {
                let t_h = Instant::now();
                let harvested = session
                    .harvest_full_scroll_view(&opts.probe, opts.max_harvest_bands)
                    .await
                    .unwrap_or_else(|_| snap.view.clone());
                report.total_capture_ms += t_h.elapsed().as_secs_f64() * 1000.0;
                harvested
            } else {
                snap.view.clone()
            };
            if let Some(ref vmd) = step_visible_md {
                if vmd.len() > full_text.len() {
                    full_text = vmd.clone();
                }
            }

            let all_urls: Vec<String> = snap.actions.iter().filter_map(|a| a.url.clone()).collect();
            let page_signals = extract_deterministic_signals(&full_text, &all_urls);
            merge_signals(&mut report.aggregated_signals, &page_signals);

            report.evidence.push(EvidencePage {
                url: snap.url.clone(),
                title: snap.title.clone(),
                reason: if any_check_resolved_here {
                    "audit_check_resolved".to_string()
                } else if has_target >= opts.done_threshold {
                    "target_data_detected".to_string()
                } else {
                    "relevant_page".to_string()
                },
                modality: modality.clone(),
                has_target_data: has_target,
                page_relevance: relevance,
                embeds_found: embeds_found.clone(),
                captured_apis,
                signals: page_signals,
                reconciliation: step_reconciliation.clone(),
                text: truncate_chars(&full_text, 22_000),
                media_mime_type: (opts.extract.is_some() && frame_b64.is_some())
                    .then(|| "image/jpeg".to_string()),
                media_base64: if opts.extract.is_some() {
                    frame_b64
                } else {
                    None
                },
            });
        } else {
            merge_signals(&mut report.aggregated_signals, &snap.signals);
        }

        // Rank unvisited non-junk embeds/PDFs by `choice.probabilities` instead of DOM order.
        let best_unvisited_embed = snap
            .actions
            .iter()
            .filter(|a| {
                (matches!(a.kind, ActionKind::Iframe | ActionKind::Embed)
                    || (a.kind == ActionKind::Link
                        && a.url.as_deref().map(is_pdf_url).unwrap_or(false)))
                    && a.url
                        .as_deref()
                        .map(|u| {
                            let cu = canonicalize_visit_url(u);
                            !is_junk_embed_url(&cu)
                                && !visited_urls.contains(&cu)
                                && !visited_keys.contains(&format!("url:{cu}"))
                                && crate::security::validate_navigation_url_sync(
                                    &cu,
                                    opts.allow_private_network,
                                    false,
                                )
                                .is_ok()
                        })
                        .unwrap_or(false)
            })
            .max_by(|a, b| {
                let pa = choice_probs.get(&a.id).copied().unwrap_or(0.0);
                let pb = choice_probs.get(&b.id).copied().unwrap_or(0.0);
                pa.partial_cmp(&pb).unwrap_or(std::cmp::Ordering::Equal)
            });

        let selected_item = snap.actions.iter().find(|a| a.id == chosen);
        let mut chosen_label = selected_item.map(|a| a.label.clone());
        let chosen_url = selected_item.and_then(|a| a.url.clone());

        let all_checks_resolved =
            opts.checks.is_empty() || check_results.iter().all(|c| c.resolved);

        let chosen_is_embed_or_pdf = selected_item.is_some_and(|i| {
            matches!(i.kind, ActionKind::Iframe | ActionKind::Embed)
                || i.url.as_deref().is_some_and(is_pdf_url)
        });
        let fastpath_embed = (opts.follow_relevant_embeds
            && has_embed >= 0.88
            && confidence < 0.45
            && !chosen_is_embed_or_pdf
            && parse_fill_choice_id(&chosen).is_none())
        .then_some(best_unvisited_embed)
        .flatten();

        let mut executed = String::new();
        let mut done = false;
        let mut need_backtrack = false;

        if let Some(emb) = fastpath_embed {
            if let Some(ref emb_url) = emb.url {
                let resolved = resolve_action_url(&session, emb_url).await;
                visited_keys.insert(format!("url:{}", canonicalize_visit_url(&resolved)));
                match navigate_or_queue_pdf(
                    &session,
                    &resolved,
                    opts,
                    &mut visited_urls,
                    &mut pending_pdf_url,
                )
                .await
                {
                    NavOutcome::QueuedPdf { url, .. } => {
                        executed = format!("follow_pdf_fastpath:{url}");
                    }
                    NavOutcome::LoadedHtml => {
                        executed = format!("follow_embed_fastpath:{resolved}");
                    }
                    NavOutcome::Failed(_) => {
                        executed = format!("follow_embed_error:{resolved}");
                        need_backtrack = opts.enable_backtracking;
                    }
                }
            }
        } else if let Some((act_id, inp_key)) = parse_fill_choice_id(&chosen) {
            if let (Some(item), Some(val)) = (
                snap.actions.iter().find(|a| a.id == act_id),
                opts.form_inputs.get(inp_key),
            ) {
                chosen_label = Some(format!("{} := {:?}", item.label, val));
                visited_keys.insert(fill_visit_key(&snap.url, item, val));
                if let Some(ref sel) = item.selector_hint {
                    match session.fill_input(sel, val, true).await {
                        Ok(true) => {
                            executed = format!("fill:{sel}={val}");
                            if session.is_current_document_pdf() {
                                pending_pdf_url = Some(
                                    session
                                        .telemetry()
                                        .final_url
                                        .unwrap_or_else(|| snap.url.clone()),
                                );
                            }
                        }
                        Ok(false) => executed = format!("fill_miss:{sel}"),
                        Err(err) => executed = format!("fill_error:{err}"),
                    }
                } else {
                    executed = "no_input_selector".to_string();
                }
            } else if opts.enable_backtracking {
                need_backtrack = true;
            }
        } else if chosen == "z_done"
            || (has_target >= opts.done_threshold
                && has_embed < opts.embed_threshold
                && all_checks_resolved)
        {
            if let Some(emb) = (opts.follow_relevant_embeds && has_embed >= opts.embed_threshold)
                .then_some(best_unvisited_embed)
                .flatten()
            {
                if let Some(ref emb_url) = emb.url {
                    let resolved = resolve_action_url(&session, emb_url).await;
                    visited_keys.insert(format!("url:{}", canonicalize_visit_url(&resolved)));
                    match navigate_or_queue_pdf(
                        &session,
                        &resolved,
                        opts,
                        &mut visited_urls,
                        &mut pending_pdf_url,
                    )
                    .await
                    {
                        NavOutcome::QueuedPdf { url, .. } => {
                            executed = format!("follow_pdf:{url}");
                        }
                        NavOutcome::LoadedHtml => {
                            executed = format!("follow_embed:{resolved}");
                        }
                        NavOutcome::Failed(_) => {
                            executed = format!("follow_embed_error:{resolved}");
                            need_backtrack = true;
                        }
                    }
                }
            } else if !all_checks_resolved && opts.enable_backtracking {
                need_backtrack = true;
            } else {
                executed = "done_found".to_string();
                report.status = InvestigationStatus::Found;
                done = true;
            }
        } else if chosen == "z_stop"
            || (step_idx > 1 && relevance < 0.85 && has_target < 0.15 && has_embed < 0.35)
        {
            if opts.enable_backtracking {
                need_backtrack = true;
            } else {
                executed = "stop".to_string();
                report.status = if !report.evidence.is_empty() {
                    InvestigationStatus::Partial
                } else {
                    InvestigationStatus::NotFound
                };
                done = true;
            }
        } else if chosen == "z_scroll" {
            match session.scroll_next(0.85).await {
                Ok(true) => executed = "scrolled".to_string(),
                Ok(false) => {
                    if opts.enable_backtracking {
                        need_backtrack = true;
                    } else {
                        executed = "scroll_at_bottom".to_string();
                        report.status = if !report.evidence.is_empty() {
                            InvestigationStatus::Partial
                        } else {
                            InvestigationStatus::NotFound
                        };
                        done = true;
                    }
                }
                Err(err) => executed = format!("scroll_error:{err}"),
            }
        } else if let Some(item) = selected_item {
            visited_keys.insert(action_visit_key(&snap.url, item));
            if item.requires_confirmation {
                executed = "blocked_requires_confirmation".to_string();
                report.status = InvestigationStatus::BlockedConfirm;
                done = true;
            } else if matches!(
                item.kind,
                ActionKind::Iframe | ActionKind::Embed | ActionKind::Link
            ) {
                if let Some(ref raw_url) = item.url {
                    let resolved = resolve_action_url(&session, raw_url).await;
                    match navigate_or_queue_pdf(
                        &session,
                        &resolved,
                        opts,
                        &mut visited_urls,
                        &mut pending_pdf_url,
                    )
                    .await
                    {
                        NavOutcome::QueuedPdf { url, via_mime } => {
                            executed = if via_mime {
                                format!("goto_pdf_mime:{url}")
                            } else {
                                format!("goto_pdf:{url}")
                            };
                        }
                        NavOutcome::LoadedHtml => executed = format!("goto:{resolved}"),
                        NavOutcome::Failed(err) => {
                            executed = format!("goto_error:{err}");
                            if opts.enable_backtracking {
                                need_backtrack = true;
                            }
                        }
                    }
                } else {
                    executed = "no_url".to_string();
                }
            } else if item.kind == ActionKind::SelectOption {
                if let (Some(ref sel), Some(ref val)) = (&item.selector_hint, &item.select_value) {
                    match session.select_option(sel, val).await {
                        Ok(true) => executed = format!("select:{sel}={val}"),
                        Ok(false) => executed = format!("select_miss:{sel}"),
                        Err(err) => executed = format!("select_error:{err}"),
                    }
                } else {
                    executed = "no_select_target".to_string();
                }
            } else if let Some(ref sel) = item.selector_hint {
                match session.click_selector_capture_popup(sel).await {
                    Ok((true, popup_url)) => {
                        executed = format!("click:{sel}");
                        if item.kind == ActionKind::Disclosure {
                            if let Some(ref ptxt) = item.hidden_panel_text {
                                if !ptxt.is_empty() {
                                    let sig = extract_deterministic_signals(ptxt, &[]);
                                    merge_signals(&mut report.aggregated_signals, &sig);
                                    report.evidence.push(EvidencePage {
                                        url: snap.url.clone(),
                                        title: format!("{} [{}]", snap.title, item.label),
                                        reason: "disclosure_expanded".to_string(),
                                        modality: "text".to_string(),
                                        has_target_data: has_target,
                                        page_relevance: relevance,
                                        embeds_found: Vec::new(),
                                        captured_apis: Vec::new(),
                                        signals: sig,
                                        reconciliation: None,
                                        text: ptxt.clone(),
                                        media_mime_type: None,
                                        media_base64: None,
                                    });
                                }
                            }
                        }
                        if let Some(pop) = popup_url {
                            let canon_pop = canonicalize_visit_url(&pop);
                            if !canon_pop.is_empty() && !visited_urls.contains(&canon_pop) {
                                match navigate_or_queue_pdf(
                                    &session,
                                    &pop,
                                    opts,
                                    &mut visited_urls,
                                    &mut pending_pdf_url,
                                )
                                .await
                                {
                                    NavOutcome::QueuedPdf { url, via_mime } => {
                                        executed = if via_mime {
                                            format!("click_popup_pdf_mime:{url}")
                                        } else {
                                            format!("click_popup_pdf:{url}")
                                        };
                                    }
                                    NavOutcome::LoadedHtml => {
                                        executed = format!("click_popup:{pop}");
                                    }
                                    NavOutcome::Failed(_) => {}
                                }
                            }
                        }
                    }
                    Ok((false, _)) => executed = format!("click_miss:{sel}"),
                    Err(err) => executed = format!("click_error:{err}"),
                }
            } else {
                executed = "no_selector".to_string();
            }
        } else if opts.enable_backtracking {
            need_backtrack = true;
        } else {
            executed = "unknown_action".to_string();
            report.status = if !report.evidence.is_empty() {
                InvestigationStatus::Partial
            } else {
                InvestigationStatus::NotFound
            };
            done = true;
        }

        if need_backtrack {
            if let Some(bt_tag) = try_backtrack_frontier(
                &session,
                &mut frontier,
                &mut visited_urls,
                &mut pending_pdf_url,
                opts,
                &mut report.backtracks_used,
            )
            .await
            {
                executed = bt_tag;
            } else {
                executed = "stop_frontier_exhausted".to_string();
                report.status = infer_terminal_status(
                    opts,
                    &check_results,
                    &report.evidence,
                    InvestigationStatus::NotFound,
                );
                done = true;
            }
        }

        let did_final_mutation = step_idx == max_steps
            && !done
            && pending_pdf_url.is_none()
            && (executed.starts_with("click:")
                || executed.starts_with("select:")
                || executed.starts_with("fill:")
                || executed.starts_with("goto:")
                || executed.starts_with("follow_embed")
                || executed.starts_with("click_popup:")
                || executed.starts_with("backtrack:")
                || executed == "scrolled");

        report.trace.push(StepDecisionRecord {
            step: step_idx,
            url: snap.url,
            modality,
            capture_ms: step_capture_ms,
            api_ms: timed.latency_ms,
            input_tokens: u.total_input_tokens,
            cost_usd: step_cost,
            has_target_data: has_target,
            has_relevant_embed: has_embed,
            has_blocking_overlay: has_overlay,
            page_relevance: relevance,
            chosen_action: chosen,
            chosen_confidence: confidence,
            chosen_label,
            target_url: chosen_url,
            executed: executed.clone(),
        });

        // Final-step zero-API DOM & XHR harvest so mutations on `step_idx == max_steps` aren't lost.
        if did_final_mutation {
            if let Ok(post_snap) = session.probe_actions(&opts.probe).await {
                report.total_capture_ms += post_snap.probe_ms;
                report.final_url = post_snap.url.clone();
                let (post_apis, post_structured) = tokio::join!(
                    async {
                        if opts.capture_xhr_json {
                            session
                                .take_captured_responses()
                                .await
                                .map(filter_captured_apis)
                                .unwrap_or_default()
                        } else {
                            Vec::new()
                        }
                    },
                    async {
                        if opts.reconcile_embedded_json {
                            session.extract_structured().await.ok()
                        } else {
                            None
                        }
                    }
                );
                let post_reconciliation = if opts.reconcile_embedded_json {
                    let s_ref = post_structured.unwrap_or_default();
                    let xhr_pairs: Vec<(String, String)> = post_apis
                        .iter()
                        .map(|a| (a.url.clone(), a.snippet.clone()))
                        .collect();
                    if !s_ref.is_empty() || !xhr_pairs.is_empty() {
                        let rec = crate::structured::reconcile_embedded_with_visible(
                            &s_ref,
                            &xhr_pairs,
                            &post_snap.text_evidence,
                            Some(&effective_goal),
                            20,
                        );
                        (!rec.is_empty()).then_some(rec)
                    } else {
                        None
                    }
                } else {
                    None
                };
                let all_urls: Vec<String> = post_snap
                    .actions
                    .iter()
                    .filter_map(|a| a.url.clone())
                    .collect();
                let post_sig = extract_deterministic_signals(&post_snap.view, &all_urls);
                merge_signals(&mut report.aggregated_signals, &post_sig);

                let canon_post = canonicalize_visit_url(&post_snap.url);
                let is_inpage_mutation = executed.starts_with("click:")
                    || executed.starts_with("select:")
                    || executed.starts_with("fill:")
                    || executed == "scrolled";
                if !post_snap.view.is_empty()
                    && (captured_evidence_urls.insert(canon_post)
                        || is_inpage_mutation
                        || !post_apis.is_empty())
                {
                    report.evidence.push(EvidencePage {
                        url: post_snap.url,
                        title: post_snap.title,
                        reason: "final_step_harvest".to_string(),
                        modality: "text".to_string(),
                        has_target_data: has_target,
                        page_relevance: relevance,
                        embeds_found: Vec::new(),
                        captured_apis: post_apis,
                        signals: post_sig,
                        reconciliation: post_reconciliation,
                        text: truncate_chars(&post_snap.view, 22_000),
                        media_mime_type: None,
                        media_base64: None,
                    });
                }
            }
        }

        if done {
            break;
        }
    }

    let _ = session.close().await;

    if report.status == InvestigationStatus::MaxSteps {
        report.status = infer_terminal_status(
            opts,
            &check_results,
            &report.evidence,
            InvestigationStatus::MaxSteps,
        );
    }

    if let Some(ref extract_spec) = opts.extract {
        if !report.evidence.is_empty() {
            match backend
                .extract_structured(extract_spec, &effective_goal, &report.evidence)
                .await
            {
                Ok(ext) => {
                    report.total_api_ms += ext.latency_ms;
                    report.total_cost_usd += ext.cost_usd;
                    report.extraction = Some(ext);
                }
                Err(err) => {
                    if report.error.is_none() {
                        report.error = Some(format!("extraction warning: {err:#}"));
                    }
                }
            }
        }
    }

    report.check_results = check_results;
    report.needs_llm_extraction =
        report.extraction.is_none() && (saw_low_confidence || !report.evidence.is_empty());
    report.total_wall_ms = wall_start.elapsed().as_secs_f64() * 1000.0;
    report
}

/// Compact cross-step evidence memory injected on `step_idx > 1` so the decision model knows what
/// was already captured on prior pages and which audit checks remain open.
pub(crate) fn build_evidence_memory_block(
    evidence: &[EvidencePage],
    check_results: &[AuditCheckResult],
    signals: &ExtractedSignals,
) -> String {
    if evidence.is_empty() && check_results.iter().all(|c| !c.resolved) {
        return String::new();
    }
    let mut out = String::from("# evidence_collected_so_far:\n");
    for ev in evidence.iter().rev().take(4).rev() {
        out.push_str(&format!(
            "- page: {} (reason={}, target={:.2})\n",
            truncate_chars(&ev.url, 90),
            ev.reason,
            ev.has_target_data
        ));
    }
    let resolved_ids: Vec<&str> = check_results
        .iter()
        .filter(|c| c.resolved)
        .map(|c| c.id.as_str())
        .collect();
    let open_ids: Vec<&str> = check_results
        .iter()
        .filter(|c| !c.resolved)
        .map(|c| c.id.as_str())
        .collect();
    if !resolved_ids.is_empty() {
        out.push_str(&format!("- checks_resolved: {}\n", resolved_ids.join(", ")));
    }
    if !open_ids.is_empty() {
        out.push_str(&format!("- checks_still_open: {}\n", open_ids.join(", ")));
    }
    if !signals.promo_snippets.is_empty() {
        let top: Vec<&str> = signals
            .promo_snippets
            .iter()
            .take(3)
            .map(String::as_str)
            .collect();
        out.push_str(&format!("- promos_seen: {}\n", top.join(" | ")));
    }
    if !signals.currency_amounts.is_empty() {
        let top: Vec<&str> = signals
            .currency_amounts
            .iter()
            .take(5)
            .map(String::as_str)
            .collect();
        out.push_str(&format!("- amounts_seen: {}\n", top.join(", ")));
    }
    out
}

/// Result of asking a [`DecisionBackend`] whether an HTTP-first static HTML response is sufficient
/// or should escalate to a full headless browser.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EscalationDecision {
    pub escalate: bool,
    pub confidence: f64,
    pub static_prob: f64,
    pub escalate_prob: f64,
    pub latency_ms: f64,
    pub input_tokens: u64,
    pub cost_usd: f64,
    pub reason: String,
}

/// Build a compact (~300-500 token) inspection summary of a static HTTP-first HTML document for
/// decision-model browser-escalation classification.
pub fn build_http_escalation_context(
    url: &str,
    html: &str,
    visible_text: &str,
    structured: &crate::structured::StructuredPageData,
    goal: Option<&str>,
) -> String {
    let lower = html.to_ascii_lowercase();
    let script_count = lower.matches("<script").count();
    let iframe_count = lower.matches("<iframe").count();
    let mut dynamic_hints: Vec<&str> = Vec::new();
    for (needle, label) in [
        ("settimeout", "setTimeout"),
        ("sightmap", "sightmap_embed"),
        ("rentcafe", "rentcafe_widget"),
        ("__next_data__", "next_hydration"),
        ("__next_f", "next_rsc"),
        ("__nuxt__", "nuxt_hydration"),
        ("data-reactroot", "react_root"),
        ("modal", "modal_markup"),
        ("popup", "popup_markup"),
        ("popover", "popover_markup"),
        ("loading...", "loading_placeholder"),
        ("enable javascript", "js_required_msg"),
    ] {
        if lower.contains(needle) {
            dynamic_hints.push(label);
        }
    }
    let rec =
        crate::structured::reconcile_embedded_with_visible(structured, &[], visible_text, goal, 10);
    let mut ctx = format!(
        "URL: {url}\nHTML bytes: {}\nVisible text chars: {}\nScripts: {script_count}, Iframes: {iframe_count}\nDynamic hints: {}\n",
        html.len(),
        visible_text.chars().count(),
        if dynamic_hints.is_empty() {
            "none".to_string()
        } else {
            dynamic_hints.join(", ")
        }
    );
    if let Some(g) = goal {
        if !g.trim().is_empty() {
            ctx.push_str(&format!("Goal: {}\n", g.trim()));
        }
    }
    ctx.push_str("\n# static_visible_text_preview:\n");
    ctx.push_str(&truncate_chars(visible_text, 1000));
    ctx.push('\n');
    let rec_block = rec.to_prompt_block(700);
    if !rec_block.is_empty() {
        ctx.push('\n');
        ctx.push_str(&rec_block);
    }
    ctx
}

/// Ask a [`DecisionBackend`] whether an HTTP-first static HTML fetch is sufficient or should
/// escalate to a real headless browser (e.g., client-rendered pricing/inventory, delayed promo
/// popovers, or hydration-only data not yet rendered in static HTML).
pub async fn decide_browser_escalation<B: DecisionBackend + ?Sized>(
    backend: &B,
    url: &str,
    html: &str,
    visible_text: &str,
    structured: &crate::structured::StructuredPageData,
    goal: Option<&str>,
    escalate_threshold: f64,
) -> Result<EscalationDecision> {
    let ctx = build_http_escalation_context(url, html, visible_text, structured, goal);
    let prompt = match goal.map(str::trim).filter(|g| !g.is_empty()) {
        Some(g) => format!(
            "Goal: {g}. Is the static HTTP HTML already sufficient, or should we escalate to a real browser to render JS, delayed popovers, or dynamic widgets?"
        ),
        None => "Is this static HTTP HTML already complete and human-readable, or should we escalate to a real browser to render JS, delayed popovers, or dynamic widgets?".to_string(),
    };
    let mut criteria = BTreeMap::new();
    criteria.insert(
        "static_sufficient".to_string(),
        "The static HTTP HTML already contains complete, human-readable content for the goal without needing JS execution or delayed overlays.".to_string(),
    );
    criteria.insert(
        "escalate_browser".to_string(),
        "Escalate to a real browser because key data requires JS rendering, interactive/iframe widgets, or delayed popovers/hydration.".to_string(),
    );
    let mut questions = BTreeMap::new();
    questions.insert(
        "needs_browser".to_string(),
        DecisionQuestion::Choice {
            instructions: prompt,
            criteria,
        },
    );
    let timed = backend.decide(DecisionInput::Text(ctx), questions).await?;
    let ans = timed.response.answers.get("needs_browser");
    let (static_prob, escalate_prob) = match ans {
        Some(DecisionAnswer::Choice {
            choice,
            probabilities,
            ..
        }) => {
            let sp = probabilities.get("static_sufficient").copied().unwrap_or(
                if choice == "static_sufficient" {
                    1.0
                } else {
                    0.0
                },
            );
            let ep = probabilities.get("escalate_browser").copied().unwrap_or(
                if choice == "escalate_browser" {
                    1.0
                } else {
                    0.0
                },
            );
            (sp, ep)
        }
        _ => (0.5, 0.5),
    };
    let escalate = escalate_prob >= escalate_threshold.clamp(0.1, 0.99);
    let confidence = if escalate { escalate_prob } else { static_prob };
    let cost_usd = backend.estimate_cost_usd(&timed.response.usage);
    let reason = if escalate {
        format!("decision_model_escalate (p={escalate_prob:.2})")
    } else {
        format!("decision_model_static_ok (p={static_prob:.2})")
    };
    Ok(EscalationDecision {
        escalate,
        confidence,
        static_prob,
        escalate_prob,
        latency_ms: timed.latency_ms,
        input_tokens: timed.response.usage.total_input_tokens,
        cost_usd,
        reason,
    })
}

/// Run many investigations concurrently over a single shared [`AnthoEngine`] worker/context pool
/// and shared [`DecisionBackend`] (such as [`GeminiDecisionClient`] or `Arc<dyn DecisionBackend>`),
/// invoking `on_report` immediately as each target finishes (ideal for crash-safe streaming JSONL
/// output) while returning reports in input order.
pub async fn investigate_batch_with_sink<B, F>(
    engine: &Arc<AnthoEngine>,
    backend: &B,
    targets: Vec<(String, String)>,
    concurrency: usize,
    opts: InvestigationOptions,
    mut on_report: F,
) -> Vec<InvestigationReport>
where
    B: DecisionBackend + Clone + 'static,
    F: FnMut(&InvestigationReport) + Send,
{
    let total = targets.len();
    if total == 0 {
        return Vec::new();
    }
    let sem = Arc::new(Semaphore::new(concurrency.max(1)));
    let (tx, mut rx) = mpsc::unbounded_channel::<(usize, InvestigationReport)>();

    for (idx, (url, goal)) in targets.into_iter().enumerate() {
        let eng = Arc::clone(engine);
        let b = backend.clone();
        let opt = opts.clone();
        let permit_sem = sem.clone();
        let tx_clone = tx.clone();
        tokio::spawn(async move {
            let _permit = permit_sem.acquire_owned().await.ok();
            let rep = investigate_url(&eng, &b, &url, &goal, &opt).await;
            let _ = tx_clone.send((idx, rep));
        });
    }
    drop(tx);

    let mut indexed: Vec<(usize, InvestigationReport)> = Vec::with_capacity(total);
    while let Some((idx, rep)) = rx.recv().await {
        on_report(&rep);
        indexed.push((idx, rep));
    }
    indexed.sort_by_key(|(idx, _)| *idx);
    indexed.into_iter().map(|(_, rep)| rep).collect()
}

/// Run many investigations concurrently over a single shared [`AnthoEngine`] worker/context pool
/// and shared [`DecisionBackend`].
pub async fn investigate_batch<B>(
    engine: &Arc<AnthoEngine>,
    backend: &B,
    targets: Vec<(String, String)>,
    concurrency: usize,
    opts: InvestigationOptions,
) -> Vec<InvestigationReport>
where
    B: DecisionBackend + Clone + 'static,
{
    investigate_batch_with_sink(engine, backend, targets, concurrency, opts, |_| {}).await
}

/// Load `(start_url, goal)` keys (plus canonicalized URL variants) from an existing `.jsonl`
/// audit output file, skipping malformed trailing lines or entries whose `status == "error"`
/// so quota-interrupted or crashed batch runs can resume cleanly without losing failed retries.
pub fn load_completed_jsonl_keys(path: &Path) -> Result<HashSet<(String, String)>> {
    if !path.exists() {
        return Ok(HashSet::new());
    }
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed reading JSONL resume file {}", path.display()))?;
    Ok(parse_completed_jsonl_str(&content))
}

fn parse_completed_jsonl_str(content: &str) -> HashSet<(String, String)> {
    let mut done = HashSet::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let status = val
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("error");
        if status == "error" {
            continue;
        }
        let Some(start_url) = val.get("start_url").and_then(|v| v.as_str()) else {
            continue;
        };
        let goal = val
            .get("goal")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        done.insert((start_url.to_string(), goal.clone()));
        done.insert((canonicalize_visit_url(start_url), goal));
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action_probe::ActionItem;

    #[test]
    fn parses_decision_2_full_range_response() {
        let raw = r#"{
            "answers": {
                "has_target_data": {"type": "noul", "noul": 0.997, "confidence": 0.997},
                "has_relevant_embed": {"type": "noul", "noul": 0.004, "confidence": 0.996},
                "next_action": {
                    "type": "choice",
                    "choice": "a_001",
                    "probabilities": {"a_001": 0.91, "z_done": 0.09},
                    "confidence": 0.91
                },
                "page_relevance": {
                    "type": "score",
                    "score": 2.4,
                    "legend": {"0": "None", "1": "Weak", "2": "Lead", "3": "Hit"},
                    "probabilities": {"0": 0.0, "1": 0.05, "2": 0.50, "3": 0.45},
                    "confidence": 0.85
                }
            },
            "usage": {
                "total_input_tokens": 920,
                "input_tokens_by_modality": [{"modality": "text", "tokens": 920}],
                "total_output_tokens": 0,
                "total_tokens": 920
            }
        }"#;
        let parsed: DecisionResponse = serde_json::from_str(raw).unwrap();
        assert_eq!(parsed.usage.total_input_tokens, 920);
        assert_eq!(parsed.usage.total_output_tokens, 0);
        match &parsed.answers["next_action"] {
            DecisionAnswer::Choice { choice, .. } => assert_eq!(choice, "a_001"),
            other => panic!("expected choice, got {other:?}"),
        }
    }

    #[test]
    fn serializes_multimodal_decision_blocks_and_checks() {
        let input = DecisionInput::Blocks(vec![
            DecisionContentBlock::Text {
                text: "Hello\n".into(),
            },
            DecisionContentBlock::Image {
                data: "YWJj".into(),
                mime_type: "image/jpeg".into(),
                resolution: Some("low".into()),
            },
            DecisionContentBlock::Document {
                data: "cGRm".into(),
                mime_type: "application/pdf".into(),
                resolution: Some("low".into()),
            },
        ]);
        let v = serde_json::to_value(&input).unwrap();
        assert!(v.is_array());
        assert_eq!(v[1]["type"], "image");
        assert_eq!(v[1]["resolution"], "low");
        assert_eq!(v[2]["type"], "document");
        assert_eq!(v[2]["mime_type"], "application/pdf");

        let chk = AuditCheck::yes_no("free_tier", "Is a free tier disclosed?");
        let pos = DecisionAnswer::Noul {
            noul: 0.92,
            confidence: 0.92,
        };
        let neg = DecisionAnswer::Noul {
            noul: 0.02,
            confidence: 0.98,
        };
        assert!(evaluate_check_resolution(&chk, &pos).0);
        assert!(!evaluate_check_resolution(&chk, &neg).0);
    }

    fn make_test_action(id: &str, kind: ActionKind, tag: &str, label: &str) -> ActionItem {
        ActionItem {
            id: id.into(),
            kind,
            tag: tag.into(),
            label: label.into(),
            url: None,
            selector_hint: None,
            select_value: None,
            requires_confirmation: false,
            disclosure_kind: None,
            hidden_panel_chars: None,
            hidden_panel_items: None,
            hidden_panel_text: None,
        }
    }

    #[test]
    fn compact_questions_include_select_options_pdfs_form_inputs_checks_and_omit_confirm() {
        let snap = ActionSnapshot {
            url: "https://example.com/".into(),
            title: "Test".into(),
            content_type: "text/html".into(),
            scroll_y: 0.0,
            scroll_height: 1080.0,
            viewport_height: 1080.0,
            uses_inner_scroller: false,
            at_bottom: true,
            visible_text_chars: 300,
            unlabeled_promo_images: 0,
            canvas_count: 0,
            stripped_invisible_chars: 0,
            redacted_hidden_elements: 0,
            truncated_view: false,
            probe_ms: 12.0,
            view: "@a_001 [IFR] Pricing (https://canva.com/x)\n@a_002 [BTN] [CONFIRM] Pay Now\n@a_003 [OPT] Billing -> Annual\n@a_004 [LNK] [PDF] Pricing PDF (https://example.com/pricing.pdf)\n@a_005 [INP:search] Search docs".into(),
            actions: vec![
                ActionItem {
                    url: Some("https://canva.com/x".into()),
                    selector_hint: Some("iframe".into()),
                    ..make_test_action("a_001", ActionKind::Iframe, "IFRAME", "Pricing")
                },
                ActionItem {
                    selector_hint: Some("#pay".into()),
                    requires_confirmation: true,
                    ..make_test_action("a_002", ActionKind::Button, "BUTTON", "Pay Now")
                },
                ActionItem {
                    selector_hint: Some("#billing".into()),
                    select_value: Some("annual".into()),
                    ..make_test_action("a_003", ActionKind::SelectOption, "OPTION", "Billing -> Annual")
                },
                ActionItem {
                    url: Some("https://example.com/pricing.pdf".into()),
                    selector_hint: Some("a.pdf".into()),
                    ..make_test_action("a_004", ActionKind::Link, "A", "Pricing PDF")
                },
                ActionItem {
                    selector_hint: Some("input#search".into()),
                    ..make_test_action("a_005", ActionKind::Input, "INPUT", "Search docs")
                },
            ],
            text_evidence: String::new(),
            signals: ExtractedSignals::default(),
        };
        let chk = AuditCheck::yes_no("has_sla", "Is an uptime SLA percentage shown?");
        let mut inputs = BTreeMap::new();
        inputs.insert("query".to_string(), "rate limits".to_string());
        let qs = build_step_questions_full(
            "find pricing and rate limits",
            &snap,
            &HashSet::new(),
            &[&chk],
            &inputs,
        );
        assert!(qs.contains_key("chk__has_sla"));
        assert!(qs.contains_key("has_blocking_overlay"));
        match &qs["next_action"] {
            DecisionQuestion::Choice { criteria, .. } => {
                assert_eq!(criteria.get("a_001").map(String::as_str), Some("embed"));
                assert!(!criteria.contains_key("a_002"));
                assert_eq!(
                    criteria.get("a_003").map(String::as_str),
                    Some("select_option")
                );
                assert_eq!(criteria.get("a_004").map(String::as_str), Some("pdf"));
                assert!(criteria.contains_key("f__a_005__query"));
                assert_eq!(
                    parse_fill_choice_id("f__a_005__query"),
                    Some(("a_005", "query"))
                );
            }
            other => panic!("expected choice, got {other:?}"),
        }
    }

    #[test]
    fn frontier_blocks_private_ssrf_urls_dedups_canonical_urls_and_parses_429_limits() {
        let mut frontier = Vec::new();
        let mut visited = HashSet::new();
        push_or_boost_frontier(
            &mut frontier,
            &visited,
            "https://example.com/faq?utm_source=ads#top".into(),
            "FAQ".into(),
            0.22,
            false,
        );
        // Duplicate canonical URL with higher score boosts existing entry rather than duplicating
        push_or_boost_frontier(
            &mut frontier,
            &visited,
            "https://example.com/faq".into(),
            "FAQ 2".into(),
            0.35,
            false,
        );
        push_or_boost_frontier(
            &mut frontier,
            &visited,
            "https://example.com/fees.pdf".into(),
            "Fees PDF".into(),
            0.61,
            false,
        );
        // SSRF private/metadata & junk chat links are rejected before entering frontier!
        push_or_boost_frontier(
            &mut frontier,
            &visited,
            "http://169.254.169.254/latest/meta-data/".into(),
            "IMDS".into(),
            0.99,
            false,
        );
        push_or_boost_frontier(
            &mut frontier,
            &visited,
            "http://127.0.0.1:9876/".into(),
            "Local Daemon".into(),
            0.99,
            false,
        );
        push_or_boost_frontier(
            &mut frontier,
            &visited,
            "https://webchat.omni.cafe/app".into(),
            "Chat".into(),
            0.95,
            false,
        );
        assert_eq!(frontier.len(), 2);
        let best = pop_best_frontier(&mut frontier, &visited, 0.08).unwrap();
        assert_eq!(best.url, "https://example.com/fees.pdf");
        assert!(is_pdf_url(&best.url));
        visited.insert("https://example.com/faq".into());
        assert!(pop_best_frontier(&mut frontier, &visited, 0.08).is_none());

        let msg = "Rate limit exceeded for model gemini-decision-2 (limit: 50000 input tokens per minute on Free Tier). Please retry in 13.4s";
        assert_eq!(parse_tpm_limit_from_429(msg), Some(50_000));
        let err = anyhow::anyhow!("HTTP 429: {msg}");
        assert!(is_rate_limited(&err));
        assert_eq!(parse_retry_after_secs(&err), Some(15));
    }

    #[test]
    fn resolves_effective_goal_from_explicit_text_or_audit_checks() {
        let checks = vec![
            AuditCheck::yes_no("pricing", "Is pricing shown?"),
            AuditCheck::yes_no("sla", "Is an SLA shown?"),
        ];
        assert_eq!(
            resolve_effective_goal("  find fees  ", &checks),
            "find fees"
        );
        assert_eq!(
            resolve_effective_goal("", &checks),
            "Verify audit checks: pricing, sla"
        );
        assert_eq!(
            resolve_effective_goal("   ", &[]),
            "Find key page information"
        );
    }

    #[test]
    fn jsonl_resume_skips_completed_and_retries_errored_or_truncated_lines() {
        let sample = concat!(
            r#"{"start_url":"https://a.example.com","goal":"pricing","status":"found"}"#,
            "\n",
            r#"{"start_url":"https://b.example.com/","goal":"pricing","status":"error","error":"HTTP 429"}"#,
            "\n",
            r#"{"start_url":"https://c.example.com/docs","goal":"sla","status":"partial"}"#,
            "\n",
            r#"{"start_url":"https://truncated.example.com""#,
        );
        let done = parse_completed_jsonl_str(sample);
        assert!(done.contains(&("https://a.example.com".into(), "pricing".into())));
        assert!(done.contains(&("https://a.example.com/".into(), "pricing".into())));
        assert!(!done.contains(&("https://b.example.com/".into(), "pricing".into())));
        assert!(done.contains(&("https://c.example.com/docs".into(), "sla".into())));
    }

    #[tokio::test]
    async fn rate_limit_governor_learns_tpm_ceiling_and_allows_requests() {
        let gov = RateLimitGovernor::new(Some(200), None);
        gov.learn_from_429("limit: 50000 input tokens per minute")
            .await;
        gov.acquire(1_500).await;
        gov.record_extra_tokens(1_500, 2_100).await;
    }

    struct MockDecisionBackend {
        model: String,
    }

    impl DecisionBackend for MockDecisionBackend {
        fn provider_name(&self) -> &str {
            "mock-local"
        }

        fn model_name(&self) -> &str {
            &self.model
        }

        fn capabilities(&self) -> DecisionCapabilities {
            DecisionCapabilities {
                supports_images: false,
                supports_pdfs: false,
                supports_extraction: false,
                max_choice_options: 4,
            }
        }

        fn decide<'a>(
            &'a self,
            _input: DecisionInput,
            _questions: BTreeMap<String, DecisionQuestion>,
        ) -> DecisionFuture<'a, TimedDecisionResponse> {
            Box::pin(async move {
                let mut answers = BTreeMap::new();
                answers.insert(
                    "has_target_data".to_string(),
                    DecisionAnswer::Noul {
                        noul: 0.95,
                        confidence: 0.95,
                    },
                );
                Ok(TimedDecisionResponse {
                    response: DecisionResponse {
                        answers,
                        usage: DecisionUsage {
                            total_input_tokens: 500,
                            total_output_tokens: 0,
                            total_tokens: 500,
                            input_tokens_by_modality: Vec::new(),
                        },
                    },
                    latency_ms: 4.2,
                })
            })
        }

        fn estimate_cost_usd(&self, usage: &DecisionUsage) -> f64 {
            (usage.total_input_tokens as f64) * 0.02 / 1_000_000.0
        }
    }

    #[tokio::test]
    async fn custom_decision_backend_supports_dynamic_dispatch_capabilities_and_limits() {
        let backend: Arc<dyn DecisionBackend> = Arc::new(MockDecisionBackend {
            model: "local-router-v1".into(),
        });
        assert_eq!(backend.provider_name(), "mock-local");
        assert_eq!(backend.model_name(), "local-router-v1");
        let caps = backend.capabilities();
        assert!(!caps.supports_images);
        assert!(!caps.supports_pdfs);
        assert_eq!(caps.max_choice_options, 4);

        let snap = ActionSnapshot {
            url: "https://example.com/".into(),
            title: "Test".into(),
            content_type: "text/html".into(),
            scroll_y: 0.0,
            scroll_height: 1080.0,
            viewport_height: 1080.0,
            uses_inner_scroller: false,
            at_bottom: true,
            visible_text_chars: 100,
            unlabeled_promo_images: 0,
            canvas_count: 0,
            stripped_invisible_chars: 0,
            redacted_hidden_elements: 0,
            truncated_view: false,
            probe_ms: 5.0,
            view: String::new(),
            actions: (1..=10)
                .map(|idx| {
                    make_test_action(
                        &format!("a_{idx:03}"),
                        ActionKind::Button,
                        "BUTTON",
                        &format!("Btn {idx}"),
                    )
                })
                .collect(),
            text_evidence: String::new(),
            signals: ExtractedSignals::default(),
        };
        let qs = build_step_questions_with_limit(
            "find pricing",
            &snap,
            &HashSet::new(),
            &[],
            &BTreeMap::new(),
            caps.max_choice_options,
        );
        match &qs["next_action"] {
            DecisionQuestion::Choice { criteria, .. } => assert_eq!(criteria.len(), 4),
            other => panic!("expected choice, got {other:?}"),
        }

        let timed = backend
            .decide(DecisionInput::Text("hello".into()), qs)
            .await
            .unwrap();
        assert!((backend.estimate_cost_usd(&timed.response.usage) - 0.00001).abs() < 1e-12);

        let ext_err = backend
            .extract_structured(
                &ExtractionSpec {
                    prompt: "extract".into(),
                    response_schema: None,
                    model: String::new(),
                },
                "goal",
                &[],
            )
            .await
            .unwrap_err();
        assert!(ext_err.to_string().contains("mock-local"));

        let bad_prov = build_backend_from_env(Some("unknown-provider"), None, None, None);
        assert!(bad_prov.is_err());
    }

    #[test]
    fn hybrid_deterministic_check_resolver_resolves_signals_and_leaves_ambiguous_open() {
        let checks = vec![
            AuditCheck::yes_no(
                "promo",
                "Does the page offer a move-in special or concession?",
            ),
            AuditCheck::yes_no("pet_fee", "Is a pet fee or pet rent disclosed?"),
            AuditCheck::yes_no("rooftop", "Does the building have a rooftop dog park?"),
        ];
        let mut results: Vec<AuditCheckResult> = checks
            .iter()
            .map(|c| AuditCheckResult {
                id: c.id.clone(),
                resolved: false,
                answer: None,
                source_url: None,
                step: None,
            })
            .collect();
        let mut scores = vec![0.0; checks.len()];
        let signals = ExtractedSignals {
            currency_amounts: vec!["$350".to_string(), "$35/mo".to_string()],
            percentages: vec![],
            promo_snippets: vec!["1 Month Free Move-In Special".to_string()],
            pdf_urls: vec![],
        };
        let resolved = try_resolve_checks_deterministically(
            &checks,
            &mut results,
            &mut scores,
            &signals,
            "Limited time: 1 Month Free Move-In Special! Pet Fee $350 and Pet Rent $35/mo.",
            &[],
            "https://example.com/specials",
            1,
        );
        assert_eq!(resolved, 2);
        assert!(results[0].resolved);
        assert!(results[1].resolved);
        assert!(!results[2].resolved);
    }
}
