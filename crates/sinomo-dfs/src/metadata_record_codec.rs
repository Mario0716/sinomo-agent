//! The encoding of the records a metadata shard stores and replicates.
//!
//! Journal entries, table-log batches and snapshot rows are object documents
//! of one format, written with the shared definitions of [`RECORD_NAMES`]: a
//! field or variant name every record repeats is written as its id, and a
//! record that fits uses 16-bit lengths. File headers and the generation
//! envelope are documents without shared definitions: a reader learns the
//! format from them before it needs the names.

use serde::Serialize;
use serde::de::DeserializeOwned;
use sinomo_core::object::{
    DecodeOptions, Error, LengthMode, SharedDefinitions, document_header, serde_ext,
};
use std::sync::OnceLock;

/// The format number every record document declares as its content version.
pub(crate) const RECORD_FORMAT: u16 =
    crate::metadata_table_store::METADATA_TABLE_SNAPSHOT_FORMAT_VERSION;

/// The id records name their shared definitions by.
const RECORD_DEFINITIONS_ID: u16 = 1;

/// The shared definitions records are written with.
pub fn metadata_record_definitions() -> &'static SharedDefinitions {
    static DEFINITIONS: OnceLock<SharedDefinitions> = OnceLock::new();
    DEFINITIONS.get_or_init(|| {
        SharedDefinitions::new(RECORD_DEFINITIONS_ID, RECORD_NAMES)
            .expect("metadata record names are distinct")
    })
}

/// Whether `bytes` begin a document that declares the record format.
pub(crate) fn declares_record_format(bytes: &[u8]) -> bool {
    document_header(bytes)
        .is_ok_and(|header| header.shared && header.content_version == RECORD_FORMAT)
}

/// One record document. The length mode follows from the value alone, so every
/// writer produces the same bytes for the same record.
pub(crate) fn encode_metadata_record<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, Error> {
    let definitions = metadata_record_definitions();
    match serde_ext::to_bytes_with_definitions(value, RECORD_FORMAT, LengthMode::U16, definitions)
    {
        Err(Error::LengthOverflow(_)) => {
            serde_ext::to_bytes_with_definitions(value, RECORD_FORMAT, LengthMode::U32, definitions)
        }
        result => result,
    }
}

pub(crate) fn decode_metadata_record<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, Error> {
    serde_ext::from_bytes_with_options(bytes, metadata_record_options())
}

/// How a record document is read.
pub fn metadata_record_options() -> DecodeOptions {
    DecodeOptions::default()
        .with_expected_version_id(RECORD_FORMAT)
        .with_definitions(metadata_record_definitions())
}

/// The names metadata records repeat, most frequent first: the position of a
/// name is its id, so a new name is appended and no name moves or leaves.
const RECORD_NAMES: &[&str] = &[
    "file_system_id",
    "object_id",
    "content_hash",
    "version",
    "owner_node_id",
    "receipt",
    "created_at",
    "policy",
    "type",
    "Table",
    "kind",
    "path",
    "operation_id",
    "owner_epoch",
    "root",
    "content_size_bytes",
    "file",
    "replica_node_id",
    "committed_version",
    "event_id",
    "received_at",
    "current_locations",
    "replicated-eventual",
    "mode",
    "gid",
    "uid",
    "modified_at_unix_nanos",
    "accessed_at_unix_nanos",
    "changed_at_unix_nanos",
    "created_at_unix_nanos",
    "namespace_link_count",
    "desired_replicas",
    "min_commit_replicas",
    "last_modified_by_event_id",
    "coordinator_node_id",
    "desired_replica_node_ids",
    "node_zones",
    "size_bytes",
    "status",
    "shard_id",
    "module_metadata",
    "retention",
    "visible",
    "locations",
    "put-receipt",
    "created_by_event_id",
    "transaction_id",
    "updated_at",
    "committed",
    "target_version",
    "intent_id",
    "publication",
    "touch_parent_on_create",
    "object_metadata",
    "current",
    "operation_order_token",
    "protocol_version",
    "inode_id",
    "retained_at",
    "request_id",
    "requester_node_id",
    "result",
    "authority_shard_id",
    "command_digest",
    "posix_coordination_result",
    "applied",
    "content_durability",
    "source_version",
    "file-written",
    "digest",
    "payload_digest",
    "prepare_sequence",
    "journal_sequence",
    "ops",
    "prefix_proof",
    "mutation",
    "commit-prepared-operation-v7",
    "prepare-operation-v7",
    "put-prepared-operation-v7",
    "dirfrag_id",
    "name",
    "name_hash",
    "parent_inode_id",
    "path_record",
    "put-version",
    "base_version",
    "transaction_digest",
    "put-namespace-transaction-receipt",
    "intent",
    "put-intent",
    "put-namespace-request-receipt",
    "record",
    "objects",
    "transaction",
    "expected_object_versions",
    "expected_path_occupants",
    "completed_request",
    "completed_request_completion",
    "content_receipts",
    "expected_journal_sequence",
    "journal_operation_id",
    "metadata_effects",
    "payload",
    "prepared_intent",
    "required_replica_node_ids",
    "terminal_intent",
    "Prepared",
    "sequence",
    "committed_entry",
    "expected_version",
    "expected_object_id",
    "versions",
    "receipts-pending",
    "completed_at",
    "directory",
    "object",
    "put-object",
    "inode",
    "put-file-system-object",
    "put-inode",
    "put-path",
    "visible_version",
    "put-dentry",
    "local-owned",
    "scope",
    "path_prefix",
    "subtree",
    "dir_inode_id",
    "dirfrag",
    "entry_count",
    "hash_end_exclusive",
    "hash_start_inclusive",
    "put-dir-fragment",
    "split_after_count",
    "operation",
    "last_recovery_error",
    "recovery_attempts",
    "display_name",
    "file_system",
    "put-file-system",
    "retention_policies",
    "subtree_policies",
    "completed",
    "catalog_generation",
    "tombstone",
    "request",
    "put-namespace-request",
    "mkdir-all",
    "expected",
    "conditional-unlink",
    "state",
    "prepared",
    "IntentRetention",
    "NamespaceRetention",
    "pending",
    "job_id",
    "root_path",
    "origin",
    "source_path",
    "target_path",
    "processed_object_count",
    "hardlink",
    "job",
    "put-namespace-job",
    "running",
    "pending_frames",
    "link_target_object_id",
    "required_node_ids",
    "committed_target",
    "expected_target",
    "assignment",
    "default_policy",
    "epoch",
    "primary_node_id",
    "alias",
    "prefix",
    "hardlink-across-shard-primaries",
    "path-prefix",
    "absent",
    "expected_destination",
    "adopt-hardlink-alias",
    "source_root",
    "hardlink-target-fence-across-shard-primary",
    "fence_job_id",
    "session_id",
    "cross-shard-hardlink-target-fence-commit",
    "replicated-confirmed",
    "destination_primary_node_id",
    "replica_node_ids",
    "set-mode",
    "moved_object",
    "old_path",
    "target_object_id",
    "rename-directory-across-shard-primaries",
    "existing_path",
    "link_path",
    "hardlink-target-fence-reservation",
    "count_plan",
    "cross-shard-dir-finish",
    "source_parent_delta",
    "target_parent_delta",
    "pin_transfer_id",
    "cross-shard-hardlink-adopt",
    "version_pin_set_fingerprint",
    "forbidden_node_ids",
    "participant_id",
    "cross-shard-dir-scan",
    "cross-shard-complete",
    "mkdir",
    "from",
    "source",
    "rename",
    "binding",
    "coordinator_scope",
    "delta",
    "parent_scope",
    "successor",
    "transfer_id",
    "target_root",
    "adopt-object-at-path",
    "destination",
    "directory-move-destination-reservation",
    "fence",
    "job_config",
    "job_digest",
    "job_offer",
    "source_config",
    "source_node_id",
    "source_offer",
    "target_config",
    "rename-object-across-shard-primaries",
    "failure_reason",
    "cross-shard-hardlink-target-fence-install",
    "namespace",
    "source_object_id",
    "cross-shard-adopt",
    "confirmed",
    "parent_participants",
    "participants",
    "phase",
    "parent-count-participant",
    "remove-prepared-operation",
    "order",
    "source-eviction",
    "source_shard_id",
    "target_shard_id",
    "tombstone_provenance",
    "finalize-cross-shard-source-eviction",
    "removed_pin_transfers",
    "removed_pins",
    "identity",
    "symlink",
    "expected_parent_object_id",
    "expected_parent_version",
    "outcome",
    "intents",
    "receipts",
    "durable_through_sequence",
    "cross-shard-dir-start",
    "mkdir-at-no-links",
    "pin_id",
    "grant",
    "object-family-adoption",
    "pin_transfer_active",
    "coordinator_job_id",
    "rename-directory",
    "hardlink_object_id",
    "put-hardlink",
    "authority_epoch",
    "participant",
    "command",
    "recorded_at_unix_nanos",
    "content_reference_identity",
    "contribution_digest",
    "granted_at_unix_nanos",
    "process_id",
    "exclusive",
    "explicit-operation",
    "conditional-current",
    "precondition",
    "generation",
    "reference_id",
    "directories",
    "target",
    "grant_id",
    "token",
    "terminal_at",
    "opened-scope",
    "preparing",
    "content-reference",
    "action",
    "coordinator_job",
    "remove-namespace-transaction-receipt",
    "transaction_floor",
    "put-intent-receipt",
    "reason",
    "hardlink-alias-mutation-across-shard-primaries",
    "withdraw-receipt",
    "withdrawal",
    "issued",
    "release-directory-move-destination",
    "reservation",
    "acquire",
    "blocking",
    "rejected",
    "self-only",
    "create_predecessor_object_id",
    "posix_error",
    "clear-directory-recursive",
    "attrs",
    "lease_deadline_unix_nanos",
    "settling",
    "conditional-rmdir",
    "rename-directory-start",
    "lease_remaining_nanos",
    "remove-version",
    "reserve",
    "resolve-prepared-operation",
    "lock-lost",
    "Eviction",
    "authority_rebind_required",
    "grant_not_before_unix_nanos",
    "next_queue_sequence",
    "put-advisory-lock-state",
    "request_outcomes",
    "capture-current",
    "file_version_pins",
    "reserved",
    "superseded",
    "scan-directory",
    "extension_expectations",
    "follow_symlink",
    "install-hardlink-target-fence",
    "set-times",
    "aborted",
    "remote-parent",
    "apply",
    "add",
    "retain",
    "rename-directory-scan",
    "content_reference_outcomes",
    "mkdir-with-attrs",
    "version_pins",
    "finalize-object-family-adoption",
    "match",
    "cross-shard-hardlink-alias-commit-with-read-set-v1",
    "unlock",
    "cancelled_waiter_count",
    "close",
    "closed",
    "released_grant",
    "commit-hardlink-target-fence",
    "unlocked",
    "mkdir-at-no-links-with-attrs",
    "acquired",
    "grants",
    "release",
    "content-copy",
    "max_steps",
    "remove-namespace-request-receipt",
    "rename-directory-bounded",
    "conflict",
    "max_evicted_operation_order_token_by_object_and_coordinator",
    "remove-intent-receipt",
    "max_evicted_request_order_token_by_requester",
    "cursor",
    "dentry",
    "aborting",
    "checkpoint",
    "rejection",
    "exact",
    "unconfirmed_holders",
    "content_reference_outcome_fingerprint",
    "copied_pins",
    "reconcile-cross-shard-pin-transfer",
    "remove-cross-shard-pin-transfer",
    "source_pins",
    "transfer",
    "object-family-adoption-finalized",
    "failed",
    "destination_path",
    "foreground_replica_repair",
    "options",
    "replica_candidates",
    "wait_for_commit",
    "renew",
    "namespace-job",
    "cleanup_complete",
    "planned",
    "source_reference",
    "source_reference_applied",
    "source_release",
    "write_operation_id",
    "busy",
    "shared",
    "directory-not-empty",
    "job_floor",
    "minimum",
    "put-namespace-job-receipt",
    "remove-namespace-job-receipt",
    "conditional-rename",
    "expected_source",
    "fenced",
    "rename-directory-complete",
    "clear-dir-recursive",
    "would-block",
    "is-directory",
    "suffix",
    "abort",
    "parent",
    "parent-only",
    "renewed",
    "scoped",
    "retained-repair",
    "content_reference_outcome_retention",
    "opaque_operation_history_evicted",
    "promotion_alias",
    "remove",
    "root-adoption-rejected",
    "compare-and-swap",
    "contended",
    "invalid-path",
    "parent-changed",
    "actual",
    "actual_kind",
    "failure",
    "keep_for_seconds",
    "keep_last",
    "precondition-failed",
    "record-access",
    "replaced",
    "rule",
    "unmanaged",
    "already-exists",
    "not-directory",
    "begin-content-copy",
    "budget",
    "capture",
    "create",
    "link",
    "missing-parent",
    "opaque_request_history_evicted_requester_node_ids",
    "retained",
    "rmdir",
    "touch-directory-modified",
    "unlink",
    "not-found",
    "observed",
    "reservation-unavailable",
    "complete-directory",
    "cross-shard-hardlink-complete",
    "acquire_request_id",
    "position",
    "queue_sequence",
    "response",
    "restored_from",
    "waiters",
    "remove-receipt",
    "remove-retained-repair-owner",
    "set-owner",
    "set-symlink-owner",
    "ReceiptWithdrawal",
    "commit-local-eventual-batch",
    "cross-shard-dir-abort",
    "expected_base_version",
    "writes",
];

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "kebab-case")]
    enum Row {
        PutVersion { object_id: String, version: u64 },
        PutReceipt { content_hash: String },
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Record {
        shard_id: String,
        sequence: u64,
        ops: Vec<Row>,
        #[serde(with = "serde_bytes")]
        payload: Vec<u8>,
    }

    fn record(payload: usize) -> Record {
        Record {
            shard_id: "users".into(),
            sequence: 7,
            ops: vec![
                Row::PutVersion {
                    object_id: "01m8mgn63y8qrt6f39pxyenb3s".into(),
                    version: 3,
                },
                Row::PutReceipt {
                    content_hash: "sha".into(),
                },
            ],
            payload: vec![0xa5; payload],
        }
    }

    fn contains(bytes: &[u8], name: &str) -> bool {
        bytes
            .windows(name.len())
            .any(|window| window == name.as_bytes())
    }

    #[test]
    fn a_record_carries_ids_for_its_names_and_reads_back() {
        let value = record(16);
        let bytes = encode_metadata_record(&value).unwrap();
        let header = document_header(&bytes).unwrap();
        assert_eq!(header.content_version, RECORD_FORMAT);
        assert_eq!(header.length_mode, LengthMode::U16);
        assert!(declares_record_format(&bytes));
        for name in ["shard_id", "sequence", "ops", "put-version", "content_hash"] {
            assert!(!contains(&bytes, name), "{name} is written in full");
        }
        assert_eq!(decode_metadata_record::<Record>(&bytes).unwrap(), value);
        // The same record always has the same bytes.
        assert_eq!(encode_metadata_record(&value).unwrap(), bytes);
    }

    #[test]
    fn a_record_too_large_for_short_lengths_uses_wide_ones() {
        let value = record(usize::from(u16::MAX) + 1);
        let bytes = encode_metadata_record(&value).unwrap();
        assert_eq!(document_header(&bytes).unwrap().length_mode, LengthMode::U32);
        assert_eq!(decode_metadata_record::<Record>(&bytes).unwrap(), value);
    }

    #[test]
    fn a_document_of_another_format_is_not_a_record() {
        let value = record(16);
        let other = serde_ext::to_bytes_with_definitions(
            &value,
            RECORD_FORMAT - 1,
            LengthMode::U32,
            metadata_record_definitions(),
        )
        .unwrap();
        assert!(!declares_record_format(&other));
        let refused = decode_metadata_record::<Record>(&other).unwrap_err();
        assert!(refused.to_string().contains("version"), "{refused}");
        // A document without the shared definitions is none either.
        let plain = serde_ext::to_bytes(&value, RECORD_FORMAT, LengthMode::U32).unwrap();
        assert!(!declares_record_format(&plain));
    }

    /// The position of a name is its id in every stored record. A name is
    /// appended; this digest of the existing names then stays as it is.
    #[test]
    fn the_names_keep_their_positions() {
        const PINNED: usize = 466;
        assert!(RECORD_NAMES.len() >= PINNED);
        let mut hasher = blake3::Hasher::new();
        for name in &RECORD_NAMES[..PINNED] {
            hasher.update(name.as_bytes());
            hasher.update(b"\n");
        }
        assert_eq!(
            hasher.finalize().to_hex().as_str(),
            "6823ba3d3ea8bee560d33961289452bf4b9480a2c447f87852fb96b23bb2983d"
        );
        assert_eq!(
            metadata_record_definitions().names().len(),
            RECORD_NAMES.len()
        );
    }
}
