//! Receipts retain the original receive decision for each accepted sequence.
use super::{coverage::StreamKey, *};
use tokio_postgres::{Row, types::ToSql};

const MATCH: &str = "workspace=$1 AND control_epoch=$2 AND channel=$3 AND producer_id=$4 AND producer_epoch=$5 AND stream_id=$6";

pub(super) async fn find(
    tx: &Transaction<'_>,
    params: &[&(dyn ToSql + Sync)],
) -> Result<Option<Row>, Error> {
    tx.query_opt(
        &format!(
            "SELECT event_id,'sha256:'||encode(digest,'hex'),bundle,contiguous::text,content_ack
             FROM observation_tier2_receipt WHERE sequence=$7::text::numeric AND
             receipt_stream_id=(SELECT id FROM observation_tier2_receipt_stream WHERE {MATCH})"
        ),
        params,
    )
    .await
    .map_err(storage)
}

pub(super) fn replay_ack(row: &Row, record: &Tier2Record) -> Result<ObservationAckV2, Error> {
    Ok(ObservationAckV2 {
        schema_version: OBSERVATION_ACK_SCHEMA_V2.into(),
        identity: identity(record),
        highest_contiguous_sequence: numeric(&row.get::<_, String>(3))?,
        highest_accounted_sequence: record.sequence(),
        content_acknowledgement: row
            .get::<_, Option<String>>(4)
            .as_deref()
            .map(decode)
            .transpose()?,
    })
}

pub(super) async fn alias(
    tx: &Transaction<'_>,
    key: &StreamKey,
    event_id: &str,
) -> Result<Option<String>, Error> {
    let mut params = key.params().to_vec();
    params.push(&event_id);
    tx.query_opt(
        &format!(
            "SELECT 'sha256:'||encode(digest,'hex') FROM observation_tier2_receipt WHERE event_id=$7 AND
             receipt_stream_id=(SELECT id FROM observation_tier2_receipt_stream WHERE {MATCH})"
        ),
        &params,
    )
    .await
    .map(|row| row.map(|row| row.get(0)))
    .map_err(storage)
}

pub(super) async fn has_data(
    tx: &Transaction<'_>,
    key: &StreamKey,
    first: u64,
    last: u64,
) -> Result<bool, Error> {
    let first = first.to_string();
    let last = last.to_string();
    let mut params = key.params().to_vec();
    params.extend([&first as &(dyn ToSql + Sync), &last]);
    tx.query_one(
        &format!(
            "SELECT EXISTS (
                 SELECT 1 FROM observation_tier2_receipt WHERE data_record
                 AND sequence BETWEEN $7::text::numeric AND $8::text::numeric AND
                 receipt_stream_id=(SELECT id FROM observation_tier2_receipt_stream WHERE {MATCH})
             )"
        ),
        &params,
    )
    .await
    .map(|row| row.get(0))
    .map_err(storage)
}

pub(super) async fn persist(
    tx: &Transaction<'_>,
    key: &StreamKey,
    stream_id: Option<i64>,
    record: &Tier2Record,
    bundle: &[u8],
    ack: &ObservationAckV2,
    data_record: bool,
) -> Result<(), Error> {
    let stream_id = match stream_id {
        Some(id) => id,
        None => ensure_stream_id(tx, key).await.map_err(storage)?,
    };
    let content_ack = ack
        .content_acknowledgement
        .as_ref()
        .map(encode)
        .transpose()?;
    tx.execute(
        "INSERT INTO observation_tier2_receipt
             (receipt_stream_id,sequence,event_id,digest,bundle,contiguous,content_ack,data_record)
         VALUES($1,$2::text::numeric,$3,decode(substr($4::text,8),'hex'),$5,$6::text::numeric,$7,$8)",
        &[
            &stream_id,
            &ack.highest_accounted_sequence.to_string(),
            &record.event_id(),
            &record.digest.as_str(),
            &bundle,
            &ack.highest_contiguous_sequence.to_string(),
            &content_ack,
            &data_record,
        ],
    )
    .await
    .map_err(storage)?;
    Ok(())
}

async fn ensure_stream_id(
    tx: &Transaction<'_>,
    key: &StreamKey,
) -> Result<i64, tokio_postgres::Error> {
    // Call only after a keyed lookup found no mapping. The follow-up statement
    // can see a mapping concurrently allocated by another ingest transaction.
    tx.execute(
        "INSERT INTO observation_tier2_receipt_stream
             (workspace,control_epoch,channel,producer_id,producer_epoch,stream_id)
         VALUES($1,$2,$3,$4,$5,$6)
         ON CONFLICT(workspace,control_epoch,channel,producer_id,producer_epoch,stream_id)
         DO NOTHING",
        &key.params(),
    )
    .await?;
    tx.query_one(
        &format!("SELECT id FROM observation_tier2_receipt_stream WHERE {MATCH}"),
        &key.params(),
    )
    .await
    .map(|row| row.get(0))
}
