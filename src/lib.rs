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

pub use action_probe::{ActionItem, ActionKind, ActionProbeOptions, ActionSnapshot};
#[cfg(unix)]
pub use daemon::serve_unix;
pub use daemon::{
    serve_tcp, DaemonClient, DaemonCrawlMeta, DaemonCrawlRequest, DaemonCrawlResult,
    DaemonScreenshotSlice, DaemonScreenshotSpec,
};
#[cfg(feature = "decision")]
pub use decision::{
    investigate_batch, investigate_url, DecisionAnswer, DecisionQuestion, DecisionResponse,
    DecisionUsage, DecisionsClient, EvidencePage, InvestigationOptions, InvestigationReport,
    InvestigationStatus, StepDecisionRecord,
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
