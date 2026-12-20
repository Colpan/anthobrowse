pub mod cdp;
pub mod daemon;
pub mod engine;
#[cfg(feature = "perception")]
pub mod perception;
pub mod proxy;
pub mod session;
pub mod stealth;
pub mod visibility;

#[cfg(unix)]
pub use daemon::serve_unix;
pub use daemon::{
    serve_tcp, DaemonClient, DaemonCrawlMeta, DaemonCrawlRequest, DaemonCrawlResult,
    DaemonScreenshotSlice, DaemonScreenshotSpec,
};
pub use engine::{AnthoEngine, BrowserMode, EngineConfig};
#[cfg(feature = "perception")]
pub use perception::{
    ActionKind, FovealCropMode, FullPageObserveOptions, FullPagePerception, NodeTarget,
    ObserveOptions, PageBandSummary, PagePerception, PerceivedNode, PerceptionBackend,
    PerceptionConfig, PerceptionEngine, TemporalMemory, WorkflowRunResult, WorkflowSpec,
    WorkflowStep, WorkflowStepResult,
};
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
