use hiroute_domain::WorkspaceId;
use hiroute_gateway::{
    ports::ExecutionScope,
    shared_redis::{RedisScript, RedisValue, SharedRedis},
};
use hiroute_management_storage::quota_provision::QuotaProvisionClaim;
use serde_json::{Value, json};
use std::sync::{Arc, OnceLock};

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Error {
    #[error("invalid management quota provisioning input")]
    InvalidInput,
    #[error("quota provisioning outcome is unavailable")]
    Unavailable,
    #[error("quota provisioning authority or ledger state was rejected")]
    Rejected,
    #[error("consumed quota grant requires ledger reconciliation")]
    LedgerMissing,
    #[error("quota ledger policy conflicts with the authorized definition")]
    PolicyConflict,
    #[error("quota ledger belongs to another issuance authority")]
    AuthorityConflict,
}

/// A consumed durable grant may verify an existing account, but cannot recreate
/// it after loss. Only the management database's committed claim enters here.
pub(crate) async fn apply(
    redis: &Arc<SharedRedis>,
    scope: &ExecutionScope,
    workspace: &WorkspaceId,
    claim: QuotaProvisionClaim,
) -> Result<Value, Error> {
    let address = claim
        .budget
        .ledger_address(workspace.as_str(), &claim.control_epoch);
    let policy = claim
        .budget
        .ledger_policy_digest()
        .map_err(|_| Error::InvalidInput)?;
    let account = format!("{}quota:{address}", redis.prefix());
    let mut keys = vec![
        account.clone(),
        format!("{account}:pending"),
        format!("{account}:reservations"),
    ];
    let mut args = vec![
        policy.as_str().to_owned(),
        claim.opening_micros.to_string(),
        claim.budget.expires_at_unix_ms.to_string(),
        u8::from(claim.first_use).to_string(),
        claim.grant_digest.clone(),
    ];
    let imported = claim.imported.as_ref();
    if let Some(opening) = imported {
        let holds=opening.holds.iter().map(|h|{
            keys.push(format!("{account}:import-hold:{}",h.token));
            json!({"token":h.token,"reservation_id":h.reservation_id,"source_budget_epoch":h.source_budget_epoch.to_string(),"source_state":h.source_state,"amount_micros":h.amount_micros.to_string(),"current_period":h.current_period})
        }).collect::<Vec<_>>();
        args.extend([
            opening
                .digest()
                .map_err(|_| Error::InvalidInput)?
                .to_string(),
            opening.available_micros.to_string(),
            opening.occupied_micros.to_string(),
            opening.spent_micros.to_string(),
            opening.lifetime_spent_micros.to_string(),
            opening.renewal_index.to_string(),
            opening.source_id.clone(),
            opening.manifest_digest.to_string(),
            serde_json::to_string(&holds).map_err(|_| Error::InvalidInput)?,
        ]);
    }
    let args = args.into_iter().map(String::into_bytes).collect::<Vec<_>>();
    static SCRIPT: OnceLock<RedisScript> = OnceLock::new();
    static IMPORT: OnceLock<RedisScript> = OnceLock::new();
    let script = if imported.is_some() {
        IMPORT.get_or_init(|| RedisScript::new(include_str!("import.lua")))
    } else {
        SCRIPT.get_or_init(|| RedisScript::new(include_str!("provision.lua")))
    };
    let outcome = match redis.eval(script, &keys, &args, &address, scope).await {
        Ok(RedisValue::Integer(1)) => "created",
        Ok(RedisValue::Integer(2)) => "existing",
        Ok(RedisValue::Integer(-1)) => return Err(Error::Rejected),
        Ok(RedisValue::Integer(-2)) => return Err(Error::LedgerMissing),
        Ok(RedisValue::Integer(-3)) => return Err(Error::PolicyConflict),
        Ok(RedisValue::Integer(-4)) => return Err(Error::AuthorityConflict),
        _ => return Err(Error::Unavailable),
    };
    Ok(json!({
        "outcome": outcome, "ledger_address": address,
        "ledger_policy_digest": policy, "grant_digest": claim.grant_digest,
    }))
}

/// Closed receipts stay available for duplicate settlement for at least a week.
/// Spending is already fenced by the immutable, expired PG-authorized period.
const TERMINAL_RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const PRUNE_PAGE: u64 = 32;
const MAX_PRUNE_PENDING: usize = 4096;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PruneCursor {
    ledger: String,
    scan: String,
    pending: Vec<String>,
}

impl PruneCursor {
    fn decode(value: Option<&str>, address: &str) -> Result<Self, Error> {
        let cursor = match value {
            None => Self {
                ledger: address.into(),
                scan: "0".into(),
                pending: vec![],
            },
            Some(raw) if raw.len() <= 1024 * 1024 => {
                serde_json::from_str(raw).map_err(|_| Error::InvalidInput)?
            }
            Some(_) => return Err(Error::InvalidInput),
        };
        if cursor.ledger != address
            || !scan_cursor(&cursor.scan)
            || cursor.pending.len() > MAX_PRUNE_PENDING
            || cursor
                .pending
                .iter()
                .any(|value| !reservation_suffix(value))
        {
            return Err(Error::InvalidInput);
        }
        Ok(cursor)
    }
}

fn scan_cursor(value: &str) -> bool {
    value
        .parse::<u64>()
        .is_ok_and(|number| number.to_string() == value)
}

fn reservation_suffix(value: &str) -> bool {
    value
        .strip_prefix("reservation:")
        .or_else(|| value.strip_prefix("import-hold:"))
        .is_some_and(|token| {
            token.len() == 64
                && token
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
}

/// Requires the independent retired-quota PG authorization. This never consumes
/// a grant, creates credit, publishes a period or mutates any unsettled state.
pub(crate) async fn prune_retired(
    redis: &Arc<SharedRedis>,
    scope: &ExecutionScope,
    workspace: &WorkspaceId,
    claim: QuotaProvisionClaim,
    cursor: Option<&str>,
) -> Result<Value, Error> {
    if claim.first_use || claim.imported.is_some() {
        return Err(Error::InvalidInput);
    }
    let address = claim
        .budget
        .ledger_address(workspace.as_str(), &claim.control_epoch);
    let policy = claim
        .budget
        .ledger_policy_digest()
        .map_err(|_| Error::InvalidInput)?;
    let cursor = PruneCursor::decode(cursor, &address)?;
    let account = format!("{}quota:{address}", redis.prefix());
    let keys = [
        account.clone(),
        format!("{account}:pending"),
        format!("{account}:reservations"),
    ];
    let args = [
        policy.to_string(),
        claim.opening_micros.to_string(),
        claim.budget.expires_at_unix_ms.to_string(),
        claim.grant_digest.clone(),
        TERMINAL_RETENTION_MS.to_string(),
        cursor.scan,
        serde_json::to_string(&cursor.pending).map_err(|_| Error::InvalidInput)?,
    ]
    .map(String::into_bytes);
    static PRUNE: OnceLock<RedisScript> = OnceLock::new();
    let result = redis
        .eval(
            PRUNE.get_or_init(|| RedisScript::new(include_str!("prune.lua"))),
            &keys,
            &args,
            &address,
            scope,
        )
        .await;
    let fields = match result {
        Ok(RedisValue::Array(fields)) => fields,
        Ok(RedisValue::Integer(-1)) => return Err(Error::Rejected),
        Ok(RedisValue::Integer(-2)) => return Err(Error::LedgerMissing),
        Ok(RedisValue::Integer(-3)) => return Err(Error::PolicyConflict),
        Ok(RedisValue::Integer(-4)) => return Err(Error::AuthorityConflict),
        _ => return Err(Error::Unavailable),
    };
    prune_receipt(fields, &address, policy.as_str(), &claim.grant_digest)
}

fn prune_receipt(
    fields: Vec<RedisValue>,
    address: &str,
    policy: &str,
    grant: &str,
) -> Result<Value, Error> {
    let [
        RedisValue::Bytes(scan),
        RedisValue::Array(tail),
        RedisValue::Integer(inspected),
        RedisValue::Integer(removed),
        RedisValue::Integer(retained),
    ]: [RedisValue; 5] = fields.try_into().map_err(|_| Error::Unavailable)?
    else {
        return Err(Error::Unavailable);
    };
    let scan = String::from_utf8(scan).map_err(|_| Error::Unavailable)?;
    if !scan_cursor(&scan)
        || tail.len() > MAX_PRUNE_PENDING
        || !(0..=PRUNE_PAGE as i64).contains(&inspected)
        || !(0..=PRUNE_PAGE as i64).contains(&removed)
        || !(0..=PRUNE_PAGE as i64).contains(&retained)
        || removed + retained != inspected
    {
        return Err(Error::Unavailable);
    }
    let pending = tail
        .into_iter()
        .map(|value| {
            let RedisValue::Bytes(value) = value else {
                return Err(Error::Unavailable);
            };
            let value = String::from_utf8(value).map_err(|_| Error::Unavailable)?;
            if !reservation_suffix(&value) {
                return Err(Error::Unavailable);
            }
            Ok(value)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let done = scan == "0" && pending.is_empty();
    let cursor = PruneCursor {
        ledger: address.into(),
        scan,
        pending,
    };
    let next = if done {
        None
    } else {
        Some(serde_json::to_string(&cursor).map_err(|_| Error::Unavailable)?)
    };
    Ok(json!({
        "outcome": "pruned_retired", "ledger_address": address,
        "ledger_policy_digest": policy, "grant_digest": grant,
        "retention_days": TERMINAL_RETENTION_MS / (24 * 60 * 60 * 1000),
        "inspected": inspected, "removed": removed, "retained": retained,
        "pending": cursor.pending.len(), "next_cursor": next, "scan_complete": done,
    }))
}

#[cfg(test)]
mod prune_tests {
    use super::*;

    #[test]
    fn prune_cursor_binds_its_ledger_and_preserves_unprocessed_tokens() {
        let suffix = format!("reservation:{}", "a".repeat(64));
        let cursor = serde_json::to_string(&PruneCursor {
            ledger: "ledger".into(),
            scan: u64::MAX.to_string(),
            pending: vec![suffix.clone()],
        })
        .unwrap();
        let decoded = PruneCursor::decode(Some(&cursor), "ledger").unwrap();
        assert_eq!(decoded.pending, [suffix]);
        assert!(PruneCursor::decode(Some(&cursor), "other").is_err());
        assert!(
            PruneCursor::decode(
                Some(r#"{"ledger":"ledger","scan":"00","pending":[]}"#),
                "ledger"
            )
            .is_err()
        );
        assert!(!reservation_suffix("other:reservation:request-body"));
    }

    #[test]
    fn prune_receipt_keeps_the_tail_even_after_the_redis_cursor_reaches_zero() {
        let suffix = format!("reservation:{}", "b".repeat(64));
        let receipt = prune_receipt(
            vec![
                RedisValue::Bytes(b"0".to_vec()),
                RedisValue::Array(vec![RedisValue::Bytes(suffix.clone().into_bytes())]),
                RedisValue::Integer(32),
                RedisValue::Integer(5),
                RedisValue::Integer(27),
            ],
            "ledger",
            "policy",
            "grant",
        )
        .unwrap();
        assert_eq!(receipt["scan_complete"], false);
        assert_eq!(
            PruneCursor::decode(receipt["next_cursor"].as_str(), "ledger")
                .unwrap()
                .pending,
            [suffix]
        );
    }
}
