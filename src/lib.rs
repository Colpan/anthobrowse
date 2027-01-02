pub mod action_probe;
pub mod bidi;
pub mod cache;
pub mod cdp;
pub mod daemon;
#[cfg(feature = "decision")]
pub mod decision;
pub mod domain_profile;
pub mod engine;
pub mod http_first;
pub mod mcp;
pub mod metrics;
pub mod pdf;
pub mod proxy;
pub(crate) mod screenshot;
pub mod security;
pub mod session;
pub mod setup;
pub mod stealth;
pub mod structured;
pub mod visibility;

pub use action_probe::{
    canonicalize_visit_url, extract_deterministic_signals, is_junk_embed_url, is_pdf_url,
    merge_scrolled_views, ActionItem, ActionKind, ActionProbeOptions, ActionSnapshot,
    ExtractedSignals,
};
pub use bidi::{
    locate_firefox_binary, BiDiConnection, FirefoxConfig, FirefoxEngine, FirefoxSession,
};
pub use cache::{AssetCacheConfig, AssetCacheStats, SharedAssetCache, StubPolicy, SyntheticStub};
#[cfg(unix)]
pub use daemon::serve_unix;
pub use daemon::{
    serve_tcp, DaemonClient, DaemonCrawlMeta, DaemonCrawlRequest, DaemonCrawlResult,
    DaemonInvestigateSpec, DaemonScreenshotSlice, DaemonScreenshotSpec, DaemonSessionCommand,
};
#[cfg(feature = "decision")]
pub use decision::{
    build_backend_from_env, build_http_escalation_context, decide_browser_escalation,
    investigate_batch, investigate_batch_with_sink, investigate_url, load_completed_jsonl_keys,
    resolve_effective_goal, AuditCheck, AuditCheckResult, CapturedApiEvidence, DecisionAnswer,
    DecisionBackend, DecisionCapabilities, DecisionContentBlock, DecisionFuture, DecisionInput,
    DecisionQuestion, DecisionResponse, DecisionUsage, DecisionsClient, EscalationDecision,
    EvidencePage, ExtractionResult, ExtractionSpec, GeminiDecisionClient, InvestigationOptions,
    InvestigationReport, InvestigationStatus, OpenAiCompatDecisionClient, RateLimitGovernor,
    StepDecisionRecord, DEFAULT_DECISION_PROVIDER,
};
pub use domain_profile::{DomainProfile, DomainProfileStore};
pub use engine::{
    current_chrome_for_testing_platform, default_browser_cache_dir, locate_headless_shell_binary,
    AnthoEngine, BrowserMode, EngineConfig, EngineMetricsSnapshot,
};
pub use http_first::{
    compute_content_hash, fetch_http_first, fetch_http_first_conditional,
    tls_impersonation_compiled, ConditionalHeaders, HttpFirstOutcome, HttpProfile,
};
pub use mcp::{
    handle_mcp_request, handle_mcp_request_with_sessions, mcp_tools_schema, run_mcp_http,
    run_mcp_stdio, McpServerConfig, McpSessionPool,
};
pub use metrics::{render_prometheus, serve_metrics_http, serve_metrics_http_with_token};
pub use pdf::{extract_pdf_text_from_bytes, fetch_and_extract_pdf, PdfExtraction};
pub use proxy::UpstreamProxy;
pub use security::{is_non_public_ip, validate_navigation_url_async, validate_navigation_url_sync};
pub use session::{
    CapturedNetworkResponse, CrawlSession, CrawlStep, DynamicLoadOptions, ImageFormat,
    ScreenshotOptions, ScrollTarget, SessionCookie, SessionHandoff, SessionOptions,
    SessionTelemetry, StepOutput,
};
pub use setup::{install_headless_shell, probe_shell_version};
pub use stealth::{PlatformOs, StealthProfile};
pub use structured::{
    extract_structured_from_html, is_borderline_static_html, reconcile_embedded_with_visible,
    EmbeddedFact, FactVisibility, ReconciliationSummary, StructuredPageData,
    VisibilityReconciliation,
};
pub use visibility::{
    render_visible_markdown, BoundingRect, ElementVisibility, HtmlExtractOptions,
    HtmlExtractionResult, VisibilityState, VisibleExtractOptions, VisibleExtractionStats,
    VisibleLink, VisibleOverlaySection, VisiblePageExtraction, VisibleTextBlock,
};
