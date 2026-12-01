//! Sole component-owned migration orchestration. Codec modules retain their
//! own checkpoint formats; caller admission does not execute their conversion.
use super::*;

mod inventory;
pub(super) mod shard_conversion;
pub(super) mod conversion_receiver;
mod retained_conversion;
mod superseded_copy;
mod scheduler;
mod source_job_wakes;
mod source_job_recheck;
mod discovery;
mod content_exposure;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod content_tests;
#[cfg(test)]
mod discovery_tests;
#[cfg(test)]
mod scheduler_tests;
#[cfg(test)]
mod shard_conversion_tests;
#[cfg(test)]
mod shard_conversion_native_tests;
use scheduler::OwnerWork;

pub(super) struct MigrationOwner {
    pub(super) work: OwnerWork,
    pub(super) authority: Arc<NativeImportAuthority>,
    pub(super) metadata: Arc<MetadataConverter>,
    pub(super) local_state: crate::local_state::LocalStateConverter,
    pub(super) _owner: Arc<sinomo_dfs::runtime_host::DfsDataOwnerLock>,
    pub(super) metadata_root: PathBuf,
    // A representation-readiness fact for this actual factory/owner lifetime.
    // Publication still consumes current native configuration/guard evidence.
    pub(super) configuration_ready: std::sync::atomic::AtomicBool,
    pub(super) routing_cache_lock: Mutex<()>,
    pub(super) lifecycle: tokio::sync::watch::Receiver<bool>,
    /// Shards a test converts by hand: their own `Metadata` units wait while
    /// held, so only the test's driver steps their conversion.
    #[cfg(test)]
    pub(super) held_conversions: Mutex<Option<Arc<Mutex<std::collections::BTreeSet<String>>>>>,
}
impl MigrationOwner {
    #[cfg(test)]
    pub(in crate::authority) fn diagnostic_scheduler(&self) -> String {
        format!("{:?}", self.work.scheduler.lock().unwrap())
    }
}

pub(super) fn new_owner_work(root: &Path) -> Result<OwnerWork> { OwnerWork::new(root) }

/// Content scopes have no unit work: their root is admitted or refused as it
/// stands, and no step of this owner changes that answer.
fn content_scope(scope: &DfsStoragePreparationScope) -> bool {
    matches!(scope, DfsStoragePreparationScope::Content | DfsStoragePreparationScope::ContentVersion { .. }
        | DfsStoragePreparationScope::ContentObject { .. } | DfsStoragePreparationScope::ContentBlob { .. }
        | DfsStoragePreparationScope::ContentInventory)
}

impl MigrationOwner {
    /// Worker-only preparation of the node-local state and of the routing
    /// cache. Never called by a foreground callback.
    fn advance_transform(&self, root: &Path, scope: &DfsStoragePreparationScope, budget: usize) -> Result<sinomo_dfs::DfsStoragePreparation> {
        let runtime = self;
        if *runtime.lifecycle.borrow() || runtime.lifecycle.has_changed().is_err() {
            return Err(error("storage provider component lifecycle closed"));
        }
        if matches!(scope, DfsStoragePreparationScope::LocalState) {
            // Preparation supplies the physical root, while the original
            // component context remains the registered runtime identity.
            let actual =
                sinomo_core::local::SinomoDataDir::new(&runtime.authority.data_root).dfs_dir();
            if root != actual {
                return Err(error(
                    "local-state preparation changed its actual owner root",
                ));
            }
            return runtime.local_state.prepare(&actual, budget);
        }
        if matches!(scope, DfsStoragePreparationScope::MetadataRouting) {
            let _routing = runtime
                .routing_cache_lock
                .lock()
                .map_err(|_| error("routing cache preparation lock poisoned"))?;
            runtime.authority.validate_routing_cache_root(root)?;
            // A current routing representation cannot certify the native
            // configuration schema consumed before the physical-shard hooks.
            let configuration = runtime.authority.prepare_configuration_records(budget)?;
            if matches!(
                configuration,
                sinomo_dfs::DfsStoragePreparation::Pending { .. }
            ) {
                return Ok(configuration);
            }
            routing_cache::require_current(root)?;
            runtime.configuration_ready.store(true, std::sync::atomic::Ordering::Release);
            return Ok(sinomo_dfs::DfsStoragePreparation::Ready);
        }
        Err(error("scoped metadata and content work must use their owning unit continuation"))
    }
}

/// Bounded current-format DATA checks; no conversion or control-plane write.
/// Core still validates activation/native authority after this representation gate.
pub(super) fn inspect_current_unit(root: &Path, scope: &DfsStoragePreparationScope) -> Result<sinomo_dfs::DfsStoragePreparation> {
    use sinomo_dfs::{DfsMetadataGenerationState, DfsStoragePreparation as State};
    let ready = match scope {
        DfsStoragePreparationScope::Metadata(shard) => {
            sinomo_dfs::inspect_metadata_storage_generation(root).is_ok_and(|header|
                header.identity.shard_id == *shard && matches!(header.state, DfsMetadataGenerationState::Active { .. }))
        }
        DfsStoragePreparationScope::MetadataGeneration { identity } => {
            sinomo_dfs::inspect_metadata_storage_generation(root).is_ok_and(|header|
                header.identity == *identity && matches!(header.state, DfsMetadataGenerationState::Active { .. }))
        }
        DfsStoragePreparationScope::MetadataRouting => routing_cache::current(root)?,
        // A root of another content format is refused; one the store has yet
        // to initialize is not current.
        DfsStoragePreparationScope::Content
        | DfsStoragePreparationScope::ContentVersion { .. }
        | DfsStoragePreparationScope::ContentObject { .. }
        | DfsStoragePreparationScope::ContentBlob { .. }
        | DfsStoragePreparationScope::ContentInventory => {
            content_exposure::admit(root)? == crate::content::ContentRoot::Current
        }
        DfsStoragePreparationScope::LocalState => crate::local_state::current(root)?,
    };
    Ok(if ready { State::Ready } else { State::Pending { processed_records: 0 } })
}

impl MigrationOwner {
    pub(super) fn binding(self: &Arc<Self>) -> sinomo_dfs::DfsStoragePreparationProviderBinding {
        let owner = Arc::clone(self);
        sinomo_dfs::DfsStoragePreparationProviderBinding {
            provider: Arc::new(move |root, scope, _caller_budget| owner.demand(root, scope)),
            readiness: self.work.changed.subscribe(),
        }
    }
    fn demand(&self, root: &Path, scope: &DfsStoragePreparationScope) -> Result<sinomo_dfs::DfsStoragePreparation> {
        use inventory::ObservedState;
        if *self.lifecycle.borrow() || self.lifecycle.has_changed().is_err() {
            return Err(error("migration owner lifecycle is closed"));
        }
        let key = inventory::UnitKey::from_scope(&self.authority.data_root, root, scope)?;
        if content_scope(scope) {
            // Ready admits the store's own initializer or its current root; it
            // does not initialize. A refusal reaches the caller on every demand.
            content_exposure::admit(root)?;
            return Ok(sinomo_dfs::DfsStoragePreparation::Ready);
        }
        if let DfsStoragePreparationScope::Metadata(shard) = scope {
            if superseded_copy::awaits_snapshot(root, shard)? {
                // The shard converted without this member: its old copy is
                // kept aside and the authenticated snapshot repair installs
                // the activated image.
                return Err(MetadataBackendError::Rejected {
                    code: sinomo_dfs::DfsMetadataRejectionCode::ReplicaUnreadable,
                    message: "metadata replica missed its shard's conversion install; authenticated snapshot repair is required".into(),
                });
            }
            if self.work.inventory.read(&key)?.is_none_or(|reference| reference.job.is_none())
                && crate::metadata::original_unit_absent(root, shard)? {
                // Preserve the core's existing authenticated missing-replica
                // bootstrap. Unreadable is not a serving/initialization grant.
                return Err(MetadataBackendError::Rejected {
                    code: sinomo_dfs::DfsMetadataRejectionCode::ReplicaUnreadable,
                    message: "metadata replica has no original local unit; authenticated snapshot bootstrap is required".into(),
                });
            }
        }
        if matches!(scope, DfsStoragePreparationScope::Metadata(_))
            && let Some(ObservedState::Blocked { evidence }) = self.work.scheduler.lock().map_err(error)?.state(&key)?
        {
            // A shard's stopped conversion is refused whatever its copy's
            // header says: this refusal is how the stop reaches DFS.
            return Err(error(format!("migration unit is blocked: {evidence}")));
        }
        if !self.routing_configuration_pending(scope)
            && matches!(inspect_current_unit(root, scope)?, sinomo_dfs::DfsStoragePreparation::Ready) {
            return Ok(sinomo_dfs::DfsStoragePreparation::Ready);
        }
        // Fresh native bootstrap belongs to core. Its original commit changes
        // the bounded header; no conversion is scheduled for that stage.
        if matches!(scope, DfsStoragePreparationScope::Metadata(_))
            && sinomo_dfs::inspect_metadata_storage_generation(root).is_ok_and(|header|
                matches!(header.identity.origin, sinomo_dfs::DfsMetadataGenerationOrigin::NativeGenesis)) {
            return Ok(sinomo_dfs::DfsStoragePreparation::Pending { processed_records: 0 });
        }
        let mut scheduler = self.work.scheduler.lock().map_err(error)?;
        if let Some(ObservedState::Blocked { evidence }) = scheduler.state(&key)? {
            return Err(error(format!("migration unit is blocked: {evidence}")));
        }
        scheduler.enqueue(key, true)?;
        drop(scheduler);
        self.work.wake.notify_one();
        Ok(sinomo_dfs::DfsStoragePreparation::Pending { processed_records: 0 })
    }
    fn routing_configuration_pending(&self, scope: &DfsStoragePreparationScope) -> bool {
        matches!(scope, DfsStoragePreparationScope::MetadataRouting)
            && !self.configuration_ready.load(std::sync::atomic::Ordering::Acquire)
    }
    pub(super) fn attach(self: &Arc<Self>, scope: &mut sinomo_module::ComponentScope) -> Result<()> {
        use std::sync::atomic::Ordering;
        if self.work.attached.swap(true, Ordering::AcqRel) { return Ok(()); }
        let owner = Arc::clone(self);
        let task = self.authority.runtime.spawn(async move { owner.run().await; });
        scope.own_task("dfs-migration-owner", task);
        let weak = Arc::downgrade(self);
        let paths = sinomo_core::network::ClusterPaths::new(self.authority.component_context.data_dir());
        let subscription = sinomo_core::cluster::subscribe_cluster_kv_committed_observations(&paths, move |observation| {
            if let Some(owner) = weak.upgrade() {
                let changed = owner.work.scheduler.lock().is_ok_and(|mut scheduler| scheduler.native_dependencies_changed(observation));
                if changed { owner.work.wake.notify_one(); }
            }
        });
        scope.defer(move || drop(subscription));
        // Units parked on an unreachable node wake on its reachability, not
        // on a timer.
        if let Ok(state) = sinomo_core::cluster::read_cluster_state_without_kv(&paths) {
            // Conversions waiting on another shard's job wake on its events.
            self.listen_for_source_jobs(&state.local_node_id, scope);
            let owner = Arc::clone(self);
            let task = self.authority.runtime.spawn(owner.watch_peer_reachability(paths, state));
            scope.own_task("dfs-migration-peer-reachability", task);
        }
        let owner = Arc::clone(self);
        scope.on_task_drain("dfs-migration-owned-steps", move |deadline| {
            let owner = Arc::clone(&owner);
            async move {
                loop {
                    let changed = owner.work.drained.notified();
                    if owner.work.active.load(Ordering::Acquire) == 0 {
                        owner.metadata.release_checkpointed_sessions().map_err(|failure| failure.to_string())?;
                        return Ok(());
                    }
                    tokio::time::timeout_at(deadline, changed).await.map_err(|_| "migration source/effect owner has not drained".to_owned())?;
                }
            }
        });
        Ok(())
    }
    async fn run(self: Arc<Self>) {
        let mut shutdown = self.lifecycle.clone();
        loop {
            if *shutdown.borrow() || shutdown.has_changed().is_err() { break; }
            if self.work.discovery.lock().map(|discovery| discovery.has_work()).unwrap_or(false) {
                let owner = Arc::clone(&self);
                let held = ActiveStep::new(Arc::clone(&self));
                let discovered = tokio::task::spawn_blocking(move || {
                    let _held = held;
                    owner.discover_step()
                }).await;
                if let Ok(Err(failure)) = discovered {
                    tracing::error!(error=%failure, "migration managed discovery remains incomplete");
                }
            }
            let work = match self.work.scheduler.lock() {
                Ok(mut scheduler) => scheduler.next(),
                Err(_) => break,
            };
            let Some((id, reference)) = work else {
                let job_retry = self.work.scheduler.lock().ok().and_then(|scheduler| scheduler.next_retry());
                let discovery_retry = self.work.discovery.lock().ok().and_then(|discovery| discovery.next_retry());
                let retry = job_retry.into_iter().chain(discovery_retry).min();
                if let Some(at) = retry {
                    // Only already-owned pending jobs get this bounded retry;
                    // no observational query creates a maintenance sweep.
                    tokio::select! { _ = shutdown.changed() => {}, _ = self.work.wake.notified() => {}, _ = tokio::time::sleep_until(at.into()) => {} }
                } else {
                    tokio::select! { _ = shutdown.changed() => {}, _ = self.work.wake.notified() => {} }
                }
                continue;
            };
            let original_reference = reference.clone();
            let owner = Arc::clone(&self);
            let held = ActiveStep::new(Arc::clone(&self));
            // The component owns this blocking step even if the async waiter
            // is cancelled. on_task_drain joins its real lifetime before lease release.
            let result = tokio::task::spawn_blocking(move || {
                let _held = held;
                owner.advance_reference(reference)
            }).await;
            match result {
                Ok(Ok(reference)) => {
                    let again = matches!(reference.state, inventory::ObservedState::Runnable);
                    let key = reference.unit.clone();
                    let mut readiness_changed = false;
                    if let Ok(mut scheduler) = self.work.scheduler.lock() {
                        readiness_changed = scheduler.finish(&id, reference);
                        if again { let _ = scheduler.enqueue(key, false); }
                    }
                    if again || readiness_changed { self.work.notify(); }
                }
                Ok(Err(failure)) => {
                    self.finish_failed_step(&id, original_reference, failure);
                }
                Err(failure) => {
                    self.finish_failed_step(&id, original_reference, error(failure));
                }
            }
        }
    }
    /// Hold this node's peer-reachability subscription only while some unit
    /// watches a node, requeue the watchers of each node that becomes
    /// reachable, and requeue the verdict watchers of each node whose verdict
    /// changes. Nothing here polls: each wake is a verdict change or a new
    /// watch.
    async fn watch_peer_reachability(
        self: Arc<Self>,
        paths: sinomo_core::network::ClusterPaths,
        state: sinomo_core::ClusterBootstrapState,
    ) {
        use sinomo_core::network::PeerPathVerdict;
        let mut shutdown = self.lifecycle.clone();
        let mut subscription: Option<sinomo_core::network::PeerReachabilitySubscription> = None;
        loop {
            if *shutdown.borrow() || shutdown.has_changed().is_err() { break; }
            let Ok(watched) = self.work.scheduler.lock().map(|scheduler| scheduler.watched_nodes()) else { break };
            if watched.is_empty() {
                subscription = None;
            } else if subscription.is_none() {
                let created = sinomo_core::network::subscribe_peer_reachability(&paths, &state);
                // A node that became reachable before this subscription
                // existed is no change to it: deliver the current verdicts once.
                let reachable = created.current().peers.iter()
                    .filter(|(node, peer)| watched.contains(*node) && peer.verdict == PeerPathVerdict::Path)
                    .map(|(node, _)| node.clone()).collect();
                subscription = Some(created);
                self.nodes_became_reachable(&reachable);
                // Verdict watchers registered before the subscription read
                // the verdicts it starts from once.
                self.node_verdicts_changed(&watched);
            }
            let changes = async {
                match subscription.as_mut() {
                    Some(subscription) => subscription.changed().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = shutdown.changed() => {}
                _ = self.work.reachability.notified() => {}
                changes = changes => {
                    let changed = changes.iter().map(|change| change.peer_node_id.clone()).collect();
                    let reachable = changes.into_iter()
                        .filter(|change| change.current.as_ref().is_some_and(|peer| peer.verdict == PeerPathVerdict::Path)
                            && change.previous.as_ref().is_none_or(|peer| peer.verdict != PeerPathVerdict::Path))
                        .map(|change| change.peer_node_id).collect();
                    self.nodes_became_reachable(&reachable);
                    self.node_verdicts_changed(&changed);
                }
            }
        }
    }
    fn nodes_became_reachable(&self, nodes: &BTreeSet<sinomo_core::node::NodeId>) {
        if nodes.is_empty() { return; }
        let changed = self.work.scheduler.lock().is_ok_and(|mut scheduler| scheduler.nodes_became_reachable(nodes));
        if changed { self.work.wake.notify_one(); }
    }
    fn node_verdicts_changed(&self, nodes: &BTreeSet<sinomo_core::node::NodeId>) {
        if nodes.is_empty() { return; }
        let changed = self.work.scheduler.lock().is_ok_and(|mut scheduler| scheduler.node_verdicts_changed(nodes));
        if changed { self.work.wake.notify_one(); }
    }
    fn discover_step(&self) -> Result<()> {
        let mut discovery = self.work.discovery.lock().map_err(error)?;
        let result = (|| -> Result<()> {
            let references = discovery.step(16)?;
            for mut reference in references {
                match self.work.inventory.read(&reference.unit) {
                    Ok(Some(original)) => reference = original,
                    Ok(None) => {},
                    Err(failure) => {
                        reference.state = inventory::ObservedState::Blocked { evidence: failure.to_string().chars().take(2048).collect() };
                        let id = reference.unit.id()?;
                        self.work.scheduler.lock().map_err(error)?.finish(&id, reference);
                        continue;
                    }
                }
                self.work.inventory.record(&reference)?;
                self.work.scheduler.lock().map_err(error)?.recovered(reference)?;
            }
            discovery.commit()
        })();
        if let Err(failure) = result {
            let _ = discovery.restart_uncommitted();
            return Err(failure);
        }
        if discovery.has_work() { self.work.wake.notify_one(); }
        Ok(())
    }
    fn finish_failed_step(&self, id: &str, mut original: inventory::UnitReference, failure: MetadataBackendError) {
        // Do not rewrite a corrupt/uncertain durable reference merely to record
        // the error. Release only the process-local running slot, retaining the
        // original job identity and bytes for actual recovery.
        let retryable = matches!(&failure, MetadataBackendError::StoragePreparationPending { .. })
            || matches!(&failure, MetadataBackendError::Io { source, .. }
                if matches!(source.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted | std::io::ErrorKind::TimedOut));
        let evidence = failure.to_string().chars().take(2048).collect();
        original.state = if retryable { inventory::ObservedState::Waiting { evidence } }
            else { inventory::ObservedState::Blocked { evidence } };
        let mut readiness_changed = false;
        if let Ok(mut scheduler) = self.work.scheduler.lock() {
            readiness_changed = scheduler.finish(id, original);
            if retryable { scheduler.retry_failed(id); }
        }
        if retryable { tracing::debug!(unit=%id, error=%failure, "migration operation awaits retry at its original checkpoint"); }
        else { tracing::error!(unit=%id, error=%failure, "migration step blocked without discarding source ownership"); }
        if readiness_changed { self.work.notify(); }
    }
    fn advance_reference(&self, reference: inventory::UnitReference) -> Result<inventory::UnitReference> {
        use inventory::UnitRole;
        let phase = match &reference.unit.role {
            UnitRole::Metadata { .. } | UnitRole::MetadataGeneration { .. } => "metadata",
            UnitRole::MetadataRouting => "routing",
            UnitRole::ContentRoot => "content-root",
            UnitRole::ContentVersion { .. } | UnitRole::ContentBlob { .. } | UnitRole::ContentObject { .. } => "content-unit",
            UnitRole::ContentInventory => "content-inventory",
            UnitRole::LocalState => "local-state",
            UnitRole::RetainedArtifact => "retained",
        };
        let span = tracing::trace_span!(target: "sinomo.perf", "dfs.migration.step",
            stage = "dfs.migration.step", phase, outcome = tracing::field::Empty);
        let _entered = span.enter();
        let result = self.advance_reference_inner(reference);
        span.record("outcome", if result.is_ok() { "ok" } else { "error" });
        result
    }
    fn advance_reference_inner(&self, mut reference: inventory::UnitReference) -> Result<inventory::UnitReference> {
        use inventory::ObservedState;
        // Demand never overwrites an existing original job reference.
        if let Some(retained) = self.work.inventory.read(&reference.unit)? { reference = retained; }
        self.work.inventory.record(&reference)?;
        let root = self.authority.data_root.join(&reference.unit.relative_root);
        let Some(scope) = reference.unit.scope() else {
            if self.shard_conversion_original_observed(&reference)? {
                reference.state = ObservedState::RetainedOriginal;
                self.work.inventory.record(&reference)?;
                return Ok(reference);
            }
            reference.state = ObservedState::Waiting { evidence: "retained original job requires source codec reconciliation".into() };
            self.work.inventory.record(&reference)?;
            return Ok(reference);
        };
        // A shard's storage record, not its copy's header, says whether the
        // copy is current: the shard's own unit reads the record.
        let current = if self.routing_configuration_pending(&scope)
            || matches!(scope, DfsStoragePreparationScope::Metadata(_)) { Ok(sinomo_dfs::DfsStoragePreparation::Pending { processed_records: 0 }) }
            else { inspect_current_unit(&root, &scope) };
        let result = current.and_then(|current| {
            if current == sinomo_dfs::DfsStoragePreparation::Ready { Ok(current) }
            // The inspection refuses a content root of another format. One
            // the store has yet to initialize is admitted as it stands.
            else if content_scope(&scope) { Ok(sinomo_dfs::DfsStoragePreparation::Ready) }
            else {
                match &scope {
                    #[cfg(test)]
                    DfsStoragePreparationScope::Metadata(shard)
                        if self.held_conversions.lock().map_err(error)?.as_ref()
                            .is_some_and(|held| held.lock().unwrap().contains(&shard.0)) =>
                    {
                        Ok(sinomo_dfs::DfsStoragePreparation::Pending { processed_records: 0 })
                    }
                    DfsStoragePreparationScope::Metadata(shard) => self.advance_metadata_unit(&reference.unit, shard),
                    // Only a per-shard conversion stages a generation on a member.
                    DfsStoragePreparationScope::MetadataGeneration { identity } => match conversion_receiver::conversion_attempt_of(identity) {
                        Some(attempt_id) => self.advance_received_conversion(&reference.unit, identity, attempt_id),
                        None => Err(error("a staged generation names no per-shard conversion attempt")),
                    },
                    _ => self.advance_transform(&root, &scope, sinomo_dfs::DFS_STORAGE_PREPARATION_RECORD_BUDGET),
                }
            }
        });
        reference.state = match result {
            Ok(sinomo_dfs::DfsStoragePreparation::Ready) => ObservedState::VerifiedCurrent,
            Ok(sinomo_dfs::DfsStoragePreparation::Pending { processed_records }) if processed_records > 0 => ObservedState::Runnable,
            Ok(sinomo_dfs::DfsStoragePreparation::Pending { .. }) => ObservedState::Waiting { evidence: "source or native dependency pending at original checkpoint".into() },
            Err(failure) => return Err(failure),
        };
        self.work.inventory.record(&reference)?;
        if matches!(reference.state, ObservedState::VerifiedCurrent)
            && matches!(scope, DfsStoragePreparationScope::Metadata(_) | DfsStoragePreparationScope::MetadataGeneration { .. }) {
            self.record_shard_conversion_original(&root)?;
        }
        Ok(reference)
    }
}
struct ActiveStep(Arc<MigrationOwner>);
impl ActiveStep {
    fn new(owner: Arc<MigrationOwner>) -> Self {
        owner.work.active.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self(owner)
    }
}
impl Drop for ActiveStep {
    fn drop(&mut self) {
        self.0.work.active.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        self.0.work.drained.notify_waiters();
    }
}

pub(super) fn validate_managed_unit(data_root: &Path, root: &Path, scope: &DfsStoragePreparationScope) -> Result<()> {
    inventory::UnitKey::from_scope(data_root, root, scope).map(|_| ())
}
