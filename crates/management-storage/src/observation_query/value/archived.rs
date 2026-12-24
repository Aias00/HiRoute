//! Preserve retained monetary rollups without restoring deleted session detail.
use super::*;
use tokio_postgres::Transaction;

const FENCES: &str = "SELECT content_only,delete_rollups FROM observation_query_tombstone t WHERE t.workspace=r.workspace AND t.control_epoch=ANY($2) AND t.request_id=r.request_id UNION ALL SELECT content_only,delete_rollups FROM observation_query_session_tombstone t WHERE t.workspace=r.workspace AND t.control_epoch=ANY($2) AND t.session_id=r.session_id AND t.through_ms>=r.started_at_ms";

fn whole_day(day: i64, q: &ObservationValueQueryV2) -> Result<bool, Error> {
    let start = day.checked_mul(DAY).ok_or(Error::Corrupt)?;
    let end = start.checked_add(DAY).ok_or(Error::Corrupt)?;
    Ok(start >= q.from_ms && end <= q.to_ms)
}

async fn retained_deleted_requests(
    tx: &Transaction<'_>,
    reader: &ObservationReaderContext,
    scope: &ListScope,
    watermark: i64,
    q: &ObservationValueQueryV2,
    now: i64,
    aggregate: &mut ValueAggregate,
) -> Result<bool, Error> {
    if !scope.recovered() {
        return Ok(false);
    }
    // Full deletion with delete_rollups=false keeps global daily value. Historical
    // rows stay read-only, so project that existing archive policy while reading;
    // never make their session/run-scoped detail visible again.
    let sql = format!(
        "WITH deleted_value_requests AS (SELECT r.* FROM observation_query_request r WHERE r.workspace=$1 AND r.control_epoch=ANY($2) AND r.control_epoch<>($2::text[])[cardinality($2)] AND r.started_at_ms>=$3 AND r.started_at_ms<$4 AND r.id<=$5 AND ($6::text IS NULL OR r.plan_id=$6) AND EXISTS(SELECT 1 FROM ({FENCES}) fences WHERE NOT content_only) AND NOT EXISTS(SELECT 1 FROM ({FENCES}) fences WHERE delete_rollups)) "
    );
    let rows = tx.query(&(sql+"SELECT valuation,billing,traffic_kind,request_id,started_at_ms FROM deleted_value_requests"),
        &[&reader.workspace().as_str(), &scope.epochs, &q.from_ms, &q.to_ms, &watermark, &q.plan_id]).await.map_err(storage)?;
    let mut boundary = false;
    for row in rows {
        reader.check(now, false, false)?;
        let started: i64 = row.try_get(4).map_err(storage)?;
        if whole_day(started.div_euclid(DAY), q)? {
            add_row(aggregate, &row)?;
        } else {
            boundary = true;
        }
    }
    Ok(boundary)
}

pub(super) async fn totals(
    tx: &Transaction<'_>,
    reader: &ObservationReaderContext,
    scope: &ListScope,
    watermark: i64,
    q: &ObservationValueQueryV2,
    now: i64,
    aggregate: &mut ValueAggregate,
) -> Result<bool, Error> {
    if scope.recovered() && q.from_ms == q.to_ms {
        return Ok(false);
    }
    let mut boundary =
        retained_deleted_requests(tx, reader, scope, watermark, q, now, aggregate).await?;
    let rows = tx.query("SELECT a.day,a.aggregate FROM observation_query_archive a WHERE a.workspace=$1 AND a.control_epoch=ANY($2) AND ($3::text IS NULL OR a.plan_id=$3) AND a.day*86400000<$5 AND (a.day+1)*86400000>$4 AND (NOT $6::bool OR NOT EXISTS(SELECT 1 FROM observation_query_session_tombstone t WHERE t.workspace=a.workspace AND t.control_epoch=ANY($2) AND t.session_id=a.session_id AND t.delete_rollups))",
        &[&reader.workspace().as_str(), &scope.epochs, &q.plan_id, &q.from_ms, &q.to_ms, &scope.recovered()]).await.map_err(storage)?;
    for row in rows {
        reader.check(now, false, false)?;
        if whole_day(row.try_get(0).map_err(storage)?, q)? {
            aggregate.merge(&decode::<ValueAggregate>(
                &row.try_get::<_, String>(1).map_err(storage)?,
            )?)?;
        } else {
            boundary = true;
        }
    }
    Ok(boundary)
}
