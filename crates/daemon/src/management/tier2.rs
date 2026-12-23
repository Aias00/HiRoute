//! Managed optional observations admitted through the authenticated workload.
use hiroute_management_rpc::tier2::{Tier2Receiver, Tier2ReceiverLimits};
use hiroute_management_storage::{
    observation_query::tier2::PgTier2Store, snapshot::PgGatewaySnapshots,
};
use std::sync::Arc;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tier2Deployment {
    pub managed_capture: bool,
    pub max_batch_records: usize,
    pub max_batch_bytes: usize,
    pub max_in_flight: usize,
    pub timeout_ms: u64,
}

fn limits(config: &Tier2Deployment) -> Tier2ReceiverLimits {
    Tier2ReceiverLimits {
        max_batch_records: config.max_batch_records,
        max_batch_bytes: config.max_batch_bytes,
        max_in_flight: config.max_in_flight,
        timeout: std::time::Duration::from_millis(config.timeout_ms),
    }
}

pub(super) fn read_direct_receiver(
    config: &Tier2Deployment,
    snapshots: PgGatewaySnapshots,
) -> Result<Tier2Receiver, String> {
    if !config.managed_capture {
        return Err("Tier2 requires managed_capture".into());
    }
    let store = Arc::new(
        PgTier2Store::new_managed(snapshots).map_err(|_| "management Tier2 storage unavailable")?,
    );
    Tier2Receiver::new_direct_managed(store, limits(config))
        .map_err(|_| "management Tier2 direct policy invalid".into())
}
