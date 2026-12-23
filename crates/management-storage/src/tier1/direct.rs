//! PostgreSQL receipt ingestion for direct Gateway delivery.
use super::{ReportError, UsageRecord, UsageStream};
use crate::observation_query::ingest::{self, AffectedRequests, RequestErasure};
use crate::{PgPool, observation_projection::validate_record};
use hiroute_control_protocol::v1::{
    DurableWatermark, ReportUsageBatchRequest, ReportUsageBatchResponse,
};
use prost::Message;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use tokio_postgres::Transaction;

/// Derive the retry identity for a sealed usage batch from its exact records.
pub fn content_addressed_batch_id(
    workspace: &str,
    control_epoch: &str,
    records: &[UsageRecord],
) -> String {
    let mut digest = Sha256::new();
    digest.update(b"hiroute.usage.batch/v1\0");
    digest.update(workspace.as_bytes());
    digest.update([0]);
    digest.update(control_epoch.as_bytes());
    digest.update([0]);
    for record in records {
        let encoded = record.encode_to_vec();
        digest.update((encoded.len() as u64).to_be_bytes());
        digest.update(encoded);
    }
    format!("{:x}", digest.finalize())
}

impl PgPool {
    /// Commit every received record, including out-of-order records. Retries are
    /// safe because event IDs are scoped and the complete encoded record is checked.
    pub async fn commit_direct_tier1_batch(
        &self,
        workspace: &str,
        control_epoch: &str,
        batch: &ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, ReportError> {
        validate_batch(workspace, control_epoch, batch)?;

        let mut streams: BTreeMap<(&str, i32), Vec<&UsageRecord>> = BTreeMap::new();
        for record in &batch.records {
            validate_record_scope(workspace, control_epoch, record)?;
            streams
                .entry((&record.producer_epoch, record.stream))
                .or_default()
                .push(record);
        }

        let mut db = self.get().await?;
        let tx = db.transaction().await?;
        tx.batch_execute("SET LOCAL synchronous_commit = on")
            .await?;
        let query_enabled =
            crate::observation_query::ingest::enabled(&tx, &self.config.schema).await?;
        if query_enabled {
            // Deletion must finish before the first stream, tombstone or event write.
            // Compatible writers can stage independent batches concurrently.
            // Current Gateways seal batches at 32 records. Bound PG advisory
            // lock consumption without rejecting larger compatible reports.
            if batch.records.len() <= 32 {
                crate::observation_query::ingest::begin_direct(&tx, workspace, control_epoch)
                    .await?;
                lock_direct_identities(&tx, workspace, control_epoch, &batch.records).await?;
            } else {
                crate::observation_query::ingest::lock(&tx, workspace, control_epoch).await?;
            }
        }

        let mut affected = AffectedRequests::new();
        let mut native_ready = Vec::new();
        let mut committed = Vec::with_capacity(streams.len());
        for ((producer_epoch, stream), records) in streams {
            let key: &[&(dyn tokio_postgres::types::ToSql + Sync)] =
                &[&workspace, &control_epoch, &producer_epoch, &stream];
            tx.execute(
                "INSERT INTO tier1_stream(workspace,control_epoch,producer_epoch,stream)
                 VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING",
                key,
            )
            .await?;
            let head = tx
                .query_one(
                    "SELECT id,through_sequence::text FROM tier1_stream
                     WHERE workspace=$1 AND control_epoch=$2 AND producer_epoch=$3 AND stream=$4
                     FOR UPDATE",
                    key,
                )
                .await?;
            let stream_id: i64 = head.get(0);
            let mut highest = head
                .get::<_, String>(1)
                .parse::<u64>()
                .map_err(|_| ReportError::DataLoss)?;

            for record in records {
                let outcome = insert_direct_event(
                    &tx,
                    stream_id,
                    workspace,
                    control_epoch,
                    stream,
                    record,
                    query_enabled,
                )
                .await?;
                highest = highest.max(record.sequence);
                let DirectInsert::Inserted { erasure } = outcome else {
                    continue;
                };
                if let Some(erasure) = erasure {
                    if erasure == RequestErasure::ContentOnly
                        && stream == UsageStream::ExecutionFact as i32
                    {
                        affected
                            .entry(record.request_id.clone())
                            .or_default()
                            .push((stream_id, record));
                    }
                    continue;
                }
                affected.entry(record.request_id.clone()).or_default();
                if query_enabled && stream == UsageStream::ExecutionFact as i32 {
                    tx.execute(
                        "INSERT INTO observation_query_execution_delivery
                         (workspace,control_epoch,producer_epoch,sequence,stream_id,event_id,digest)
                         SELECT s.workspace,s.control_epoch,s.producer_epoch,e.sequence,e.stream_id,e.event_id,sha256(e.record)
                         FROM tier1_event e JOIN tier1_stream s ON s.id=e.stream_id
                         WHERE e.stream_id=$1 AND e.sequence=$2::text::numeric AND octet_length(e.record)>0
                         ON CONFLICT DO NOTHING",
                        &[&stream_id, &record.sequence.to_string()],
                    )
                    .await?;
                }
                if query_enabled && stream == UsageStream::NativeContinuation as i32 {
                    native_ready.push((stream_id, record.clone()));
                }
            }
            tx.execute(
                "UPDATE tier1_stream SET through_sequence=GREATEST(through_sequence,$2::text::numeric)
                 WHERE id=$1",
                &[&stream_id, &highest.to_string()],
            )
            .await?;
            committed.push(DurableWatermark {
                producer_epoch: producer_epoch.to_owned(),
                stream,
                through_sequence: highest,
            });
        }

        if query_enabled {
            ingest::refresh(&tx, workspace, control_epoch, &affected).await?;
            for (stream_id, record) in native_ready {
                if ingest::erasure(&tx, workspace, control_epoch, &record.request_id)
                    .await?
                    .is_some()
                {
                    continue;
                }
                crate::observation_query::analysis::project_native_record(
                    &tx,
                    workspace,
                    control_epoch,
                    stream_id,
                    &record,
                )
                .await?;
            }
        }
        tx.commit().await?;
        Ok(ReportUsageBatchResponse {
            control_epoch: control_epoch.to_owned(),
            batch_id: batch.batch_id.clone(),
            committed,
        })
    }
}

/// A request can span producers and a late session tombstone can scrub its
/// earlier records. Serialize those mutations, plus conflicting event IDs,
/// before taking any stream locks. Order the actual lock keys across the
/// entire batch, independently of wire order. Collisions only reduce concurrency.
async fn lock_direct_identities(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    records: &[UsageRecord],
) -> Result<(), tokio_postgres::Error> {
    let identities: Vec<_> = records
        .iter()
        .flat_map(|record| {
            [
                format!("request/{}", record.request_id),
                format!("event/{}/{}", record.stream, record.event_id),
            ]
        })
        .collect();
    tx.query(
        "SELECT pg_advisory_xact_lock(k) FROM (
            SELECT DISTINCT hashtextextended(jsonb_build_array(
                'hiroute.direct', $1::text, $2::text, identity)::text, 0) AS k
            FROM unnest($3::text[]) AS ids(identity) ORDER BY k
         ) AS ordered_locks",
        &[&workspace, &epoch, &identities],
    )
    .await?;
    Ok(())
}

fn validate_batch(
    workspace: &str,
    control_epoch: &str,
    batch: &ReportUsageBatchRequest,
) -> Result<(), ReportError> {
    if workspace.is_empty()
        || control_epoch.is_empty()
        || batch.control_epoch != control_epoch
        || batch.records.is_empty()
        || batch.batch_id != content_addressed_batch_id(workspace, control_epoch, &batch.records)
    {
        return Err(ReportError::InvalidRecord);
    }
    Ok(())
}

fn validate_record_scope(
    workspace: &str,
    control_epoch: &str,
    record: &UsageRecord,
) -> Result<(), ReportError> {
    let bundle = record
        .bundle_version
        .as_ref()
        .ok_or(ReportError::InvalidRecord)?;
    if bundle.workspace_id != workspace
        || bundle.control_epoch != control_epoch
        || record.sequence == 0
        || record.event_id.is_empty()
        || record.request_id.is_empty()
        || record.producer_epoch.is_empty()
        || record.envelope_schema.is_empty()
        || bundle.bundle_revision == 0
        || bundle.bundle_sha256.len() != 32
        || !matches!(
            UsageStream::try_from(record.stream),
            Ok(UsageStream::ExecutionFact
                | UsageStream::RunRelation
                | UsageStream::NativeContinuation)
        )
        || Sha256::digest(&record.envelope)[..] != record.envelope_sha256
    {
        return Err(ReportError::InvalidRecord);
    }
    validate_record(record)
}

enum DirectInsert {
    Inserted { erasure: Option<RequestErasure> },
    Duplicate,
}

fn direct_row_matches(
    row: &tokio_postgres::Row,
    encoded: &[u8],
    digest: &[u8],
    record: &UsageRecord,
    query_enabled: bool,
) -> bool {
    let existing_record: Vec<u8> = row.get(0);
    let existing_event_id: String = row.get(1);
    let existing_request_id: String = row.get(2);
    if existing_event_id != record.event_id || existing_request_id != record.request_id {
        return false;
    }
    if existing_record == encoded {
        return true;
    }
    query_enabled
        && row
            .get::<_, Option<Vec<u8>>>(3)
            .is_some_and(|retired| retired.as_slice() == digest)
}

async fn insert_direct_event(
    tx: &Transaction<'_>,
    stream_id: i64,
    workspace: &str,
    control_epoch: &str,
    stream: i32,
    record: &UsageRecord,
    query_enabled: bool,
) -> Result<DirectInsert, ReportError> {
    let encoded = record.encode_to_vec();
    let digest = Sha256::digest(&encoded).to_vec();
    if query_enabled {
        crate::observation_query::ingest::retire_deleted_session(
            tx,
            workspace,
            control_epoch,
            record,
        )
        .await?;
    }
    let event_select = if query_enabled {
        "SELECT e.record,e.event_id,e.request_id,e.retired_digest FROM tier1_event e JOIN tier1_stream s ON s.id=e.stream_id
         WHERE s.workspace=$1 AND s.control_epoch=$2 AND s.stream=$3 AND e.event_id=$4
         FOR UPDATE OF e"
    } else {
        "SELECT e.record,e.event_id,e.request_id FROM tier1_event e JOIN tier1_stream s ON s.id=e.stream_id
         WHERE s.workspace=$1 AND s.control_epoch=$2 AND s.stream=$3 AND e.event_id=$4
         FOR UPDATE OF e"
    };
    if let Some(row) = tx
        .query_opt(
            event_select,
            &[&workspace, &control_epoch, &stream, &record.event_id],
        )
        .await?
    {
        if !direct_row_matches(&row, &encoded, &digest, record, query_enabled) {
            return Err(ReportError::DataLoss);
        }
        return Ok(DirectInsert::Duplicate);
    }

    let sequence = record.sequence.to_string();
    let seq_select = if query_enabled {
        "SELECT record,event_id,request_id,retired_digest FROM tier1_event WHERE stream_id=$1 AND sequence=$2::text::numeric FOR UPDATE"
    } else {
        "SELECT record,event_id,request_id FROM tier1_event WHERE stream_id=$1 AND sequence=$2::text::numeric FOR UPDATE"
    };
    if let Some(row) = tx.query_opt(seq_select, &[&stream_id, &sequence]).await? {
        if !direct_row_matches(&row, &encoded, &digest, record, query_enabled) {
            return Err(ReportError::DataLoss);
        }
        return Ok(DirectInsert::Duplicate);
    }

    let erasure = if query_enabled {
        ingest::erasure(tx, workspace, control_epoch, &record.request_id).await?
    } else {
        None
    };
    let erased = erasure.is_some();
    let stored = if erased { Vec::new() } else { encoded.clone() };
    let inserted = if query_enabled {
        let retired = erased.then_some(digest.clone());
        tx.execute(
            "INSERT INTO tier1_event(stream_id,sequence,event_id,request_id,record,retired_digest,workspace,control_epoch,stream)
             VALUES($1,$2::text::numeric,$3,$4,$5,$6,$7,$8,$9)
             ON CONFLICT DO NOTHING",
            &[
                &stream_id,
                &sequence,
                &record.event_id,
                &record.request_id,
                &stored,
                &retired,
                &workspace,
                &control_epoch,
                &stream,
            ],
        )
        .await?
    } else {
        tx.execute(
            "INSERT INTO tier1_event(stream_id,sequence,event_id,request_id,record,workspace,control_epoch,stream)
             VALUES($1,$2::text::numeric,$3,$4,$5,$6,$7,$8)
             ON CONFLICT DO NOTHING",
            &[
                &stream_id,
                &sequence,
                &record.event_id,
                &record.request_id,
                &stored,
                &workspace,
                &control_epoch,
                &stream,
            ],
        )
        .await?
    };
    if inserted == 1 {
        return Ok(DirectInsert::Inserted { erasure });
    }

    let row = tx
        .query_opt(
            event_select,
            &[&workspace, &control_epoch, &stream, &record.event_id],
        )
        .await?;
    if row.is_some_and(|row| direct_row_matches(&row, &encoded, &digest, record, query_enabled)) {
        Ok(DirectInsert::Duplicate)
    } else {
        Err(ReportError::DataLoss)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(sequence: u64, event_id: &str) -> UsageRecord {
        UsageRecord {
            sequence,
            event_id: event_id.into(),
            ..UsageRecord::default()
        }
    }

    #[test]
    fn content_addressed_batch_id_is_deterministic_and_ordered() {
        let records = [record(1, "one"), record(2, "two")];
        let first = content_addressed_batch_id("workspace", "epoch", &records);
        assert_eq!(
            first,
            content_addressed_batch_id("workspace", "epoch", &records)
        );
        assert_ne!(
            first,
            content_addressed_batch_id("workspace", "epoch", &records[..1])
        );
        assert_ne!(
            first,
            content_addressed_batch_id(
                "workspace",
                "epoch",
                &[records[1].clone(), records[0].clone()]
            )
        );
    }

    #[test]
    fn content_addressed_batch_id_changes_when_payload_changes() {
        let original = [record(1, "one")];
        let mut changed = original[0].clone();
        changed.request_id = "different".into();
        assert_ne!(
            content_addressed_batch_id("workspace", "epoch", &original),
            content_addressed_batch_id("workspace", "epoch", &[changed]),
        );
    }
}
