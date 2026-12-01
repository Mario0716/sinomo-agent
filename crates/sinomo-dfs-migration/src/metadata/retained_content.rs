//! Recorded content durability of a captured source: the data grant a
//! released version omitted, restored from the committed write plan and the
//! original W receipts in the same source cut. Nothing here creates a copy, a
//! receipt or publication authority.
use super::*;
use sinomo_dfs::{
    DfsContentDurability, DfsMetadataTableSnapshotTables, DfsObjectVersionRecord,
    DfsReplicaReceiptRecord,
};
use std::collections::{BTreeMap, BTreeSet};

type VersionKey = (
    DfsFileSystemId,
    sinomo_dfs::DfsObjectId,
    sinomo_dfs::DfsVersion,
);
type ReceiptIndex = BTreeMap<VersionKey, Vec<DfsReplicaReceiptRecord>>;

fn source_receipts(receipts: &[DfsReplicaReceiptRecord]) -> ReceiptIndex {
    let mut index = BTreeMap::<_, Vec<_>>::new();
    for receipt in receipts {
        index
            .entry((
                receipt.receipt.file_system_id.clone(),
                receipt.receipt.object_id.clone(),
                receipt.receipt.committed_version.clone(),
            ))
            .or_default()
            .push(receipt.clone());
    }
    index
}

fn validate_data_receipts(
    version: &DfsObjectVersionRecord,
    data_version: &sinomo_dfs::DfsVersion,
    durability: &DfsContentDurability,
    receipts: &[DfsReplicaReceiptRecord],
) -> Result<()> {
    sinomo_dfs::validate_replication_plan(&durability.desired_replica_node_ids, &durability.policy)
        .map_err(error)?;
    if &durability.source_version != data_version
        || version.content_hash.is_none()
        || version.size_bytes.is_none()
    {
        return Err(error(
            "import durability changes the exact immutable source revision",
        ));
    }
    let mut copies = BTreeSet::new();
    for receipt in receipts {
        if receipt.receipt.file_system_id != version.file_system_id
            || receipt.receipt.object_id != version.object_id
            || &receipt.receipt.committed_version != data_version
            || receipt.receipt.owner_node_id != durability.coordinator_node_id
            || receipt.content_hash != version.content_hash
            || !durability
                .desired_replica_node_ids
                .contains(&receipt.replica_node_id)
            || !copies.insert(receipt.replica_node_id.clone())
        {
            return Err(error(
                "import receipt changes revision, content, owner, or replica identity",
            ));
        }
    }
    if copies.len() < durability.policy.min_commit_replicas {
        return Err(error(
            "import durability lacks its actual distinct W receipts",
        ));
    }
    Ok(())
}

fn has_recorded_source_receipts(
    version: &DfsObjectVersionRecord,
    durability: &DfsContentDurability,
    index: &ReceiptIndex,
) -> bool {
    // Metadata-only successors retain the recorded data generation and its
    // actual receipts. They do not claim a second original byte publication.
    let key = (
        version.file_system_id.clone(),
        version.object_id.clone(),
        durability.source_version.clone(),
    );
    let receipts = index
        .get(&key)
        .into_iter()
        .flatten()
        .filter(|receipt| {
            receipt.receipt.file_system_id == version.file_system_id
                && receipt.receipt.object_id == version.object_id
                && receipt.receipt.committed_version == durability.source_version
                && receipt.content_hash == version.content_hash
                && durability
                    .desired_replica_node_ids
                    .contains(&receipt.replica_node_id)
        })
        .cloned()
        .collect::<Vec<_>>();
    validate_data_receipts(version, &durability.source_version, durability, &receipts).is_ok()
}

// Released managed placement owns repair of the
// existing byte version. Its complete reserved operation identity separates
// that obligation from publication; equal base/target alone also occurs on
// stable-write retries and is never enough to classify an operation.
fn released_current_placement(
    publication: &sinomo_dfs::DfsWritePublication,
    status: &sinomo_dfs::DfsWriteIntentStatus,
    intent_id: &str,
    object: &sinomo_dfs::DfsObjectId,
    base: Option<&sinomo_dfs::DfsVersion>,
    target: &sinomo_dfs::DfsVersion,
    has_write_claim: bool,
) -> bool {
    publication.is_current()
        && *status == sinomo_dfs::DfsWriteIntentStatus::Committed
        && base == Some(target)
        && !has_write_claim
        && intent_id
            .strip_prefix("placement:")
            .and_then(|suffix| suffix.split_once(':'))
            .is_some_and(|(job, _)| {
                !job.is_empty() && intent_id == format!("placement:{job}:{object}:{target}")
            })
}

/// Released versions omitted their data grant while the committed write plan
/// and its original W receipts remained in the same source cut. Restore only
/// that recorded grant; this creates no copy, receipt or publication authority.
pub(super) fn restore_recorded_source_durability(
    tables: &mut DfsMetadataTableSnapshotTables,
) -> Result<()> {
    let receipts = source_receipts(&tables.receipts);
    let versions = tables
        .versions
        .iter()
        .filter(|version| version.content_durability.is_none() && version.content_hash.is_some())
        .map(|version| {
            (
                (
                    version.file_system_id.clone(),
                    version.object_id.clone(),
                    version.version.clone(),
                ),
                version,
            )
        })
        .collect::<BTreeMap<_, _>>();
    let plans = tables
        .intents
        .iter()
        .filter(|intent| intent.status == sinomo_dfs::DfsWriteIntentStatus::Committed)
        .map(|intent| {
            (
                (
                    intent.file_system_id.clone(),
                    intent.object_id.clone(),
                    intent.target_version.clone(),
                ),
                intent.content_hash.as_ref(),
                intent.intent_id.as_str(),
                "intent",
                released_current_placement(
                    &intent.publication,
                    &intent.status,
                    &intent.intent_id,
                    &intent.object_id,
                    intent.base_version.as_ref(),
                    &intent.target_version,
                    intent.operation_id.is_some()
                        || intent.operation_order_token.is_some()
                        || intent.touch_parent_on_create
                        || intent.create_predecessor_object_id.is_some(),
                ),
                DfsContentDurability {
                    source_version: intent.target_version.clone(),
                    coordinator_node_id: intent.coordinator_node_id.clone(),
                    owner_epoch: intent.owner_epoch,
                    desired_replica_node_ids: intent.desired_replica_node_ids.clone(),
                    policy: intent.policy.clone(),
                },
            )
        })
        .chain(
            tables
                .intent_receipts
                .iter()
                .filter(|receipt| receipt.status == sinomo_dfs::DfsWriteIntentStatus::Committed)
                .map(|receipt| {
                    (
                        (
                            receipt.file_system_id.clone(),
                            receipt.object_id.clone(),
                            receipt.target_version.clone(),
                        ),
                        receipt.content_hash.as_ref(),
                        receipt.intent_id.as_str(),
                        "intent receipt",
                        released_current_placement(
                            &receipt.publication,
                            &receipt.status,
                            &receipt.intent_id,
                            &receipt.object_id,
                            receipt.base_version.as_ref(),
                            &receipt.target_version,
                            receipt.operation_id.is_some()
                                || receipt.operation_order_token.is_some()
                                || receipt.touch_parent_on_create
                                || receipt.create_predecessor_object_id.is_some(),
                        ),
                        DfsContentDurability {
                            source_version: receipt.target_version.clone(),
                            coordinator_node_id: receipt.coordinator_node_id.clone(),
                            owner_epoch: receipt.owner_epoch,
                            desired_replica_node_ids: receipt.desired_replica_node_ids.clone(),
                            policy: receipt.policy.clone(),
                        },
                    )
                }),
        );
    let mut recorded = BTreeMap::<VersionKey, (DfsContentDurability, bool, &str, &str)>::new();
    for (key, hash, operation, family, placement, durability) in plans {
        let Some(version) = versions.get(&key) else {
            continue;
        };
        if hash.is_some() && hash != version.content_hash.as_ref() {
            return Err(error(format!(
                "recorded source write plan changes immutable content: filesystem {} object {} version {}; {family} {operation}",
                key.0, key.1, key.2,
            )));
        }
        sinomo_dfs::validate_replication_plan(
            &durability.desired_replica_node_ids,
            &durability.policy,
        )
        .map_err(|cause| error(format!(
            "invalid recorded source write plan: filesystem {} object {} version {}; {family} {operation}: {cause}",
            key.0, key.1, key.2,
        )))?;
        // Preserve the plan and its receipts for repair/retry. It does not
        // compete to define the original byte grant. Immutable content and
        // plan validity above still apply to this released operation class.
        if placement {
            continue;
        }
        if let Some((old, recorded_hash, old_operation, old_family)) = recorded.get_mut(&key) {
            if old != &durability {
                return Err(error(format!(
                    "committed source write plans disagree on original durability: filesystem {} object {} version {}; {old_family} {old_operation} versus {family} {operation}",
                    key.0, key.1, key.2,
                )));
            }
            *recorded_hash |= hash.is_some();
        } else {
            recorded.insert(key, (durability, hash.is_some(), operation, family));
        }
    }
    for version in &mut tables.versions {
        let key = (
            version.file_system_id.clone(),
            version.object_id.clone(),
            version.version.clone(),
        );
        if let Some((durability, recorded_hash, _, _)) = recorded.remove(&key) {
            if recorded_hash && has_recorded_source_receipts(version, &durability, &receipts) {
                version.content_durability = Some(Box::new(durability));
            }
            // No original W proof: retain the ordinary fresh native bytework.
        }
    }
    Ok(())
}
