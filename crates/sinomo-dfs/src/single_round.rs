//! Holder rules of the single-round replicated write commit.
//!
//! A prepared content write names its holders before they have answered, so
//! the receipts sealed in a prepared body are a plan until the commit point.
//! This module reads that plan out of a body and states the two facts every
//! participant decides locally: which content a body names a node a holder
//! of, and whether a content store durably holds it. The exchange itself
//! lives with the metadata authority round; see
//! `docs/plans/dfs-single-round-write-commit.md`.

use sinomo_core::node::NodeId;

use crate::content_store::LocalContentStore;
use crate::{
    DfsFileSystemId, DfsMetadataAuthorityOperation, DfsMetadataBackend, DfsMetadataMutation,
    DfsObjectId, DfsPreparedHolderContent, DfsPreparedOperationPayload, DfsVersion,
    MetadataBackendError,
};

/// The content write one prepared change publishes and the holders it names.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DfsPreparedWriteHolders {
    pub(crate) file_system_id: DfsFileSystemId,
    pub(crate) intent_id: String,
    pub(crate) object_id: DfsObjectId,
    pub(crate) version: DfsVersion,
    pub(crate) content_hash: String,
    /// Every node whose receipt the change seals as required.
    pub(crate) holders: Vec<NodeId>,
    /// Content W of the write.
    pub(crate) min_commit_replicas: usize,
    /// The named holders that had not confirmed when the change was
    /// prepared. Every other named holder held the content before the change
    /// named it, the preparing primary included, so the change is the
    /// evidence of its holding, as a recorded receipt is, and no later
    /// primary asks it.
    pub(crate) planned: std::collections::BTreeSet<NodeId>,
}

/// The identity of the receipt a prepared change seals for a holder that has
/// not yet confirmed: an event id derived from the receipt's own slot. A
/// receipt sealed after its holder answered carries a generated event id, so
/// whoever later commits the change can tell a plan from a recorded fact
/// without any state beside the change.
pub(crate) fn planned_receipt_event_id(
    object_id: &DfsObjectId,
    version: &DfsVersion,
    replica_node_id: &NodeId,
    generation: u64,
) -> sinomo_core::events::EventId {
    sinomo_core::events::EventId::derived(
        "sinomo.dfs.receipt.planned",
        format!("{object_id}\0{version}\0{replica_node_id}\0{generation}"),
    )
}

/// Whether `receipt` was sealed for a holder that had not yet confirmed.
pub(crate) fn receipt_is_planned(receipt: &crate::DfsReplicaReceiptRecord) -> bool {
    receipt.receipt.event_id
        == planned_receipt_event_id(
            &receipt.receipt.object_id,
            &receipt.receipt.committed_version,
            &receipt.replica_node_id,
            receipt.generation,
        )
}

/// Whether `receipt` is still only a plan for the open write `intent`: its
/// holder had not confirmed when the write's change was prepared, and the
/// change has not committed. The shard tables hold a prepared change's
/// receipts from the moment it is prepared, so every reader that restores an
/// open write's durable receipts from them skips these: a planned receipt
/// serves no read and counts toward no W.
pub(crate) fn receipt_is_unconfirmed_plan(
    intent: &crate::DfsWriteIntentRecord,
    receipt: &crate::DfsReplicaReceiptRecord,
) -> bool {
    crate::intent::write_intent_status_is_active(&intent.status) && receipt_is_planned(receipt)
}

/// The holders `payload` names, when it publishes a current content write.
///
/// Retained-content and repair publications seal receipts their holders
/// confirmed before the body was built and are not part of this exchange.
pub(crate) fn prepared_write_holders(
    payload: &DfsPreparedOperationPayload,
) -> Option<DfsPreparedWriteHolders> {
    let terminal = payload.terminal_intent.as_ref()?;
    if !terminal.publication.is_current() || payload.required_replica_node_ids.is_empty() {
        return None;
    }
    let content_hash = terminal.content_hash.clone()?;
    let planned = payload
        .content_receipts
        .iter()
        .filter(|receipt| {
            receipt.receipt.object_id == terminal.object_id
                && receipt.receipt.committed_version == terminal.target_version
                && payload
                    .required_replica_node_ids
                    .contains(&receipt.replica_node_id)
                && receipt_is_planned(receipt)
        })
        .map(|receipt| receipt.replica_node_id.clone())
        .collect();
    Some(DfsPreparedWriteHolders {
        file_system_id: terminal.file_system_id.clone(),
        intent_id: terminal.intent_id.clone(),
        object_id: terminal.object_id.clone(),
        version: terminal.target_version.clone(),
        content_hash,
        holders: payload.required_replica_node_ids.clone(),
        min_commit_replicas: terminal.policy.min_commit_replicas,
        planned,
    })
}

/// Whether `content` durably holds exactly this object version's bytes.
pub(crate) fn content_store_holds(
    content: &LocalContentStore,
    object_id: &DfsObjectId,
    version: &DfsVersion,
    content_hash: &str,
) -> bool {
    content
        .read_manifest(object_id.as_str(), version.as_str())
        .ok()
        .is_some_and(|manifest| {
            manifest.content_hash == content_hash
                && content
                    .manifest_content_available(&manifest)
                    .unwrap_or(false)
        })
}

/// Store the content a prepared change carries for this holder. Storing is
/// idempotent for the same bytes.
pub(crate) fn store_holder_content(
    content: &LocalContentStore,
    carried: &DfsPreparedHolderContent,
) -> Result<(), crate::content_store::ContentStoreError> {
    if carried.bytes.len() as u64 > crate::protocol::DFS_SINGLE_ROUND_CONTENT_MAX_BYTES {
        return Err(crate::content_store::ContentStoreError::InvalidContentLayout {
            message: "prepared change carries more content than one message admits".into(),
        });
    }
    content
        .put_object_version_with_expected_hash(
            carried.object_id.as_str(),
            carried.version.as_str(),
            &carried.content_hash,
            &carried.bytes,
        )
        .map(drop)
}

/// Whether `operation_id` is the identity of a content write's prepared
/// change: `write:` followed by the write's intent, or that change
/// republished by recovery at a later epoch. Every other prepared change
/// names no holder, so a member answers for it without reading its body.
pub(crate) fn operation_publishes_content_write(operation_id: &str) -> bool {
    let mut original = operation_id;
    while let Some(recovered) = original.strip_prefix("recover:") {
        original = recovered;
    }
    original.starts_with("write:")
}

/// The write holders of the operation an authority probe names, read from the
/// prepare frame the batch carries or else from this member's durable record.
/// `None` when the operation is not a current content write.
pub(crate) fn probed_write_holders(
    backend: &mut dyn DfsMetadataBackend,
    frames: &[crate::DfsMetadataJournalFrameRecord],
    operation: &DfsMetadataAuthorityOperation,
) -> Result<Option<DfsPreparedWriteHolders>, MetadataBackendError> {
    let DfsMetadataAuthorityOperation::PreparedOperation {
        operation_id,
        prepare_sequence,
        payload_digest,
        ..
    } = operation;
    if !operation_publishes_content_write(operation_id) {
        return Ok(None);
    }
    if let Some(frame) = frames
        .iter()
        .find(|frame| frame.sequence == *prepare_sequence)
    {
        let entry = crate::metadata_journal::decode_metadata_journal_frame_record(frame)?;
        if let DfsMetadataMutation::PrepareOperationV7 { record, .. } = &entry.mutation
            && record.digest.operation_id == *operation_id
            && record.digest.payload_digest == *payload_digest
        {
            return Ok(prepared_write_holders(&record.payload));
        }
    }
    let record = match backend.prepared_operation_record(operation_id)? {
        Some(record) => record,
        None => {
            // The frames are durable before their table view is rebuilt.
            backend.materialize_pending_replica_journal()?;
            backend
                .prepared_operation_record(operation_id)?
                .ok_or_else(|| {
                    MetadataBackendError::Serde(
                        "acknowledged operation has no durable complete preparation".into(),
                    )
                })?
        }
    };
    if record.digest.payload_digest != *payload_digest {
        return Err(MetadataBackendError::Serde(
            "acknowledged operation differs from its durable preparation".into(),
        ));
    }
    Ok(prepared_write_holders(&record.payload))
}

/// Why this member withholds its acknowledgement of the probed operation, if
/// that operation names it a holder of content it does not durably hold.
///
/// A member answers for itself on every acknowledgement, the first and each
/// repeated one: its acknowledgement is also its content confirmation. That
/// holds for a holder named after it confirmed as well, so content it lost
/// since is found before the change commits.
pub(crate) fn holder_acknowledgement_refusal(
    backend: &mut dyn DfsMetadataBackend,
    frames: &[crate::DfsMetadataJournalFrameRecord],
    operation: &DfsMetadataAuthorityOperation,
    local_node_id: &NodeId,
    content: Option<&LocalContentStore>,
) -> Result<Option<crate::DfsMetadataRejection>, MetadataBackendError> {
    let Some(write) = probed_write_holders(backend, frames, operation)? else {
        return Ok(None);
    };
    if !write.holders.contains(local_node_id) {
        return Ok(None);
    }
    if content.is_some_and(|content| {
        content_store_holds(
            content,
            &write.object_id,
            &write.version,
            &write.content_hash,
        )
    }) {
        return Ok(None);
    }
    Ok(Some(crate::DfsMetadataRejection::new(
        crate::DfsMetadataRejectionCode::HolderContentMissing,
        format!(
            "member {local_node_id} is named a holder of {} {} but does not hold its content",
            write.object_id, write.version
        ),
    )))
}

/// Whether every DFS metadata member the configuration names advertises the
/// single-round write commit. A primary names unconfirmed holders only then:
/// a member without it acknowledges from the frames alone and, as a successor,
/// commits without confirming holders.
pub(crate) fn members_support_single_round<'a>(
    members: impl IntoIterator<Item = &'a sinomo_core::ClusterMemberRecord>,
    participants: &std::collections::BTreeSet<NodeId>,
) -> bool {
    let has = |record: &sinomo_core::ClusterMemberRecord, wanted: &str| {
        record
            .capabilities
            .iter()
            .any(|capability| capability.as_str() == wanted)
    };
    let mut seen = std::collections::BTreeSet::new();
    for record in members {
        if !record.state.is_authorized() {
            continue;
        }
        let metadata_member = has(
            record,
            sinomo_core::node::DFS_METADATA_PREPARED_OPERATION_V7_CAPABILITY,
        );
        let supports = has(
            record,
            sinomo_core::node::DFS_WRITE_SINGLE_ROUND_COMMIT_V1_CAPABILITY,
        );
        if (metadata_member || participants.contains(&record.node_id)) && !supports {
            return false;
        }
        seen.insert(record.node_id.clone());
    }
    participants.is_subset(&seen)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(name: &str, capabilities: &[&str]) -> sinomo_core::ClusterMemberRecord {
        let node_id = NodeId::from_legacy_named(name).unwrap();
        let mut record = sinomo_core::ClusterMemberRecord::local_voter(
            sinomo_core::Id::from_legacy_named("single-round-cluster").unwrap(),
            node_id.clone(),
            node_id.to_string(),
            format!("pk-{node_id}"),
            time::OffsetDateTime::UNIX_EPOCH,
        );
        record.capabilities = capabilities
            .iter()
            .map(|capability| sinomo_core::CapabilityName::new(*capability).unwrap())
            .collect();
        record
    }

    #[test]
    fn content_write_changes_are_recognized_through_recovery_republication() {
        let write = "write:dfs_write_op_0123";
        assert!(operation_publishes_content_write(write));
        let recovered = crate::metadata_records::recovery_operation_id(write, 4);
        assert!(operation_publishes_content_write(&recovered));
        assert!(operation_publishes_content_write(
            &crate::metadata_records::recovery_operation_id(&recovered, 5)
        ));
        for other in ["metadata:write:1", "recover:metadata:1:4", "genesis:fs:root:1"] {
            assert!(!operation_publishes_content_write(other), "{other}");
        }
    }

    #[test]
    fn every_metadata_member_and_participant_must_advertise_the_exchange() {
        let v7 = sinomo_core::node::DFS_METADATA_PREPARED_OPERATION_V7_CAPABILITY;
        let single = sinomo_core::node::DFS_WRITE_SINGLE_ROUND_COMMIT_V1_CAPABILITY;
        let a = member("single-round-a", &[v7, single]);
        let b = member("single-round-b", &[v7, single]);
        let old = member("single-round-old", &[v7]);
        let bystander = member("single-round-bystander", &[]);
        let participants = [a.node_id.clone(), b.node_id.clone()]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();
        assert!(members_support_single_round(
            [&a, &b, &bystander],
            &participants
        ));
        // A metadata member outside this write can still be recruited and
        // take over, so it gates the exchange too.
        assert!(!members_support_single_round([&a, &b, &old], &participants));
        // A participant the configuration does not name is not known to
        // support anything.
        assert!(!members_support_single_round([&a], &participants));
        let with_bystander = [a.node_id.clone(), bystander.node_id.clone()]
            .into_iter()
            .collect();
        assert!(!members_support_single_round(
            [&a, &b, &bystander],
            &with_bystander
        ));
    }
}
