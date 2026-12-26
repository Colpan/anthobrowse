use crate::action_probe::{
    truncate_chars, ActionItem, ActionKind, ActionProbeOptions, ActionSnapshot,
};
use crate::engine::AnthoEngine;
use crate::session::{DynamicLoadOptions, SessionOptions};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

pub const DEFAULT_DECISION_MODEL: &str = "gemini-decision-2";
pub const DEFAULT_DECISIONS_ENDPOINT: &str =
    "https://generativelanguage.googleapis.com/v1beta/decisions";
pub const MAX_CHOICE_OPTIONS: usize = 255;

/// Client for the Gemini Decisions API (`POST /v1beta/decisions`).
///
/// Uses `ureq` with `native-tls` + `RootCerts::PlatformVerifier` behind the opt-in
/// `decision` feature so Anthobrowse's default build stays zero-HTTP-client and zero-ONNX.
#[derive(Clone)]
pub struct DecisionsClient {
    api_key: String,
    model: String,
    endpoint: String,
    timeout: Duration,
    max_retries_429: u32,
}

impl std::fmt::Debug for DecisionsClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecisionsClient")
            .field("model", &self.model)
            .field("endpoint", &self.endpoint)
            .field("timeout", &self.timeout)
            .field("max_retries_429", &self.max_retries_429)
            .field("api_key", &"<redacted>")
            .finish()
    }
}

impl DecisionsClient {
    /// Reads `GEMINI_DECISION_API_KEY` first, falling back to `GEMINI_API_KEY`.
    pub fn from_env() -> Result<Self> {
        let api_key = std::env::var("GEMINI_DECISION_API_KEY")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var("GEMINI_API_KEY")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            })
            .context("neither GEMINI_DECISION_API_KEY nor GEMINI_API_KEY is set")?;
        Ok(Self::new(api_key))
    }

    pub fn new(api_key: String) -> Self {
        Self {
            api_key,
            model: DEFAULT_DECISION_MODEL.to_string(),
            endpoint: DEFAULT_DECISIONS_ENDPOINT.to_string(),
            timeout: Duration::from_secs(30),
            max_retries_429: 2,
        }
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_max_retries_429(mut self, retries: u32) -> Self {
        self.max_retries_429 = retries;
        self
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Blocking Decisions API call returning typed answers, exact usage, and wall-clock latency.
    pub fn decide_sync(
        &self,
        input: &str,
        questions: &BTreeMap<String, DecisionQuestion>,
    ) -> Result<TimedDecisionResponse> {
        let req = DecisionRequest {
            model: &self.model,
            input,
            questions,
        };
        let payload = serde_json::to_vec(&req).context("failed to serialize Decisions request")?;

        let cfg = ureq::Agent::config_builder()
            .timeout_global(Some(self.timeout))
            .http_status_as_error(false)
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .provider(ureq::tls::TlsProvider::NativeTls)
                    .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                    .build(),
            )
            .build();
        let agent: ureq::Agent = cfg.into();

        let started = Instant::now();
        let mut resp = agent
            .post(&self.endpoint)
            .header("x-goog-api-key", &self.api_key)
            .header("Content-Type", "application/json")
            .send(&payload[..])
            .context("HTTP request to Gemini Decisions API failed")?;
        let latency_ms = started.elapsed().as_secs_f64() * 1000.0;

        let status = resp.status().as_u16();
        let body = resp
            .body_mut()
            .read_to_string()
            .context("failed to read Decisions API response body")?;

        if !(200..300).contains(&status) {
            bail!("Gemini Decisions API returned HTTP {status}: {body}");
        }

        let response: DecisionResponse =
            serde_json::from_str(&body).context("failed to parse Decisions API response JSON")?;
        Ok(TimedDecisionResponse {
            response,
            latency_ms,
        })
    }

    /// Async wrapper running [`Self::decide_sync`] on Tokio's blocking pool with bounded 429 retry.
    pub async fn decide(
        &self,
        input: String,
        questions: BTreeMap<String, DecisionQuestion>,
    ) -> Result<TimedDecisionResponse> {
        let mut attempt = 0u32;
        loop {
            let client = self.clone();
            let inp = input.clone();
            let qs = questions.clone();
            let res = tokio::task::spawn_blocking(move || client.decide_sync(&inp, &qs))
                .await
                .context("decision task panicked")?;
            match res {
                Ok(ok) => return Ok(ok),
                Err(err) if attempt < self.max_retries_429 && is_rate_limited(&err) => {
                    attempt += 1;
                    let delay_secs = parse_retry_after_secs(&err).unwrap_or(10 * attempt as u64);
                    tokio::time::sleep(Duration::from_secs(delay_secs.min(60))).await;
                }
                Err(err) => return Err(err),
            }
        }
    }
}

fn is_rate_limited(err: &anyhow::Error) -> bool {
    err.to_string().contains("HTTP 429")
}

fn parse_retry_after_secs(err: &anyhow::Error) -> Option<u64> {
    let msg = err.to_string();
    let idx = msg.find("retry in ")?;
    let rest = &msg[idx + "retry in ".len()..];
    let digits: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    digits.parse::<f64>().ok().map(|v| (v.ceil() as u64) + 1)
}

#[derive(Serialize)]
struct DecisionRequest<'a> {
    model: &'a str,
    input: &'a str,
    questions: &'a BTreeMap<String, DecisionQuestion>,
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

/// Compute approximate cost in USD at Gemini Decision 2's published paid rate ($0.10 / 1M input tokens, $0 output).
pub fn estimate_cost_usd(input_tokens: u64) -> f64 {
    (input_tokens as f64) * 0.10 / 1_000_000.0
}

/// Build the ultra-compact single-pass Decisions API question batch for an [`ActionSnapshot`].
///
/// Because [`ActionSnapshot::view`] already lists every handle inline (`@a_001 [IFR] Fee Guide (...)`),
/// `next_action.criteria` uses terse empty descriptions (`""`) instead of repeating labels and URLs,
/// cutting per-step input tokens dramatically while keeping accuracy sharp.
pub fn build_compact_step_questions(
    goal: &str,
    snapshot: &ActionSnapshot,
    visited_keys: &HashSet<String>,
) -> BTreeMap<String, DecisionQuestion> {
    let mut qs = BTreeMap::new();

    qs.insert(
        "has_target_data".to_string(),
        DecisionQuestion::Noul {
            instructions: format!("Are concrete values/text for this goal directly visible here: {goal}?"),
            criteria: Some(NoulCriteria {
                true_description: "Actual target data is already present in the page text.".to_string(),
                false_description: "Only links, teasers, embeds, or unrelated text appear; more navigation is needed.".to_string(),
            }),
        },
    );

    qs.insert(
        "has_relevant_embed".to_string(),
        DecisionQuestion::Noul {
            instructions: format!(
                "Does an unvisited [IFR] or [EMB] handle likely contain: {goal}?"
            ),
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
                "Strong lead (link, disclosure, or embed).".to_string(),
                "Direct hit (concrete target data visible).".to_string(),
            ],
        },
    );

    let mut choices = BTreeMap::new();
    choices.insert(
        "z_done".to_string(),
        "Stop: concrete target data is already directly visible.".to_string(),
    );
    if !snapshot.at_bottom {
        choices.insert(
            "z_scroll".to_string(),
            "Scroll down to reveal more content on this page.".to_string(),
        );
    }
    choices.insert(
        "z_stop".to_string(),
        "Stop: no remaining action looks relevant.".to_string(),
    );

    let max_actions = MAX_CHOICE_OPTIONS.saturating_sub(choices.len());
    for a in snapshot.actions.iter().take(max_actions) {
        if a.requires_confirmation {
            continue;
        }
        if matches!(
            a.kind,
            ActionKind::Input | ActionKind::Select | ActionKind::Canvas
        ) {
            continue;
        }
        if visited_keys.contains(&action_visit_key(&snapshot.url, a)) {
            continue;
        }
        // Terse value: the full tag, label, disclosure size, and URL sit right next to `@a_NNN` in `view`.
        let hint = match a.kind {
            ActionKind::Iframe | ActionKind::Embed => "embed",
            ActionKind::Disclosure => "disclosure",
            _ => "",
        };
        choices.insert(a.id.clone(), hint.to_string());
    }

    qs.insert(
        "next_action".to_string(),
        DecisionQuestion::Choice {
            instructions: format!(
                "Pick the single best @a_NNN handle from the page above (or z_done/z_scroll/z_stop) to advance: {goal}"
            ),
            criteria: choices,
        },
    );

    qs
}

fn action_visit_key(page_url: &str, item: &ActionItem) -> String {
    if let Some(ref u) = item.url {
        format!("url:{u}")
    } else if let Some(ref sel) = item.selector_hint {
        format!("sel:{page_url}#{sel}")
    } else {
        format!("lbl:{page_url}#{}", item.label)
    }
}

/// Configuration for an autonomous decision-driven investigation.
#[derive(Clone, Debug)]
pub struct InvestigationOptions {
    pub max_steps: usize,
    /// Follow high-confidence embeds even if partial target data already appears on the host page.
    pub follow_relevant_embeds: bool,
    pub embed_threshold: f64,
    pub done_threshold: f64,
    pub min_confidence: f64,
    /// Collect extra evidence from collapsed disclosures on visited pages.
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
    BlockedConfirm,
    Error,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StepDecisionRecord {
    pub step: usize,
    pub url: String,
    pub capture_ms: f64,
    pub api_ms: f64,
    pub input_tokens: u64,
    pub cost_usd: f64,
    pub has_target_data: f64,
    pub has_relevant_embed: f64,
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
    pub has_target_data: f64,
    pub page_relevance: f64,
    pub embeds_found: Vec<String>,
    pub text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InvestigationReport {
    pub goal: String,
    pub start_url: String,
    pub final_url: String,
    pub status: InvestigationStatus,
    pub steps_taken: usize,
    pub total_input_tokens: u64,
    pub total_cost_usd: f64,
    pub total_capture_ms: f64,
    pub total_api_ms: f64,
    pub total_wall_ms: f64,
    /// True when confidence was low or when free-form extraction should run on `evidence`.
    pub needs_llm_extraction: bool,
    pub evidence: Vec<EvidencePage>,
    pub trace: Vec<StepDecisionRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Drive a single Anthobrowse session autonomously using `gemini-decision-2` until target
/// evidence is found (following relevant links, disclosures, and cross-origin iframes).
pub async fn investigate_url(
    engine: &Arc<AnthoEngine>,
    client: &DecisionsClient,
    start_url: &str,
    goal: &str,
    opts: &InvestigationOptions,
) -> InvestigationReport {
    let wall_start = Instant::now();
    let mut report = InvestigationReport {
        goal: goal.to_string(),
        start_url: start_url.to_string(),
        final_url: start_url.to_string(),
        status: InvestigationStatus::MaxSteps,
        steps_taken: 0,
        total_input_tokens: 0,
        total_cost_usd: 0.0,
        total_capture_ms: 0.0,
        total_api_ms: 0.0,
        total_wall_ms: 0.0,
        needs_llm_extraction: false,
        evidence: Vec::new(),
        trace: Vec::new(),
        error: None,
    };

    let session = match engine.new_session(opts.session.clone()).await {
        Ok(s) => s,
        Err(err) => {
            report.status = InvestigationStatus::Error;
            report.error = Some(format!("{err:#}"));
            report.total_wall_ms = wall_start.elapsed().as_secs_f64() * 1000.0;
            return report;
        }
    };

    let mut visited_urls: HashSet<String> = HashSet::new();
    let mut visited_keys: HashSet<String> = HashSet::new();

    if let Err(err) = session.goto(start_url, None).await {
        let _ = session.close().await;
        report.status = InvestigationStatus::Error;
        report.error = Some(format!("goto failed: {err:#}"));
        report.total_wall_ms = wall_start.elapsed().as_secs_f64() * 1000.0;
        return report;
    }
    let _ = session.force_dynamic_load(&opts.dynamic_load).await;
    visited_urls.insert(start_url.to_string());

    let mut captured_evidence_urls: HashSet<String> = HashSet::new();
    let mut saw_low_confidence = false;

    for step_idx in 1..=opts.max_steps.max(1) {
        let snap = match session.probe_actions(&opts.probe).await {
            Ok(s) => s,
            Err(err) => {
                report.status = InvestigationStatus::Error;
                report.error = Some(format!("probe failed: {err:#}"));
                break;
            }
        };
        report.final_url = snap.url.clone();
        report.total_capture_ms += snap.probe_ms;
        visited_urls.insert(snap.url.clone());

        let questions = build_compact_step_questions(goal, &snap, &visited_keys);
        let timed = match client.decide(snap.view.clone(), questions).await {
            Ok(t) => t,
            Err(err) => {
                report.status = InvestigationStatus::Error;
                report.error = Some(format!("decision API failed: {err:#}"));
                break;
            }
        };

        let u = &timed.response.usage;
        let step_cost = estimate_cost_usd(u.total_input_tokens);
        report.steps_taken += 1;
        report.total_input_tokens += u.total_input_tokens;
        report.total_cost_usd += step_cost;
        report.total_api_ms += timed.latency_ms;

        let has_target = match timed.response.answers.get("has_target_data") {
            Some(DecisionAnswer::Noul { noul, .. }) => *noul,
            _ => 0.0,
        };
        let has_embed = match timed.response.answers.get("has_relevant_embed") {
            Some(DecisionAnswer::Noul { noul, .. }) => *noul,
            _ => 0.0,
        };
        let relevance = match timed.response.answers.get("page_relevance") {
            Some(DecisionAnswer::Score { score, .. }) => *score,
            _ => 0.0,
        };
        let (chosen, confidence) = match timed.response.answers.get("next_action") {
            Some(DecisionAnswer::Choice {
                choice, confidence, ..
            }) => (choice.clone(), *confidence),
            _ => ("z_stop".to_string(), 0.0),
        };
        if confidence < opts.min_confidence {
            saw_low_confidence = true;
        }

        let embeds_found: Vec<String> = snap
            .actions
            .iter()
            .filter(|a| matches!(a.kind, ActionKind::Iframe | ActionKind::Embed))
            .filter_map(|a| a.url.clone())
            .collect();

        // Save evidence whenever the page already looks directly relevant or holds concrete target data.
        // Store `snap.view` (what the decision model actually scored) so clickable card items like
        // unit pricing buttons/links are preserved alongside prose text.
        if (has_target >= 0.45 || relevance >= 2.2)
            && captured_evidence_urls.insert(snap.url.clone())
        {
            report.evidence.push(EvidencePage {
                url: snap.url.clone(),
                title: snap.title.clone(),
                reason: if has_target >= opts.done_threshold {
                    "target_data_detected".to_string()
                } else {
                    "relevant_page".to_string()
                },
                has_target_data: has_target,
                page_relevance: relevance,
                embeds_found: embeds_found.clone(),
                text: truncate_chars(&snap.view, 18_000),
            });
        }

        // Check if there is an unvisited iframe/embed we should still inspect even when host data exists.
        let unvisited_embed = snap.actions.iter().find(|a| {
            matches!(a.kind, ActionKind::Iframe | ActionKind::Embed)
                && a.url
                    .as_deref()
                    .map(|u| {
                        !visited_urls.contains(u) && !visited_keys.contains(&format!("url:{u}"))
                    })
                    .unwrap_or(false)
        });

        let selected_item = snap.actions.iter().find(|a| a.id == chosen);
        let chosen_label = selected_item.map(|a| a.label.clone());
        let chosen_url = selected_item.and_then(|a| a.url.clone());

        let mut executed = String::new();
        let mut done = false;

        if chosen == "z_done"
            || (has_target >= opts.done_threshold && has_embed < opts.embed_threshold)
        {
            if opts.follow_relevant_embeds && has_embed >= opts.embed_threshold {
                if let Some(emb) = unvisited_embed {
                    if let Some(ref emb_url) = emb.url {
                        visited_keys.insert(format!("url:{emb_url}"));
                        executed = format!("follow_embed:{emb_url}");
                        if let Ok(resolved) = session.resolve_href(emb_url).await {
                            let _ = session.goto(&resolved, None).await;
                            let _ = session.force_dynamic_load(&opts.dynamic_load).await;
                        }
                    }
                } else {
                    executed = "done_found".to_string();
                    report.status = InvestigationStatus::Found;
                    done = true;
                }
            } else {
                executed = "done_found".to_string();
                report.status = InvestigationStatus::Found;
                done = true;
            }
        } else if chosen == "z_stop" {
            executed = "stop".to_string();
            report.status = if !report.evidence.is_empty() {
                InvestigationStatus::Partial
            } else {
                InvestigationStatus::NotFound
            };
            done = true;
        } else if chosen == "z_scroll" {
            match session.scroll_next(0.85).await {
                Ok(true) => executed = "scrolled".to_string(),
                Ok(false) => {
                    executed = "scroll_at_bottom".to_string();
                    report.status = if !report.evidence.is_empty() {
                        InvestigationStatus::Partial
                    } else {
                        InvestigationStatus::NotFound
                    };
                    done = true;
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
                    let resolved = session
                        .resolve_href(raw_url)
                        .await
                        .unwrap_or_else(|_| raw_url.clone());
                    executed = format!("goto:{resolved}");
                    if let Err(err) = session.goto(&resolved, None).await {
                        executed = format!("goto_error:{err}");
                    } else {
                        let _ = session.force_dynamic_load(&opts.dynamic_load).await;
                        visited_urls.insert(resolved);
                    }
                } else {
                    executed = "no_url".to_string();
                }
            } else if let Some(ref sel) = item.selector_hint {
                match session.click_selector(sel).await {
                    Ok(true) => {
                        executed = format!("click:{sel}");
                        if item.kind == ActionKind::Disclosure {
                            // Capture expanded disclosure panel immediately if available.
                            if let Some(ref ptxt) = item.hidden_panel_text {
                                if !ptxt.is_empty() {
                                    report.evidence.push(EvidencePage {
                                        url: snap.url.clone(),
                                        title: format!("{} [{}]", snap.title, item.label),
                                        reason: "disclosure_expanded".to_string(),
                                        has_target_data: has_target,
                                        page_relevance: relevance,
                                        embeds_found: Vec::new(),
                                        text: ptxt.clone(),
                                    });
                                }
                            }
                        }
                    }
                    Ok(false) => executed = format!("click_miss:{sel}"),
                    Err(err) => executed = format!("click_error:{err}"),
                }
            } else {
                executed = "no_selector".to_string();
            }
        } else {
            executed = "unknown_action".to_string();
            report.status = if !report.evidence.is_empty() {
                InvestigationStatus::Partial
            } else {
                InvestigationStatus::NotFound
            };
            done = true;
        }

        report.trace.push(StepDecisionRecord {
            step: step_idx,
            url: snap.url,
            capture_ms: snap.probe_ms,
            api_ms: timed.latency_ms,
            input_tokens: u.total_input_tokens,
            cost_usd: step_cost,
            has_target_data: has_target,
            has_relevant_embed: has_embed,
            page_relevance: relevance,
            chosen_action: chosen,
            chosen_confidence: confidence,
            chosen_label,
            target_url: chosen_url,
            executed,
        });

        if done {
            break;
        }
    }

    let _ = session.close().await;
    report.needs_llm_extraction = saw_low_confidence || !report.evidence.is_empty();
    report.total_wall_ms = wall_start.elapsed().as_secs_f64() * 1000.0;
    report
}

/// Run many investigations concurrently over a single shared [`AnthoEngine`] worker/context pool.
pub async fn investigate_batch(
    engine: &Arc<AnthoEngine>,
    client: &DecisionsClient,
    targets: Vec<(String, String)>,
    concurrency: usize,
    opts: InvestigationOptions,
) -> Vec<InvestigationReport> {
    let sem = Arc::new(Semaphore::new(concurrency.max(1)));
    let mut handles = Vec::with_capacity(targets.len());

    for (url, goal) in targets {
        let eng = Arc::clone(engine);
        let cli = client.clone();
        let opt = opts.clone();
        let permit_sem = sem.clone();
        handles.push(tokio::spawn(async move {
            let _permit = permit_sem.acquire_owned().await.ok();
            investigate_url(&eng, &cli, &url, &goal, &opt).await
        }));
    }

    let mut out = Vec::with_capacity(handles.len());
    for h in handles {
        if let Ok(r) = h.await {
            out.push(r);
        }
    }
    out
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
    fn compact_questions_omit_confirmed_and_visited_items() {
        let snap = ActionSnapshot {
            url: "https://example.com/".into(),
            title: "Test".into(),
            scroll_y: 0.0,
            scroll_height: 1080.0,
            viewport_height: 1080.0,
            uses_inner_scroller: false,
            at_bottom: true,
            stripped_invisible_chars: 0,
            truncated_view: false,
            probe_ms: 12.0,
            view: "@a_001 [IFR] Fees (https://canva.com/x)\n@a_002 [BTN] [CONFIRM] Pay Now".into(),
            actions: vec![
                ActionItem {
                    id: "a_001".into(),
                    kind: ActionKind::Iframe,
                    tag: "IFRAME".into(),
                    label: "Fees".into(),
                    url: Some("https://canva.com/x".into()),
                    selector_hint: Some("iframe".into()),
                    requires_confirmation: false,
                    disclosure_kind: None,
                    hidden_panel_chars: None,
                    hidden_panel_items: None,
                    hidden_panel_text: None,
                },
                ActionItem {
                    id: "a_002".into(),
                    kind: ActionKind::Button,
                    tag: "BUTTON".into(),
                    label: "Pay Now".into(),
                    url: None,
                    selector_hint: Some("#pay".into()),
                    requires_confirmation: true,
                    disclosure_kind: None,
                    hidden_panel_chars: None,
                    hidden_panel_items: None,
                    hidden_panel_text: None,
                },
            ],
            text_evidence: String::new(),
        };
        let qs = build_compact_step_questions("find fees", &snap, &HashSet::new());
        match &qs["next_action"] {
            DecisionQuestion::Choice { criteria, .. } => {
                assert_eq!(criteria.get("a_001").map(String::as_str), Some("embed"));
                assert!(!criteria.contains_key("a_002"));
                assert!(!criteria.contains_key("z_scroll"));
                assert!(criteria.contains_key("z_done"));
                assert!(criteria.contains_key("z_stop"));
            }
            other => panic!("expected choice, got {other:?}"),
        }
    }

    #[test]
    fn parses_retry_after_and_redacts_key() {
        let err = anyhow::anyhow!("Gemini Decisions API returned HTTP 429: Please retry in 13.4s");
        assert!(is_rate_limited(&err));
        assert_eq!(parse_retry_after_secs(&err), Some(15));

        let client = DecisionsClient::new("secret-xyz".into());
        assert!(!format!("{client:?}").contains("secret-xyz"));
    }
}
