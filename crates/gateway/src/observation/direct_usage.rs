//! Bounded, volatile Tier 1 delivery with immutable retry batches.
#[path = "direct_usage/metrics.rs"]
mod metrics;
#[path = "direct_usage/record.rs"]
mod record;
#[path = "direct_usage/reporter.rs"]
mod reporter;
pub use metrics::DirectUsageMetrics;
pub(crate) use reporter::run_direct_reporter_with_drain;
pub use reporter::{DirectUsageReportPort, ReportErrorKind};

use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock, TryLockError};
use std::time::Instant;

use hiroute_control_protocol::v1::{InstanceIdentity, ReportUsageBatchRequest, UsageRecord};
use tokio::sync::Notify;

use super::{
    GatewayObservationSinks, ObservationAck, ObservationNack, ObservationRecord,
    ObservationRecordSink, accounted_acknowledgement,
};

pub const DEFAULT_MAX_BYTES: usize = 33_554_432;
pub const DEFAULT_MAX_BATCHES: usize = 4096;
const BATCH_RECORD_LIMIT: usize = 32;
const BATCH_BYTES_LIMIT: usize = 256 * 1024;

struct DirectBatch {
    id: u64,
    workspace: String,
    control_epoch: String,
    records: Vec<UsageRecord>,
    wire_bytes: usize,
    memory_bytes: usize,
    batch_id: OnceLock<String>,
    created_at: Instant,
}

impl DirectBatch {
    fn batch_id(&self) -> &str {
        self.batch_id
            .get_or_init(|| record::batch_id(&self.workspace, &self.control_epoch, &self.records))
    }

    fn request(&self, instance: &InstanceIdentity) -> ReportUsageBatchRequest {
        ReportUsageBatchRequest {
            instance: Some(instance.clone()),
            control_epoch: self.control_epoch.clone(),
            batch_id: self.batch_id().to_owned(),
            records: self.records.clone(),
        }
    }
}

struct QueuedBatch {
    batch: Arc<DirectBatch>,
    sealed: bool,
    in_flight: bool,
}

#[derive(Default)]
struct QueueState {
    batches: VecDeque<QueuedBatch>,
    bytes: usize,
    next_id: u64,
    closed: bool,
}

/// The foreground sink uses `try_lock` and never waits for delivery or capacity.
/// An admitted batch remains immutable after its first reporting attempt.
pub struct DirectUsageBuffer {
    state: Mutex<QueueState>,
    metrics: Arc<DirectUsageMetrics>,
    wake: Notify,
    reporter_running: AtomicBool,
    max_bytes: usize,
    max_batches: usize,
}

impl Default for DirectUsageBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_BYTES, DEFAULT_MAX_BATCHES)
    }
}

impl DirectUsageBuffer {
    pub fn new(max_bytes: usize, max_batches: usize) -> Self {
        Self {
            state: Mutex::default(),
            metrics: Arc::default(),
            wake: Notify::new(),
            reporter_running: AtomicBool::new(false),
            max_bytes,
            max_batches,
        }
    }

    pub fn metrics(&self) -> Arc<DirectUsageMetrics> {
        self.metrics.clone()
    }

    pub(super) fn sinks(self: &Arc<Self>) -> GatewayObservationSinks {
        let mut sinks = GatewayObservationSinks::discard();
        sinks.execution_fact = self.clone();
        sinks.run_relation = self.clone();
        sinks.native_continuation = self.clone();
        sinks
    }

    /// Number of retained records, including an outstanding report.
    #[cfg(test)]
    fn pending_records(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .batches
            .iter()
            .map(|queued| queued.batch.records.len())
            .sum()
    }

    /// Atomically closes admission and accounts every remaining record after
    /// the shutdown delivery deadline. Late producer deliveries remain closed.
    pub(crate) fn discard_pending(&self) -> usize {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.closed = true;
        let records = state
            .batches
            .iter()
            .map(|queued| queued.batch.records.len())
            .sum();
        self.metrics.dropped(records, state.batches.len());
        state.batches.clear();
        state.bytes = 0;
        self.sync_metrics(&state);
        records
    }

    fn enqueue(&self, observation: &ObservationRecord) {
        if observation.is_gap_heartbeat() {
            return;
        }
        let Some(usage) = record::capture(observation) else {
            self.metrics.rejected();
            return;
        };
        self.enqueue_usage(usage);
    }

    fn enqueue_usage(&self, usage: UsageRecord) {
        let Some(version) = usage.bundle_version.as_ref() else {
            return;
        };
        let workspace = version.workspace_id.clone();
        let epoch = version.control_epoch.clone();
        let wire_bytes = record::encode(&usage).len();
        let heap_bytes = record::heap_bytes(&usage);
        let batch_memory = batch_header_bytes(&workspace, &epoch)
            .saturating_add(std::mem::size_of::<UsageRecord>())
            .saturating_add(heap_bytes);
        // An individually oversized record cannot displace the healthy backlog.
        if batch_memory > self.max_bytes || self.max_batches == 0 {
            self.metrics.dropped(1, 1);
            self.wake.notify_one();
            return;
        }
        let mut state = match self.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => {
                self.metrics.dropped(1, 1);
                self.wake.notify_one();
                return;
            }
        };
        if state.closed {
            self.metrics.dropped(1, 1);
            return;
        }
        let append = state.batches.back().is_some_and(|queued| {
            !queued.sealed
                && queued.batch.workspace == workspace
                && queued.batch.control_epoch == epoch
                && queued.batch.records.len() < BATCH_RECORD_LIMIT
                && queued.batch.wire_bytes.saturating_add(wire_bytes) <= BATCH_BYTES_LIMIT
        });
        let added_memory = if append {
            let queued = state.batches.back_mut().expect("checked tail");
            let batch = Arc::get_mut(&mut queued.batch).expect("unsealed batch has one owner");
            let capacity = batch.records.capacity();
            batch.records.reserve_exact(1);
            let added = heap_bytes.saturating_add(
                (batch.records.capacity() - capacity) * std::mem::size_of::<UsageRecord>(),
            );
            batch.records.push(usage);
            batch.wire_bytes = batch.wire_bytes.saturating_add(wire_bytes);
            batch.memory_bytes = batch.memory_bytes.saturating_add(added);
            added
        } else {
            let id = state.next_id;
            state.next_id = state.next_id.wrapping_add(1);
            state.batches.push_back(QueuedBatch {
                batch: Arc::new(DirectBatch {
                    id,
                    workspace,
                    control_epoch: epoch,
                    records: vec![usage],
                    wire_bytes,
                    memory_bytes: batch_memory,
                    batch_id: OnceLock::new(),
                    created_at: Instant::now(),
                }),
                sealed: false,
                in_flight: false,
            });
            batch_memory
        };
        state.bytes = state.bytes.saturating_add(added_memory);
        while state.bytes > self.max_bytes || state.batches.len() > self.max_batches {
            // Every in-flight payload remains owned by a network future. Pick
            // the oldest queued payload that can be reclaimed immediately.
            let Some(index) = state.batches.iter().position(|queued| !queued.in_flight) else {
                break;
            };
            let evicted = state.batches.remove(index).expect("located queued batch");
            state.bytes = state.bytes.saturating_sub(evicted.batch.memory_bytes);
            self.metrics.dropped(evicted.batch.records.len(), 1);
        }
        self.sync_metrics(&state);
        drop(state);
        self.wake.notify_one();
    }

    fn sync_metrics(&self, state: &QueueState) {
        self.metrics.queue(
            state.batches.len(),
            state.bytes,
            state.batches.front().map(|queued| queued.batch.created_at),
        );
    }

    fn next_batch(&self, workspace: &str, epoch: &str) -> Option<Arc<DirectBatch>> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let queued = state.batches.iter_mut().find(|queued| {
            queued.batch.workspace == workspace && queued.batch.control_epoch == epoch
        })?;
        queued.sealed = true;
        queued.in_flight = true;
        // The payload copy and content hash happen after releasing this lock.
        Some(queued.batch.clone())
    }

    fn settle(&self, id: u64, remove: bool) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let Some(index) = state
            .batches
            .iter()
            .position(|queued| queued.batch.id == id)
        else {
            return;
        };
        if remove {
            let queued = state.batches.remove(index).expect("located batch");
            state.bytes = state.bytes.saturating_sub(queued.batch.memory_bytes);
        } else {
            state.batches[index].in_flight = false;
        }
        self.sync_metrics(&state);
    }

    fn is_empty(&self) -> bool {
        self.metrics.queue_batches() == 0
    }
}

fn batch_header_bytes(workspace: &String, epoch: &String) -> usize {
    std::mem::size_of::<DirectBatch>()
        + std::mem::size_of::<QueuedBatch>()
        + 2 * std::mem::size_of::<usize>()
        + workspace.capacity()
        + epoch.capacity()
        + 64
}

impl ObservationRecordSink for DirectUsageBuffer {
    fn deliver(&self, record: &ObservationRecord) -> Result<ObservationAck, ObservationNack> {
        self.enqueue(record);
        Ok(accounted_acknowledgement(record))
    }

    fn deliver_batch(
        &self,
        records: &[ObservationRecord],
    ) -> Vec<Result<ObservationAck, ObservationNack>> {
        records.iter().map(|record| self.deliver(record)).collect()
    }
}

#[cfg(test)]
#[path = "direct_usage/tests.rs"]
mod tests;
