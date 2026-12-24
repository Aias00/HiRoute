//! Workload-authenticated loss-tolerant usage ingestion.
use crate::{ManagementHandlers, WorkloadIdentity, review::ProcessEpochValidation};
use hiroute_control_protocol::v1::{
    BundleVersion, ReportUsageBatchRequest, ReportUsageBatchResponse, SyncConfigRequest,
    SyncConfigResponse,
};
use hiroute_management_storage::{PgPool, tier1::ReportError};
use std::{future::Future, sync::Arc};
use tonic::Status;

#[derive(Clone)]
pub struct UsageReceiver {
    pool: PgPool,
    scope: Arc<(String, String)>,
}
impl UsageReceiver {
    pub fn new_direct(pool: PgPool, workspace: String, control_epoch: String) -> Self {
        Self {
            pool,
            scope: Arc::new((workspace, control_epoch)),
        }
    }
    pub fn with_sync_config<S, F>(self, sync: S) -> impl ManagementHandlers
    where
        S: Fn(WorkloadIdentity, SyncConfigRequest) -> F + Send + Sync + 'static,
        F: Future<Output = Result<SyncConfigResponse, Status>> + Send,
    {
        UsageHandlers { usage: self, sync }
    }
    pub(crate) fn authorize_wire_source(&self, source: &BundleVersion) -> Result<(), Status> {
        if source.workspace_id != self.scope.0 || source.control_epoch != self.scope.1 {
            return Err(quarantined());
        }
        Ok(())
    }
    pub async fn report_usage_batch(
        &self,
        caller: WorkloadIdentity,
        request: ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, Status> {
        authorize_direct(&caller, &request, &self.scope.1)?;
        self.pool
            .commit_direct_tier1_batch(&self.scope.0, &self.scope.1, &request)
            .await
            .map_err(direct_report_status)
    }
}
fn quarantined() -> Status {
    Status::failed_precondition("usage generation quarantined")
}

struct UsageHandlers<S> {
    usage: UsageReceiver,
    sync: S,
}

#[tonic::async_trait]
impl<S, F> ManagementHandlers for UsageHandlers<S>
where
    S: Fn(WorkloadIdentity, SyncConfigRequest) -> F + Send + Sync + 'static,
    F: Future<Output = Result<SyncConfigResponse, Status>> + Send,
{
    async fn sync_config(
        &self,
        caller: WorkloadIdentity,
        request: SyncConfigRequest,
    ) -> Result<SyncConfigResponse, Status> {
        (self.sync)(caller, request).await
    }

    async fn report_usage_batch(
        &self,
        caller: WorkloadIdentity,
        request: ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, Status> {
        self.usage.report_usage_batch(caller, request).await
    }
}

fn direct_report_status(error: ReportError) -> Status {
    match error {
        ReportError::InvalidRecord => Status::invalid_argument("invalid direct Tier 1 report"),
        ReportError::WrongScope => quarantined(),
        ReportError::DataLoss => {
            eprintln!("management direct Tier 1 report rejected: conflicting durable event");
            Status::already_exists("conflicting durable Tier 1 event")
        }
        ReportError::Storage(_) => Status::unavailable("Tier 1 commit unconfirmed"),
    }
}

fn authorize_direct(
    caller: &WorkloadIdentity,
    request: &ReportUsageBatchRequest,
    control_epoch: &str,
) -> Result<(), Status> {
    let instance = request
        .instance
        .as_ref()
        .ok_or_else(|| Status::unauthenticated("missing workload identity"))?;
    if !caller.matches_instance(instance, ProcessEpochValidation::Bounded) {
        return Err(Status::permission_denied("workload identity mismatch"));
    }
    if request.control_epoch != control_epoch {
        return Err(quarantined());
    }
    if request.batch_id.is_empty() || request.records.is_empty() {
        return Err(Status::invalid_argument("invalid direct Tier 1 report"));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
