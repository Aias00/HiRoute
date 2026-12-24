//! Projection retries reuse safe facts while retaining all historical accounting.
use super::*;

fn nonce() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated PG16.16 and the direct Gateway usage input"]
async fn incremental_projection_skips_old_fact_inserts_and_backfills_missing_facts() {
    let suffix = nonce();
    let epoch = format!("projection-incremental-{suffix}");
    let baseline = format!("projection-baseline-{suffix}");
    let (pg, _) = fixture().await;
    let mut input = records(&epoch);
    let request = input[0].request_id.clone();
    input.retain(|r| r.request_id == request);
    input.sort_by_key(|r| r.sequence);
    assert!(input.len() >= 4);
    let split = input.len() / 2;
    pg.commit_direct_tier1_batch(
        WorkspaceId::DEFAULT,
        &epoch,
        &batch(&epoch, input[..split].to_vec()),
    )
    .await
    .unwrap();
    let complete = input
        .iter()
        .cloned()
        .map(|mut r| {
            r.bundle_version.as_mut().unwrap().control_epoch = baseline.clone();
            r
        })
        .collect::<Vec<_>>();
    pg.commit_direct_tier1_batch(WorkspaceId::DEFAULT, &baseline, &batch(&baseline, complete))
        .await
        .unwrap();
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    let migrate: PgConfig = serde_json::from_slice(
        &std::fs::read(manifest["configs"]["migrate"].as_str().unwrap()).unwrap(),
    )
    .unwrap();
    let owner = PgPool::open(migrate).await.unwrap();
    let admin = owner.get().await.unwrap();
    // Simulate a previously retained Tier 1 fact whose projection is absent.
    let removed = admin.execute(
        "DELETE FROM observation_query_fact WHERE id=(SELECT min(id) FROM observation_query_fact WHERE workspace=$1 AND control_epoch=$2)",
        &[&WorkspaceId::DEFAULT,&epoch],
    ).await.unwrap();
    assert_eq!(removed, 1);
    // BEFORE INSERT executes even for INSERT .. ON CONFLICT DO NOTHING. This
    // makes the regression fail if a later batch retries any old safe-fact write.
    let guard = format!("projection_guard_{suffix}");
    admin.batch_execute(&format!(
        "CREATE FUNCTION hiroute.{guard}() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF NEW.control_epoch='{epoch}' AND EXISTS(
             SELECT 1 FROM observation_query_fact WHERE stream_id=NEW.stream_id AND sequence=NEW.sequence)
           THEN RAISE EXCEPTION 'redundant safe-fact insert'; END IF;
           RETURN NEW;
         END $$;
         CREATE TRIGGER {guard} BEFORE INSERT ON observation_query_fact
           FOR EACH ROW EXECUTE FUNCTION hiroute.{guard}()"
    )).await.unwrap();
    let result = pg
        .commit_direct_tier1_batch(
            WorkspaceId::DEFAULT,
            &epoch,
            &batch(&epoch, input[split..].to_vec()),
        )
        .await;
    admin
        .batch_execute(&format!(
            "DROP TRIGGER {guard} ON observation_query_fact; DROP FUNCTION hiroute.{guard}()"
        ))
        .await
        .unwrap();
    result.unwrap();
    let count: i64 = admin
        .query_one(
            "SELECT count(*) FROM observation_query_fact WHERE workspace=$1 AND control_epoch=$2",
            &[&WorkspaceId::DEFAULT, &epoch],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(count as usize, input.len());
    let same: bool = admin.query_one(
        "SELECT (a.summary,a.valuation,a.billing,a.timeline_facts,a.receipt,a.facts_completeness)
              IS NOT DISTINCT FROM
                (b.summary,b.valuation,b.billing,b.timeline_facts,b.receipt,b.facts_completeness)
         FROM observation_query_request a JOIN observation_query_request b
           ON a.workspace=b.workspace AND a.request_id=b.request_id
         WHERE a.workspace=$1 AND a.control_epoch=$2 AND b.control_epoch=$3 AND a.request_id=$4",
        &[&WorkspaceId::DEFAULT,&epoch,&baseline,&request],
    ).await.unwrap().get(0);
    assert!(
        same,
        "split batches must match the complete-history projection"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated PG16.16 and the direct Gateway usage input"]
async fn historical_session_tombstone_blocks_projection_after_a_fresh_late_record() {
    use sha2::{Digest, Sha256};
    let epoch = format!("projection-historical-session-{}", nonce());
    let (pg, _) = fixture().await;
    let mut input = records(&epoch);
    let request = input[0].request_id.clone();
    input.retain(|r| r.request_id == request);
    input.sort_by_key(|r| r.sequence);
    let first = &input[0];
    let fact = project_execution_payload(&first.envelope).unwrap();
    let cutoff = fact.occurred_at_ms().unwrap();
    let session = fact.correlation.conversation_id.to_string();
    pg.commit_direct_tier1_batch(
        WorkspaceId::DEFAULT,
        &epoch,
        &batch(&epoch, vec![first.clone()]),
    )
    .await
    .unwrap();
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    let migrate: PgConfig = serde_json::from_slice(
        &std::fs::read(manifest["configs"]["migrate"].as_str().unwrap()).unwrap(),
    )
    .unwrap();
    let owner = PgPool::open(migrate).await.unwrap();
    let admin = owner.get().await.unwrap();
    // Simulate Tier 1 history predating the query indexes and a session
    // deletion that has not yet encountered this request's retained raw event.
    admin
        .execute(
            "DELETE FROM observation_query_fact WHERE workspace=$1 AND control_epoch=$2",
            &[&WorkspaceId::DEFAULT, &epoch],
        )
        .await
        .unwrap();
    admin
        .execute(
            "DELETE FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2",
            &[&WorkspaceId::DEFAULT, &epoch],
        )
        .await
        .unwrap();
    admin.execute(
        "INSERT INTO observation_query_session_tombstone(workspace,control_epoch,session_id,content_only,delete_rollups,deleted_at_ms,through_ms)
         VALUES($1,$2,$3,false,false,$4,$4)",
        &[&WorkspaceId::DEFAULT,&epoch,&session,&cutoff],
    ).await.unwrap();
    let mut fresh = input.last().unwrap().clone();
    assert_ne!(fresh.sequence, first.sequence);
    let mut body: Value = serde_json::from_slice(&fresh.envelope).unwrap();
    body["occurred_at_unix_nanos"] = serde_json::json!((cutoff as u64 + 1000) * 1_000_000);
    fresh.envelope = serde_json::to_vec(&body).unwrap();
    fresh.envelope_sha256 = Sha256::digest(&fresh.envelope).to_vec();
    // This event itself is beyond the session cutoff. The retained old event
    // must still trigger erasure before the combined history is projected.
    pg.commit_direct_tier1_batch(WorkspaceId::DEFAULT, &epoch, &batch(&epoch, vec![fresh]))
        .await
        .unwrap();
    let row = admin.query_one(
        "SELECT (SELECT count(*) FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2),
                (SELECT count(*) FROM observation_query_fact WHERE workspace=$1 AND control_epoch=$2),
                (SELECT count(*) FROM observation_query_tombstone WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3),
                COALESCE(sum(octet_length(e.record)),0)::bigint
         FROM tier1_event e JOIN tier1_stream s ON s.id=e.stream_id
         WHERE s.workspace=$1 AND s.control_epoch=$2 AND e.request_id=$3",
        &[&WorkspaceId::DEFAULT,&epoch,&request],
    ).await.unwrap();
    assert_eq!(row.get::<_, i64>(0), 0);
    assert_eq!(row.get::<_, i64>(1), 0);
    assert_eq!(row.get::<_, i64>(2), 1);
    assert_eq!(row.get::<_, i64>(3), 0);
}
