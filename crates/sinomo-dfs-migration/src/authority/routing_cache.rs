//! Admission of the derived routing cache beside the metadata shards. The
//! cache is current when it is absent or decodes strictly as the current
//! topology history. A cache of any other representation has no conversion
//! and is refused.
use super::{NativeImportAuthority, Result, error};
use serde::{Deserialize, Serialize};
use sinomo_core::object::serde_ext;
use sinomo_dfs::{DfsMetadataShardConfig, MetadataBackendError};
use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

const MAX_CACHE_BYTES: usize = 4 * 1024 * 1024;
const MAX_CACHE_RECORDS: usize = 4096;

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct CurrentRoutingTopologyHistory {
    #[serde(default)]
    active: Vec<DfsMetadataShardConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    fallbacks: Vec<Vec<DfsMetadataShardConfig>>,
}
impl CurrentRoutingTopologyHistory {
    fn records(&self) -> impl Iterator<Item = &DfsMetadataShardConfig> {
        self.active.iter().chain(self.fallbacks.iter().flatten())
    }
    fn validate(&self) -> Result<()> {
        if self.records().count() > MAX_CACHE_RECORDS {
            return Err(error("routing cache exceeds bounded topology record count"));
        }
        for topology in std::iter::once(&self.active).chain(self.fallbacks.iter()) {
            let mut keys = BTreeSet::new();
            for config in topology {
                let mut components = Path::new(&config.shard_id).components();
                if !matches!(components.next(), Some(Component::Normal(_)))
                    || components.next().is_some()
                    || config.shard_id.contains(['/', '\\'])
                    || config.shard_id.chars().any(char::is_control)
                    || !keys.insert(sinomo_dfs::metadata_shard_key(
                        &config.file_system_id,
                        &config.shard_id,
                    ))
                {
                    return Err(error(
                        "routing cache has an invalid or duplicate shard scope",
                    ));
                }
                let mut nodes = BTreeSet::from([config.primary_node_id.clone()]);
                if config
                    .replica_node_ids
                    .iter()
                    .any(|node| !nodes.insert(node.clone()))
                {
                    return Err(error("routing cache repeats a configured member"));
                }
                // Reuse the pure current routing selector for path syntax. No
                // assignment, member, publication receipt, or KV row is inferred.
                let path = match &config.assignment {
                    sinomo_dfs::DfsMetadataShardAssignment::PathPrefix { prefix } => {
                        prefix.as_str()
                    }
                    _ => "/",
                };
                sinomo_dfs::select_metadata_shard_config_for_path(
                    &config.file_system_id,
                    topology,
                    path,
                )
                .map_err(error)?;
            }
        }
        Ok(())
    }
}
fn path(root: &Path) -> PathBuf {
    root.join("shard-index").join("routing-topologies.sobj")
}
fn read(root: &Path) -> Result<Option<Vec<u8>>> {
    let path = path(root);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(failed) if failed.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(failed) => return Err(error(failed)),
    };
    if !metadata.is_file() || metadata.len() > MAX_CACHE_BYTES as u64 {
        return Err(error("routing cache is not a bounded ordinary file"));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&path)
        .map_err(error)?
        .take((MAX_CACHE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(error)?;
    if bytes.len() > MAX_CACHE_BYTES {
        return Err(error("routing cache grew beyond its bounded source size"));
    }
    Ok(Some(bytes))
}
fn strict_current(bytes: &[u8]) -> Result<CurrentRoutingTopologyHistory> {
    let current: CurrentRoutingTopologyHistory = serde_ext::from_bytes(bytes).map_err(error)?;
    current.validate()?;
    Ok(current)
}
pub(super) fn current(root: &Path) -> Result<bool> {
    Ok(match read(root)? {
        None => true,
        Some(bytes) => strict_current(&bytes).is_ok(),
    })
}
/// Refuses a routing cache that is not current. Without the file the node
/// writes a new cache that holds its current shard topology and none of the
/// earlier topologies the refused cache recorded.
pub(super) fn require_current(root: &Path) -> Result<()> {
    if current(root)? {
        return Ok(());
    }
    Err(MetadataBackendError::Rejected {
        code: sinomo_dfs::DfsMetadataRejectionCode::Other,
        message: format!(
            "routing topology cache at {} is not of the current format, and earlier formats have no conversion; once it is removed the node writes a new cache that holds only its current shard topology",
            path(root).display()
        ),
    })
}

impl NativeImportAuthority {
    pub(super) fn validate_routing_cache_root(&self, root: &Path) -> Result<()> {
        let expected = sinomo_core::local::SinomoDataDir::new(&self.data_root)
            .dfs_dir()
            .join("metadata");
        let physical = if root.exists() {
            root.canonicalize().map_err(error)?
        } else {
            root.to_owned()
        };
        if physical != expected {
            return Err(error(
                "routing preparation changed the component's actual metadata root",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sinomo_core::object::LengthMode;

    fn install(root: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path(root).parent().unwrap()).unwrap();
        std::fs::write(path(root), bytes).unwrap();
    }

    #[test]
    fn an_absent_cache_is_current() {
        let root = sinomo_testdir::TestDir::new("routing-cache-absent");
        assert!(current(root.path()).unwrap());
        require_current(root.path()).unwrap();
    }

    #[test]
    fn a_cache_of_the_current_format_is_current() {
        let root = sinomo_testdir::TestDir::new("routing-cache-current");
        let history = CurrentRoutingTopologyHistory {
            active: vec![DfsMetadataShardConfig {
                file_system_id: sinomo_dfs::sifs_file_system_id(),
                shard_id: "root".into(),
                primary_node_id: sinomo_core::node::NodeId::generate(),
                replica_node_ids: vec![sinomo_core::node::NodeId::generate()],
                epoch: 1,
                assignment: sinomo_dfs::DfsMetadataShardAssignment::Root,
                default_policy: sinomo_core::DfsObjectPolicy::ReplicatedEventual,
            }],
            fallbacks: Vec::new(),
        };
        install(
            root.path(),
            &serde_ext::to_bytes(&history, 1, LengthMode::U32).unwrap(),
        );
        assert_eq!(
            strict_current(&read(root.path()).unwrap().unwrap()).unwrap(),
            history
        );
        require_current(root.path()).unwrap();
    }

    #[test]
    fn a_cache_the_codec_does_not_read_is_refused() {
        let root = sinomo_testdir::TestDir::new("routing-cache-earlier");
        // The first bytes of a document of format version 1.
        let earlier = b"SOBJ\x01\x00\x04\x00\x10\x00\x00\x00\x00\x00\x00\x00";
        install(root.path(), earlier);
        assert!(!current(root.path()).unwrap());
        let refusal = require_current(root.path()).unwrap_err().to_string();
        assert!(refusal.contains("routing-topologies.sobj"), "{refusal}");
        assert_eq!(read(root.path()).unwrap().unwrap(), earlier);
    }
}
