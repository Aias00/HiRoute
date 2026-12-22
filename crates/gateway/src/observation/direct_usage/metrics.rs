use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// In-memory counters and gauges. Scraping performs no filesystem operations.
pub struct DirectUsageMetrics {
    batches: AtomicUsize,
    bytes: AtomicUsize,
    origin: Instant,
    oldest: AtomicU64,
    retries: AtomicU64,
    rejected: AtomicU64,
    dropped_records: AtomicU64,
    dropped_batches: AtomicU64,
    last_ack: AtomicU64,
}

impl DirectUsageMetrics {
    pub fn render_prometheus(&self) -> String {
        let stamp = self.oldest.load(Ordering::Relaxed);
        let oldest = if stamp == 0 {
            0.0
        } else {
            self.origin.elapsed().as_secs_f64() - (stamp - 1) as f64 / 1_000_000_000.0
        }
        .max(0.0);
        format!(
            "# TYPE hiroute_usage_queue_batches gauge\nhiroute_usage_queue_batches {}\n\
# TYPE hiroute_usage_queue_bytes gauge\nhiroute_usage_queue_bytes {}\n\
# TYPE hiroute_usage_oldest_batch_age_seconds gauge\nhiroute_usage_oldest_batch_age_seconds {}\n\
# TYPE hiroute_usage_retries_total counter\nhiroute_usage_retries_total {}\n\
# TYPE hiroute_usage_rejected_total counter\nhiroute_usage_rejected_total {}\n\
# TYPE hiroute_usage_dropped_total counter\nhiroute_usage_dropped_total{{unit=\"records\"}} {}\nhiroute_usage_dropped_total{{unit=\"batches\"}} {}\n\
# TYPE hiroute_usage_last_ack_timestamp_seconds gauge\nhiroute_usage_last_ack_timestamp_seconds {}\n",
            self.queue_batches(),
            self.queue_bytes(),
            oldest,
            self.retries_total(),
            self.rejected_total(),
            self.dropped_total(),
            self.dropped_batches_total(),
            self.last_ack.load(Ordering::Relaxed),
        )
    }
    pub fn queue_batches(&self) -> usize {
        self.batches.load(Ordering::Relaxed)
    }
    pub fn queue_bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }
    pub fn retries_total(&self) -> u64 {
        self.retries.load(Ordering::Relaxed)
    }
    pub fn rejected_total(&self) -> u64 {
        self.rejected.load(Ordering::Relaxed)
    }
    pub fn dropped_total(&self) -> u64 {
        self.dropped_records.load(Ordering::Relaxed)
    }
    pub fn dropped_batches_total(&self) -> u64 {
        self.dropped_batches.load(Ordering::Relaxed)
    }
    pub(super) fn queue(&self, batches: usize, bytes: usize, oldest: Option<Instant>) {
        self.batches.store(batches, Ordering::Relaxed);
        self.bytes.store(bytes, Ordering::Relaxed);
        let stamp = oldest.map_or(0, |time| {
            time.saturating_duration_since(self.origin)
                .as_nanos()
                .min((u64::MAX - 1) as u128) as u64
                + 1
        });
        self.oldest.store(stamp, Ordering::Relaxed);
    }
    pub(super) fn dropped(&self, records: usize, batches: usize) {
        self.dropped_records
            .fetch_add(records as u64, Ordering::Relaxed);
        self.dropped_batches
            .fetch_add(batches as u64, Ordering::Relaxed);
    }
    pub(super) fn rejected(&self) {
        self.rejected.fetch_add(1, Ordering::Relaxed);
    }
    pub(super) fn retry(&self) {
        self.retries.fetch_add(1, Ordering::Relaxed);
    }
    pub(super) fn ack(&self) {
        self.last_ack.store(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            Ordering::Relaxed,
        );
    }
}

impl Default for DirectUsageMetrics {
    fn default() -> Self {
        Self {
            batches: AtomicUsize::new(0),
            bytes: AtomicUsize::new(0),
            origin: Instant::now(),
            oldest: AtomicU64::new(0),
            retries: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            dropped_records: AtomicU64::new(0),
            dropped_batches: AtomicU64::new(0),
            last_ack: AtomicU64::new(0),
        }
    }
}
