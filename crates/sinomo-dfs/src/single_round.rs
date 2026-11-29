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
    DfsObjectId, DfsPreparedOperationPayload, DfsVersion, MetadataBackendError,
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
    /// The version the write replaces, as its prepared intent records it.
    pub(crate) base_version: Option<DfsVersion>,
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
        base_version: payload
            .prepared_intent
            .as_ref()
            .and_then(|intent| intent.base_version.clone()),
        planned,
    })
}

/// The manifest under which `content` holds this object version's bytes for
/// a holder that answers for itself, binding it when the store holds the
/// bytes only as a blob: a holder a commit records serves that version by
/// its manifest. A manifest that names other content is never replaced.
pub(crate) fn bind_held_content(
    content: &LocalContentStore,
    object_id: &DfsObjectId,
    version: &DfsVersion,
    content_hash: &str,
) -> Option<crate::ContentManifest> {
    match content.read_manifest(object_id.as_str(), version.as_str()) {
        Ok(manifest) => (manifest.content_hash == content_hash
            && content.manifest_content_available(&manifest).unwrap_or(false))
        .then_some(manifest),
        Err(crate::content_store::ContentStoreError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            let size_bytes = content.open_blob_stream(content_hash).ok()?.size_bytes();
            content
                .put_blob_only_manifest(object_id.as_str(), version.as_str(), content_hash, size_bytes)
                .ok()
        }
        Err(_) => None,
    }
}

/// Why this member does not store content a prepared change would have it
/// hold: the fences a staged transfer of the same content passes before it
/// is stored. The batch that carries the content is already authenticated as
/// its shard primary's at the current epoch, which is the authority check;
/// what remains is that the content is still wanted here and collides with
/// nothing this member holds for the same version.
fn holder_content_fence(
    backend: &dyn DfsMetadataBackend,
    content: &LocalContentStore,
    local_node_id: &NodeId,
    write: &DfsPreparedWriteHolders,
) -> Result<Option<String>, MetadataBackendError> {
    // Stale base: the object moved past the version this write replaces and
    // no longer references these bytes.
    if let Some(current) = backend.get_object(&write.object_id)?
        && let Some(refusal) = crate::service_replica_transfer::command_base_refusal(
            "holder content",
            &current,
            write.base_version.as_ref(),
            &write.version,
            &write.content_hash,
        )
    {
        return Ok(Some(refusal.to_string()));
    }
    // Conflicting write: the same version already names other bytes, in the
    // shard tables or in this member's content store.
    if backend
        .get_version(&write.object_id, &write.version)?
        .is_some_and(|version| version.content_hash.as_deref() != Some(&write.content_hash))
        || crate::metadata_receipt::receipt_for_replica_from_backend(
            backend,
            &write.object_id,
            &write.version,
            local_node_id,
            crate::DFS_METADATA_OBJECT_RECEIPT_PAGE_SIZE,
        )?
        .is_some_and(|receipt| receipt.content_hash.as_deref() != Some(&write.content_hash))
        || content
            .read_manifest(write.object_id.as_str(), write.version.as_str())
            .is_ok_and(|manifest| manifest.content_hash != write.content_hash)
    {
        return Ok(Some(format!(
            "{} {} already names other content on {local_node_id}",
            write.object_id, write.version
        )));
    }
    Ok(None)
}

/// The member side of the exchange before the frames are validated and
/// persisted: store the content an authority probe carries for this member.
///
/// Content is stored only for the write the probe names: its object, version
/// and hash are the ones the prepared change in this batch, or else this
/// member's durable copy of it, names this member a holder of. It passes
/// [`holder_content_fence`] first. Content that is not stored leaves the
/// member without it, and [`holder_acknowledgement_refusal`] then withholds
/// the acknowledgement.
pub(crate) fn store_carried_holder_content(
    backend: &mut dyn DfsMetadataBackend,
    frames: &[crate::DfsMetadataJournalFrameRecord],
    probe: &crate::DfsMetadataAuthorityProbe,
    local_node_id: &NodeId,
    content: Option<&LocalContentStore>,
) {
    let Some(carried) = probe.holder_content.as_ref() else {
        return;
    };
    let stored = (|| -> Result<(), String> {
        let content = content.ok_or("this member has no content store")?;
        let write = probed_write_holders(backend, frames, &probe.operation)
            .map_err(|error| error.to_string())?
            .ok_or("the probed operation prepares no content write")?;
        if carried.object_id != write.object_id
            || carried.version != write.version
            || carried.content_hash != write.content_hash
            || !write.holders.contains(local_node_id)
        {
            return Err("the content is not what the prepared change names this member for".into());
        }
        if carried.bytes.len() as u64 > crate::protocol::DFS_SINGLE_ROUND_CONTENT_MAX_BYTES {
            return Err("more content than one message admits".into());
        }
        if let Some(refusal) = holder_content_fence(backend, content, local_node_id, &write)
            .map_err(|error| error.to_string())?
        {
            return Err(refusal);
        }
        // Storing is idempotent for the same bytes. The holder's content
        // write is part of the request it answers and is traced under it.
        let traceparent = crate::service_trace::current_dfs_traceparent();
        let _stored = tracing::trace_span!(target: "sinomo.perf",
            "dfs.metadata.holder_content", stage = "dfs.metadata.holder_content",
            traceparent = traceparent.as_deref().unwrap_or_default())
        .entered();
        content
            .put_object_version_with_expected_hash(
                carried.object_id.as_str(),
                carried.version.as_str(),
                &carried.content_hash,
                &carried.bytes,
            )
            .map(drop)
            .map_err(|error| error.to_string())
    })();
    if let Err(error) = stored {
        tracing::warn!(
            target: "sinomo.dfs.metadata",
            object_id = %carried.object_id,
            version = %carried.version,
            %error,
            "content carried with a prepared change was not stored"
        );
    }
}

/// The intent of the content write whose prepared change `operation_id`
/// names: `write:` followed by the intent, or that change republished by
/// recovery at later epochs. `None` for every other prepared change, which
/// names no holder, so a member answers for it without reading its body.
pub(crate) fn content_write_intent_id(operation_id: &str) -> Option<&str> {
    let mut original = operation_id;
    while let Some(recovered) = original.strip_prefix("recover:") {
        original = recovered.rsplit_once(':')?.0;
    }
    original.strip_prefix("write:")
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
    if content_write_intent_id(operation_id).is_none() {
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
/// that operation names holders before they answered and names this member a
/// holder of content it does not durably hold.
///
/// A member answers for itself on every acknowledgement of such a change, the
/// first and each repeated one: its acknowledgement is also its content
/// confirmation. That holds for a holder the change named after it confirmed
/// as well, so content it lost since is found before the change commits.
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
    // A change that names every holder after it confirmed comes from the
    // staged transfer, whose primary expects an acknowledgement from the
    // frames alone and sends no content with them.
    if write.planned.is_empty() || !write.holders.contains(local_node_id) {
        return Ok(None);
    }
    if content.is_some_and(|content| {
        bind_held_content(
            content,
            &write.object_id,
            &write.version,
            &write.content_hash,
        )
        .is_some()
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

/// The capability a member record advertises the exchange with.
pub(crate) fn member_supports_single_round(record: &sinomo_core::ClusterMemberRecord) -> bool {
    record.state.is_authorized()
        && record.capabilities.iter().any(|capability| {
            capability.as_str() == sinomo_core::node::DFS_WRITE_SINGLE_ROUND_COMMIT_V1_CAPABILITY
        })
}

/// Whether every DFS metadata member the configuration names advertises the
/// single-round write commit. A primary names unconfirmed holders only then:
/// a member without it acknowledges from the frames alone and, as a successor,
/// commits without confirming holders. A metadata member outside one write
/// can still be recruited and take over, so it gates the exchange too.
pub(crate) fn members_support_single_round<'a>(
    members: impl IntoIterator<Item = &'a sinomo_core::ClusterMemberRecord>,
) -> bool {
    members.into_iter().all(|record| {
        !record.state.is_authorized()
            || !record.capabilities.iter().any(|capability| {
                capability.as_str()
                    == sinomo_core::node::DFS_METADATA_PREPARED_OPERATION_V7_CAPABILITY
            })
            || member_supports_single_round(record)
    })
}

/// One run of a node: its registered runtime host, which a restart replaces.
/// A service outside a host has the one run `None`.
pub(crate) type DfsNodeRun = Option<std::sync::Weak<crate::runtime_host::DfsRuntimeHost>>;

fn same_run(noted: &DfsNodeRun, current: &DfsNodeRun) -> bool {
    match (noted, current) {
        (None, None) => true,
        // A host that ended is no run of any service, whatever was allocated
        // where it lived.
        (Some(noted), Some(current)) => {
            noted.upgrade().is_some() && std::sync::Weak::ptr_eq(noted, current)
        }
        _ => false,
    }
}

/// Prepared content writes a node appended and has sent to no participant,
/// by node and operation id, with the run of the node that appended them.
/// Only these may still be aborted by that node alone. Every service of the
/// node reads the same set, so a round one of them starts ends the claim for
/// all of them. A node that restarts or takes a shard over finds none of its
/// prepared writes here and resolves them by commit. An entry leaves when a
/// round of its change starts, when the change commits, when it is aborted
/// and when a later run of the node appends a prepared write.
static UNSENT_PREPARED_WRITES: std::sync::Mutex<
    std::collections::BTreeMap<(NodeId, String), DfsNodeRun>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

fn unsent_prepared_writes()
-> std::sync::MutexGuard<'static, std::collections::BTreeMap<(NodeId, String), DfsNodeRun>> {
    UNSENT_PREPARED_WRITES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

/// `node_id`, in the run `run`, appended the prepared content write
/// `operation_id` and has sent it to no participant yet.
pub(crate) fn note_prepared_write_unsent(node_id: &NodeId, run: DfsNodeRun, operation_id: &str) {
    let mut unsent = unsent_prepared_writes();
    unsent.retain(|(node, _), noted| node != node_id || same_run(noted, &run));
    unsent.insert((node_id.clone(), operation_id.to_owned()), run);
}

/// The prepared write `operation_id` of `node_id` is about to reach a
/// participant, or is resolved: it is no longer that node's alone to abort.
pub(crate) fn forget_unsent_prepared_write(node_id: &NodeId, operation_id: &str) {
    unsent_prepared_writes().remove(&(node_id.clone(), operation_id.to_owned()));
}

/// Whether `node_id`, in the run `run`, alone still holds the prepared write
/// `operation_id`.
pub(crate) fn prepared_write_is_unsent(
    node_id: &NodeId,
    run: &DfsNodeRun,
    operation_id: &str,
) -> bool {
    unsent_prepared_writes()
        .get(&(node_id.clone(), operation_id.to_owned()))
        .is_some_and(|noted| same_run(noted, run))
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
        assert_eq!(content_write_intent_id(write), Some("dfs_write_op_0123"));
        let recovered = crate::metadata_records::recovery_operation_id(write, 4);
        assert_eq!(
            content_write_intent_id(&recovered),
            Some("dfs_write_op_0123")
        );
        assert_eq!(
            content_write_intent_id(&crate::metadata_records::recovery_operation_id(
                &recovered, 5
            )),
            Some("dfs_write_op_0123")
        );
        for other in ["metadata:write:1", "recover:metadata:1:4", "genesis:fs:root:1"] {
            assert_eq!(content_write_intent_id(other), None, "{other}");
        }
    }

    #[test]
    fn every_metadata_member_must_advertise_the_exchange() {
        let v7 = sinomo_core::node::DFS_METADATA_PREPARED_OPERATION_V7_CAPABILITY;
        let single = sinomo_core::node::DFS_WRITE_SINGLE_ROUND_COMMIT_V1_CAPABILITY;
        let a = member("single-round-a", &[v7, single]);
        let b = member("single-round-b", &[v7, single]);
        let old = member("single-round-old", &[v7]);
        let bystander = member("single-round-bystander", &[]);
        assert!(members_support_single_round([&a, &b, &bystander]));
        // A metadata member outside one write can still be recruited and
        // take over, so it gates the exchange too.
        assert!(!members_support_single_round([&a, &b, &old]));
        assert!(member_supports_single_round(&a));
        assert!(!member_supports_single_round(&old));
        assert!(!member_supports_single_round(&bystander));
    }
}
