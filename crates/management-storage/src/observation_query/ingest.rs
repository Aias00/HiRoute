//! Query indexes and Direct events become visible at the same transaction commit.
pub(crate) use super::retention::retire_deleted_session;
use super::*;
use crate::tier1::{BilledAttempt, ReportError, rebill_retained_attempts};
use hiroute_control_protocol::v1::{UsageRecord, UsageStream};
use hiroute_domain::*;
use hiroute_integrations::gateway::project_execution_payload;
use hiroute_observation::{
    receipt, store::project_safe_fact, valuation::aggregate_projected_amounts,
};
use prost::Message;
use std::collections::{BTreeMap, BTreeSet};
use tokio_postgres::Transaction;

pub(crate) async fn enabled(
    tx: &impl deadpool_postgres::GenericClient,
    schema: &str,
) -> Result<bool, tokio_postgres::Error> {
    Ok(tx
        .query_one(
            "SELECT to_regclass($1)::text",
            &[&format!("{schema}.observation_query_meta")],
        )
        .await?
        .get::<_, Option<String>>(0)
        .is_some())
}
/// Writers share a deletion fence until commit. Retention and other owners
/// still take the exclusive fence before `observation_query_meta FOR UPDATE`,
/// so erasure cannot interleave with event insertion and cannot queue on
/// `observation_query_meta`'s tuple lock ahead of an in-flight writer's
/// `FOR NO KEY UPDATE` projection upgrade (which would otherwise form a
/// 3-way PostgreSQL `LockTuple`/`MultiXact` deadlock).
pub(crate) async fn begin_direct(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
) -> Result<(), tokio_postgres::Error> {
    tx.query_one(
        "SELECT pg_advisory_xact_lock_shared(
            hashtextextended(jsonb_build_array('hiroute.observation_query.fence', $1::text, $2::text)::text, 0)
         )",
        &[&ws, &epoch],
    )
    .await?;
    ensure_meta(tx, ws, epoch).await?;
    tx.query_one("SELECT revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2 FOR KEY SHARE",&[&ws,&epoch]).await?;
    Ok(())
}

async fn ensure_meta(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
) -> Result<(), tokio_postgres::Error> {
    tx.execute("INSERT INTO observation_query_meta(workspace,control_epoch) VALUES($1,$2) ON CONFLICT DO NOTHING",&[&ws,&epoch]).await?;
    Ok(())
}

pub(crate) async fn lock(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
) -> Result<(), tokio_postgres::Error> {
    tx.query_one(
        "SELECT pg_advisory_xact_lock(
            hashtextextended(jsonb_build_array('hiroute.observation_query.fence', $1::text, $2::text)::text, 0)
         )",
        &[&ws, &epoch],
    )
    .await?;
    ensure_meta(tx, ws, epoch).await?;
    tx.query_one("SELECT revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2 FOR UPDATE",&[&ws,&epoch]).await?;
    Ok(())
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestErasure {
    ContentOnly,
    Full,
}

pub(crate) async fn erasure(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    request: &str,
) -> Result<Option<RequestErasure>, tokio_postgres::Error> {
    Ok(tx.query_opt("SELECT content_only FROM observation_query_tombstone WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&ws,&epoch,&request]).await?.map(|row| {
        if row.get(0) {
            RequestErasure::ContentOnly
        } else {
            RequestErasure::Full
        }
    }))
}

pub(crate) async fn retired(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    request: &str,
) -> Result<bool, tokio_postgres::Error> {
    Ok(erasure(tx, ws, epoch, request).await?.is_some())
}

pub(crate) type AffectedRequests<'a> = BTreeMap<String, Vec<(i64, &'a UsageRecord)>>;

pub(crate) async fn refresh(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    requests: &AffectedRequests<'_>,
) -> Result<(), crate::tier1::ReportError> {
    if requests.is_empty() {
        return Ok(());
    }
    // Only the projection tail needs a single commit order: sessions, turns,
    // quality, numeric generations and native graphs span multiple requests.
    // NO KEY UPDATE is compatible with the other writers' deletion fences.
    // Never upgrade to FOR UPDATE here, including in nested maintenance.
    tx.query_one("SELECT revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2 FOR NO KEY UPDATE",&[&ws,&epoch]).await?;
    let mut memberships = Vec::new();
    let mut changed = false;
    'requests: for (request, late) in requests {
        let content_only = match erasure(tx, ws, epoch, request).await? {
            Some(RequestErasure::Full) => continue,
            Some(RequestErasure::ContentOnly) => true,
            None => false,
        };
        let mut facts = Vec::new();
        let mut records = Vec::new();
        let retained = if content_only {
            let Some((retained_facts, billing)) =
                apply_late_accounting(tx, ws, epoch, request, late).await?
            else {
                continue;
            };
            facts = retained_facts;
            Some(billing)
        } else {
            let rows=tx.query("SELECT e.stream_id,e.record FROM tier1_event e JOIN tier1_stream s ON s.id=e.stream_id WHERE s.workspace=$1 AND s.control_epoch=$2 AND e.request_id=$3 AND e.sequence<=s.through_sequence AND octet_length(e.record)>0 ORDER BY s.producer_epoch,s.stream,e.sequence",&[&ws,&epoch,&request]).await?;
            let committed = rows
                .into_iter()
                .map(|row| {
                    let record = UsageRecord::decode(row.get::<_, &[u8]>(1))
                        .map_err(|_| ReportError::DataLoss)?;
                    Ok((row.get::<_, i64>(0), record))
                })
                .collect::<Result<Vec<_>, ReportError>>()?;
            // Check older raw events before projecting any of them. Tier 1 can
            // already hold records from before the query schema was installed.
            changed = true;
            for (_, record) in &committed {
                if retire_deleted_session(tx, ws, epoch, record).await? {
                    continue 'requests;
                }
            }
            for (stream_id, record) in committed {
                if record.stream == UsageStream::RunRelation as i32 {
                    let link: RunObservationLink = serde_json::from_slice(&record.envelope)
                        .map_err(|_| crate::tier1::ReportError::DataLoss)?;
                    let scope = CanonicalDigest::of(&(
                        &link.task_id,
                        &link.run_id,
                        &link.plan_id,
                        &link.plan_revision,
                        &link.publication_ref,
                        &link.harness_id,
                        &link.protocol_kind,
                        &link.native_session_id,
                        &link.native_turn_id,
                        &link.parent_context_ref,
                        &link.continued_from_run_id,
                    ))
                    .map_err(|_| crate::tier1::ReportError::DataLoss)?
                    .to_string();
                    let body = serde_json::to_string(&link)
                        .map_err(|_| crate::tier1::ReportError::DataLoss)?;
                    tx.execute("INSERT INTO observation_query_relation(workspace,control_epoch,request_id,body,scope_digest,run_id) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(workspace,control_epoch,request_id) DO UPDATE SET conflicted=observation_query_relation.conflicted OR observation_query_relation.scope_digest<>excluded.scope_digest",&[&ws,&epoch,&request,&body,&scope,&link.run_id]).await?;
                } else if record.stream == UsageStream::ExecutionFact as i32 {
                    let fact = project_execution_payload(&record.envelope)
                        .map_err(|_| crate::tier1::ReportError::DataLoss)?;
                    persist_fact(tx, ws, epoch, stream_id, &fact, &record.envelope, false).await?;
                    facts.push(fact);
                    records.push(record);
                }
            }
            None
        };
        if facts.is_empty() {
            continue;
        }
        facts.sort_by_key(|f| f.sequence);
        receipt::validate_projected_facts(&facts)
            .map_err(|_| crate::tier1::ReportError::DataLoss)?;
        changed = true;
        let first = &facts[0];
        let started = first
            .occurred_at_ms()
            .map_err(|_| crate::tier1::ReportError::DataLoss)?;
        let updated = facts
            .iter()
            .filter_map(|f| f.occurred_at_ms().ok())
            .max()
            .unwrap_or(started);
        let mut summary = summary(&facts).map_err(|_| crate::tier1::ReportError::DataLoss)?;
        let complete = receipt::completeness_from_facts(&facts);
        let billing = if let Some(retained) = retained {
            rebill_retained_attempts(retained, &facts)?
        } else {
            crate::tier1::bill_records(records)?
        };
        let terminal = facts
            .iter()
            .any(|f| matches!(f.fact, ExecutionFactV1::RequestFinished { .. }));
        let attempts = billing
            .iter()
            .filter_map(|a| a.valuation.clone())
            .collect::<Vec<_>>();
        let unknown = billing.iter().filter(|a| a.valuation.is_none()).count() as u64;
        let amounts = aggregate_projected_amounts(
            &attempts,
            unknown,
            complete != FactsCompleteness::Complete,
            terminal,
        );
        let input_revision = facts
            .iter()
            .filter(|f| {
                matches!(
                    f.fact,
                    ExecutionFactV1::RouteDecision(_)
                        | ExecutionFactV1::AttemptStarted { .. }
                        | ExecutionFactV1::UsageAndCache { .. }
                        | ExecutionFactV1::RequestFinished { .. }
                )
            })
            .count() as u64;
        let valuation = ObservationValuationSummaryV2 {
            schema: "hiroute.observation.valuation-summary/v2".into(),
            request_id: first.correlation.request_id.clone(),
            input_revision,
            settled_revision: Some(input_revision),
            pending: false,
            terminal_observed: terminal,
            facts_partial: complete != FactsCompleteness::Complete,
            unknown_attempt_count: Some(unknown),
            amounts: amounts
                .into_iter()
                .map(|v| ObservationValuationAmountV2 {
                    currency: v.currency,
                    valuation_kind: v.valuation_kind,
                    known_sum_micros: v.known_sum_micros,
                    coverage: match v.coverage {
                        hiroute_observation::valuation::MetricCoverage::Complete => {
                            ObservationMetricCoverageV2::Complete
                        }
                        hiroute_observation::valuation::MetricCoverage::Partial => {
                            ObservationMetricCoverageV2::Partial
                        }
                        _ => ObservationMetricCoverageV2::Unknown,
                    },
                    missing_attempt_count: v.missing_attempt_count,
                })
                .collect(),
        };
        let terminal_metadata = facts.iter().find_map(|f| match f.fact {
            ExecutionFactV1::RequestFinished {
                accepted_attempt_ordinal,
                ..
            } => Some((f.occurred_at_ms(), accepted_attempt_ordinal)),
            _ => None,
        });
        let finished_at_ms = terminal_metadata
            .as_ref()
            .map(|(at, _)| *at)
            .transpose()
            .map_err(|_| crate::tier1::ReportError::DataLoss)?;
        let accepted_ordinal = terminal_metadata
            .and_then(|(_, ordinal)| ordinal)
            .map(i32::try_from)
            .transpose()
            .map_err(|_| crate::tier1::ReportError::DataLoss)?;

        let facts_completeness = serde_json::to_value(complete)
            .map_err(|_| crate::tier1::ReportError::DataLoss)?
            .as_str()
            .ok_or(crate::tier1::ReportError::DataLoss)?
            .to_owned();
        let turn_id = first.correlation.turn_id.to_string();
        let session = summary.session_id.clone();
        let model = summary.final_native_model.clone();
        let outcome = summary.outcome.clone();
        if content_only {
            // The content eraser removed the receipt body. Keep only an ID that
            // already belonged to the retained request.
            summary.receipt_id = tx
                .query_one(
                    "SELECT receipt_id FROM observation_query_request
                 WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",
                    &[&ws, &epoch, &request],
                )
                .await?
                .get(0);
        }
        let json =
            serde_json::to_string(&summary).map_err(|_| crate::tier1::ReportError::DataLoss)?;
        let value =
            serde_json::to_string(&valuation).map_err(|_| crate::tier1::ReportError::DataLoss)?;
        let timeline_facts =
            serde_json::to_string(&facts).map_err(|_| crate::tier1::ReportError::DataLoss)?;
        let billed =
            serde_json::to_string(&billing).map_err(|_| crate::tier1::ReportError::DataLoss)?;
        let relation=tx.query_opt("SELECT conflicted FROM observation_query_relation WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&ws,&epoch,&request]).await?;
        let linked = relation.as_ref().is_some_and(|r| !r.get::<_, bool>(0));
        let conflicted = relation.as_ref().is_some_and(|r| r.get::<_, bool>(0));
        let explicit = facts.iter().find_map(|f| match f.fact {
            ExecutionFactV1::ValueSnapshot { traffic_kind, .. } => Some(traffic_kind),
            _ => None,
        });
        let traffic = receipt::projected_traffic_kind(
            explicit,
            linked,
            facts
                .iter()
                .any(|f| matches!(f.fact, ExecutionFactV1::UsageAndCache { .. })),
            conflicted,
        )
        .map_err(|_| crate::tier1::ReportError::DataLoss)?;
        if content_only {
            tx.execute(
                "UPDATE observation_query_request
                 SET updated_at_ms=GREATEST(updated_at_ms,$4), outcome=$5, native_model=$6,
                     summary=$7, valuation=$8, billing=$9, traffic_kind=$10,
                     finished_at_ms=$11, accepted_ordinal=$12, timeline_facts=$13,
                     facts_completeness=$14
                 WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",
                &[
                    &ws,
                    &epoch,
                    &request,
                    &updated,
                    &outcome,
                    &model,
                    &json,
                    &value,
                    &billed,
                    &traffic,
                    &finished_at_ms,
                    &accepted_ordinal,
                    &timeline_facts,
                    &facts_completeness,
                ],
            )
            .await?;
            tx.execute(
                "UPDATE observation_query_legacy_session SET updated_at_ms=GREATEST(updated_at_ms,$4)
                 WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3",
                &[&ws, &epoch, &session, &updated],
            ).await?;
            super::content_state::session_facts(tx, ws, epoch, &session)
                .await
                .map_err(|_| ReportError::DataLoss)?;
            continue;
        }
        let old_quality=tx.query_opt("SELECT quality FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&ws,&epoch,&request]).await?.and_then(|row|row.get::<_,Option<String>>(0)).map(|body|serde_json::from_str::<Vec<ExecutionFactEnvelopeV1>>(&body)).transpose().map_err(|_|crate::tier1::ReportError::DataLoss)?.unwrap_or_default();
        if quality_effects(&old_quality)? != quality_effects(&facts)? {
            tx.execute("UPDATE observation_query_meta SET quality_revision=quality_revision+1 WHERE workspace=$1 AND control_epoch=$2",&[&ws,&epoch]).await?;
        }
        memberships.extend(
            facts
                .iter()
                .filter(|f| {
                    matches!(
                        f.fact,
                        ExecutionFactV1::AgentTurnAdmitted(_)
                            | ExecutionFactV1::AgentTurnFinished { .. }
                            | ExecutionFactV1::RouteDecision(_)
                    )
                })
                .cloned(),
        );
        for attempt in &billing {
            tx.execute("INSERT INTO observation_query_attempt_model(workspace,control_epoch,request_id,model) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING",&[&ws,&epoch,&request,&attempt.model]).await?;
        }
        quality_members(tx, ws, epoch, &facts).await?;
        let plan = summary.routing_context.plan_id.clone();
        let plan_revision = match first.trust.route {
            hiroute_domain::ModelRequestRouteV2::Plan { revision, .. } => {
                Some(i64::try_from(revision).map_err(|_| crate::tier1::ReportError::DataLoss)?)
            }
            _ => None,
        };
        let frozen_receipt = if terminal {
            Some(
                receipt::build_projected_receipt(&facts, complete)
                    .map_err(|_| crate::tier1::ReportError::DataLoss)?,
            )
        } else {
            None
        };
        let receipt_id = frozen_receipt.as_ref().map(|r| r.receipt_id.to_string());
        let receipt_json = frozen_receipt
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| crate::tier1::ReportError::DataLoss)?;
        let quality = serde_json::to_string(
            &facts
                .iter()
                .filter(|f| {
                    matches!(
                        f.fact,
                        ExecutionFactV1::RouteDecision(_)
                            | ExecutionFactV1::AgentTurnAdmitted(_)
                            | ExecutionFactV1::CandidateDecision(_)
                            | ExecutionFactV1::AgentTurnFinished { .. }
                            | ExecutionFactV1::BranchAssessmentRecorded { .. }
                            | ExecutionFactV1::StageAssessmentRecorded(_)
                    )
                })
                .collect::<Vec<_>>(),
        )
        .map_err(|_| crate::tier1::ReportError::DataLoss)?;
        let new_request:bool=!tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3)",&[&ws,&epoch,&request]).await?.get::<_,bool>(0);
        let correlation = serde_json::to_value(first.correlation.correlation_provenance)
            .map_err(|_| crate::tier1::ReportError::DataLoss)?
            .as_str()
            .ok_or(crate::tier1::ReportError::DataLoss)?
            .to_owned();
        let session_scope = serde_json::to_value(first.correlation.session_scope)
            .map_err(|_| crate::tier1::ReportError::DataLoss)?
            .as_str()
            .ok_or(crate::tier1::ReportError::DataLoss)?
            .to_owned();
        let capture_policy = super::content_state::capture_policy(&facts);
        tx.execute("INSERT INTO observation_query_request(workspace,control_epoch,request_id,session_id,started_at_ms,updated_at_ms,plan_id,outcome,native_model,summary,valuation,billing,quality,traffic_kind,correlation,session_scope,plan_revision,finished_at_ms,accepted_ordinal,timeline_facts,turn_id,receipt_id,receipt,facts_completeness,content_capture_enabled) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23,$24,$25) ON CONFLICT(workspace,control_epoch,request_id) DO UPDATE SET receipt_id=coalesce(observation_query_request.receipt_id,excluded.receipt_id),receipt=coalesce(observation_query_request.receipt,excluded.receipt),facts_completeness=excluded.facts_completeness,updated_at_ms=excluded.updated_at_ms,outcome=excluded.outcome,native_model=excluded.native_model,summary=excluded.summary,valuation=excluded.valuation,billing=excluded.billing,quality=excluded.quality,traffic_kind=excluded.traffic_kind,correlation=excluded.correlation,session_scope=excluded.session_scope,plan_revision=excluded.plan_revision,finished_at_ms=excluded.finished_at_ms,accepted_ordinal=excluded.accepted_ordinal,timeline_facts=excluded.timeline_facts,content_capture_enabled=coalesce(observation_query_request.content_capture_enabled,excluded.content_capture_enabled)",&[&ws,&epoch,&request,&session,&started,&updated,&plan,&outcome,&model,&json,&value,&billed,&quality,&traffic,&correlation,&session_scope,&plan_revision,&finished_at_ms,&accepted_ordinal,&timeline_facts,&turn_id,&receipt_id,&receipt_json,&facts_completeness,&capture_policy]).await?;
        if let Some(row)=tx.query_opt("SELECT correlation FROM observation_query_legacy_session WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3",&[&ws,&epoch,&session]).await?{let previous:String=row.get(0);if previous!="unproven"&&previous!=correlation{return Err(crate::tier1::ReportError::DataLoss)}}
        tx.execute("INSERT INTO observation_query_legacy_session(workspace,control_epoch,session_id,agent_id,correlation,started_at_ms,updated_at_ms,facts_completeness,content_completeness) VALUES($1,$2,$3,'',$4,$5,$6,$7,'unknown') ON CONFLICT(workspace,control_epoch,session_id) DO UPDATE SET updated_at_ms=greatest(observation_query_legacy_session.updated_at_ms,excluded.updated_at_ms),correlation=CASE WHEN observation_query_legacy_session.correlation='unproven' THEN excluded.correlation ELSE observation_query_legacy_session.correlation END,content_completeness=CASE WHEN $8 THEN 'unknown' ELSE observation_query_legacy_session.content_completeness END,tombstone_reason=CASE WHEN $8 THEN NULL ELSE observation_query_legacy_session.tombstone_reason END",&[&ws,&epoch,&session,&correlation,&started,&updated,&facts_completeness,&new_request]).await?;
        super::content_state::request(tx, ws, epoch, request)
            .await
            .map_err(|_| crate::tier1::ReportError::DataLoss)?;
        super::content_state::session_facts(tx, ws, epoch, &session)
            .await
            .map_err(|_| crate::tier1::ReportError::DataLoss)?;
    }
    if !changed {
        return Ok(());
    }
    super::delivery::order(tx, ws, epoch, &mut memberships, true)
        .await
        .map_err(|_| crate::tier1::ReportError::DataLoss)?;
    for fact in &memberships {
        super::turns::project(tx, ws, epoch, fact).await?;
    }
    super::analysis::reasons::project(tx, ws, epoch, &memberships).await?;
    super::analysis::numeric::reconcile_locked(tx, ws, epoch, 200)
        .await
        .map_err(|e| match e {
            Error::Corrupt => crate::tier1::ReportError::DataLoss,
            _ => crate::tier1::ReportError::Storage(PgError::Database),
        })?;
    tx.execute("UPDATE observation_query_meta SET revision=revision+1 WHERE workspace=$1 AND control_epoch=$2",&[&ws,&epoch]).await?;
    Ok(())
}

async fn persist_fact(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    stream_id: i64,
    fact: &ExecutionFactEnvelopeV1,
    original: &[u8],
    sensitive_fields_deleted: bool,
) -> Result<(), ReportError> {
    let mut safe = project_safe_fact(fact, &CanonicalDigest::of_bytes(original))
        .map_err(|_| ReportError::DataLoss)?;
    safe.sensitive_fields_deleted = sensitive_fields_deleted;
    let safe = serde_json::to_string(&safe).map_err(|_| ReportError::DataLoss)?;
    tx.execute(
        "INSERT INTO observation_query_fact(workspace,control_epoch,request_id,stream_id,sequence,safe_fact)
         VALUES($1,$2,$3,$4,$5::text::numeric,$6) ON CONFLICT DO NOTHING",
        &[&ws,&epoch,&fact.correlation.request_id.as_str(),&stream_id,&fact.sequence.to_string(),&safe],
    ).await?;
    Ok(())
}

async fn apply_late_accounting(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    request: &str,
    late: &[(i64, &UsageRecord)],
) -> Result<Option<(Vec<ExecutionFactEnvelopeV1>, Vec<BilledAttempt>)>, ReportError> {
    if late.is_empty() {
        return Ok(None);
    }
    // A session fence can also create a tombstone for a previously unseen
    // request. Require the retained projection marked by the actual eraser.
    let Some(row) = tx.query_opt(
        "SELECT r.timeline_facts,r.billing FROM observation_query_request r
         JOIN observation_query_tombstone t USING(workspace,control_epoch,request_id,session_id)
         WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.request_id=$3
           AND r.timeline_facts IS NOT NULL AND r.billing IS NOT NULL
           AND EXISTS(SELECT 1 FROM observation_query_fact f
               WHERE (f.workspace,f.control_epoch,f.request_id)=(r.workspace,r.control_epoch,r.request_id)
                 AND f.safe_fact::jsonb->>'sensitive_fields_deleted'='true')",
        &[&ws, &epoch, &request],
    ).await? else {
        return Ok(None);
    };
    let mut facts: Vec<ExecutionFactEnvelopeV1> =
        serde_json::from_str(row.get(0)).map_err(|_| ReportError::DataLoss)?;
    let billing: Vec<BilledAttempt> =
        serde_json::from_str(row.get(1)).map_err(|_| ReportError::DataLoss)?;
    let original_count = facts.len();
    for &(stream_id, record) in late {
        let fact =
            project_execution_payload(&record.envelope).map_err(|_| ReportError::DataLoss)?;
        match &fact.fact {
            // Pricing and attempt identity come from the retained start.
            ExecutionFactV1::UsageAndCache { .. } => {
                let attempt = fact.attempt_id.as_ref().ok_or(ReportError::DataLoss)?;
                if !facts.iter().any(|start| {
                    start.sequence < fact.sequence
                        && start.attempt_id == fact.attempt_id
                        && matches!(start.fact, ExecutionFactV1::AttemptStarted { .. })
                }) {
                    continue;
                }
                if !billing
                    .iter()
                    .any(|start| start.attempt_id == attempt.as_str())
                {
                    return Err(ReportError::DataLoss);
                }
            }
            // The optional failure reason is a validated closed code.
            ExecutionFactV1::RequestFinished { .. } => {}
            _ => continue,
        }
        let first = facts.first().ok_or(ReportError::DataLoss)?;
        if fact.producer != first.producer
            || fact.correlation != first.correlation
            || fact.trust != first.trust
        {
            return Err(ReportError::DataLoss);
        }
        persist_fact(tx, ws, epoch, stream_id, &fact, &record.envelope, true).await?;
        facts.push(fact);
    }
    Ok((facts.len() > original_count).then_some((facts, billing)))
}

pub(super) fn summary(facts: &[ExecutionFactEnvelopeV1]) -> Result<ObservedRequestSummary, Error> {
    let first = facts.first().ok_or(Error::NotFound)?;
    let mut models = BTreeSet::new();
    let mut by_ordinal = BTreeMap::new();
    let mut outcome = None;
    let mut accepted = None;
    for e in facts {
        match &e.fact {
            ExecutionFactV1::AttemptStarted {
                ordinal,
                request_model,
                ..
            } => {
                models.insert(request_model.clone());
                by_ordinal.insert(*ordinal, request_model.clone());
            }
            ExecutionFactV1::RequestFinished {
                outcome: o,
                accepted_attempt_ordinal,
                ..
            } => {
                outcome = Some(
                    serde_json::to_value(o)
                        .map_err(storage)?
                        .as_str()
                        .ok_or(Error::Corrupt)?
                        .into(),
                );
                accepted = *accepted_attempt_ordinal;
            }
            _ => {}
        }
    }
    let receipt = outcome.as_ref().and_then(|_| {
        receipt::build_projected_receipt(facts, receipt::completeness_from_facts(facts)).ok()
    });
    Ok(ObservedRequestSummary {
        session_id: first.correlation.conversation_id.to_string(),
        request_id: first.correlation.request_id.to_string(),
        started_at_ms: first.occurred_at_ms().map_err(storage)?,
        outcome,
        receipt_id: receipt.map(|r| r.receipt_id.to_string()),
        run_id: None,
        parent_context_ref: None,
        native_turn_id: None,
        relation_conflicted: false,
        routing_context: ObservationRoutingContextV1::from_execution_trust(&first.trust),
        native_auxiliary: None,
        attempted_model_count: models.len() as u32,
        within_request_fallback: if models.is_empty() {
            None
        } else {
            Some(models.len() > 1)
        },
        final_native_model: accepted.and_then(|i| by_ordinal.get(&i).cloned()),
        between_turn_model_change: None,
        previous_native_turn_id: None,
        previous_turn_model: None,
        turn_final_native_model: None,
    })
}

fn quality_effects(facts: &[ExecutionFactEnvelopeV1]) -> Result<String, crate::tier1::ReportError> {
    let effects = facts
        .iter()
        .filter(|f| match &f.fact {
            ExecutionFactV1::AgentTurnFinished { .. }
            | ExecutionFactV1::StageAssessmentRecorded(_)
            | ExecutionFactV1::BranchAssessmentRecorded { .. } => true,
            ExecutionFactV1::RouteDecision(d) => d
                .complexity
                .as_ref()
                .is_some_and(|c| c.competence_trigger.is_some()),
            _ => false,
        })
        .collect::<Vec<_>>();
    serde_json::to_string(&effects).map_err(|_| crate::tier1::ReportError::DataLoss)
}
async fn quality_members(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    facts: &[ExecutionFactEnvelopeV1],
) -> Result<(), crate::tier1::ReportError> {
    for fact in facts {
        let segment = match &fact.fact {
            ExecutionFactV1::AgentTurnFinished { segment_id, .. }
            | ExecutionFactV1::BranchAssessmentRecorded { segment_id, .. } => {
                Some(segment_id.as_str())
            }
            ExecutionFactV1::StageAssessmentRecorded(a) => Some(a.segment_id.as_str()),
            ExecutionFactV1::RouteDecision(d) => d
                .complexity
                .as_ref()
                .and_then(|c| c.competence_trigger.as_ref())
                .map(|t| t.segment_id.as_str()),
            _ => None,
        };
        if let Some(segment) = segment {
            tx.execute("INSERT INTO observation_query_quality_member(workspace,control_epoch,segment_id,request_id) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING",&[&ws,&epoch,&segment,&fact.correlation.request_id.as_str()]).await?;
        }
        if let ExecutionFactV1::AgentTurnFinished {
            segment_id,
            ordinal,
            first_request_id,
            plan_id,
            ..
        } = &fact.fact
        {
            if let Some(row)=tx.query_opt("SELECT session_id,plan_id FROM observation_query_quality_owner WHERE workspace=$1 AND control_epoch=$2 AND segment_id=$3",&[&ws,&epoch,&segment_id]).await?
                && (row.try_get::<_,String>(0).map_err(|_|crate::tier1::ReportError::DataLoss)?!=fact.correlation.conversation_id.as_str()||row.try_get::<_,String>(1).map_err(|_|crate::tier1::ReportError::DataLoss)?!=plan_id.as_str()) {return Err(crate::tier1::ReportError::DataLoss)}
            tx.execute("INSERT INTO observation_query_quality_owner(workspace,control_epoch,segment_id,first_request_id,first_turn_ordinal,session_id,plan_id) VALUES($1,$2,$3,$4,$5::text::numeric,$6,$7) ON CONFLICT(workspace,control_epoch,segment_id) DO UPDATE SET first_request_id=excluded.first_request_id,first_turn_ordinal=excluded.first_turn_ordinal WHERE excluded.first_turn_ordinal<observation_query_quality_owner.first_turn_ordinal",&[&ws,&epoch,&segment_id,&first_request_id.as_ref().map(|r|r.as_str()),&ordinal.to_string(),&fact.correlation.conversation_id.as_str(),&plan_id.as_str()]).await?;
            let old=tx.query_one("SELECT execution_witness FROM observation_query_quality_owner WHERE workspace=$1 AND control_epoch=$2 AND segment_id=$3",&[&ws,&epoch,&segment_id]).await?.get::<_,Option<String>>(0);
            let witness = if let Some(old) = old {
                let old: ExecutionFactEnvelopeV1 =
                    serde_json::from_str(&old).map_err(|_| crate::tier1::ReportError::DataLoss)?;
                super::witness::merge(&old, fact)?
            } else {
                fact.clone()
            };
            let witness =
                serde_json::to_string(&witness).map_err(|_| crate::tier1::ReportError::DataLoss)?;
            tx.execute("UPDATE observation_query_quality_owner SET execution_witness=$4 WHERE workspace=$1 AND control_epoch=$2 AND segment_id=$3",&[&ws,&epoch,&segment_id,&witness]).await?;
        }
    }
    Ok(())
}
