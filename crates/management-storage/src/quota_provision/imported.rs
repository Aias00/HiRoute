//! Decode historical import grants so the claim path can explicitly reject them.
use super::*;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaImportBinding {
    pub source_id: String,
    pub manifest_digest: CanonicalDigest,
    pub source_budget_epoch: u64,
    pub source_renewal_index: u64,
}
