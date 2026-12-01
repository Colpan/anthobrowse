pub mod cdp;
pub mod daemon;
pub mod engine;
pub mod proxy;
pub mod session;
pub mod stealth;
pub mod visibility;

#[cfg(unix)]
pub use daemon::serve_unix;
pub use daemon::{
    serve_tcp, DaemonClient, DaemonCrawlMeta, DaemonCrawlRequest, DaemonCrawlResult,
    DaemonScreenshotSpec,
};
pub use engine::{AnthoEngine, EngineConfig};
pub use proxy::UpstreamProxy;
pub use session::{
    CrawlSession, DynamicLoadOptions, ImageFormat, ScreenshotOptions, ScrollTarget, SessionOptions,
    SessionTelemetry,
};
pub use stealth::{PlatformOs, StealthProfile};
pub use visibility::{
    BoundingRect, ElementVisibility, VisibilityState, VisibleExtractOptions,
    VisibleExtractionStats, VisibleLink, VisibleOverlaySection, VisiblePageExtraction,
    VisibleTextBlock,
};
