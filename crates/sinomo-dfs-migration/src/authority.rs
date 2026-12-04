//! Native control-plane boundary of the migration component. Conversion bytes
//! stay in migration storage; only compact identities cross existing Raft.
use crate::metadata::{MetadataCapturedKvEntry, MetadataConverter, MetadataImportAuthority, MetadataSourceCut};
use serde::{Deserialize, Serialize};
use sinomo_core::kv::{
    KvAuthorityBasis, KvAuthorityProof, KvCommand, KvCompare, KvEntry, KvError, KvTxnRequest,
};
#[cfg(test)]
use sinomo_core::kv::{KvOp, KvRequestId, KvTxn};
use sinomo_core::service::{ClusterAccess, ServiceError};
use sinomo_dfs::{
    DfsMetadataShardConfig, DfsNativeTxnCommit, DfsStoragePreparationScope, MetadataBackendError,
};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

mod configuration;
pub(crate) mod contribution_source;
mod contribution_extraction;
pub(crate) mod contribution_sources;
mod owner;
use owner::MigrationOwner;
#[cfg(test)]
mod native_fixtures;
mod routing_cache;
mod staged_service;

type Result<T> = std::result::Result<T, MetadataBackendError>;
/// Keep native read availability distinct from domain rejection until the
/// ordinary wrapper reports it. This is private MIG evaluation state, no wire.
#[derive(Debug)]
pub(self) enum NativeEvaluationError {
    Native(sinomo_core::service::ServiceError),
    Domain(sinomo_dfs::MetadataBackendError),
}
impl From<sinomo_dfs::MetadataBackendError> for NativeEvaluationError {
    fn from(error: sinomo_dfs::MetadataBackendError) -> Self {
        Self::Domain(error)
    }
}
fn error(value: impl std::fmt::Display) -> MetadataBackendError {
    MetadataBackendError::Serde(format!("native metadata import: {value}"))
}
/// Peer source effects require the actual main-daemon owner. Same-node
/// effects retain their existing direct handlers, including Embedded hosts.
fn source_effect_rpc_options() -> sinomo_core::network::ClusterObjectRpcOptions {
    sinomo_core::network::ClusterObjectRpcOptions::default().with_destination_process_affinity(
        sinomo_core::network::DestinationProcessAffinity::MainDaemon,
    )
}
fn current_authority(proof: &KvAuthorityProof) -> Result<()> {
    match proof.basis {
        KvAuthorityBasis::CurrentTermQuorum {
            voter_acks,
            required_quorum,
        } if proof.term != 0 && required_quorum != 0 && voter_acks >= required_quorum => Ok(()),
        _ => Err(error("fresh native current-term authority is unavailable")),
    }
}
fn block_native<T, E: std::fmt::Display>(
    runtime: &tokio::runtime::Handle,
    future: impl Future<Output = std::result::Result<T, E>>,
) -> Result<T> {
    if let Ok(current) = tokio::runtime::Handle::try_current() {
        if current.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
            return Err(error(
                "native conversion cannot block a current-thread executor",
            ));
        }
        tokio::task::block_in_place(|| runtime.block_on(future)).map_err(error)
    } else {
        runtime.block_on(future).map_err(error)
    }
}
fn digest(value: &impl Serialize) -> Result<String> {
    Ok(blake3::hash(&serde_json::to_vec(value).map_err(error)?)
        .to_hex()
        .to_string())
}

/// Compares that hold while every entry is still what was read.
#[cfg(test)]
fn captured_compares(entries: &[MetadataCapturedKvEntry]) -> Vec<KvCompare> {
    entries
        .iter()
        .flat_map(|captured| match &captured.entry {
            Some(entry) => vec![
                KvCompare::ValueEquals {
                    key: captured.key.clone(),
                    value: entry.value.clone(),
                },
                KvCompare::ModifyRevisionEquals {
                    key: captured.key.clone(),
                    revision: entry.modify_revision,
                },
                KvCompare::LeaseEquals {
                    key: captured.key.clone(),
                    lease_id: entry.lease_id,
                },
            ],
            None => vec![KvCompare::Missing {
                key: captured.key.clone(),
            }],
        })
        .collect()
}

#[derive(Clone)]
struct NativeImportAuthority {
    component_context: sinomo_module::ComponentContext,
    data_root: PathBuf,
    metadata_root: PathBuf,
    receiver_root: PathBuf,
    cluster: Option<Arc<dyn ClusterAccess>>,
    runtime: tokio::runtime::Handle,
    transport: Option<Arc<dyn sinomo_module::ComponentObjectRpcTransport>>,
    contribution_extractions: Arc<Mutex<contribution_extraction::Extractions>>,
    source_verifiers:
        Arc<Mutex<BTreeMap<PathBuf, Arc<Mutex<staged_service::SourceTransferVerifier>>>>>,
}
impl NativeImportAuthority {
    pub(super) fn local_node(&self) -> Result<sinomo_core::node::NodeId> {
        Ok(sinomo_core::cluster::read_cluster_state_without_kv(
            &sinomo_core::network::ClusterPaths::new(&sinomo_core::local::SinomoDataDir::new(
                &self.data_root,
            )),
        )
        .map_err(error)?
        .local_node_id)
    }
    fn cluster(&self) -> Result<&Arc<dyn ClusterAccess>> {
        self.cluster.as_ref().ok_or_else(|| error("retained metadata conversion requires the node's cluster access"))
    }
    fn validate_source_root(&self, root: &Path) -> Result<()> {
        let root = root.canonicalize().map_err(error)?;
        if !root.starts_with(&self.data_root) {
            return Err(error(
                "source root is outside the component's actual data owner",
            ));
        }
        Ok(())
    }
    fn read_exact(
        &self, keys: &[String],
    ) -> Result<(Vec<MetadataCapturedKvEntry>, KvAuthorityProof)> {
        self.read_exact_evaluated(keys).map_err(|failure| match failure {
            NativeEvaluationError::Native(native) => self.native_read_error(native),
            NativeEvaluationError::Domain(domain) => domain,
        })
    }
    /// Native read admission can be temporarily unavailable during startup or
    /// membership convergence. Keep that typed absence of authority pending;
    /// malformed data and failed proof validation still reject the unit.
    fn native_read_error(&self, failure: sinomo_core::service::ServiceError) -> MetadataBackendError {
        use sinomo_core::network::NetworkError as Network;
        let retryable = match &failure {
            ServiceError::Network(network) => matches!(network,
                Network::ClusterReadOnly { .. } | Network::VerifiedClusterNonLeader { .. }
                | Network::Timeout { .. } | Network::RetryExhausted { .. }
                | Network::DeliveryFailed { .. } | Network::OutcomeUnknown { .. }
                | Network::Io { .. } | Network::MailboxFull { .. }
                | Network::UnknownNode { .. } | Network::UnknownRoute { .. }
                | Network::ObjectRpcRouteSaturated { .. } | Network::ObjectFrameMemoryUnavailable { .. }),
            ServiceError::Kv(kv) => matches!(kv, KvError::Busy { .. } | KvError::AuthorityUnavailable { .. }
                | KvError::LeaderOffline { .. } | KvError::QuorumUnavailable { .. }
                | KvError::StaleLeadershipTerm { .. }),
            _ => false,
        };
        if retryable {
            tracing::debug!(root=%self.metadata_root.display(), error=%failure,
                "migration awaits native read authority");
            MetadataBackendError::StoragePreparationPending {
                root: self.metadata_root.clone(), processed_records: 0,
            }
        } else { error(failure) }
    }
    fn read_native<T>(&self, future: impl Future<Output = std::result::Result<T, sinomo_core::service::ServiceError>>) -> Result<T> {
        block_native(&self.runtime, async { Ok::<_, MetadataBackendError>(future.await) })?
            .map_err(|failure| self.native_read_error(failure))
    }
    // Read-only probes and idempotent DATA enrollment retain typed transport
    // failures until the owner chooses a retry. This does not infer an effect.
    fn read_peer<T>(&self, future: impl Future<Output = std::result::Result<T, sinomo_core::network::NetworkError>>) -> Result<T> {
        let result = block_native(&self.runtime, async { Ok::<_, MetadataBackendError>(future.await) })?;
        match result {
            // These callers already selected an exact admitted participant.
            // Its transport/route can be absent while its component mounts.
            Err(failure @ (sinomo_core::network::NetworkError::UnknownNode { .. }
                | sinomo_core::network::NetworkError::UnknownRoute { .. })) => {
                tracing::debug!(error=%failure, "migration awaits its admitted peer transport");
                Err(MetadataBackendError::StoragePreparationPending {
                    root: self.metadata_root.clone(), processed_records: 0,
                })
            }
            result => result.map_err(|failure| self.native_read_error(ServiceError::Network(failure))),
        }
    }
    pub(super) fn read_exact_evaluated(
        &self, keys: &[String],
    ) -> std::result::Result<(Vec<MetadataCapturedKvEntry>, KvAuthorityProof), NativeEvaluationError> {
        let read = block_native(&self.runtime, async {
            Ok::<_, MetadataBackendError>(self.cluster()?.kv_get_authoritative_exact_set_async(keys.to_vec()).await)
        })?.map_err(NativeEvaluationError::Native)?;
        current_authority(&read.authority)?;
        if read.value.len() != keys.len() {
            return Err(error(
                "native exact-set response changed its key cardinality",
            ).into());
        }
        if keys.iter().zip(&read.value).any(|(expected, actual)|
            actual.as_ref().is_some_and(|entry| &entry.key != expected)) {
            return Err(error("native exact-set response changed its requested key scope").into());
        }
        let entries = keys
            .iter()
            .cloned()
            .zip(read.value)
            .map(|(key, entry)| MetadataCapturedKvEntry { key, entry })
            .collect();
        Ok((entries, read.authority))
    }
    /// Submit `request`, reporting native unavailability as an ordinary error.
    #[cfg(test)]
    fn commit(&self, request: KvTxnRequest) -> Result<DfsNativeTxnCommit> {
        self.commit_evaluated(request).map_err(|failure| match failure {
            NativeEvaluationError::Native(native) => error(native),
            NativeEvaluationError::Domain(domain) => domain,
        })
    }
    /// Preserve native availability separately from invalid command/outcome DATA.
    /// Callers retain the same exact request while its outcome is uncertain.
    pub(super) fn commit_evaluated(&self, request: KvTxnRequest)
        -> std::result::Result<DfsNativeTxnCommit, NativeEvaluationError> {
        let result = block_native(&self.runtime, async {
            Ok::<_, MetadataBackendError>(self.cluster()?.kv_commit_compact_async(request.clone()).await)
        })?.map_err(NativeEvaluationError::Native)?;
        let submitted = sinomo_core::kv::kv_command_digest(&KvCommand::Txn(request.txn.clone()))
            .map_err(error)?;
        if result.request_id != request.request_id
            || result.submitted_command_digest != Some(submitted)
        {
            return Err(error(
                "native commit receipt differs from the exact submitted import request",
            ).into());
        }
        let response = result
            .txn_response
            .as_ref()
            .ok_or_else(|| error("native commit returned no transaction response"))?;
        if response.revision != result.authority.revision {
            return Err(error(
                "native import CAS did not commit against its captured control-plane state",
            ).into());
        }
        Ok(DfsNativeTxnCommit { request, result })
    }
    fn require_committed(commit: &DfsNativeTxnCommit) -> Result<()> {
        if !commit
            .result
            .txn_response
            .as_ref()
            .is_some_and(|r| r.succeeded)
        {
            return Err(error(
                "exact native import request did not commit its success branch",
            ));
        }
        match commit.result.authority.basis {
            KvAuthorityBasis::CurrentTermQuorum { .. } => {
                current_authority(&commit.result.authority)
            }
            KvAuthorityBasis::ExactCommittedRequest if commit.result.authority.term != 0 => Ok(()),
            _ => Err(error(
                "native import outcome has no exact committed authority",
            )),
        }
    }
    fn save_blueprint(root: &Path, name: &str, value: &impl Serialize) -> Result<()> {
        let path = root.join(name);
        let bytes = serde_json::to_vec(value).map_err(error)?;
        if path.exists() {
            if std::fs::read(&path).map_err(error)? != bytes {
                return Err(error(format!(
                    "immutable native import blueprint changed: {name}"
                )));
            }
            return Ok(());
        }
        sinomo_core::storage::durable_file::write_file_atomic(
            &path,
            &bytes,
            sinomo_core::storage::durable_file::DurableAtomicFileOptions::new("import", "tmp")
                .sync_all(),
        )
        .map_err(error)
    }
}

impl MetadataImportAuthority for NativeImportAuthority {
    fn validate_owned_source(
        &self,
        root: &Path,
        _scope: &sinomo_dfs::DfsMetadataShardId,
        _file_system_ids: &[sinomo_dfs::DfsFileSystemId],
    ) -> Result<()> {
        self.validate_source_root(root)?;
        let _fence = crate::metadata::retain_source_fence(root)?;
        Ok(())
    }
    fn assignments(
        &self,
        file_system_ids: &[sinomo_dfs::DfsFileSystemId],
    ) -> Result<Vec<DfsMetadataShardConfig>> {
        let cluster = self.cluster()?;
        let mut initial = BTreeMap::new();
        for fs in file_system_ids {
            let read = self.read_native(
                cluster.kv_range_prefix_authoritative_async(format!(
                    "{}/",
                    sinomo_dfs::metadata_shards_prefix(fs)
                )),
            )?;
            current_authority(&read.authority)?;
            for entry in read.value {
                initial.insert(entry.key.clone(), entry);
            }
        }
        if initial.is_empty() {
            return Err(error(
                "retained data has no authoritative assignments; native genesis is forbidden",
            ));
        }
        let keys = initial.keys().cloned().collect::<Vec<_>>();
        let (captured, _) = self.read_exact(&keys)?;
        let mut assignments = Vec::with_capacity(captured.len());
        for capture in captured {
            let entry = capture.entry.ok_or_else(|| {
                error("assignment disappeared during exact native partition planning")
            })?;
            if initial.get(&capture.key) != Some(&entry) {
                // A sibling activation can advance the catalogue between the
                // two reads; retry the observation.
                return Err(MetadataBackendError::StoragePreparationPending {
                    root: self.metadata_root.clone(), processed_records: 0,
                });
            }
            let cfg: DfsMetadataShardConfig = entry.decode().map_err(|failure| {
                error(format!(
                    "shard assignment {} is not a current record and has no conversion: {failure}",
                    capture.key
                ))
            })?;
            if !file_system_ids.contains(&cfg.file_system_id)
                || sinomo_dfs::metadata_shard_key(&cfg.file_system_id, &cfg.shard_id) != capture.key
            {
                return Err(error(
                    "native assignment identity differs from its actual KV key",
                ));
            }
            assignments.push(cfg);
        }
        for fs in file_system_ids {
            if !assignments.iter().any(|cfg| &cfg.file_system_id == fs) {
                return Err(error(
                    "retained filesystem has no exact native routing assignment",
                ));
            }
        }
        assignments.sort_by(|a, b| {
            (&a.file_system_id, &a.shard_id).cmp(&(&b.file_system_id, &b.shard_id))
        });
        Ok(assignments)
    }
}

static OWNERS: OnceLock<Mutex<BTreeMap<PathBuf, Weak<MigrationOwner>>>> = OnceLock::new();
fn source_effect_host(context: &sinomo_module::ComponentContext) -> bool {
    matches!(
        context.host_role(),
        sinomo_module::ComponentHostRole::Main | sinomo_module::ComponentHostRole::Embedded
    )
}
fn shared_owner(
    context: &sinomo_module::ComponentContext,
    lifecycle: tokio::sync::watch::Receiver<bool>,
) -> std::result::Result<Arc<MigrationOwner>, sinomo_module::ComponentError> {
    if !source_effect_host(context) {
        return Err(sinomo_module::ComponentError::component(
            "dfs-migration",
            "shadow host cannot own source conversion, staging, or activation",
        ));
    }
    let paths = sinomo_dfs::runtime_host::DfsRuntimePaths::for_host_role(
        context.data_dir(),
        context.host_role(),
    );
    let owner = sinomo_dfs::runtime_host::retain_component_data_owner(context)
        .map_err(|e| sinomo_module::ComponentError::component("dfs-migration", e))?;
    if *lifecycle.borrow() || lifecycle.has_changed().is_err() {
        return Err(sinomo_module::ComponentError::component(
            "dfs-migration",
            "storage provider component lifecycle is closed",
        ));
    }
    let mut roots = OWNERS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(runtime) = roots.get(&paths.root).and_then(Weak::upgrade) {
        if Arc::ptr_eq(&runtime._owner, &owner)
            && !*runtime.lifecycle.borrow()
            && runtime.lifecycle.has_changed().is_ok()
        {
            if !runtime.lifecycle.same_channel(&lifecycle) {
                return Err(sinomo_module::ComponentError::component(
                    "dfs-migration",
                    "actual data owner already has a live migration controller under another provider lifecycle",
                ));
            }
            return Ok(runtime);
        }
    }
    let runtime = context.runtime().cloned().ok_or_else(|| {
        sinomo_module::ComponentError::RuntimeUnavailable {
            component_id: "dfs-migration".into(),
        }
    })?;
    let data_root = context
        .data_dir_root()
        .canonicalize()
        .map_err(|e| sinomo_module::ComponentError::component("dfs-migration", e))?;
    let registered_cluster = sinomo_dfs::runtime_host::registered_component_cluster(context)
        .map_err(|e| sinomo_module::ComponentError::component("dfs-migration", e))?;
    let authority = Arc::new(NativeImportAuthority {
        component_context: context.clone(),
        data_root,
        metadata_root: context.data_dir().dfs_dir().join("metadata"),
        receiver_root: paths.root.join("dfs-migration/receivers"),
        cluster: registered_cluster.or_else(|| context.cluster_access()),
        runtime,
        transport: context.object_rpc_transport(),
        contribution_extractions: Arc::new(Mutex::new(Default::default())),
        source_verifiers: Arc::new(Mutex::new(BTreeMap::new())),
    });
    let metadata_authority: Arc<dyn MetadataImportAuthority> = authority.clone();
    let value = Arc::new(MigrationOwner {
        work: owner::new_owner_work(&authority.data_root).map_err(|error| sinomo_module::ComponentError::component("dfs-migration", error))?,
        metadata: Arc::new(MetadataConverter::with_authority(metadata_authority)),
        authority,
        local_state: crate::local_state::LocalStateConverter::default(),
        _owner: owner,
        metadata_root: context.data_dir().dfs_dir().join("metadata"),
        configuration_ready: std::sync::atomic::AtomicBool::new(false),
        routing_cache_lock: Mutex::new(()),
        lifecycle,
        #[cfg(test)]
        held_conversions: Mutex::new(None),
    });
    roots.insert(paths.root, Arc::downgrade(&value));
    Ok(value)
}

/// Mount after the normal DFS component has acquired its real storage lease.
/// The service exposes only hidden native candidates, never normal DFS routes.
pub fn staged_import_component_factory()
-> std::result::Result<sinomo_module::StaticComponentFactory, sinomo_module::ComponentError> {
    staged_service::factory()
        .map(|factory| factory.with_storage_paths(crate::register_storage_paths))
}

/// Built after the component factory has retained its real data-owner lease.
pub fn storage_preparation_provider(
    context: &sinomo_module::ComponentContext,
    scope: &mut sinomo_module::ComponentScope,
    lifecycle: tokio::sync::watch::Receiver<bool>,
) -> std::result::Result<sinomo_dfs::DfsStoragePreparationProviderBinding, sinomo_module::ComponentError> {
    if !source_effect_host(context) {
        let held_owner = sinomo_dfs::runtime_host::retain_component_data_owner(context)
            .map_err(|failure| sinomo_module::ComponentError::component("dfs-migration", failure))?;
        let data_root = context.data_dir_root().canonicalize()
            .map_err(|failure| sinomo_module::ComponentError::component("dfs-migration", failure))?;
        let (changed, readiness) = tokio::sync::watch::channel(0);
        return Ok(sinomo_dfs::DfsStoragePreparationProviderBinding {
            provider: Arc::new(move |root, unit, _budget| {
                let _actual_owner = &held_owner;
                let _readiness_lifetime = &changed;
                if *lifecycle.borrow() || lifecycle.has_changed().is_err() {
                    return Err(error("read-only migration observation lifecycle is closed"));
                }
                owner::validate_managed_unit(&data_root, root, unit)?;
                owner::inspect_current_unit(root, unit)
            }),
            readiness,
        });
    }
    let owner = shared_owner(context, lifecycle)?;
    owner.attach(scope).map_err(|error| sinomo_module::ComponentError::component("dfs-migration", error))?;
    Ok(owner.binding())
}

#[cfg(test)]
mod provider_lifecycle_tests {
    use super::*;

    #[test]
    fn native_cold_client_continuation_resumes_negative_pending_but_not_errors() {
        use sinomo_dfs::runtime_host::DfsRuntimeError;
        let (native, nodes) = native_fixtures::native_migration_cluster(
            "native-cold-client-preparation-control", 1,
        );
        let node = &nodes[0];
        let root = sinomo_dfs::default_dfs_metadata_shards_root(native.data_dir(node))
            .join("root").canonicalize().unwrap();
        let open = |deny_first: bool| {
            let deadline = std::time::Instant::now() + sinomo_core::network::DEFAULT_NETWORK_TIMEOUT;
            let mut actual_opens = 0;
            let result = native_fixtures::continue_native_source_step(&root, deadline, || {
                let actual = native.client_with_startup_deadline_once(
                    node, tokio::time::Instant::from_std(deadline),
                );
                let result = actual.and_then(|client| {
                    actual_opens += 1;
                    if actual_opens != 1 {
                        return Ok(client);
                    }
                    // Negative-only consumer-boundary control after a genuine
                    // open. Drop that shell before yielding; no successful
                    // provider result, authority or receipt is fabricated.
                    drop(client);
                    if deny_first {
                        Err(DfsRuntimeError::StoragePreparationPending {
                            root: root.clone(), processed_records: 0,
                        })
                    } else {
                        Err(DfsRuntimeError::Parse {
                            detail: "controlled native preparation failure".into(),
                        })
                    }
                });
                result.map_err(|value| match value {
                    DfsRuntimeError::StoragePreparationPending { root, processed_records } =>
                        MetadataBackendError::StoragePreparationPending { root, processed_records },
                    other => error(other),
                })
            });
            (result, actual_opens)
        };
        let (positive, pending_opens) = open(true);
        let positive = match positive {
            Ok(mut client) => client.posix_stat_distributed("/")
                .map(|stat| stat.file_system_id).map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        };
        let (terminal, terminal_opens) = open(false);
        let terminal_error = terminal.err().map(|error| error.to_string());
        std::fs::write(native.data_dir(node).root().join("boundary-diagnostic-client-preparation-control.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "positive": positive, "pending_actual_opens": pending_opens,
                "terminal_error": terminal_error, "terminal_actual_opens": terminal_opens,
                "qualification": "Negative-only consumer-boundary injection after genuine registered native opens. Complements actual source-writer-release and typed-error controls; does not reproduce historical provider contention."
            })).unwrap()).unwrap();
        native.close().unwrap();
        assert_eq!(positive.unwrap(), sinomo_dfs::sifs_file_system_id());
        assert_eq!(pending_opens, 2, "Pending must reopen through the actual native owner");
        assert!(terminal_error.unwrap().contains("controlled native preparation failure"));
        assert_eq!(terminal_opens, 1, "an unrelated error must not turn into another open");
    }

    #[test]
    fn native_large_complete_filesystem_prefix_reopens_before_normal_dfs_write() {
        use sinomo_dfs::test_support::DfsTestRuntime;
        const VALUE_BYTES: usize = 3 * 1024 * 1024;
        const PREFIX: &str = "/dfs/filesystems/";
        let name = "native-large-complete-prefix-bootstrap";
        let node = DfsTestRuntime::ordered_node_ids(name, 1).remove(0);
        let mut native = DfsTestRuntime::new(name, node.clone()).unwrap();
        native
            .configure_component_factories(vec![
                Arc::new(
                    sinomo_dfs::component_factory_with_storage_preparation(Arc::new(
                        storage_preparation_provider,
                    ))
                    .unwrap(),
                ),
                Arc::new(staged_import_component_factory().unwrap()),
            ])
            .unwrap();
        native.start_nodes().unwrap();
        let context = native.component_context(&node).unwrap();
        let cluster = context.cluster_access().unwrap();
        let runtime = native.runtime_handle();
        let fs = sinomo_dfs::sifs_file_system_id();
        let keys = (0..3)
            .map(|index| format!("{PREFIX}{fs}/extensions/native-bootstrap/{index}"))
            .collect::<Vec<_>>();
        // Opaque extension DATA is neither a config nor an intent/receipt/grant.
        // The provider preserves unknown keys while decoding only owned schemas.
        for (index, key) in keys.iter().enumerate() {
            let request = KvTxnRequest::generated(KvTxn {
                compares: vec![KvCompare::Missing { key: key.clone() }],
                success: vec![KvOp::Put {
                    key: key.clone(),
                    value: vec![index as u8; VALUE_BYTES],
                    lease_id: None,
                }],
                failure: Vec::new(),
            });
            let submitted =
                sinomo_core::kv::kv_command_digest(&KvCommand::Txn(request.txn.clone())).unwrap();
            let id = request.request_id.clone();
            let commit = runtime
                .block_on(cluster.kv_commit_compact_async(request))
                .unwrap();
            assert_eq!(commit.request_id, id);
            assert_eq!(commit.submitted_command_digest, Some(submitted));
            assert!(commit.txn_response.unwrap().succeeded);
        }
        let ordinary = runtime
            .block_on(cluster.kv_range_prefix_authoritative_async(PREFIX.into()))
            .unwrap_err();
        assert!(ordinary.to_string().contains("payload bytes"), "{ordinary}");
        assert!(
            ordinary
                .to_string()
                .contains(&sinomo_core::kv::CLUSTER_KV_RANGE_PREFIX_MAX_PAYLOAD_BYTES.to_string()),
            "{ordinary}"
        );
        let before = runtime
            .block_on(cluster.kv_range_prefix_complete_authoritative_async(PREFIX.into()))
            .unwrap();
        sinomo_core::kv::validate_cluster_kv_authoritative_complete_range_prefix_read(
            PREFIX, &before,
        )
        .unwrap();
        let payload = before
            .value
            .iter()
            .map(|entry| entry.key.len() + entry.value.len())
            .sum::<usize>();
        assert!(payload > sinomo_core::kv::CLUSTER_KV_RANGE_PREFIX_MAX_PAYLOAD_BYTES);
        assert!(payload < sinomo_core::kv::CLUSTER_KV_COMPLETE_RANGE_PREFIX_MAX_PAYLOAD_BYTES);
        for (index, key) in keys.iter().enumerate() {
            let entry = before.value.iter().find(|entry| &entry.key == key).unwrap();
            assert_eq!(entry.value, vec![index as u8; VALUE_BYTES]);
        }
        drop(cluster);
        drop(context);
        native.stop_node(&node).unwrap();
        native.reopen_node(node.clone()).unwrap();
        let context = native.component_context(&node).unwrap();
        let cluster = context.cluster_access().unwrap();
        let after = runtime
            .block_on(cluster.kv_range_prefix_complete_authoritative_async(PREFIX.into()))
            .unwrap();
        sinomo_core::kv::validate_cluster_kv_authoritative_complete_range_prefix_read(
            PREFIX, &after,
        )
        .unwrap();
        assert!(after.authority.revision >= before.authority.revision);
        for key in &keys {
            assert_eq!(
                after.value.iter().find(|entry| &entry.key == key).unwrap(),
                before.value.iter().find(|entry| &entry.key == key).unwrap()
            );
        }
        let mut client = native.client(&node).unwrap();
        let path = "/services/after-large-complete-prefix-bootstrap";
        client
            .posix_write_file(
                path,
                b"real native complete prefix is ready",
                sinomo_dfs::DfsWriteOptions::replicated_eventual(vec![node.clone()]),
            )
            .unwrap();
        assert_eq!(
            client.posix_read_file_distributed(path).unwrap(),
            b"real native complete prefix is ready"
        );
        drop(client);
        drop(cluster);
        drop(context);
        native.close().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn actual_aliased_host_prepares_physical_local_state_and_queues_on_its_own_runtime() {
        let name = "migration-actual-aliased-runtime-root";
        let node = sinomo_dfs::test_support::DfsTestRuntime::ordered_node_ids(name, 1).remove(0);
        let mut native =
            sinomo_dfs::test_support::DfsTestRuntime::new_with_data_dir_alias(name, node.clone())
                .unwrap();
        native.start_nodes().unwrap();
        let context = native.component_context(&node).unwrap();
        let mut scope = sinomo_module::ComponentScope::new(sinomo_module::ComponentDescriptor::new(
            "migration-aliased-provider",
            "1",
        ));
        let runtime = shared_owner(&context, scope.shutdown_receiver()).unwrap();
        assert_ne!(runtime.authority.data_root, context.data_dir_root());
        let lifecycle = scope.shutdown_receiver();
        let binding = storage_preparation_provider(&context, &mut scope, lifecycle).unwrap();
        let provider = binding.provider;
        let mut changed = binding.readiness;
        let physical = context.data_dir().dfs_dir().canonicalize().unwrap();
        block_native(&native.runtime_handle(), async {
            let deadline = tokio::time::Instant::now() + sinomo_core::network::DEFAULT_NETWORK_TIMEOUT;
            while provider(&physical, &DfsStoragePreparationScope::LocalState, 4)?
                != sinomo_dfs::DfsStoragePreparation::Ready
            {
                tokio::time::timeout_at(deadline, changed.changed())
                    .await
                    .map_err(|_| error("aliased local-state preparation did not become ready"))?
                    .map_err(error)?;
            }
            Ok::<_, MetadataBackendError>(())
        })
        .unwrap();
        // A sibling physical root is never admitted as this provider's source.
        assert!(
            provider(
                physical.parent().unwrap(),
                &DfsStoragePreparationScope::LocalState,
                4
            )
            .is_err()
        );
        let actual = runtime.authority.component_context.data_dir().clone();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        sinomo_dfs::runtime_host::queue_namespace_reconciliation_work(
            &actual,
            Arc::clone(&runtime._owner),
            "actual-aliased-owner-work".into(),
            false,
            Arc::new(move || {
                observed.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                Ok(true)
            }),
        )
        .unwrap();
        for _ in 0..64 {
            let pass = native
                .maintenance_tick(&node, sinomo_core::network::DEFAULT_NETWORK_TIMEOUT)
                .unwrap();
            assert!(pass.outcome.is_ok());
            if calls.load(std::sync::atomic::Ordering::Acquire) > 0 {
                break;
            }
        }
        assert!(
            calls.load(std::sync::atomic::Ordering::Acquire) > 0,
            "SAME real aliased registered owner must run retained work"
        );
        drop(provider);
        drop(runtime);
        drop(scope);
        drop(context);
        native.close().unwrap();
    }

    #[test]
    fn incomplete_permit_source_is_archived_and_rejected_without_deletion() {
        let name = "malformed-permit-source-retention";
        let node = sinomo_dfs::test_support::DfsTestRuntime::ordered_node_ids(name, 1).remove(0);
        let mut native = sinomo_dfs::test_support::DfsTestRuntime::new(name, node.clone()).unwrap();
        native.start_nodes().unwrap();
        let data_dir = native.data_dir(&node).clone();
        let context = sinomo_module::ComponentContext::new(Arc::new(data_dir.clone()))
            .with_host_role(sinomo_module::ComponentHostRole::Embedded)
            .with_runtime(native.runtime_handle());
        let scope = sinomo_module::ComponentScope::new(sinomo_module::ComponentDescriptor::new(
            "malformed-permit-source-control",
            "1",
        ));
        let runtime = shared_owner(&context, scope.shutdown_receiver()).unwrap();
        let cluster = sinomo_core::cluster::read_cluster_state_without_kv(
            &sinomo_core::network::ClusterPaths::new(&data_dir),
        )
        .unwrap();
        let fs = sinomo_dfs::sifs_file_system_id();
        let key = sinomo_dfs::placement_authority_permit_key(&fs);
        for mask in 0..7 {
            // Deliberately malformed SOURCE input. This does not model a
            // successful old producer or create a healthy authority receipt.
            let mut raw = serde_json::json!({"job_id":"malformed-source-job", "holder_id":"malformed-source-holder"});
            if mask & 1 != 0 {
                raw["holder_cluster_id"] = serde_json::json!(cluster.cluster_id);
            }
            if mask & 2 != 0 {
                raw["holder_node_id"] = serde_json::json!(node);
            }
            if mask & 4 != 0 {
                raw["holder_session_id"] = serde_json::json!(sinomo_core::Id::generate());
            }
            let (old, _) = runtime.authority.read_exact(&[key.clone()]).unwrap();
            let committed = runtime
                .authority
                .commit(KvTxnRequest::generated(KvTxn {
                    compares: captured_compares(&old),
                    success: vec![KvOp::Put {
                        key: key.clone(),
                        value: sinomo_core::kv::encode_kv_value(&raw).unwrap(),
                        lease_id: None,
                    }],
                    failure: Vec::new(),
                }))
                .unwrap();
            NativeImportAuthority::require_committed(&committed).unwrap();
            let (before, _) = runtime.authority.read_exact(&[key.clone()]).unwrap();
            assert!(matches!(
                runtime.authority.prepare_configuration_records(1),
                Err(MetadataBackendError::Rejected {
                    code: sinomo_dfs::DfsMetadataRejectionCode::Other,
                    ..
                })
            ));
            let (after, _) = runtime.authority.read_exact(&[key.clone()]).unwrap();
            assert_eq!(
                after[0].entry, before[0].entry,
                "raw value/revisions/lease remain unchanged"
            );
            let original = before[0].entry.as_ref().unwrap();
            let archive = runtime
                .authority
                .receiver_root
                .join("configuration-v7")
                .join(format!("original-{}.json", digest(original).unwrap()));
            let captured: KvEntry =
                serde_json::from_slice(&std::fs::read(archive).unwrap()).unwrap();
            assert_eq!(&captured, original);
        }
        drop(runtime);
        drop(scope);
        drop(context);
        native.close().unwrap();
    }

    #[test]
    fn fresh_component_watch_cannot_reuse_retired_ready_runtime_with_the_same_owner() {
        let name = "migration-real-owner-new-provider-lifecycle";
        let nodes = sinomo_dfs::test_support::DfsTestRuntime::ordered_node_ids(name, 1);
        let mut native =
            sinomo_dfs::test_support::DfsTestRuntime::new(name, nodes[0].clone()).unwrap();
        native.start_nodes().unwrap();
        let data_dir = native.data_dir(&nodes[0]).clone();
        let context = native.component_context(&nodes[0]).unwrap();
        let mut first_scope = sinomo_module::ComponentScope::new(
            sinomo_module::ComponentDescriptor::new("native-provider-lifecycle-control", "1"),
        );
        let first_watch = first_scope.shutdown_receiver();
        let first = shared_owner(&context, first_watch.clone()).unwrap();
        assert!(!first.configuration_ready.load(std::sync::atomic::Ordering::Acquire));
        let binding = storage_preparation_provider(&context, &mut first_scope, first_watch.clone()).unwrap();
        let provider = binding.provider;
        let mut changed = binding.readiness;
        assert!(Arc::ptr_eq(
            &first,
            &shared_owner(&context, first_watch.clone()).unwrap()
        ));
        let unrelated_scope = sinomo_module::ComponentScope::new(
            sinomo_module::ComponentDescriptor::new("unrelated-provider-lifecycle", "1"),
        );
        assert!(
            shared_owner(&context, unrelated_scope.shutdown_receiver()).is_err(),
            "another open scope must not replace the actual owner's live controller"
        );
        assert!(Arc::ptr_eq(
            &first,
            &shared_owner(&context, first_watch.clone()).unwrap()
        ));
        drop(unrelated_scope);
        let content_deadline =
            std::time::Instant::now() + sinomo_core::network::DEFAULT_NETWORK_TIMEOUT;
        loop {
            assert!(
                std::time::Instant::now() < content_deadline,
                "actual content continuation must settle within its existing native budget"
            );
            match provider(
                &data_dir.dfs_dir().join("content"),
                &DfsStoragePreparationScope::Content,
                256,
            )
            .unwrap()
            {
                sinomo_dfs::DfsStoragePreparation::Ready => break,
                sinomo_dfs::DfsStoragePreparation::Pending { processed_records } => {
                    assert!(processed_records <= 256);

                }
            }
        }
        // The independent owner may have normalized configuration while
        // content was requested. Only its routing continuation certifies that
        // readiness, and a new component lifetime must qualify it again.
        block_native(&native.runtime_handle(), async {
            let deadline = tokio::time::Instant::now() + sinomo_core::network::DEFAULT_NETWORK_TIMEOUT;
            loop {
                if provider(&data_dir.dfs_dir().join("metadata"),
                    &DfsStoragePreparationScope::MetadataRouting, 256)?
                    == sinomo_dfs::DfsStoragePreparation::Ready { break; }
                tokio::time::timeout_at(deadline, changed.changed()).await
                    .map_err(|_| error("owned routing configuration did not become ready"))?
                    .map_err(error)?;
            }
            Ok::<_, MetadataBackendError>(())
        }).unwrap();
        assert_eq!(
            provider(
                &data_dir.dfs_dir().join("metadata/root"),
                &DfsStoragePreparationScope::Metadata(sinomo_dfs::DfsMetadataShardId::new("root")),
                256,
            )
            .unwrap(),
            sinomo_dfs::DfsStoragePreparation::Ready,
        );
        assert!(
            first
                .configuration_ready
                .load(std::sync::atomic::Ordering::Acquire)
        );
        let actual_owner = Arc::clone(&first._owner);
        drop(first_scope);
        assert!(
            provider(
                &data_dir.dfs_dir().join("content"),
                &DfsStoragePreparationScope::Content,
                256,
            )
            .is_err(),
            "a held old callback cannot mutate after its real scope closes"
        );
        let second_scope = sinomo_module::ComponentScope::new(
            sinomo_module::ComponentDescriptor::new("native-provider-lifecycle-control", "1"),
        );
        let second = shared_owner(&context, second_scope.shutdown_receiver()).unwrap();
        assert!(
            Arc::ptr_eq(&actual_owner, &second._owner),
            "the control retains the SAME real native owner FD"
        );
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(!second.lifecycle.same_channel(&first.lifecycle));
        assert!(
            !second
                .configuration_ready
                .load(std::sync::atomic::Ordering::Acquire)
        );
        assert!(shared_owner(&context, first_watch).is_err());
        drop(second_scope);
        drop(provider);
        drop(second);
        drop(first);
        drop(actual_owner);
        native.close().unwrap();
    }
}
