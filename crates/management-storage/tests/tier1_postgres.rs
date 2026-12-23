//! This case owns the database instance and exercises an actual restart.
use hiroute_control_protocol::v1::{
    BundleVersion, ReportUsageBatchRequest, UsageRecord, UsageStream,
};
use hiroute_management_storage::{
    PgConfig, PgPool,
    tier1::{ReportError, content_addressed_batch_id},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;

const WS: &str = "personal/default";
const EPOCH: &str = "accounting-a";
fn relation(sequence: u64, event: &str) -> UsageRecord {
    let bytes = serde_json::to_vec(&json!({
        "workspace_id":WS,"request_id":"request-example","task_id":"task","run_id":"run",
        "producer_epoch":"producer-a","source_event_id":event,"plan_id":"plan","plan_revision":"1",
        "publication_ref":"publication","harness_id":"harness","protocol_kind":"responses"
    }))
    .unwrap();
    UsageRecord {
        producer_epoch: "producer-a".into(),
        stream: UsageStream::RunRelation as i32,
        sequence,
        event_id: event.into(),
        request_id: "request-example".into(),
        bundle_version: Some(BundleVersion {
            workspace_id: WS.into(),
            control_epoch: EPOCH.into(),
            bundle_revision: 2,
            bundle_sha256: vec![42; 32],
        }),
        envelope_schema: "hiroute.domain.run-observation-link/v1".into(),
        envelope_sha256: Sha256::digest(&bytes).to_vec(),
        envelope: bytes,
    }
}

const DIRECT_WS: &str = "personal/direct-tier1";
const DIRECT_EPOCH: &str = "accounting-direct";

fn direct_relation(sequence: u64, event: &str) -> UsageRecord {
    let mut row = relation(sequence, event);
    let bundle = row.bundle_version.as_mut().unwrap();
    bundle.workspace_id = DIRECT_WS.into();
    bundle.control_epoch = DIRECT_EPOCH.into();
    let mut envelope: Value = serde_json::from_slice(&row.envelope).unwrap();
    envelope["workspace_id"] = DIRECT_WS.into();
    row.envelope = serde_json::to_vec(&envelope).unwrap();
    row.envelope_sha256 = Sha256::digest(&row.envelope).to_vec();
    row
}

fn native() -> UsageRecord {
    let mut row = relation(1, "native-one");
    row.stream = UsageStream::NativeContinuation as i32;
    row.envelope_schema = hiroute_domain::NATIVE_CONTINUATION_SCHEMA_V1.to_string();
    row.envelope = serde_json::to_vec(&json!({
        "schema_version":row.envelope_schema, "workspace_id":WS,
        "request_id":row.request_id, "current_session_id":"test-session",
        "ids":["test-session"], "complete":false, "proof_observation":null,
        "current_state":null,"invalid_edges":null,"ingress_at_ms":1,
        "producer_id":"gateway-native-continuation","producer_epoch":row.producer_epoch,
        "stream_id":"native-stream","sequence":1,"event_id":row.event_id
    }))
    .unwrap();
    row.envelope_sha256 = Sha256::digest(&row.envelope).to_vec();
    row
}

fn batch(records: Vec<UsageRecord>) -> ReportUsageBatchRequest {
    ReportUsageBatchRequest {
        instance: None,
        control_epoch: EPOCH.into(),
        batch_id: "batch".into(),
        records,
    }
}
async fn through(pool: &PgPool, records: Vec<UsageRecord>) -> u64 {
    pool.commit_tier1_batch(WS, EPOCH, &batch(records))
        .await
        .unwrap()
        .committed[0]
        .through_sequence
}
#[tokio::test]
#[ignore = "requires an isolated, disposable PostgreSQL 16.16 fixture"]
async fn commit_retry_conflict_hole_and_restart() {
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["backend"], "native");
    let root = Path::new(manifest["root"].as_str().unwrap());
    assert!(root.join(".hiroute-management-pg-fixture").is_file());
    let config = |name: &str| -> PgConfig {
        serde_json::from_slice(&std::fs::read(manifest["configs"][name].as_str().unwrap()).unwrap())
            .unwrap()
    };
    let migration = PgPool::open(config("migrate")).await.unwrap();
    migration.bootstrap("hiroute_runtime").await.unwrap();
    migration.install_tier1_schema().await.unwrap();
    let runtime = PgPool::open(config("runtime")).await.unwrap();
    assert_eq!(through(&runtime, vec![relation(3, "third")]).await, 0);
    // A successful commit may be followed by loss of the response. Repeat the identical record.
    // The receiver commits but its connection closes before a single reply byte is written.
    // This is a local adapter fault harness. The authenticated RPC belongs to T12.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let commit_pool = runtime.clone();
    let receiver = tokio::spawn(async move {
        let (mut connection, _) = listener.accept().await.unwrap();
        assert_eq!(connection.read_u8().await.unwrap(), 1);
        assert_eq!(through(&commit_pool, vec![relation(1, "first")]).await, 1);
        drop(connection);
    });
    let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
    client.write_u8(1).await.unwrap();
    let mut reply = Vec::new();
    client.read_to_end(&mut reply).await.unwrap();
    assert!(reply.is_empty());
    receiver.await.unwrap();

    assert_eq!(through(&runtime, vec![relation(1, "first")]).await, 1);
    // The first insert must roll back when the second record reuses an event ID.
    let conflict = batch(vec![relation(2, "second"), relation(4, "first")]);
    assert!(matches!(
        runtime.commit_tier1_batch(WS, EPOCH, &conflict).await,
        Err(ReportError::DataLoss)
    ));
    assert_eq!(
        runtime
            .tier1_request_records(WS, EPOCH, "request-example")
            .await
            .unwrap()
            .len(),
        2
    );
    // Identical sequence with changed bundle metadata is a conflict even for identical raw payload.
    let mut changed = relation(1, "first");
    changed.bundle_version.as_mut().unwrap().bundle_revision = 3;
    assert!(matches!(
        runtime
            .commit_tier1_batch(WS, EPOCH, &batch(vec![changed]))
            .await,
        Err(ReportError::DataLoss)
    ));
    let (left, right) = tokio::join!(
        through(&runtime, vec![relation(2, "second")]),
        through(&runtime, vec![relation(2, "second")])
    );
    assert_eq!((left, right), (3, 3));
    assert!(
        runtime
            .tier1_request_records("other", EPOCH, "request-example")
            .await
            .unwrap()
            .is_empty()
    );
    for command in ["stop", "start"] {
        let status = tokio::process::Command::new("python3")
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../scripts/management-pg-fixture.py"),
            )
            .arg("--root")
            .arg(root)
            .arg(command)
            .status()
            .await
            .unwrap();
        assert!(status.success());
    }
    let after = PgPool::open(config("runtime")).await.unwrap();
    let records = after
        .tier1_request_records(WS, EPOCH, "request-example")
        .await
        .unwrap();
    assert_eq!(
        records.iter().map(|r| r.sequence).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert_eq!(through(&after, vec![relation(3, "third")]).await, 3);
    let both = batch(vec![relation(3, "third"), native()]);
    for _ in 0..2 {
        let response = after.commit_tier1_batch(WS, EPOCH, &both).await.unwrap();
        assert_eq!(response.committed.len(), 2);
        assert_eq!(response.committed[0].through_sequence, 3);
        assert_eq!(response.committed[1].through_sequence, 1);
    }
    assert_eq!(
        after
            .tier1_request_records(WS, EPOCH, "request-example")
            .await
            .unwrap()
            .len(),
        4
    );
    let mut wrong = native();
    wrong.request_id = "different".into();
    assert!(matches!(
        after
            .commit_tier1_batch(WS, EPOCH, &batch(vec![wrong]))
            .await,
        Err(ReportError::InvalidRecord)
    ));
    assert!(matches!(
        after.commit_tier1_batch(WS, "old", &both).await,
        Err(ReportError::WrongScope)
    ));
}

#[tokio::test]
#[ignore = "requires an isolated, disposable PostgreSQL 16.16 fixture"]
async fn direct_commit_is_out_of_order_idempotent_and_loss_tolerant() {
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    let config = |name: &str| -> PgConfig {
        serde_json::from_slice(&std::fs::read(manifest["configs"][name].as_str().unwrap()).unwrap())
            .unwrap()
    };
    let migration = PgPool::open(config("migrate")).await.unwrap();
    migration.bootstrap("hiroute_runtime").await.unwrap();
    migration.install_tier1_schema().await.unwrap();
    let runtime = PgPool::open(config("runtime")).await.unwrap();
    let records = vec![direct_relation(3, "third"), direct_relation(1, "first")];
    let batch = ReportUsageBatchRequest {
        instance: None,
        control_epoch: DIRECT_EPOCH.into(),
        batch_id: content_addressed_batch_id(DIRECT_WS, DIRECT_EPOCH, &records),
        records: records.clone(),
    };
    let response = runtime
        .commit_direct_tier1_batch(DIRECT_WS, DIRECT_EPOCH, &batch)
        .await
        .unwrap();
    assert_eq!(response.committed[0].through_sequence, 3);
    assert_eq!(
        runtime
            .tier1_request_records(DIRECT_WS, DIRECT_EPOCH, "request-example")
            .await
            .unwrap()
            .len(),
        2
    );

    let retry = runtime
        .commit_direct_tier1_batch(DIRECT_WS, DIRECT_EPOCH, &batch)
        .await
        .unwrap();
    assert_eq!(retry.committed.len(), response.committed.len());
    assert_eq!(
        retry.committed[0].through_sequence,
        response.committed[0].through_sequence
    );

    let mut conflict = direct_relation(3, "third");
    conflict.bundle_version.as_mut().unwrap().bundle_revision = 3;
    let conflict = ReportUsageBatchRequest {
        instance: None,
        control_epoch: DIRECT_EPOCH.into(),
        batch_id: content_addressed_batch_id(DIRECT_WS, DIRECT_EPOCH, &[conflict.clone()]),
        records: vec![conflict],
    };
    assert!(matches!(
        runtime
            .commit_direct_tier1_batch(DIRECT_WS, DIRECT_EPOCH, &conflict)
            .await,
        Err(ReportError::DataLoss)
    ));

    let db = runtime.get().await.unwrap();
    let loss_tolerant: bool = db
        .query_one(
            "SELECT loss_tolerant FROM tier1_stream WHERE workspace=$1 AND control_epoch=$2 AND producer_epoch=$3 AND stream=$4",
            &[&DIRECT_WS, &DIRECT_EPOCH, &"producer-a", &(UsageStream::RunRelation as i32)],
        )
        .await
        .unwrap()
        .get(0);
    assert!(loss_tolerant);
}

#[tokio::test]
#[ignore = "requires an isolated, disposable PostgreSQL 16.16 fixture"]
async fn tier1_commit_waits_for_retention_lock_before_writing_events() {
    const RETENTION_WS: &str = "enterprise/tier1-retention-lock";
    const RETENTION_EPOCH: &str = "epoch-retention-lock";

    let manifest: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    let config = |name: &str| -> PgConfig {
        serde_json::from_slice(&std::fs::read(manifest["configs"][name].as_str().unwrap()).unwrap())
            .unwrap()
    };
    let migration = PgPool::open(config("migrate")).await.unwrap();
    migration.bootstrap("hiroute_runtime").await.unwrap();
    migration.install_tier1_schema().await.unwrap();
    migration.install_observation_query_schema().await.unwrap();
    let runtime = PgPool::open(config("runtime")).await.unwrap();

    // Seed stream rows ahead of time so an observer can probe `FOR UPDATE NOWAIT`
    // while retention holds `observation_query_meta FOR UPDATE`. If a Tier 1 commit
    // locked `tier1_stream` before `observation_query_meta`, this probe would fail.
    {
        let seed = runtime.get().await.unwrap();
        for (producer, loss_tolerant) in [("producer-a", false), ("producer-direct", true)] {
            seed.execute(
                "INSERT INTO tier1_stream(workspace,control_epoch,producer_epoch,stream,loss_tolerant)
                 VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
                &[
                    &RETENTION_WS,
                    &RETENTION_EPOCH,
                    &producer,
                    &(UsageStream::RunRelation as i32),
                    &loss_tolerant,
                ],
            )
            .await
            .unwrap();
        }
    }

    // Model retention::erase_request holding the ingest lock while inserting tombstones.
    let mut eraser_db = runtime.get().await.unwrap();
    let eraser = eraser_db.transaction().await.unwrap();
    eraser
        .execute(
            "INSERT INTO observation_query_meta(workspace,control_epoch) VALUES($1,$2) ON CONFLICT DO NOTHING",
            &[&RETENTION_WS, &RETENTION_EPOCH],
        )
        .await
        .unwrap();
    eraser
        .query_one(
            "SELECT revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2 FOR UPDATE",
            &[&RETENTION_WS, &RETENTION_EPOCH],
        )
        .await
        .unwrap();
    for (req_id, session_id) in [
        ("retention-race", "retention-session"),
        ("direct-retention-race", "direct-retention-session"),
    ] {
        eraser
            .execute(
                "INSERT INTO observation_query_tombstone(workspace,control_epoch,request_id,session_id,content_only,delete_rollups,deleted_at_ms) VALUES($1,$2,$3,$4,false,false,$5)",
                &[&RETENTION_WS, &RETENTION_EPOCH, &req_id, &session_id, &1_i64],
            )
            .await
            .unwrap();
    }

    let mut wal_record = relation(1, "retention-race");
    wal_record.bundle_version.as_mut().unwrap().workspace_id = RETENTION_WS.into();
    wal_record.bundle_version.as_mut().unwrap().control_epoch = RETENTION_EPOCH.into();
    let wal_batch = ReportUsageBatchRequest {
        control_epoch: RETENTION_EPOCH.into(),
        batch_id: "batch-retention-wal".into(),
        records: vec![wal_record],
        ..Default::default()
    };

    let mut direct_record = relation(1, "direct-retention-race");
    direct_record.producer_epoch = "producer-direct".into();
    direct_record.bundle_version.as_mut().unwrap().workspace_id = RETENTION_WS.into();
    direct_record.bundle_version.as_mut().unwrap().control_epoch = RETENTION_EPOCH.into();
    let direct_records = vec![direct_record];
    let direct_batch = ReportUsageBatchRequest {
        control_epoch: RETENTION_EPOCH.into(),
        batch_id: content_addressed_batch_id(RETENTION_WS, RETENTION_EPOCH, &direct_records),
        records: direct_records,
        ..Default::default()
    };
    let direct_retry = direct_batch.clone();

    let wal_pool = runtime.clone();
    let wal_commit = tokio::spawn(async move {
        wal_pool
            .commit_tier1_batch(RETENTION_WS, RETENTION_EPOCH, &wal_batch)
            .await
    });
    let direct_pool = runtime.clone();
    let direct_commit = tokio::spawn(async move {
        direct_pool
            .commit_direct_tier1_batch(RETENTION_WS, RETENTION_EPOCH, &direct_batch)
            .await
    });

    // Give both spawned tasks time to reach the first blocking PG lock, then verify
    // neither acquired `tier1_stream FOR UPDATE` ahead of `observation_query_meta`.
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert!(!wal_commit.is_finished());
    assert!(!direct_commit.is_finished());
    {
        let mut probe_db = runtime.get().await.unwrap();
        let probe_tx = probe_db.transaction().await.unwrap();
        let locked_streams = probe_tx
            .query(
                "SELECT id FROM tier1_stream WHERE workspace=$1 AND control_epoch=$2 FOR UPDATE NOWAIT",
                &[&RETENTION_WS, &RETENTION_EPOCH],
            )
            .await
            .expect("Tier 1 commits must wait on observation_query_meta before locking tier1_stream");
        assert_eq!(locked_streams.len(), 2);
        probe_tx.rollback().await.unwrap();
    }

    eraser.commit().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), wal_commit)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), direct_commit)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    // Both WAL and Direct tombstoned events must be stored scrubbed with retired_digest,
    // and retrying the scrubbed Direct batch must succeed idempotently.
    let observer = runtime.get().await.unwrap();
    for req_id in ["retention-race", "direct-retention-race"] {
        let row = observer
            .query_one(
                "SELECT octet_length(e.record), e.retired_digest IS NOT NULL FROM tier1_event e JOIN tier1_stream s ON s.id=e.stream_id WHERE s.workspace=$1 AND s.control_epoch=$2 AND e.request_id=$3",
                &[&RETENTION_WS, &RETENTION_EPOCH, &req_id],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, i32>(0), 0);
        assert!(row.get::<_, bool>(1));
    }
    runtime
        .commit_direct_tier1_batch(RETENTION_WS, RETENTION_EPOCH, &direct_retry)
        .await
        .expect("retrying a tombstoned/scrubbed direct batch must remain idempotent");
}

#[derive(serde::Deserialize)]
struct Captured {
    epoch: String,
    sequence: u64,
    id: String,
    request: String,
    version: CapturedVersion,
    schema: String,
    digest: Vec<u8>,
    body: Vec<u8>,
}
#[derive(serde::Deserialize)]
struct CapturedVersion {
    workspace_id: String,
    control_epoch: String,
    bundle_revision: u64,
    bundle_sha256: Vec<u8>,
}

#[tokio::test]
#[ignore = "requires original T13 ordinary WAL bytes and an isolated PG fixture"]
async fn replay_recovered_gateway_records_and_read_billing() {
    let required = [
        "HIROUTE_WAL_CAPTURE",
        "HIROUTE_PG_FIXTURE_MANIFEST",
        "HIROUTE_SUPPLIER_LEDGER",
        "HIROUTE_BILLING_RECEIPT",
    ];
    if let Some(missing) = required.iter().find(|name| std::env::var(name).is_err()) {
        eprintln!("skipping replay evidence test because {missing} is not set");
        return;
    }
    let captured: Vec<Captured> = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_WAL_CAPTURE").unwrap()).unwrap(),
    )
    .unwrap();
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    let config = |role: &str| {
        serde_json::from_slice(&std::fs::read(manifest["configs"][role].as_str().unwrap()).unwrap())
            .unwrap()
    };
    let management = PgPool::open(config("migrate")).await.unwrap();
    management.bootstrap("hiroute_runtime").await.unwrap();
    management.install_tier1_schema().await.unwrap();
    let pg = PgPool::open(config("runtime")).await.unwrap();
    let epoch = captured[0].version.control_epoch.clone();
    let records = captured
        .into_iter()
        .map(|r| UsageRecord {
            producer_epoch: r.epoch,
            sequence: r.sequence,
            event_id: r.id,
            request_id: r.request,
            stream: UsageStream::ExecutionFact as i32,
            bundle_version: Some(BundleVersion {
                workspace_id: r.version.workspace_id,
                control_epoch: r.version.control_epoch,
                bundle_revision: r.version.bundle_revision,
                bundle_sha256: r.version.bundle_sha256,
            }),
            envelope_schema: r.schema,
            envelope_sha256: r.digest,
            envelope: r.body,
        })
        .collect::<Vec<_>>();
    let ids = records
        .iter()
        .map(|r| r.request_id.clone())
        .collect::<std::collections::BTreeSet<_>>();
    let mut request = batch(records);
    request.control_epoch = epoch.clone();
    let initial = pg.commit_tier1_batch(WS, &epoch, &request).await.unwrap();
    let retry = pg.commit_tier1_batch(WS, &epoch, &request).await.unwrap();
    assert!(initial.committed == retry.committed);
    let mut all = std::collections::BTreeMap::new();
    let mut models = Vec::new();
    for id in ids {
        let attempts = pg.tier1_request_billing(WS, &epoch, &id).await.unwrap();
        for a in &attempts {
            assert_eq!(a.usage.input, Some(3));
            assert_eq!(a.usage.output, Some(2));
            assert_eq!(
                a.valuation.as_ref().unwrap().known_sum_micros,
                Some(7 * a.bundle_revision)
            );
            models.push(a.model.clone());
        }
        all.insert(id, attempts);
    }
    let suppliers: Vec<Value> = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_SUPPLIER_LEDGER").unwrap()).unwrap(),
    )
    .unwrap();
    let mut billed_models = models;
    let mut upstream_models: Vec<String> = suppliers
        .iter()
        .filter(|v| v["status"] == 200)
        .map(|v| v["model"].as_str().unwrap().to_owned())
        .collect();
    billed_models.sort();
    upstream_models.sort();
    // The original producer lost an explicit range during the disk fault.
    // No accounting query may manufacture unseen calls. Compare recovered, covered attempts.
    for model in &billed_models {
        let index = upstream_models
            .iter()
            .position(|m| m == model)
            .expect("unexpected billed model");
        upstream_models.remove(index);
    }
    assert_eq!(billed_models.len(), 4);
    let receipt = json!({"verdict":"pass","report_records":request.records.len(),"attempts_by_request":all,"recovered_supplier_calls":billed_models.len(),"unmatched_supplier_models":upstream_models});
    std::fs::write(
        std::env::var("HIROUTE_BILLING_RECEIPT").unwrap(),
        serde_json::to_vec_pretty(&receipt).unwrap(),
    )
    .unwrap();
}
