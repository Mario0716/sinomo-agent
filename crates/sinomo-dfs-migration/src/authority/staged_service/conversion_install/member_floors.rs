//! The acknowledgement floors a member's own copy of a converting shard
//! retains.
//!
//! A conversion image may replace a member's copy only if every prefix that
//! copy acknowledged is an ancestor of the attempt's source cut. The member
//! reads the floors under the source fence of its copy; the stage then proves
//! every floor an ancestor of the cut by extending it with the primary's
//! retained source journal frames up to the cut's exact prefix.
//!
//! A current copy retains exactly its own shard's floors, each with a
//! version-2 prefix proof. A copy that holds no rows retains none. A copy in
//! another storage format has no conversion and is refused.
//!
//! A floor of another shard, one without such a proof, and one the cut does
//! not extend refuse the stage with a [`FloorRefusal`].
use crate::metadata::MetadataSourceCut;
use crate::metadata::ack_floor::LegacyAcknowledgement;
use crate::metadata::source_ancestry::SourceAncestryVerifier;
use sinomo_dfs::{DfsMetadataShardId, MetadataBackendError};
use std::path::Path;
use std::sync::Arc;

type Result<T> = std::result::Result<T, MetadataBackendError>;

fn error(value: impl std::fmt::Display) -> MetadataBackendError {
    MetadataBackendError::Serde(value.to_string())
}

/// Why a member refuses to reconcile its copy's floors with a source cut.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::authority) enum FloorRefusal {
    /// The copy retains a floor of another shard, or one without a version-2
    /// prefix proof.
    UnanchoredNativeFloor { journal_sequence: u64 },
    /// The floors are not proved ancestors of the source cut.
    NotAncestor { reason: String },
}

impl std::fmt::Display for FloorRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnanchoredNativeFloor { journal_sequence } => write!(
                f,
                "this member's copy retains a foreign or unanchored floor at {journal_sequence}"
            ),
            Self::NotAncestor { reason } => write!(
                f,
                "this member's floors are not proved ancestors of the source cut: {reason}"
            ),
        }
    }
}

impl FloorRefusal {
    pub(in crate::authority) fn not_ancestor(failure: impl std::fmt::Display) -> Self {
        Self::NotAncestor {
            reason: failure.to_string(),
        }
    }
}

impl From<FloorRefusal> for MetadataBackendError {
    fn from(refusal: FloorRefusal) -> Self {
        error(format!("shard conversion stage refused: {refusal}"))
    }
}

/// A member's floors, held under the source fence of the copy they were read
/// from.
pub(in crate::authority) struct MemberFloors {
    _fences: Vec<Arc<std::fs::File>>,
    pub floors: Vec<LegacyAcknowledgement>,
}

impl MemberFloors {
    /// The verifier that proves these floors ancestors of `cut`.
    pub(in crate::authority) fn verifier(
        &self,
        cut: &MetadataSourceCut,
    ) -> Result<SourceAncestryVerifier> {
        SourceAncestryVerifier::new(cut, &self.floors)
            .map_err(|failure| FloorRefusal::not_ancestor(failure).into())
    }
}

/// The floors the member's copy of `shard` under `metadata_root` retains, or
/// the refusal that stops the stage.
pub(in crate::authority) fn member_floors(
    metadata_root: &Path,
    shard: &DfsMetadataShardId,
    cut: &MetadataSourceCut,
) -> Result<MemberFloors> {
    if cut.scope_shard != *shard {
        return Err(error(
            "the attempt's source cut names another physical shard",
        ));
    }
    let own = metadata_root.join(&shard.0);
    let mut fences = Vec::new();
    let mut floors = Vec::new();
    if own.try_exists().map_err(error)? {
        fences.push(crate::metadata::retain_source_fence(&own)?);
        if crate::metadata::original_native_root_format(&own)?.is_some() {
            floors = crate::metadata::ack_floor::acknowledged_source_floors_for_root(&own, shard)?;
            if let Some(floor) = floors.iter().find(|floor| {
                floor.shard_id != *shard
                    || floor
                        .durable_prefix_proof
                        .as_ref()
                        .is_none_or(|proof| proof.version != 2)
            }) {
                return Err(FloorRefusal::UnanchoredNativeFloor {
                    journal_sequence: floor.journal_sequence,
                }
                .into());
            }
        }
    }
    let floors = MemberFloors {
        _fences: fences,
        floors,
    };
    floors.verifier(cut)?;
    Ok(floors)
}
