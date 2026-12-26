pub mod action_probe;
pub mod cdp;
pub mod daemon;
#[cfg(feature = "decision")]
pub mod decision;
pub mod engine;
pub mod proxy;
pub mod session;
pub mod stealth;
pub mod visibility;

pub use action_probe::{
    extract_deterministic_signals, is_junk_embed_url, is_pdf_url, merge_scrolled_views, ActionItem,
    ActionKind, ActionProbeOptions, ActionSnapshot, ExtractedSignals,
};
#[cfg(unix)]
pub use daemon::serve_unix;
pub use daemon::{
    serve_tcp, DaemonClient, DaemonCrawlMeta, DaemonCrawlRequest, DaemonCrawlResult,
    DaemonInvestigateSpec, DaemonScreenshotSlice, DaemonScreenshotSpec,
};
#[cfg(feature = "decision")]
pub use decision::{
    investigate_batch, investigate_url, AuditCheck, AuditCheckResult, CapturedApiEvidence,
    DecisionAnswer, DecisionContentBlock, DecisionInput, DecisionQuestion, DecisionResponse,
    DecisionUsage, DecisionsClient, EvidencePage, ExtractionResult, ExtractionSpec,
    InvestigationOptions, InvestigationReport, InvestigationStatus, RateLimitGovernor,
    StepDecisionRecord,
};
pub use engine::{AnthoEngine, BrowserMode, EngineConfig};
pub use proxy::UpstreamProxy;
pub use session::{
    CapturedNetworkResponse, CrawlSession, CrawlStep, DynamicLoadOptions, ImageFormat,
    ScreenshotOptions, ScrollTarget, SessionOptions, SessionTelemetry, StepOutput,
};
pub use stealth::{PlatformOs, StealthProfile};
pub use visibility::{
    BoundingRect, ElementVisibility, HtmlExtractOptions, HtmlExtractionResult, VisibilityState,
    VisibleExtractOptions, VisibleExtractionStats, VisibleLink, VisibleOverlaySection,
    VisiblePageExtraction, VisibleTextBlock,
};
