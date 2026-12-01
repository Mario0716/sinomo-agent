//! Admission of the DFS configuration records in cluster KV before current
//! DFS admission. Every classified record must be of the current format; a
//! record of any other representation has no conversion and is refused. This
//! phase reads native authority, changes no record and grants no DFS
//! publication permission.
use super::*;
use crate::metadata::source_document::{
    SourceDocumentContext, SourcePayloadWire, decode_original_document,
};
use sinomo_dfs::{DfsFileSystemConfig, DfsStoragePreparation};

const PREFIX: &str = "/dfs/filesystems/";

#[derive(Clone, Copy)]
enum RecordKind {
    FileSystem,
    Assignment,
    Handoff,
    HandoffProof,
    PlacementPermit,
}

fn record_kind(key: &str) -> Option<RecordKind> {
    let relative = key.strip_prefix(PREFIX)?;
    let parts = relative.split('/').collect::<Vec<_>>();
    match parts.as_slice() {
        [fs, "config"] if !fs.is_empty() => Some(RecordKind::FileSystem),
        [fs, "placement-authority-permit-v1"] if !fs.is_empty() => {
            Some(RecordKind::PlacementPermit)
        }
        [fs, "metadata-shards", shard] if !fs.is_empty() && !shard.is_empty() => {
            Some(RecordKind::Assignment)
        }
        [fs, "metadata-membership-handoffs", shard] if !fs.is_empty() && !shard.is_empty() => {
            Some(RecordKind::Handoff)
        }
        [fs, "metadata-membership-handoff-proofs", shard]
            if !fs.is_empty() && !shard.is_empty() =>
        {
            Some(RecordKind::HandoffProof)
        }
        _ => None,
    }
}

fn pointer_segment(value: &str) -> String {
    value.replace('~', "~0").replace('/', "~1")
}

fn module_payload_paths(value: &serde_json::Value) -> Vec<String> {
    value
        .get("module_metadata")
        .and_then(serde_json::Value::as_object)
        .into_iter()
        .flat_map(|map| map.keys())
        .map(|namespace| format!("/module_metadata/{}/payload", pointer_segment(namespace)))
        .collect()
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CompletePlacementPermitSource {
    job_id: String,
    holder_id: String,
    holder_cluster_id: String,
    holder_node_id: sinomo_core::node::NodeId,
    holder_session_id: String,
}
fn validate_complete_placement_permit_source(entry: &KvEntry) -> Result<()> {
    let rejected = || MetadataBackendError::Rejected {
        code: sinomo_dfs::DfsMetadataRejectionCode::Other,
        message: format!(
            "placement permit {} is malformed: no production acquisition writes missing holder cluster/node/session identity; original bytes are retained",
            entry.key
        ),
    };
    let raw = decode_original_document(&entry.value).map_err(|_| rejected())?;
    let data: CompletePlacementPermitSource =
        serde_json::from_value(raw).map_err(|_| rejected())?;
    if [
        &data.job_id,
        &data.holder_id,
        &data.holder_cluster_id,
        &data.holder_session_id,
    ]
    .into_iter()
    .any(|value| value.is_empty() || value.len() > 512 || value.chars().any(char::is_control))
    {
        return Err(rejected());
    }
    let _actual_named_owner = data.holder_node_id;
    Ok(())
}

/// Whether `entry` is a record of the current format. A value the codec does
/// not read, and a document that does not decode as the record's current
/// type, is not. A record of the current format that names another scope than
/// its key, and a permit document without its complete holder identity, are
/// errors.
fn current_record(entry: &KvEntry, kind: RecordKind) -> Result<bool> {
    match kind {
        RecordKind::PlacementPermit => {
            if sinomo_core::object::document_header(&entry.value).is_err() {
                return Ok(false);
            }
            validate_complete_placement_permit_source(entry)?;
            Ok(true)
        }
        RecordKind::FileSystem => {
            let Ok(config) = entry.decode::<DfsFileSystemConfig>() else {
                return Ok(false);
            };
            if sinomo_dfs::file_system_config_key(&config.file_system_id) != entry.key {
                return Err(error(
                    "current filesystem config differs from its native key",
                ));
            }
            // A current module payload is bytes. The typed decoding also
            // accepts a list of numbers of the same shape, which is not.
            let value = decode_original_document(&entry.value)?;
            let context = SourceDocumentContext::new(&entry.value, "")?;
            for path in module_payload_paths(&value) {
                if matches!(context.raw_payload_wire(&path)?, SourcePayloadWire::Json) {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        RecordKind::Assignment => match entry.decode::<DfsMetadataShardConfig>() {
            Ok(config) => {
                if sinomo_dfs::metadata_shard_key(&config.file_system_id, &config.shard_id)
                    != entry.key
                {
                    return Err(error("current assignment differs from its native key"));
                }
                Ok(true)
            }
            Err(_) => Ok(false),
        },
        RecordKind::Handoff => {
            match entry.decode::<sinomo_dfs::DfsMetadataShardMembershipHandoff>() {
                Ok(handoff) => {
                    if handoff.retiring_shard.file_system_id != handoff.desired_shard.file_system_id
                        || handoff.retiring_shard.shard_id != handoff.desired_shard.shard_id
                        || sinomo_dfs::metadata_shard_membership_handoff_key(
                            &handoff.retiring_shard.file_system_id,
                            &handoff.retiring_shard.shard_id,
                        ) != entry.key
                    {
                        return Err(error(
                            "current handoff differs from its actual native scope key",
                        ));
                    }
                    Ok(true)
                }
                Err(_) => Ok(false),
            }
        }
        RecordKind::HandoffProof => {
            match entry.decode::<sinomo_dfs::DfsMetadataShardMembershipHandoffProof>() {
                Ok(proof) => {
                    if proof.retiring_shard.file_system_id != proof.desired_shard.file_system_id
                        || proof.retiring_shard.shard_id != proof.desired_shard.shard_id
                        || sinomo_dfs::metadata_shard_membership_handoff_proof_key(
                            &proof.retiring_shard.file_system_id,
                            &proof.retiring_shard.shard_id,
                        ) != entry.key
                    {
                        return Err(error(
                            "current handoff proof differs from its actual native scope key",
                        ));
                    }
                    Ok(true)
                }
                Err(_) => Ok(false),
            }
        }
    }
}

fn not_current(key: &str) -> MetadataBackendError {
    MetadataBackendError::Rejected {
        code: sinomo_dfs::DfsMetadataRejectionCode::Other,
        message: format!(
            "DFS configuration record {key} is not of the current format, and earlier formats have no conversion; the cluster's DFS configuration must be recreated"
        ),
    }
}

impl NativeImportAuthority {
    /// sinomo:kv-configuration: Admit DFS only over configuration records of
    /// the current format, read from one native authority cut before DFS
    /// readiness.
    pub(super) fn prepare_configuration_records(
        &self,
        max_records: usize,
    ) -> Result<DfsStoragePreparation> {
        if max_records == 0 {
            return Ok(DfsStoragePreparation::Pending {
                processed_records: 0,
            });
        }
        // The native prefix API inventories the compact control-plane rows in
        // one read, which `max_records` does not bound. This gate classifies
        // the DFS configuration records among them; a cluster that holds none
        // yet is ready.
        let native = self.read_native(
            self.cluster()?
                .kv_range_prefix_complete_authoritative_async("/".into()),
        )?;
        current_authority(&native.authority)?;
        for entry in &native.value {
            let Some(kind) = record_kind(&entry.key) else {
                continue;
            };
            match current_record(entry, kind) {
                Ok(true) => {}
                Ok(false) => return Err(not_current(&entry.key)),
                Err(failed) => {
                    // The refused row stays in KV as it is. Its exact bytes,
                    // revisions and lease are also kept beside the node.
                    let archive = self.receiver_root.join("configuration-v7");
                    std::fs::create_dir_all(&archive).map_err(error)?;
                    let binding = digest(entry)?;
                    Self::save_blueprint(&archive, &format!("original-{binding}.json"), entry)?;
                    return Err(failed);
                }
            }
        }
        Ok(DfsStoragePreparation::Ready)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sinomo_core::kv::{KvRevision, KvVersion, encode_kv_value};

    /// The first bytes of a document of format version 1.
    const EARLIER_DOCUMENT: &[u8] = b"SOBJ\x01\x00\x04\x00\x10\x00\x00\x00\x00\x00\x00\x00";

    fn row(key: String, value: Vec<u8>) -> KvEntry {
        KvEntry {
            key,
            value,
            create_revision: KvRevision(7),
            modify_revision: KvRevision(9),
            version: KvVersion(2),
            lease_id: None,
        }
    }

    fn current(key: String, value: Vec<u8>) -> Result<bool> {
        let kind = record_kind(&key).expect("a classified configuration key");
        current_record(&row(key, value), kind)
    }

    fn permit(node: &sinomo_core::node::NodeId) -> serde_json::Value {
        serde_json::json!({
            "job_id": "job",
            "holder_id": "holder",
            "holder_cluster_id": "cluster",
            "holder_node_id": node,
            "holder_session_id": "session",
        })
    }

    #[test]
    fn records_of_the_current_format_are_current() {
        let node = sinomo_core::node::NodeId::generate();
        let config = DfsFileSystemConfig::from(&sinomo_dfs::DfsFileSystem::sifs(node.clone()));
        let fs = config.file_system_id.clone();
        let assignment = DfsMetadataShardConfig {
            file_system_id: fs.clone(),
            shard_id: "root".into(),
            primary_node_id: node.clone(),
            replica_node_ids: Vec::new(),
            epoch: 1,
            assignment: sinomo_dfs::DfsMetadataShardAssignment::Root,
            default_policy: sinomo_core::DfsObjectPolicy::ReplicatedEventual,
        };
        for (key, value) in [
            (
                sinomo_dfs::file_system_config_key(&fs),
                encode_kv_value(&config).unwrap(),
            ),
            (
                sinomo_dfs::metadata_shard_key(&fs, "root"),
                encode_kv_value(&assignment).unwrap(),
            ),
            (
                sinomo_dfs::placement_authority_permit_key(&fs),
                encode_kv_value(&permit(&node)).unwrap(),
            ),
        ] {
            assert!(current(key.clone(), value).unwrap(), "{key}");
        }
    }

    #[test]
    fn a_value_the_codec_does_not_read_is_not_current() {
        let fs = sinomo_dfs::sifs_file_system_id();
        for key in [
            sinomo_dfs::file_system_config_key(&fs),
            sinomo_dfs::metadata_shard_key(&fs, "root"),
            sinomo_dfs::metadata_shard_membership_handoff_key(&fs, "root"),
            sinomo_dfs::metadata_shard_membership_handoff_proof_key(&fs, "root"),
            sinomo_dfs::placement_authority_permit_key(&fs),
        ] {
            assert!(
                !current(key.clone(), EARLIER_DOCUMENT.to_vec()).unwrap(),
                "{key}"
            );
        }
        assert!(
            not_current("/dfs/filesystems/fs/config")
                .to_string()
                .contains("/dfs/filesystems/fs/config")
        );
    }

    #[test]
    fn a_current_record_under_another_key_and_an_incomplete_permit_are_errors() {
        let node = sinomo_core::node::NodeId::generate();
        let config = DfsFileSystemConfig::from(&sinomo_dfs::DfsFileSystem::sifs(node.clone()));
        let other = sinomo_core::Id::generate();
        assert!(
            current(
                sinomo_dfs::file_system_config_key(&other),
                encode_kv_value(&config).unwrap(),
            )
            .is_err()
        );
        let mut incomplete = permit(&node);
        incomplete
            .as_object_mut()
            .unwrap()
            .remove("holder_session_id");
        assert!(matches!(
            current(
                sinomo_dfs::placement_authority_permit_key(&config.file_system_id),
                encode_kv_value(&incomplete).unwrap(),
            ),
            Err(MetadataBackendError::Rejected {
                code: sinomo_dfs::DfsMetadataRejectionCode::Other,
                ..
            })
        ));
    }
}
