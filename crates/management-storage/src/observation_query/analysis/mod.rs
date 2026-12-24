//! Retained, epoch-bound analysis. R/native, E/numeric and P/price leases remain
//! independent authorities; view assembly never infers missing source evidence.
mod admission;
mod cost;
pub(crate) mod lifecycle;
pub(crate) mod native;
pub(crate) mod numeric;
pub(crate) mod prices;
mod read;
pub(crate) mod reasons;
pub(crate) mod scope;
#[cfg(test)]
#[path = "../../../tests/support/usage_records.rs"]
mod usage_records;
mod views;
use crate::{
    observation_query::{decode, storage},
    tier1::ReportError,
};
pub(super) use admission::TABLES;
use hiroute_domain::{CanonicalDigest, NativeContinuationEvidenceV1, ObservationQueryError};

pub(crate) async fn project_native_record(
    tx: &tokio_postgres::Transaction<'_>,
    workspace: &str,
    epoch: &str,
    stream_id: i64,
    record: &hiroute_control_protocol::v1::UsageRecord,
) -> Result<(), ReportError> {
    tx.execute("INSERT INTO observation_query_native_ready(workspace,control_epoch,ready) VALUES($1,$2,true) ON CONFLICT DO NOTHING",&[&workspace,&epoch]).await?;
    let ready:bool=tx.query_one("SELECT ready FROM observation_query_native_ready WHERE workspace=$1 AND control_epoch=$2",&[&workspace,&epoch]).await?.get(0);
    if !ready {
        return Ok(());
    }
    let event: NativeContinuationEvidenceV1 =
        decode(std::str::from_utf8(&record.envelope).map_err(|_| ReportError::DataLoss)?)
            .map_err(|_| ReportError::DataLoss)?;
    let digest = CanonicalDigest::of(&event)
        .map_err(|_| ReportError::DataLoss)?
        .to_string();
    if let Some(row)=tx.query_opt("SELECT digest FROM observation_query_native_applied WHERE workspace=$1 AND control_epoch=$2 AND event_id=$3",&[&workspace,&epoch,&record.event_id]).await?{
        return if row.get::<_,String>(0)==digest{Ok(())}else{Err(ReportError::DataLoss)};
    }
    native::project(tx, workspace, epoch, &event).await?;
    tx.execute("INSERT INTO observation_query_native_applied(workspace,control_epoch,event_id,digest,stream_id,sequence) VALUES($1,$2,$3,$4,$5,$6::text::numeric)",&[&workspace,&epoch,&record.event_id,&digest,&stream_id,&record.sequence.to_string()]).await?;
    Ok(())
}
pub(crate) async fn check_native_ready(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &str,
    epoch: &str,
) -> Result<(), ObservationQueryError> {
    if tx.query_opt("SELECT ready FROM observation_query_native_ready WHERE workspace=$1 AND control_epoch=$2",&[&workspace,&epoch]).await.map_err(storage)?.is_some_and(|r|!r.get::<_,bool>(0)){return Err(ObservationQueryError::Unavailable)}
    Ok(())
}
