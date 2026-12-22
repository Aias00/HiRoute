//! Read existing, consumed authority for retiring expired Redis ledger state.
use super::*;
use deadpool_postgres::Transaction;

impl PgPool {
    /// Verify an already claimed, expired, non-import grant in the current
    /// control epoch. This never registers, claims or changes a grant. The
    /// returned original expiry must also be checked against Redis server time
    /// and its terminal-state retention window before Redis cleanup.
    pub async fn retired_quota_provision(
        &self,
        workspace: &WorkspaceId,
        grant_id: &str,
        redis_target: &str,
        redis_prefix: &str,
    ) -> Result<QuotaProvisionClaim, QuotaProvisionError> {
        if !valid_text(grant_id) || !valid_text(redis_target) || !valid_text(redis_prefix) {
            return Err(QuotaProvisionError::InvalidGrant);
        }
        tokio::time::timeout(
            Duration::from_millis(self.config.statement_timeout_ms),
            self.claim_quota_provision_in(
                workspace,
                grant_id,
                redis_target,
                redis_prefix,
                ClaimMode::Retired,
            ),
        )
        .await
        .map_err(|_| QuotaProvisionError::Unavailable)?
    }
}

pub(super) async fn require_workspace(
    tx: &Transaction<'_>,
    companion: &str,
    workspace: &WorkspaceId,
    control_epoch: &str,
) -> Result<(), QuotaProvisionError> {
    let valid: bool = tx
        .query_one(
            &format!("SELECT \"{companion}\".quota_retired_workspace($1,$2)"),
            &[&workspace.as_str(), &control_epoch],
        )
        .await
        .map_err(|error| match error.code() {
            Some(code) if *code == tokio_postgres::error::SqlState::UNDEFINED_FUNCTION => {
                QuotaProvisionError::Schema
            }
            Some(code) if *code == tokio_postgres::error::SqlState::INSUFFICIENT_PRIVILEGE => {
                QuotaProvisionError::Permission
            }
            _ => QuotaProvisionError::Unavailable,
        })?
        .try_get(0)
        .map_err(|_| QuotaProvisionError::Schema)?;
    if !valid {
        return Err(QuotaProvisionError::MissingAuthority);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retirement_requires_consumed_authority_at_the_original_expiry() {
        for (claimed, now, accepted) in [
            (false, 9, false),
            (false, 10, false),
            (false, 11, false),
            (true, 9, false),
            (true, 10, true),
            (true, 11, true),
        ] {
            assert_eq!(
                ClaimMode::Retired.validate_period(claimed, now, 10).is_ok(),
                accepted
            );
        }
    }

    #[test]
    fn normal_claims_still_refuse_expiry_even_after_consumption() {
        for claimed in [false, true] {
            assert!(ClaimMode::Opening.validate_period(claimed, 9, 10).is_ok());
            for now in [10, 11] {
                assert!(
                    ClaimMode::Opening
                        .validate_period(claimed, now, 10)
                        .is_err()
                );
            }
        }
    }
}
