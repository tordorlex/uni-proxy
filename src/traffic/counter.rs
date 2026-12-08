use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Http,
    Sse,
    WebSocket,
}

impl Protocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Sse => "sse",
            Self::WebSocket => "websocket",
        }
    }

    pub fn from_db(value: &str) -> Self {
        match value {
            "sse" => Self::Sse,
            "websocket" => Self::WebSocket,
            _ => Self::Http,
        }
    }
}

impl std::fmt::Display for Protocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BucketKey {
    pub bucket_start: i64,
    pub target_id: u64,
    pub protocol: Protocol,
}

#[derive(Debug)]
struct Bucket {
    upload: AtomicU64,
    download: AtomicU64,
    requests: AtomicU64,
}

impl Bucket {
    fn new() -> Self {
        Self {
            upload: AtomicU64::new(0),
            download: AtomicU64::new(0),
            requests: AtomicU64::new(0),
        }
    }
}

/// One persisted aggregate row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsageDelta {
    pub bucket_start: i64,
    pub target: String,
    pub protocol: Protocol,
    pub upload_bytes: u64,
    pub download_bytes: u64,
    pub requests: u64,
}

/// Per-request counter handle shared by request/response body wrappers.
#[derive(Clone, Debug)]
pub struct TrafficHandle {
    collector: Arc<CollectorInner>,
    bucket: Arc<Bucket>,
    target: Arc<str>,
    protocol: Protocol,
}

impl TrafficHandle {
    pub fn add_upload(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let bytes = bytes as u64;
        self.bucket.upload.fetch_add(bytes, Ordering::Relaxed);
        self.collector
            .total_upload
            .fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn add_download(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let bytes = bytes as u64;
        self.bucket.download.fetch_add(bytes, Ordering::Relaxed);
        self.collector
            .total_download
            .fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn target(&self) -> &str {
        &self.target
    }

    pub fn protocol(&self) -> Protocol {
        self.protocol
    }
}

/// Keeps live connection gauges correct until the response body or tunnel is
/// finished. Dropping it is the only way to decrement the gauges.
#[derive(Debug)]
pub struct ActiveGuard {
    collector: Arc<CollectorInner>,
    protocol: Protocol,
}

impl ActiveGuard {
    pub fn protocol(&self) -> Protocol {
        self.protocol
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.collector.active_total.fetch_sub(1, Ordering::Relaxed);
        match self.protocol {
            Protocol::Http => {
                self.collector.active_http.fetch_sub(1, Ordering::Relaxed);
            }
            Protocol::Sse => {
                self.collector.active_sse.fetch_sub(1, Ordering::Relaxed);
            }
            Protocol::WebSocket => {
                self.collector
                    .active_websocket
                    .fetch_sub(1, Ordering::Relaxed);
            }
        }
    }
}

#[derive(Debug)]
struct RateWindow {
    last: Instant,
    count: u64,
    last_rate: f64,
}

#[derive(Debug)]
struct CollectorInner {
    buckets: Mutex<HashMap<BucketKey, Arc<Bucket>>>,
    targets: Mutex<HashMap<u64, Arc<str>>>,
    target_ids: Mutex<HashMap<Arc<str>, u64>>,
    next_target_id: AtomicU64,
    active_total: AtomicU64,
    active_http: AtomicU64,
    active_sse: AtomicU64,
    active_websocket: AtomicU64,
    total_upload: AtomicU64,
    total_download: AtomicU64,
    total_requests: AtomicU64,
    rate: Mutex<RateWindow>,
    started_at: Instant,
    started_wall: DateTime<Utc>,
}

/// In-memory atomic traffic collector. Database writes happen in the
/// background flush task, never on the request path.
#[derive(Debug, Clone)]
pub struct TrafficCollector {
    inner: Arc<CollectorInner>,
}

impl Default for TrafficCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl TrafficCollector {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(CollectorInner {
                buckets: Mutex::new(HashMap::new()),
                targets: Mutex::new(HashMap::new()),
                target_ids: Mutex::new(HashMap::new()),
                next_target_id: AtomicU64::new(1),
                active_total: AtomicU64::new(0),
                active_http: AtomicU64::new(0),
                active_sse: AtomicU64::new(0),
                active_websocket: AtomicU64::new(0),
                total_upload: AtomicU64::new(0),
                total_download: AtomicU64::new(0),
                total_requests: AtomicU64::new(0),
                rate: Mutex::new(RateWindow {
                    last: Instant::now(),
                    count: 0,
                    last_rate: 0.0,
                }),
                started_at: Instant::now(),
                started_wall: Utc::now(),
            }),
        }
    }

    /// Register a request and return its byte-counting handle plus the active
    /// connection guard.
    pub fn record_request(&self, target: &str, protocol: Protocol) -> (TrafficHandle, ActiveGuard) {
        let bucket_start = minute_bucket(Utc::now());
        let target_id = self.target_id(target);
        let key = BucketKey {
            bucket_start,
            target_id,
            protocol,
        };
        let bucket = {
            let mut buckets = self.inner.buckets.lock().expect("traffic bucket lock");
            buckets
                .entry(key)
                .or_insert_with(|| Arc::new(Bucket::new()))
                .clone()
        };
        bucket.requests.fetch_add(1, Ordering::Relaxed);
        self.inner.total_requests.fetch_add(1, Ordering::Relaxed);
        {
            let mut rate = self.inner.rate.lock().expect("traffic rate lock");
            rate.count = rate.count.saturating_add(1);
        }

        self.inner.active_total.fetch_add(1, Ordering::Relaxed);
        match protocol {
            Protocol::Http => {
                self.inner.active_http.fetch_add(1, Ordering::Relaxed);
            }
            Protocol::Sse => {
                self.inner.active_sse.fetch_add(1, Ordering::Relaxed);
            }
            Protocol::WebSocket => {
                self.inner.active_websocket.fetch_add(1, Ordering::Relaxed);
            }
        }

        let target: Arc<str> = self.target_name(target_id);
        let handle = TrafficHandle {
            collector: self.inner.clone(),
            bucket,
            target,
            protocol,
        };
        let guard = ActiveGuard {
            collector: self.inner.clone(),
            protocol,
        };
        (handle, guard)
    }

    fn target_id(&self, target: &str) -> u64 {
        let mut ids = self.inner.target_ids.lock().expect("traffic target lock");
        if let Some(id) = ids.get(target) {
            return *id;
        }
        let id = self.inner.next_target_id.fetch_add(1, Ordering::Relaxed);
        let name: Arc<str> = Arc::from(target);
        ids.insert(name.clone(), id);
        self.inner
            .targets
            .lock()
            .expect("traffic target names lock")
            .insert(id, name);
        id
    }

    fn target_name(&self, id: u64) -> Arc<str> {
        self.inner
            .targets
            .lock()
            .expect("traffic target names lock")
            .get(&id)
            .cloned()
            .unwrap_or_else(|| Arc::from("unknown"))
    }

    fn target_string(&self, id: u64) -> String {
        self.target_name(id).to_string()
    }

    pub fn flush_pending(&self) -> Vec<UsageDelta> {
        let mut buckets = self.inner.buckets.lock().expect("traffic bucket lock");
        let current_minute = minute_bucket(Utc::now());
        let mut out = Vec::with_capacity(buckets.len());
        let mut remove = Vec::new();

        for (key, bucket) in buckets.iter() {
            let upload = bucket.upload.swap(0, Ordering::Relaxed);
            let download = bucket.download.swap(0, Ordering::Relaxed);
            let requests = bucket.requests.swap(0, Ordering::Relaxed);
            if upload == 0 && download == 0 && requests == 0 {
                // Keep buckets belonging to the current/previous minute because
                // live request handles may still write to them.
                if key.bucket_start < current_minute - 60 && Arc::strong_count(bucket) == 1 {
                    remove.push(*key);
                }
                continue;
            }
            out.push(UsageDelta {
                bucket_start: key.bucket_start,
                target: self.target_string(key.target_id),
                protocol: key.protocol,
                upload_bytes: upload,
                download_bytes: download,
                requests,
            });
        }

        for key in remove {
            buckets.remove(&key);
        }
        out
    }

    /// Put a failed batch back so a later flush can retry it.
    pub fn restore_pending(&self, deltas: Vec<UsageDelta>) {
        if deltas.is_empty() {
            return;
        }
        let mut buckets = self.inner.buckets.lock().expect("traffic bucket lock");
        for delta in deltas {
            let target_id = self.target_id(&delta.target);
            let key = BucketKey {
                bucket_start: delta.bucket_start,
                target_id,
                protocol: delta.protocol,
            };
            let bucket = buckets
                .entry(key)
                .or_insert_with(|| Arc::new(Bucket::new()));
            bucket
                .upload
                .fetch_add(delta.upload_bytes, Ordering::Relaxed);
            bucket
                .download
                .fetch_add(delta.download_bytes, Ordering::Relaxed);
            bucket.requests.fetch_add(delta.requests, Ordering::Relaxed);
        }
    }

    pub fn live_snapshot(&self) -> LiveSnapshot {
        let requests_per_sec = {
            let mut rate = self.inner.rate.lock().expect("traffic rate lock");
            let elapsed = rate.last.elapsed();
            if elapsed >= Duration::from_millis(500) {
                let value = rate.count as f64 / elapsed.as_secs_f64();
                rate.last = Instant::now();
                rate.count = 0;
                rate.last_rate = value;
                value
            } else {
                rate.last_rate
            }
        };

        LiveSnapshot {
            active_connections: self.inner.active_total.load(Ordering::Relaxed),
            active_http: self.inner.active_http.load(Ordering::Relaxed),
            active_sse: self.inner.active_sse.load(Ordering::Relaxed),
            active_websocket: self.inner.active_websocket.load(Ordering::Relaxed),
            requests_total: self.inner.total_requests.load(Ordering::Relaxed),
            upload_bytes_total: self.inner.total_upload.load(Ordering::Relaxed),
            download_bytes_total: self.inner.total_download.load(Ordering::Relaxed),
            requests_per_sec: (requests_per_sec * 100.0).round() / 100.0,
            uptime_secs: self.inner.started_at.elapsed().as_secs(),
            started_at: self.inner.started_wall.timestamp(),
        }
    }

    /// Non-destructive active-connection gauges.
    pub fn gauges(&self) -> ActiveGauges {
        ActiveGauges {
            total: self.inner.active_total.load(Ordering::Relaxed),
            http: self.inner.active_http.load(Ordering::Relaxed),
            sse: self.inner.active_sse.load(Ordering::Relaxed),
            websocket: self.inner.active_websocket.load(Ordering::Relaxed),
        }
    }

    /// Non-destructive counters; used for diagnostics without resetting rates.
    pub fn totals(&self) -> (u64, u64, u64) {
        (
            self.inner.total_upload.load(Ordering::Relaxed),
            self.inner.total_download.load(Ordering::Relaxed),
            self.inner.total_requests.load(Ordering::Relaxed),
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ActiveGauges {
    pub total: u64,
    pub http: u64,
    pub sse: u64,
    pub websocket: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LiveSnapshot {
    pub active_connections: u64,
    pub active_http: u64,
    pub active_sse: u64,
    pub active_websocket: u64,
    pub requests_total: u64,
    pub upload_bytes_total: u64,
    pub download_bytes_total: u64,
    pub requests_per_sec: f64,
    pub uptime_secs: u64,
    pub started_at: i64,
}

pub fn minute_bucket(now: DateTime<Utc>) -> i64 {
    now.timestamp().div_euclid(60) * 60
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_aggregate_and_reset() {
        let collector = TrafficCollector::new();
        let (handle, _guard) = collector.record_request("api.example.com", Protocol::Http);
        handle.add_upload(10);
        handle.add_download(20);
        let (handle2, _guard2) = collector.record_request("api.example.com", Protocol::Http);
        handle2.add_upload(5);

        let snapshot = collector.live_snapshot();
        assert_eq!(snapshot.active_connections, 2);
        assert_eq!(snapshot.active_http, 2);
        assert_eq!(snapshot.upload_bytes_total, 15);
        assert_eq!(snapshot.download_bytes_total, 20);
        assert_eq!(snapshot.requests_total, 2);

        let drained = collector.flush_pending();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].upload_bytes, 15);
        assert_eq!(drained[0].download_bytes, 20);
        assert_eq!(drained[0].requests, 2);

        let drained = collector.flush_pending();
        assert!(drained.is_empty());
    }

    #[test]
    fn active_guard_decrements_protocol_gauge() {
        let collector = TrafficCollector::new();
        let (_handle, guard) = collector.record_request("x", Protocol::Sse);
        assert_eq!(collector.live_snapshot().active_sse, 1);
        drop(guard);
        assert_eq!(collector.live_snapshot().active_sse, 0);
    }

    #[test]
    fn restore_after_failed_flush() {
        let collector = TrafficCollector::new();
        let (handle, _guard) = collector.record_request("x", Protocol::Http);
        handle.add_upload(7);
        let drained = collector.flush_pending();
        collector.restore_pending(drained.clone());
        assert_eq!(collector.flush_pending(), drained);
    }
}
