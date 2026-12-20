//! Anthobrowse-native self-healing workflow replay format (`anthobrowse-workflow-v1`).
//!
//! Stores parameterized browser workflows keyed by `anchor128` embeddings with optional
//! CSS selector fallbacks and deterministic `allow_commit` gating — replaying at 0 LLM
//! tokens inside any warm Anthobrowse `CrawlSession`.

use crate::perception::{FullPageObserveOptions, ObserveOptions, PerceivedNode, ANCHOR_DIM};
use crate::visibility::VisibleExtractOptions;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

pub const WORKFLOW_SCHEMA_VERSION: &str = "anthobrowse-workflow-v1";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkflowSpec {
    #[serde(default = "default_schema_version")]
    pub schema_version: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_url: Option<String>,
    pub steps: Vec<WorkflowStep>,
}

fn default_schema_version() -> String {
    WORKFLOW_SCHEMA_VERSION.to_string()
}

fn default_min_score() -> f32 {
    0.55
}

fn default_min_margin() -> f32 {
    0.03
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum WorkflowStep {
    Goto {
        url: String,
        #[serde(default)]
        ready_selector: Option<String>,
    },
    Observe {
        #[serde(default)]
        options: ObserveOptions,
    },
    ObserveFullPage {
        #[serde(default)]
        options: FullPageObserveOptions,
    },
    ClickAnchor {
        #[serde(default)]
        label: String,
        anchor128: Vec<f32>,
        #[serde(default = "default_min_score")]
        min_score: f32,
        #[serde(default = "default_min_margin")]
        min_margin: f32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fallback_selector: Option<String>,
        #[serde(default)]
        allow_commit: bool,
    },
    FillAnchor {
        #[serde(default)]
        label: String,
        anchor128: Vec<f32>,
        /// Supports `{{input_key}}` placeholders resolved from replay inputs.
        value_template: String,
        #[serde(default = "default_min_score")]
        min_score: f32,
        #[serde(default = "default_min_margin")]
        min_margin: f32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fallback_selector: Option<String>,
    },
    SelectAnchor {
        #[serde(default)]
        label: String,
        anchor128: Vec<f32>,
        /// Supports `{{input_key}}` placeholders resolved from replay inputs.
        value_template: String,
        #[serde(default = "default_min_score")]
        min_score: f32,
        #[serde(default = "default_min_margin")]
        min_margin: f32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fallback_selector: Option<String>,
    },
    ExtractVisible {
        #[serde(default)]
        options: VisibleExtractOptions,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkflowStepResult {
    pub step_index: usize,
    pub action: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_via: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_score: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view_1d: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_blocks: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkflowRunResult {
    pub name: String,
    pub ok: bool,
    pub steps_executed: usize,
    pub total_ms: f64,
    pub steps: Vec<WorkflowStepResult>,
}

impl WorkflowSpec {
    pub fn load_from_file(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read workflow {}", path.display()))?;
        let spec: Self = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse workflow JSON {}", path.display()))?;
        spec.validate()?;
        Ok(spec)
    }

    pub fn save_to_file(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let json = serde_json::to_string_pretty(self)?;
        fs::write(path, json)
            .with_context(|| format!("failed to write workflow {}", path.display()))?;
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != WORKFLOW_SCHEMA_VERSION {
            bail!(
                "unsupported workflow schema_version `{}` (expected `{}`)",
                self.schema_version,
                WORKFLOW_SCHEMA_VERSION
            );
        }
        for (idx, step) in self.steps.iter().enumerate() {
            let anchor = match step {
                WorkflowStep::ClickAnchor { anchor128, .. }
                | WorkflowStep::FillAnchor { anchor128, .. }
                | WorkflowStep::SelectAnchor { anchor128, .. } => Some(anchor128),
                _ => None,
            };
            if let Some(a) = anchor {
                if a.len() != ANCHOR_DIM {
                    bail!(
                        "workflow step {idx} anchor128 has length {} (expected {ANCHOR_DIM})",
                        a.len()
                    );
                }
            }
        }
        Ok(())
    }

    /// Helper to build a `ClickAnchor` step from a `PerceivedNode` captured with `include_anchors: true`.
    pub fn click_step_from_node(node: &PerceivedNode, allow_commit: bool) -> Result<WorkflowStep> {
        let anchor128 = node.anchor128.clone().ok_or_else(|| {
            anyhow::anyhow!(
                "node {} has no anchor128 (enable include_anchors: true)",
                node.id
            )
        })?;
        Ok(WorkflowStep::ClickAnchor {
            label: if !node.text.is_empty() {
                node.text.clone()
            } else {
                node.aria_label.clone()
            },
            anchor128,
            min_score: default_min_score(),
            min_margin: default_min_margin(),
            fallback_selector: (!node.selector_hint.is_empty()).then(|| node.selector_hint.clone()),
            allow_commit,
        })
    }

    /// Helper to build a `FillAnchor` step from a `PerceivedNode` captured with `include_anchors: true`.
    pub fn fill_step_from_node(
        node: &PerceivedNode,
        value_template: impl Into<String>,
    ) -> Result<WorkflowStep> {
        let anchor128 = node.anchor128.clone().ok_or_else(|| {
            anyhow::anyhow!(
                "node {} has no anchor128 (enable include_anchors: true)",
                node.id
            )
        })?;
        Ok(WorkflowStep::FillAnchor {
            label: if !node.placeholder.is_empty() {
                node.placeholder.clone()
            } else {
                node.aria_label.clone()
            },
            anchor128,
            value_template: value_template.into(),
            min_score: default_min_score(),
            min_margin: default_min_margin(),
            fallback_selector: (!node.selector_hint.is_empty()).then(|| node.selector_hint.clone()),
        })
    }
}

/// Replace `{{key}}` placeholders using values from `inputs`.
pub fn render_template(template: &str, inputs: &HashMap<String, String>) -> String {
    let mut out = template.to_string();
    for (k, v) in inputs {
        let needle = format!("{{{{{k}}}}}");
        if out.contains(&needle) {
            out = out.replace(&needle, v);
        }
    }
    out
}
