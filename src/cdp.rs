use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, Notify};
use tokio_tungstenite::tungstenite::{protocol::WebSocketConfig, Message};

#[derive(Clone, Debug)]
pub struct CapturedResponseMeta {
    pub request_id: String,
    pub url: String,
    pub status: u16,
    pub mime_type: String,
}

/// `(bytes_by_type, top_hosts_by_bytes, cache_hits, cache_bytes_saved, stubbed_requests)`
pub type BandwidthBreakdown = (BTreeMap<String, u64>, Vec<(String, u64)>, u64, u64, u64);

struct TrackerState {
    in_flight: HashSet<String>,
    critical_in_flight: HashSet<String>,
    last_activity: Instant,
    last_critical_activity: Instant,
    capture_patterns: Vec<String>,
    pending_captures: HashMap<String, CapturedResponseMeta>,
    finished_captures: Vec<CapturedResponseMeta>,
    main_frame_id: Option<String>,
    main_status_code: Option<u16>,
    main_mime_type: Option<String>,
    final_url: Option<String>,
    request_count: u64,
    encoded_bytes: u64,
    req_meta: HashMap<String, (String, String)>,
    bytes_by_type: HashMap<String, u64>,
    bytes_by_host: HashMap<String, u64>,
    cache_hits: u64,
    cache_bytes_saved: u64,
    stubbed_requests: u64,
    local_fulfilled: HashSet<String>,
}

pub struct SessionNetworkTracker {
    document_pause: Mutex<Option<oneshot::Sender<Value>>>,
    fetch_pause_tx: Mutex<Option<mpsc::UnboundedSender<Value>>>,
    activity_notify: Arc<Notify>,
    state: Mutex<TrackerState>,
}

impl SessionNetworkTracker {
    pub fn new(capture_patterns: Vec<String>) -> Self {
        let now = Instant::now();
        Self {
            document_pause: Mutex::new(None),
            fetch_pause_tx: Mutex::new(None),
            activity_notify: Arc::new(Notify::new()),
            state: Mutex::new(TrackerState {
                in_flight: HashSet::new(),
                critical_in_flight: HashSet::new(),
                last_activity: now,
                last_critical_activity: now,
                capture_patterns,
                pending_captures: HashMap::new(),
                finished_captures: Vec::new(),
                main_frame_id: None,
                main_status_code: None,
                main_mime_type: None,
                final_url: None,
                request_count: 0,
                encoded_bytes: 0,
                req_meta: HashMap::new(),
                bytes_by_type: HashMap::new(),
                bytes_by_host: HashMap::new(),
                cache_hits: 0,
                cache_bytes_saved: 0,
                stubbed_requests: 0,
                local_fulfilled: HashSet::new(),
            }),
        }
    }

    pub(crate) fn set_fetch_pause_sender(&self, tx: mpsc::UnboundedSender<Value>) {
        if let Ok(mut slot) = self.fetch_pause_tx.lock() {
            *slot = Some(tx);
        }
    }

    pub(crate) fn clear_fetch_pause_sender(&self) {
        if let Ok(mut slot) = self.fetch_pause_tx.lock() {
            slot.take();
        }
    }

    pub(crate) fn record_cache_hit(&self, network_id: Option<&str>, saved_bytes: u64) {
        if let Ok(mut guard) = self.state.lock() {
            guard.cache_hits = guard.cache_hits.saturating_add(1);
            guard.cache_bytes_saved = guard.cache_bytes_saved.saturating_add(saved_bytes);
            if let Some(nid) = network_id {
                guard.local_fulfilled.insert(nid.to_string());
            }
        }
    }

    pub(crate) fn record_stubbed(&self, network_id: Option<&str>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.stubbed_requests = guard.stubbed_requests.saturating_add(1);
            if let Some(nid) = network_id {
                guard.local_fulfilled.insert(nid.to_string());
            }
        }
    }

    /// Returns `(bytes_by_type, top_hosts_by_bytes, cache_hits, cache_bytes_saved, stubbed_requests)`.
    pub fn bandwidth_breakdown(&self) -> BandwidthBreakdown {
        let Ok(guard) = self.state.lock() else {
            return (BTreeMap::new(), Vec::new(), 0, 0, 0);
        };
        let by_type: BTreeMap<String, u64> = guard
            .bytes_by_type
            .iter()
            .filter(|(_, &b)| b > 0)
            .map(|(k, &v)| (k.clone(), v))
            .collect();
        let mut hosts: Vec<(String, u64)> = guard
            .bytes_by_host
            .iter()
            .filter(|(_, &b)| b > 0)
            .map(|(k, &v)| (k.clone(), v))
            .collect();
        hosts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        hosts.truncate(8);
        (
            by_type,
            hosts,
            guard.cache_hits,
            guard.cache_bytes_saved,
            guard.stubbed_requests,
        )
    }

    pub(crate) fn expect_document(&self) -> Result<oneshot::Receiver<Value>> {
        let mut slot = self
            .document_pause
            .lock()
            .map_err(|_| anyhow!("Document listener poisoned"))?;
        anyhow::ensure!(slot.is_none(), "Another document navigation is in progress");
        let (tx, rx) = oneshot::channel();
        *slot = Some(tx);
        Ok(rx)
    }

    pub(crate) fn clear_document_listener(&self) {
        if let Ok(mut slot) = self.document_pause.lock() {
            slot.take();
        }
    }

    pub fn set_main_frame_id(&self, frame_id: &str) {
        if let Ok(mut guard) = self.state.lock() {
            guard.main_frame_id = Some(frame_id.to_string());
        }
    }

    pub fn main_frame_id(&self) -> Option<String> {
        self.state.lock().ok().and_then(|g| g.main_frame_id.clone())
    }

    pub fn reset_navigation_metrics(&self) {
        let now = Instant::now();
        if let Ok(mut guard) = self.state.lock() {
            guard.main_status_code = None;
            guard.main_mime_type = None;
            guard.final_url = None;
            guard.request_count = 0;
            guard.encoded_bytes = 0;
            guard.in_flight.clear();
            guard.critical_in_flight.clear();
            guard.last_activity = now;
            guard.last_critical_activity = now;
            guard.pending_captures.clear();
            guard.finished_captures.clear();
            guard.req_meta.clear();
            guard.bytes_by_type.clear();
            guard.bytes_by_host.clear();
            guard.cache_hits = 0;
            guard.cache_bytes_saved = 0;
            guard.stubbed_requests = 0;
            guard.local_fulfilled.clear();
        }
        self.activity_notify.notify_waiters();
    }

    fn update(
        &self,
        req_id: &str,
        started: bool,
        is_critical: bool,
        encoded_delta: u64,
        meta: Option<(&str, &str)>,
    ) {
        let now = Instant::now();
        if let Ok(mut guard) = self.state.lock() {
            if started {
                if guard.in_flight.insert(req_id.to_string()) {
                    guard.request_count = guard.request_count.saturating_add(1);
                }
                if let Some((rtype, url)) = meta {
                    let host = extract_host(url);
                    if guard.req_meta.len() < 4096 {
                        guard
                            .req_meta
                            .insert(req_id.to_string(), (rtype.to_string(), host));
                    }
                }
                if is_critical && guard.critical_in_flight.insert(req_id.to_string()) {
                    guard.last_critical_activity = now;
                }
            } else {
                guard.in_flight.remove(req_id);
                if guard.critical_in_flight.remove(req_id) {
                    guard.last_critical_activity = now;
                }
                let was_local = guard.local_fulfilled.remove(req_id);
                let wire_delta = if was_local { 0 } else { encoded_delta };
                guard.encoded_bytes = guard.encoded_bytes.saturating_add(wire_delta);
                if let Some((rtype, host)) = guard.req_meta.remove(req_id) {
                    if wire_delta > 0 {
                        *guard.bytes_by_type.entry(rtype).or_insert(0) += wire_delta;
                        if !host.is_empty() {
                            *guard.bytes_by_host.entry(host).or_insert(0) += wire_delta;
                        }
                    }
                }
                if let Some(meta) = guard.pending_captures.remove(req_id) {
                    if guard.finished_captures.len() < 100 {
                        guard.finished_captures.push(meta);
                    }
                }
            }
            guard.last_activity = now;
        }
        if !started {
            self.activity_notify.notify_waiters();
        }
    }

    pub(crate) fn record_bidi_request(
        &self,
        req_id: &str,
        started: bool,
        is_critical: bool,
        encoded_delta: u64,
        meta: Option<(&str, &str)>,
    ) {
        self.update(req_id, started, is_critical, encoded_delta, meta);
    }

    pub(crate) fn record_bidi_main_response(
        &self,
        frame_id: &str,
        url: &str,
        status: u16,
        mime_type: &str,
    ) {
        self.on_response_received("", frame_id, "Document", url, status, mime_type);
    }

    pub fn main_status_code(&self) -> Option<u16> {
        self.state.lock().ok().and_then(|g| g.main_status_code)
    }

    pub fn main_mime_type(&self) -> Option<String> {
        self.state
            .lock()
            .ok()
            .and_then(|g| g.main_mime_type.clone())
    }

    pub fn final_url(&self) -> Option<String> {
        self.state.lock().ok().and_then(|g| g.final_url.clone())
    }

    pub fn critical_inflight_and_quiet(&self) -> (usize, Duration) {
        self.state
            .lock()
            .map(|g| {
                (
                    g.critical_in_flight.len(),
                    g.last_critical_activity.elapsed(),
                )
            })
            .unwrap_or((0, Duration::ZERO))
    }

    fn on_response_received(
        &self,
        req_id: &str,
        frame_id: &str,
        rtype: &str,
        url: &str,
        status: u16,
        mime_type: &str,
    ) {
        if let Ok(mut guard) = self.state.lock() {
            if rtype == "Document" && !url.starts_with("data:") && url != "about:blank" {
                let matches_main = match guard.main_frame_id {
                    Some(ref mf) => mf == frame_id,
                    None => true,
                };
                if matches_main {
                    guard.main_status_code = Some(status);
                    guard.main_mime_type = Some(mime_type.to_string());
                    guard.final_url = Some(url.to_string());
                }
            }
            if guard.capture_patterns.is_empty() || guard.finished_captures.len() >= 100 {
                return;
            }
            if !matches!(rtype, "XHR" | "Fetch") && !mime_type.contains("json") {
                return;
            }
            let matched = guard
                .capture_patterns
                .iter()
                .any(|p| wildcard_match(p, url));
            if matched {
                guard.pending_captures.insert(
                    req_id.to_string(),
                    CapturedResponseMeta {
                        request_id: req_id.to_string(),
                        url: url.to_string(),
                        status,
                        mime_type: mime_type.to_string(),
                    },
                );
            }
        }
    }

    pub fn summary(&self) -> (u64, u64, Option<u16>, Option<String>) {
        self.state
            .lock()
            .map(|g| {
                (
                    g.request_count,
                    g.encoded_bytes,
                    g.main_status_code,
                    g.final_url.clone(),
                )
            })
            .unwrap_or((0, 0, None, None))
    }

    pub fn drain_finished_captures(&self) -> Vec<CapturedResponseMeta> {
        self.state
            .lock()
            .map(|mut g| std::mem::take(&mut g.finished_captures))
            .unwrap_or_default()
    }

    pub async fn wait_quiescent(
        &self,
        max_inflight: usize,
        quiet_window: Duration,
        max_wait: Duration,
    ) {
        let start = Instant::now();
        loop {
            let notified = self.activity_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let (inflight, quiet_for) = self
                .state
                .lock()
                .map(|g| (g.in_flight.len(), g.last_activity.elapsed()))
                .unwrap_or((0, Duration::ZERO));
            let elapsed = start.elapsed();
            if (inflight <= max_inflight && quiet_for >= quiet_window) || elapsed >= max_wait {
                return;
            }
            let max_remaining = max_wait.saturating_sub(elapsed);
            let wait_dur = if inflight <= max_inflight {
                quiet_window.saturating_sub(quiet_for).min(max_remaining)
            } else {
                max_remaining
            };
            tokio::select! {
                _ = notified => {}
                _ = tokio::time::sleep(wait_dur) => {}
            }
        }
    }
}

/// Multiplexed Chrome DevTools Protocol client with 64 MB frames for synchronous screenshot payloads.
pub struct CdpConnection {
    next_id: AtomicU64,
    tx: mpsc::UnboundedSender<Message>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
    net_trackers: Arc<Mutex<HashMap<String, Arc<SessionNetworkTracker>>>>,
    disconnected: Arc<AtomicBool>,
    close_notify: Arc<Notify>,
}

impl CdpConnection {
    pub async fn discover_ws_url(host: &str, port: u16) -> Result<String> {
        let probe = async {
            let mut stream = TcpStream::connect((host, port)).await?;
            let req = format!("GET /json/version HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n");
            stream.write_all(req.as_bytes()).await?;
            let mut buf = [0u8; 16384];
            let mut total = 0usize;
            while total < buf.len() {
                let n = stream.read(&mut buf[total..]).await?;
                if n == 0 {
                    break;
                }
                total += n;
                let text = String::from_utf8_lossy(&buf[..total]);
                if let Some((_, body)) = text.split_once("\r\n\r\n") {
                    if let Ok(v) = serde_json::from_str::<Value>(body.trim()) {
                        if let Some(ws) = v.get("webSocketDebuggerUrl").and_then(|s| s.as_str()) {
                            return Ok::<Option<String>, std::io::Error>(Some(ws.to_string()));
                        }
                    }
                }
            }
            Ok(None)
        };

        tokio::time::timeout(Duration::from_secs(3), probe)
            .await
            .context("Timed out querying /json/version on headless shell")?
            .context("Failed reading /json/version")?
            .ok_or_else(|| anyhow!("Missing webSocketDebuggerUrl in /json/version"))
    }

    pub async fn connect(ws_url: &str) -> Result<Arc<Self>> {
        let ws_cfg = WebSocketConfig {
            max_message_size: Some(64 * 1024 * 1024),
            max_frame_size: Some(64 * 1024 * 1024),
            ..Default::default()
        };

        let (ws_stream, _) =
            tokio_tungstenite::connect_async_with_config(ws_url, Some(ws_cfg), true)
                .await
                .with_context(|| format!("Failed connecting CDP WebSocket to {ws_url}"))?;

        let (mut write, mut read) = ws_stream.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let net_trackers: Arc<Mutex<HashMap<String, Arc<SessionNetworkTracker>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if write.send(msg).await.is_err() {
                    break;
                }
            }
        });

        let disconnected = Arc::new(AtomicBool::new(false));
        let close_notify = Arc::new(Notify::new());

        let pending_reader = pending.clone();
        let trackers_reader = net_trackers.clone();
        let disc_reader = disconnected.clone();
        let notify_reader = close_notify.clone();
        tokio::spawn(async move {
            while let Some(Ok(msg)) = read.next().await {
                let Message::Text(txt) = msg else { continue };
                if !is_relevant_cdp_frame(&txt) {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(&txt) else {
                    continue;
                };
                if let Some(id) = val.get("id").and_then(|v| v.as_u64()) {
                    if let Some(waiter) = pending_reader.lock().ok().and_then(|mut m| m.remove(&id))
                    {
                        let _ = waiter.send(val);
                    }
                } else if val.get("method").and_then(|s| s.as_str()).is_some()
                    && val.get("sessionId").and_then(|s| s.as_str()).is_some()
                {
                    dispatch_network_event(&trackers_reader, val);
                }
            }
            disc_reader.store(true, Ordering::Release);
            if let Ok(mut pending_map) = pending_reader.lock() {
                pending_map.clear();
            }
            notify_reader.notify_waiters();
        });

        Ok(Arc::new(Self {
            next_id: AtomicU64::new(1),
            tx,
            pending,
            net_trackers,
            disconnected,
            close_notify,
        }))
    }

    pub fn is_disconnected(&self) -> bool {
        self.disconnected.load(Ordering::Acquire)
    }

    pub fn close_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.close_notify.notified()
    }

    pub fn register_network_tracker(
        &self,
        session_id: &str,
        capture_patterns: Vec<String>,
    ) -> Arc<SessionNetworkTracker> {
        let tracker = Arc::new(SessionNetworkTracker::new(capture_patterns));
        if let Ok(mut map) = self.net_trackers.lock() {
            map.insert(session_id.to_string(), tracker.clone());
        }
        tracker
    }

    pub fn unregister_network_tracker(&self, session_id: &str) {
        if let Ok(mut map) = self.net_trackers.lock() {
            map.remove(session_id);
        }
    }

    pub async fn call(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<Value> {
        self.call_timeout(method, params, session_id, Duration::from_secs(20))
            .await
    }

    pub async fn call_timeout(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        timeout_dur: Duration,
    ) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut payload = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session_id {
            payload["sessionId"] = Value::String(sid.to_string());
        }

        let (otx, orx) = oneshot::channel();
        self.pending
            .lock()
            .map_err(|_| anyhow!("CDP pending map poisoned"))?
            .insert(id, otx);
        self.tx
            .send(Message::Text(payload.to_string()))
            .map_err(|_| anyhow!("CDP WebSocket writer closed"))?;

        let mut resp = match tokio::time::timeout(timeout_dur, orx).await {
            Ok(Ok(v)) => v,
            Ok(Err(_)) => return Err(anyhow!("CDP response channel dropped on {method}")),
            Err(_) => {
                if let Ok(mut m) = self.pending.lock() {
                    m.remove(&id);
                }
                return Err(anyhow!("CDP timeout ({timeout_dur:?}) on {method}"));
            }
        };

        if let Some(err) = resp.get("error") {
            return Err(anyhow!("CDP error on {method}: {err}"));
        }
        Ok(resp
            .as_object_mut()
            .and_then(|obj| obj.remove("result"))
            .unwrap_or(Value::Null))
    }
}

fn dispatch_network_event(
    trackers: &Arc<Mutex<HashMap<String, Arc<SessionNetworkTracker>>>>,
    mut val: Value,
) {
    let Some(sid) = val.get("sessionId").and_then(|s| s.as_str()) else {
        return;
    };
    let Some(tracker) = trackers.lock().ok().and_then(|map| map.get(sid).cloned()) else {
        return;
    };
    if val.get("method").and_then(|s| s.as_str()) == Some("Fetch.requestPaused") {
        let params = val
            .as_object_mut()
            .and_then(|obj| obj.remove("params"))
            .unwrap_or(Value::Null);
        let is_doc = params
            .get("resourceType")
            .and_then(Value::as_str)
            .map(|r| r == "Document")
            .unwrap_or(false);
        if is_doc {
            if let Ok(mut slot) = tracker.document_pause.lock() {
                if let Some(sender) = slot.take() {
                    let _ = sender.send(params);
                    return;
                }
            }
        }
        if let Ok(slot) = tracker.fetch_pause_tx.lock() {
            if let Some(tx) = slot.as_ref() {
                let _ = tx.send(params);
            }
        }
        return;
    }
    let Some(method) = val.get("method").and_then(|s| s.as_str()) else {
        return;
    };
    let Some(req_id) = val.pointer("/params/requestId").and_then(|s| s.as_str()) else {
        return;
    };

    match method {
        "Network.requestWillBeSent" => {
            let rtype = val
                .pointer("/params/type")
                .and_then(|s| s.as_str())
                .unwrap_or("");
            let url = val
                .pointer("/params/request/url")
                .and_then(|s| s.as_str())
                .unwrap_or("");
            if matches!(rtype, "WebSocket" | "EventSource" | "Ping") || url.starts_with("data:") {
                return;
            }
            let is_critical = matches!(rtype, "Document" | "Script" | "XHR" | "Fetch")
                && !is_non_hydration_beacon(url);
            tracker.update(req_id, true, is_critical, 0, Some((rtype, url)));
        }
        "Network.responseReceived" => {
            let rtype = val
                .pointer("/params/type")
                .and_then(|s| s.as_str())
                .unwrap_or("");
            let frame_id = val
                .pointer("/params/frameId")
                .and_then(|s| s.as_str())
                .unwrap_or("");
            let mime = val
                .pointer("/params/response/mimeType")
                .and_then(|s| s.as_str())
                .unwrap_or("");
            let url = val
                .pointer("/params/response/url")
                .and_then(|s| s.as_str())
                .unwrap_or("");
            let status = val
                .pointer("/params/response/status")
                .and_then(|n| n.as_u64())
                .unwrap_or(0) as u16;
            tracker.on_response_received(req_id, frame_id, rtype, url, status, mime);
        }
        "Network.loadingFinished" => {
            let encoded = val
                .pointer("/params/encodedDataLength")
                .and_then(|n| n.as_u64())
                .unwrap_or(0);
            tracker.update(req_id, false, false, encoded, None);
        }
        "Network.loadingFailed" | "Network.requestServedFromCache" => {
            tracker.update(req_id, false, false, 0, None);
        }
        _ => {}
    }
}

fn extract_host(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        host_port
            .split(']')
            .next()
            .unwrap_or(host_port)
            .trim_start_matches('[')
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    host.to_ascii_lowercase()
}

fn is_non_hydration_beacon(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("google-analytics.com/collect")
        || lower.contains("google-analytics.com/g/collect")
        || lower.contains("stats.g.doubleclick.net")
        || lower.contains("googletagmanager.com/gtag")
        || lower.contains("connect.facebook.net")
        || lower.contains("facebook.com/tr")
        || lower.contains("bat.bing.com")
        || lower.contains("analytics.tiktok.com")
        || lower.contains("clarity.ms")
        || lower.contains("sentry.io/api/")
        || lower.contains("browser-intake-datadoghq")
        || lower.contains("fullstory.com")
        || lower.contains("pendo.io")
        || lower.contains("widget.intercom.io")
        || lower.contains("js-agent.newrelic.com")
        || lower.contains("bam.nr-data.net")
        || lower.contains("/cdn-cgi/rum")
        || lower.contains("hbopenbid")
}

/// Case-insensitive `*` wildcard matcher; falls back to substring matching if pattern has no `*`.
pub(crate) fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p = pattern.to_ascii_lowercase();
    let t = text.to_ascii_lowercase();
    if !p.contains('*') {
        return t.contains(&p);
    }
    let parts: Vec<&str> = p.split('*').collect();
    let mut pos = 0usize;
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if i == 0 && !p.starts_with('*') {
            if !t[pos..].starts_with(part) {
                return false;
            }
            pos += part.len();
        } else if i == parts.len() - 1 && !p.ends_with('*') {
            return t[pos..].ends_with(part);
        } else if let Some(found) = t[pos..].find(part) {
            pos += found + part.len();
        } else {
            return false;
        }
    }
    true
}

/// Fast zero-allocation pre-filter for incoming CDP WebSocket text frames.
/// Always passes command responses (which contain `"id":`) and the 6 event methods
/// dispatched by [`dispatch_network_event`], while dropping noisy Chrome events
/// (`Network.dataReceived`, `Runtime.consoleAPICalled`, `Page.frame*`, etc.) before
/// invoking `serde_json::from_str`.
#[inline]
fn is_relevant_cdp_frame(txt: &str) -> bool {
    let prefix = txt.get(..96).unwrap_or(txt);
    if let Some(after) = prefix.strip_prefix("{\"method\":\"") {
        return after.starts_with("Fetch.requestPaused\"")
            || after.starts_with("Network.requestWillBeSent\"")
            || after.starts_with("Network.responseReceived\"")
            || after.starts_with("Network.loadingFinished\"")
            || after.starts_with("Network.loadingFailed\"")
            || after.starts_with("Network.requestServedFromCache\"");
    }
    true
}

#[cfg(test)]
mod tests {
    use super::{dispatch_network_event, wildcard_match, SessionNetworkTracker};
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    #[test]
    fn wildcard_matches_api_urls() {
        assert!(wildcard_match(
            "/api/pricing",
            "https://site.com/api/pricing?v=2"
        ));
        assert!(wildcard_match("*graphql*", "https://site.com/v1/GraphQL"));
        assert!(wildcard_match(
            "https://site.com/*.json",
            "https://site.com/data.json"
        ));
        assert!(!wildcard_match(
            "https://site.com/*.json",
            "https://site.com/data.html"
        ));
    }

    #[test]
    fn critical_inflight_tracks_hydration_assets_and_ignores_beacons() {
        let tracker = Arc::new(SessionNetworkTracker::new(Vec::new()));
        tracker.set_main_frame_id("main-frame-1");
        let trackers = Arc::new(Mutex::new(HashMap::from([(
            "sess-1".to_string(),
            tracker.clone(),
        )])));

        let send = |method: &str, params: serde_json::Value| {
            dispatch_network_event(
                &trackers,
                json!({ "sessionId": "sess-1", "method": method, "params": params }),
            );
        };

        // Document main response captures 200 status
        send(
            "Network.requestWillBeSent",
            json!({
                "requestId": "req-doc",
                "type": "Document",
                "request": { "url": "https://example.com/" }
            }),
        );
        send(
            "Network.responseReceived",
            json!({
                "requestId": "req-doc",
                "type": "Document",
                "frameId": "main-frame-1",
                "response": { "url": "https://example.com/", "status": 200 }
            }),
        );
        send(
            "Network.loadingFinished",
            json!({ "requestId": "req-doc", "encodedDataLength": 1024 }),
        );
        assert_eq!(tracker.main_status_code(), Some(200));

        // Critical Script + Fetch requests count toward critical_inflight
        send(
            "Network.requestWillBeSent",
            json!({
                "requestId": "req-js",
                "type": "Script",
                "request": { "url": "https://example.com/app.js" }
            }),
        );
        send(
            "Network.requestWillBeSent",
            json!({
                "requestId": "req-api",
                "type": "Fetch",
                "request": { "url": "https://example.com/api/units" }
            }),
        );
        // Image & analytics beacon XHR do not count toward critical_inflight
        send(
            "Network.requestWillBeSent",
            json!({
                "requestId": "req-img",
                "type": "Image",
                "request": { "url": "https://example.com/hero.jpg" }
            }),
        );
        send(
            "Network.requestWillBeSent",
            json!({
                "requestId": "req-ga",
                "type": "XHR",
                "request": { "url": "https://www.google-analytics.com/g/collect?v=2" }
            }),
        );
        assert_eq!(tracker.critical_inflight_and_quiet().0, 2);

        send(
            "Network.loadingFinished",
            json!({ "requestId": "req-js", "encodedDataLength": 2048 }),
        );
        send(
            "Network.loadingFinished",
            json!({ "requestId": "req-api", "encodedDataLength": 512 }),
        );
        assert_eq!(tracker.critical_inflight_and_quiet().0, 0);
    }

    #[test]
    fn cdp_fast_path_skips_ignored_events_and_keeps_responses_and_handled_events() {
        assert!(super::is_relevant_cdp_frame(r#"{"id":42,"result":{}}"#));
        assert!(super::is_relevant_cdp_frame(
            r#"{"method":"Network.requestWillBeSent","params":{},"sessionId":"S1"}"#
        ));
        assert!(super::is_relevant_cdp_frame(
            r#"{"method":"Fetch.requestPaused","params":{},"sessionId":"S1"}"#
        ));
        assert!(!super::is_relevant_cdp_frame(
            r#"{"method":"Network.dataReceived","params":{"dataLength":16384},"sessionId":"S1"}"#
        ));
        assert!(!super::is_relevant_cdp_frame(
            r#"{"method":"Runtime.consoleAPICalled","params":{},"sessionId":"S1"}"#
        ));
    }
}
