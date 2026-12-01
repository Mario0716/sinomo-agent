//! Acknowledgement floors a current copy retains. The caller owns the copy's
//! writer fence; these shard-scoped files do not encode a filesystem identity.
use super::{MetadataBackendError, Result};
use serde::{Deserialize, Serialize};
use sinomo_dfs::{DfsMetadataPrefixProof, DfsMetadataShardId};
use std::path::Path;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct LegacyAcknowledgement {
    pub(crate) shard_id: DfsMetadataShardId,
    pub(crate) journal_sequence: u64,
    #[serde(default)]
    pub(crate) state_fingerprint: String,
    #[serde(default)]
    pub(crate) durable_prefix_proof: Option<DfsMetadataPrefixProof>,
}

fn invalid(message: impl std::fmt::Display) -> MetadataBackendError {
    MetadataBackendError::Serde(message.to_string())
}
fn merge(
    current: &LegacyAcknowledgement,
    incoming: &LegacyAcknowledgement,
) -> Result<LegacyAcknowledgement> {
    if incoming.journal_sequence != current.journal_sequence {
        return Ok(if incoming.journal_sequence > current.journal_sequence {
            incoming
        } else {
            current
        }
        .clone());
    }
    if !current.state_fingerprint.is_empty()
        && !incoming.state_fingerprint.is_empty()
        && current.state_fingerprint != incoming.state_fingerprint
        || current
            .durable_prefix_proof
            .as_ref()
            .zip(incoming.durable_prefix_proof.as_ref())
            .is_some_and(|(old, new)| old != new)
    {
        return Err(invalid(
            "retained acknowledgement forks at the same sequence",
        ));
    }
    let mut result = incoming.clone();
    if result.state_fingerprint.is_empty() {
        result.state_fingerprint = current.state_fingerprint.clone();
    }
    result.durable_prefix_proof = result
        .durable_prefix_proof
        .or_else(|| current.durable_prefix_proof.clone());
    Ok(result)
}
/// The floors the current copy at `root` retains for `shard`, read through
/// the ordinary floor reader. The caller has established that the copy is in
/// the current storage format; callers retain their source writer, identity
/// and native authority checks.
pub(crate) fn acknowledged_source_floors_for_root(
    root: &Path,
    shard: &DfsMetadataShardId,
) -> Result<Vec<LegacyAcknowledgement>> {
    let (prefix, authority) =
        sinomo_dfs::read_current_metadata_acknowledgement_floors(root, shard)?;
    let mut floors = Vec::new();
    if let Some(prefix) = prefix {
        floors.push(LegacyAcknowledgement {
            shard_id: prefix.shard_id,
            journal_sequence: prefix.journal_sequence,
            state_fingerprint: prefix.state_fingerprint,
            durable_prefix_proof: Some(prefix.durable_prefix_proof),
        });
    }
    if let Some(authority) = authority {
        let floor = LegacyAcknowledgement {
            shard_id: authority.shard_id,
            journal_sequence: authority.journal_sequence,
            state_fingerprint: String::new(),
            durable_prefix_proof: Some(authority.durable_prefix_proof),
        };
        for prefix in &floors {
            // A prefix floor and an authority floor at one sequence carry the
            // same proof.
            let _ = merge(prefix, &floor)?;
        }
        floors.push(floor);
    }
    Ok(floors)
}
