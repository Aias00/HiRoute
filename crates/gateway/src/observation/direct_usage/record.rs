use super::super::{ExecutionFactEnvelopeV1, ObservationRecord};
use hiroute_control_protocol::v1::{BundleVersion, UsageRecord, UsageStream};
use hiroute_domain::{NativeContinuationEvidenceV1, RunObservationLink};
use sha2::{Digest, Sha256};

pub(super) fn capture(record: &ObservationRecord) -> Option<UsageRecord> {
    let version = record.stamp().bundle_version.as_deref()?;
    let identity = &record.stamp().identity;
    let (stream, event_id, request_id, schema) = match identity.channel.as_ref() {
        "execution_fact" => {
            let envelope: ExecutionFactEnvelopeV1 =
                serde_json::from_slice(record.payload()).ok()?;
            if envelope.sequence != record.stamp().sequence
                || envelope.producer.producer_epoch != identity.producer_epoch.as_ref()
                || envelope.producer.producer_id != identity.producer_id.as_ref()
                || envelope.producer.stream_id != identity.stream_id.as_ref()
                || envelope.schema_version != super::super::EXECUTION_FACT_SCHEMA
            {
                return None;
            }
            (
                UsageStream::ExecutionFact,
                envelope.event_id,
                envelope.correlation.request_id,
                envelope.schema_version,
            )
        }
        "run_relation" => {
            let envelope: RunObservationLink = serde_json::from_slice(record.payload()).ok()?;
            if envelope.producer_epoch != identity.producer_epoch.as_ref() {
                return None;
            }
            (
                UsageStream::RunRelation,
                envelope.source_event_id,
                envelope.request_id.to_string(),
                "hiroute.domain.run-observation-link/v1".into(),
            )
        }
        "native_continuation" => {
            let envelope: NativeContinuationEvidenceV1 =
                serde_json::from_slice(record.payload()).ok()?;
            if envelope.sequence != record.stamp().sequence
                || envelope.producer_epoch != identity.producer_epoch.as_ref()
                || envelope.producer_id != identity.producer_id.as_ref()
                || envelope.stream_id != identity.stream_id.as_ref()
                || envelope.schema_version != hiroute_domain::NATIVE_CONTINUATION_SCHEMA_V1
            {
                return None;
            }
            (
                UsageStream::NativeContinuation,
                envelope.event_id,
                envelope.request_id,
                envelope.schema_version,
            )
        }
        _ => return None,
    };
    if event_id.is_empty()
        || request_id.is_empty()
        || version.workspace_id.is_empty()
        || version.control_epoch.is_empty()
        || version.bundle_revision == 0
        || version.bundle_sha256.len() != 32
    {
        return None;
    }
    Some(UsageRecord {
        producer_epoch: identity.producer_epoch.to_string(),
        stream: stream as i32,
        sequence: record.stamp().sequence,
        event_id,
        request_id,
        bundle_version: Some(BundleVersion {
            workspace_id: version.workspace_id.clone(),
            control_epoch: version.control_epoch.clone(),
            bundle_revision: version.bundle_revision,
            bundle_sha256: version.bundle_sha256.clone(),
        }),
        envelope_schema: schema,
        envelope: record.payload().to_vec(),
        envelope_sha256: Sha256::digest(record.payload()).to_vec(),
    })
}

pub(super) fn batch_id(workspace: &str, epoch: &str, records: &[UsageRecord]) -> String {
    let mut digest = Sha256::new();
    digest.update(b"hiroute.usage.batch/v1\0");
    digest.update(workspace.as_bytes());
    digest.update(b"\0");
    digest.update(epoch.as_bytes());
    digest.update(b"\0");
    let mut encoded = Vec::new();
    for record in records {
        hiroute_control_protocol::bundles::encode_usage_record_into(record, &mut encoded);
        digest.update((encoded.len() as u64).to_be_bytes());
        digest.update(&encoded);
    }
    format!("{:x}", digest.finalize())
}

pub(super) fn wire_len(record: &UsageRecord) -> usize {
    hiroute_control_protocol::bundles::usage_record_encoded_len(record)
}

#[cfg(test)]
pub(super) fn encode(record: &UsageRecord) -> Vec<u8> {
    let mut output = Vec::new();
    hiroute_control_protocol::bundles::encode_usage_record_into(record, &mut output);
    output
}

/// Retained heap payload accounting, independent of protobuf wire limits.
pub(super) fn heap_bytes(record: &UsageRecord) -> usize {
    let bundle = record.bundle_version.as_ref().map_or(0, |bundle| {
        bundle.workspace_id.capacity()
            + bundle.control_epoch.capacity()
            + bundle.bundle_sha256.capacity()
    });
    record.producer_epoch.capacity()
        + record.event_id.capacity()
        + record.request_id.capacity()
        + record.envelope_schema.capacity()
        + record.envelope.capacity()
        + record.envelope_sha256.capacity()
        + bundle
}
