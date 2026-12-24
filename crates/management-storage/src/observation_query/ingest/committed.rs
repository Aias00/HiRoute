//! Read the full accounting history without repeating persisted safe-fact writes.
use super::*;
use prost::Message;

pub(super) struct Record {
    pub stream_id: i64,
    pub record: UsageRecord,
    pub fact: Option<ExecutionFactEnvelopeV1>,
    pub persisted: bool,
}

pub(super) async fn load(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    request: &str,
) -> Result<Option<Vec<Record>>, ReportError> {
    let rows = tx
        .query(
            "SELECT e.stream_id,e.record,EXISTS(
             SELECT 1 FROM observation_query_fact f
             WHERE f.workspace=$1 AND f.control_epoch=$2
               AND f.request_id=e.request_id
               AND f.stream_id=e.stream_id AND f.sequence=e.sequence)
         FROM tier1_event e JOIN tier1_stream s ON s.id=e.stream_id
         WHERE s.workspace=$1 AND s.control_epoch=$2 AND e.request_id=$3
           AND e.sequence<=s.through_sequence AND octet_length(e.record)>0
         ORDER BY s.producer_epoch,s.stream,e.sequence",
            &[&ws, &epoch, &request],
        )
        .await?;
    let committed = rows
        .into_iter()
        .map(|row| {
            let record =
                UsageRecord::decode(row.get::<_, &[u8]>(1)).map_err(|_| ReportError::DataLoss)?;
            let fact = if record.stream == UsageStream::ExecutionFact as i32 {
                Some(
                    project_execution_payload(&record.envelope)
                        .map_err(|_| ReportError::InvalidRecord)?,
                )
            } else {
                None
            };
            // Admission binds the envelope sequence to the wire sequence.
            // Also require that identity here for historical rows before
            // treating a stored projection as the current decoded fact.
            let persisted = row.get::<_, bool>(2)
                && fact
                    .as_ref()
                    .is_some_and(|fact| fact.sequence == record.sequence);
            Ok(Record {
                stream_id: row.get(0),
                record,
                fact,
                persisted,
            })
        })
        .collect::<Result<Vec<_>, ReportError>>()?;
    let sessions = committed
        .iter()
        .filter_map(|record| record.fact.as_ref())
        .map(|fact| fact.correlation.conversation_id.to_string())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    if sessions.is_empty() {
        return Ok(Some(committed));
    }
    // Older raw events can predate installation of the query schema. They must
    // still pass every session erasure fence before any history is projected.
    // One lookup covers all their sessions under the existing deletion fence.
    let tombstones = session_tombstones(tx, ws, epoch, &sessions).await?;
    for record in &committed {
        if let Some(fact) = &record.fact
            && let Some(through) = tombstones.get(fact.correlation.conversation_id.as_str())
            && fact.occurred_at_ms().map_err(|_| ReportError::DataLoss)? <= *through
            && retire_deleted_session(tx, ws, epoch, &record.record).await?
        {
            return Ok(None);
        }
    }
    Ok(Some(committed))
}

/// One deletion-fenced lookup for all sessions in an incoming or retained batch.
pub(crate) async fn session_tombstones(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    sessions: &[String],
) -> Result<BTreeMap<String, i64>, tokio_postgres::Error> {
    if sessions.is_empty() {
        return Ok(BTreeMap::new());
    }
    Ok(tx
        .query(
            "SELECT session_id,through_ms FROM observation_query_session_tombstone
         WHERE workspace=$1 AND control_epoch=$2 AND session_id=ANY($3::text[])",
            &[&ws, &epoch, &sessions],
        )
        .await?
        .into_iter()
        .map(|row| (row.get::<_, String>(0), row.get::<_, i64>(1)))
        .collect())
}
