//! Authenticated usage delivery follows the Gateway listener lifecycle.
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use hiroute_control_protocol::loss::v1::{ReportLossEvidenceRequest, ReportLossEvidenceResponse};
use hiroute_control_protocol::v1::{
    InstanceIdentity, ReportUsageBatchRequest, ReportUsageBatchResponse,
};
use pingora_core::{server::ShutdownWatch, services::background::BackgroundService};
use tokio::sync::watch;

use super::{UsageDelivery, channel::ManagementChannel};
use crate::server::core_runtime::observation::direct_usage::{
    DirectUsageBuffer, DirectUsageReportPort, ReportErrorKind, run_direct_reporter_with_drain,
};
use crate::server::core_runtime::observation::wal::{
    loss::{LossReportPort, run_loss_reporter},
    reporter::{
        ReportGeneration, ReportUnavailable, ReporterDrain, UsageReportPort,
        run_reporter_with_drain,
    },
};

#[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
#[path = "loss_metadata.rs"]
mod loss_metadata;
#[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
#[path = "usage_metadata.rs"]
pub(super) mod metadata;

impl ManagementChannel {
    async fn submit_usage_batch(
        &self,
        batch: ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, ReportErrorKind> {
        #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
        let observation = metadata::Observation::start(&batch);
        let (mut client, request) = match self.prepare(batch).await {
            Ok(value) => value,
            Err(_) => {
                #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
                if let Some(observation) = observation {
                    observation.finish("prepare_error", None, None);
                }
                return Err(ReportErrorKind::Retryable);
            }
        };
        #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
        if let Some(observation) = observation.as_ref() {
            observation.dispatched();
        }
        let result = client.report_usage_batch(request).await;
        #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
        if let Some(observation) = observation {
            match &result {
                Ok(response) => {
                    observation.finish("response_received", Some(response.get_ref()), None)
                }
                Err(error) => {
                    observation.finish("rpc_error", None, Some(&format!("{:?}", error.code())))
                }
            }
        }
        result
            .map(tonic::Response::into_inner)
            .map_err(|status| report_error_kind(status.code()))
    }
}

fn report_error_kind(code: tonic::Code) -> ReportErrorKind {
    match code {
        tonic::Code::InvalidArgument | tonic::Code::AlreadyExists | tonic::Code::DataLoss => {
            ReportErrorKind::Rejected
        }
        _ => ReportErrorKind::Retryable,
    }
}

#[async_trait]
impl UsageReportPort for ManagementChannel {
    async fn report_usage_batch(
        &self,
        batch: ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, ReportUnavailable> {
        self.submit_usage_batch(batch)
            .await
            .map_err(|_| ReportUnavailable)
    }
}

#[async_trait]
impl DirectUsageReportPort for ManagementChannel {
    async fn report_direct_usage_batch(
        &self,
        batch: ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, ReportErrorKind> {
        self.submit_usage_batch(batch).await
    }
}

#[async_trait]
impl LossReportPort for ManagementChannel {
    async fn report_loss_evidence(
        &self,
        evidence: ReportLossEvidenceRequest,
    ) -> Result<ReportLossEvidenceResponse, ReportUnavailable> {
        #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
        let observation = loss_metadata::Observation::start(&evidence);
        let (channel, request) = match self.prepare_rpc(evidence).await {
            Ok(value) => value,
            Err(_) => {
                #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
                if let Some(observation) = observation {
                    observation.finish("prepare_error", None, None);
                }
                return Err(ReportUnavailable);
            }
        };
        #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
        if let Some(observation) = observation.as_ref() {
            observation.dispatched();
        }
        let result = hiroute_control_protocol::loss::v1::gateway_loss_report_client::GatewayLossReportClient::new(channel)
            .report_loss_evidence(request)
            .await;
        #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
        if let Some(observation) = observation {
            match &result {
                Ok(response) => {
                    observation.finish("response_received", Some(response.get_ref()), None)
                }
                Err(error) => {
                    observation.finish("rpc_error", None, Some(&format!("{:?}", error.code())))
                }
            }
        }
        result
            .map(tonic::Response::into_inner)
            .map_err(|_| ReportUnavailable)
    }
}

pub(in crate::server) struct UsageService {
    pub(super) delivery: UsageDelivery,
    pub(super) channel: ManagementChannel,
    pub(super) identity: InstanceIdentity,
    pub(super) generations: watch::Receiver<Option<ReportGeneration>>,
    pub(super) drain: Arc<ReporterDrain>,
}

pub(in crate::server) struct UsageDrain {
    pub(in crate::server) reporter: Arc<ReporterDrain>,
    pub(in crate::server) direct: Option<Arc<DirectUsageBuffer>>,
}

impl UsageService {
    pub(in crate::server) fn drain_handle(&self) -> UsageDrain {
        UsageDrain {
            reporter: self.drain.clone(),
            direct: match &self.delivery {
                UsageDelivery::Wal(_) => None,
                UsageDelivery::Direct(buffer) => Some(buffer.clone()),
            },
        }
    }

    pub(in crate::server) fn service_name(&self) -> &'static str {
        match &self.delivery {
            UsageDelivery::Wal(_) => "management WAL reporting",
            UsageDelivery::Direct(_) => "management direct usage reporting",
        }
    }

    async fn run(&self) {
        match &self.delivery {
            UsageDelivery::Wal(wal) => {
                let delivery = async {
                    if let Err(error) = run_reporter_with_drain(
                        wal.clone(),
                        self.identity.clone(),
                        self.generations.clone(),
                        Arc::new(self.channel.clone()),
                        self.drain.clone(),
                    )
                    .await
                    {
                        eprintln!("gateway WAL reporting stopped: {error}");
                    }
                };
                let losses = async {
                    if let Err(error) = run_loss_reporter(
                        wal.clone(),
                        self.identity.clone(),
                        self.generations.clone(),
                        Arc::new(self.channel.clone()),
                    )
                    .await
                    {
                        eprintln!("gateway loss reporting stopped: {error}");
                    }
                };
                // Keep loss reporting alive independently of the WAL reporter.
                tokio::join!(delivery, losses);
            }
            UsageDelivery::Direct(buffer) => {
                if let Err(error) = run_direct_reporter_with_drain(
                    buffer.clone(),
                    self.identity.clone(),
                    self.generations.clone(),
                    Arc::new(self.channel.clone()),
                    self.drain.clone(),
                )
                .await
                {
                    eprintln!("gateway direct usage reporting stopped: {error}");
                }
            }
        }
    }
}

impl UsageDrain {
    pub(in crate::server) async fn finish(&self, window: Duration) -> String {
        let empty = self.reporter.drain(window).await;
        match &self.direct {
            Some(buffer) => match buffer.discard_pending() {
                0 => "direct_usage=flushed".into(),
                count => format!("direct_usage=dropped:{count}"),
            },
            None if empty => "wal=empty".into(),
            None => "wal=retained".into(),
        }
    }
}

#[async_trait]
impl BackgroundService for UsageService {
    async fn start(&self, mut shutdown: ShutdownWatch) {
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|stop| *stop) => {}
            _ = self.run() => {}
        }
    }
}
