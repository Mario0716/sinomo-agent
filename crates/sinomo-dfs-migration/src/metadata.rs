//! Owned, resumable capture of a metadata shard's retained copy: the bounded,
//! source-fenced replay its per-shard conversion builds the shard's image from.
pub(crate) mod ack_floor;
pub(crate) mod canonical_generation;
mod legacy_projection;
mod retained_content;
pub(crate) mod scope_mapping;
pub(crate) mod source;
pub(crate) mod source_document;
pub(crate) mod source_ancestry;
mod source_proof;

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sinomo_dfs::{
    DfsFileSystemId, DfsMetadataPrefixProof, DfsMetadataShardConfig, DfsMetadataShardId,
    DfsStoragePreparation, MetadataBackendError,
};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

type Result<T> = std::result::Result<T, MetadataBackendError>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MetadataSourceCut {
    pub source_root: PathBuf,
    pub source_identity: String,
    pub scope_shard: DfsMetadataShardId,
    pub file_system_ids: Vec<DfsFileSystemId>,
    pub source_snapshot_fingerprint: String,
    /// Actual independently reread source SnapshotHeader; never target format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_format_version: Option<u16>,
    pub source_exact_prefix: Option<DfsMetadataPrefixProof>,
    /// Conversion projection digest; distinct from the native image identity.
    pub converted_image_fingerprint: String,
    pub current_image_fingerprint: String,
    pub target_exact_prefix: DfsMetadataPrefixProof,
    pub source_journal_sequence: u64,
    pub source_state_fingerprint: String,
    pub projection_assignments: Vec<DfsMetadataShardConfig>,
    pub staged_root: PathBuf,
    pub pending_operations: Vec<Value>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MetadataCapturedKvEntry {
    pub key: String,
    pub entry: Option<sinomo_core::kv::KvEntry>,
}
/// The native owner under which the converter captures a shard's own copy:
/// the copy's ownership and the current assignments.
pub trait MetadataImportAuthority: Send + Sync {
    fn validate_owned_source(
        &self,
        root: &Path,
        scope: &DfsMetadataShardId,
        fs_ids: &[DfsFileSystemId],
    ) -> Result<()>;
    fn assignments(
        &self,
        file_system_ids: &[DfsFileSystemId],
    ) -> Result<Vec<DfsMetadataShardConfig>>;
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Phase {
    Source,
    JournalTail,
    Build,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Progress {
    source: source::SourceCursor,
    events: sinomo_core::storage::migration::stream::StreamCursor,
    phase: Phase,
    tail_after: u64,
}

/// Immutable source facts captured before target partitioning/materialization.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct CapturedSourceCut {
    source_identity: String,
    source_snapshot_fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_format_version: Option<u16>,
    source_exact_prefix: Option<DfsMetadataPrefixProof>,
    source_journal_sequence: u64,
    source_state_fingerprint: String,
    file_system_ids: Vec<DfsFileSystemId>,
    projection_assignments: Vec<DfsMetadataShardConfig>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
enum ConversionEvent {
    Source {
        record: source::SourceRecord,
        point: source::SourceCursor,
    },
    Tail(Value),
}
struct Session {
    captured_unit: Option<Arc<canonical_generation::CapturedMetadataUnit>>,
    _source_lock: Arc<File>,
    source_root: PathBuf,
    destination_root: PathBuf,
    staged_root: PathBuf,
    inventory: source::SourceInventory,
    progress: Progress,
    replay_cursor: sinomo_core::storage::migration::stream::StreamCursor,
    replayed_events: u64,
    replay_source: source::SourceCursor,
    replay_tail_after: Option<u64>,
    replay_validated: bool,
    projection: legacy_projection::LegacyProjection,
    header: serde_json::Map<String, Value>,
    materialized_through: u64,
    source_head: u64,
    source_prefix: Option<DfsMetadataPrefixProof>,
    journal_sequences: std::collections::BTreeSet<u64>,
    journal_frame_digests: BTreeMap<u64, String>,
    // Only this bounded turn owns these unpublished files. They are synced and
    // installed before a reader or the durable event cursor can consume them.
    pending_journal_evidence: BTreeMap<u64, (PathBuf, File)>,
    journal_evidence_dirty: bool,
}
struct RootSlot {
    shard: DfsMetadataShardId,
    session: Mutex<Option<Session>>,
}
impl RootSlot {
    fn try_lock_session(&self) -> Option<std::sync::MutexGuard<'_, Option<Session>>> {
        match self.session.try_lock() {
            Ok(session) => Some(session),
            Err(std::sync::TryLockError::WouldBlock) => None,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                let mut session = poisoned.into_inner();
                session.take();
                self.session.clear_poison();
                Some(session)
            }
        }
    }
}
/// A component-owned controller; sessions retain the physical source lock,
/// source cut and conversion cursor across Pending and cancellation boundaries.
#[derive(Default)]
pub struct MetadataConverter {
    roots: Mutex<BTreeMap<PathBuf, Arc<RootSlot>>>,
    authority: Option<Arc<dyn MetadataImportAuthority>>,
}
impl MetadataConverter {
    /// Release warm source custody after the sole owner has joined its workers.
    /// Durable event/checkpoint files remain the restart source of truth.
    pub(crate) fn release_checkpointed_sessions(&self) -> Result<()> {
        let mut roots = self.roots.lock().map_err(error)?;
        let slots = roots.values().cloned().collect::<Vec<_>>();
        let mut held = Vec::with_capacity(slots.len());
        for slot in &slots {
            let guard = match slot.session.try_lock() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => return Err(error("source sessions cannot drain while an owner step is still active")),
            };
            held.push(guard);
        }
        let sessions = held.iter_mut().filter_map(|session| session.take()).collect::<Vec<_>>();
        for slot in &slots { slot.session.clear_poison(); }
        roots.clear();
        drop(held);
        drop(roots);
        drop(sessions);
        Ok(())
    }

    fn capture_metadata_unit_progress(&self, destination: &Path, source: &Path,
        shard: &DfsMetadataShardId, budget: usize)
        -> Result<(DfsStoragePreparation, Option<Arc<canonical_generation::CapturedMetadataUnit>>)> {
        if source.join("metadata-generation.sobj").exists()
            && matches!(sinomo_dfs::inspect_metadata_storage_generation(source)?.state,
                sinomo_dfs::DfsMetadataGenerationState::Staged { .. }) {
            return Err(error("a staged current target is not a new original source; resume its existing owner job"));
        }
        let progress = self.prepare_source(destination, source, shard, budget)?;
        let destination = canonical_destination(destination)?;
        let slot = self.roots.lock().map_err(error)?.get(&destination).cloned()
            .ok_or_else(|| error("source capture lost its checkpointed session"))?;
        let Some(session) = slot.try_lock_session() else { return Ok((progress, None)); };
        Ok((progress, session.as_ref().and_then(|session| session.captured_unit.clone())))
    }

    pub fn with_authority(authority: Arc<dyn MetadataImportAuthority>) -> Self {
        Self {
            roots: Mutex::new(BTreeMap::new()),
            authority: Some(authority),
        }
    }

    fn prepare_source(
        &self,
        destination: &Path,
        source: &Path,
        shard: &DfsMetadataShardId,
        budget: usize,
    ) -> Result<DfsStoragePreparation> {
        if budget == 0 {
            return Err(error("metadata conversion budget must be positive"));
        }
        let destination = canonical_destination(destination)?;
        // No filesystem work runs under the shared directory mutex. A stable
        // slot also serializes waiting aliases across errors and final rename.
        let slot = {
            let mut roots = self.roots.lock().unwrap_or_else(|error| error.into_inner());
            Arc::clone(roots.entry(destination.clone()).or_insert_with(|| {
                Arc::new(RootSlot {
                    shard: shard.clone(),
                    session: Mutex::new(None),
                })
            }))
        };
        if slot.shard != *shard {
            return Err(error(
                "one physical metadata destination was requested under different shard identities",
            ));
        }
        // A lifecycle caller can retain admission/cache state needed by the
        // active owner. Yield without waiting, advancing or replacing its slot.
        // The same owner retains physical source custody and the exact cursor.
        let Some(mut session) = slot.try_lock_session() else {
            return Ok(DfsStoragePreparation::Pending {
                processed_records: 0,
            });
        };
        let replayed_events_before = session.as_ref().map(|state| state.replayed_events);
        tracing::trace!(
            target: "sinomo.dfs.perf",
            converter = ?(self as *const Self),
            slot = ?Arc::as_ptr(&slot),
            destination = %destination.display(),
            source = %source.display(),
            shard = %shard.0,
            budget,
            warm_session = session.is_some(),
            replayed_events = ?replayed_events_before,
            durable_events = ?session.as_ref().map(|state| state.progress.events.records),
            phase = ?session.as_ref().map(|state| &state.progress.phase),
            "migration bounded metadata prepare started"
        );
        let result = self.prepare_with_source_inner(&destination, source, shard, budget, &mut session);
        let reset_session = matches!(&result, Ok(DfsStoragePreparation::Ready))
            || (result.is_err() && !matches!(&result, Err(MetadataBackendError::StoragePreparationPending { .. })));
        tracing::trace!(
            target: "sinomo.dfs.perf",
            converter = ?(self as *const Self),
            slot = ?Arc::as_ptr(&slot),
            destination = %destination.display(),
            shard = %shard.0,
            replayed_events_before = ?replayed_events_before,
            replayed_events_after = ?session.as_ref().map(|state| state.replayed_events),
            durable_events = ?session.as_ref().map(|state| state.progress.events.records),
            phase = ?session.as_ref().map(|state| &state.progress.phase),
            replay_validated = ?session.as_ref().map(|state| state.replay_validated),
            outcome = ?result,
            reset_session,
            "migration bounded metadata prepare returned"
        );
        if reset_session {
            // Invalid source state drops the warm view under the same lock.
            // A typed native wait keeps its exact cursor and source custody;
            // the next attempt still verifies the source and native authority.
            session.take();
        }
        drop(session);
        if matches!(&result, Ok(DfsStoragePreparation::Ready))
            && !self.current_generation_ready_before_open(&destination, shard)?
        {
            return Ok(DfsStoragePreparation::Pending { processed_records: 0 });
        }
        result
    }

    fn current_generation_ready_before_open(
        &self,
        destination: &Path,
        shard: &DfsMetadataShardId,
    ) -> Result<bool> {
        // Current admission is generation-bound. Core owns the actual
        // activation witness and checks it again on ordinary open.
        let header = sinomo_dfs::inspect_metadata_storage_generation(destination)?;
        if header.identity.shard_id != *shard {
            return Err(error("current generation belongs to another physical scope"));
        }
        Ok(matches!(header.state, sinomo_dfs::DfsMetadataGenerationState::Active { .. }))
    }

    fn prepare_with_source_inner(
        &self,
        destination: &Path,
        source: &Path,
        shard: &DfsMetadataShardId,
        budget: usize,
        warm_session: &mut Option<Session>,
    ) -> Result<DfsStoragePreparation> {
        if budget == 0 {
            return Err(error("metadata conversion budget must be positive"));
        }
        refuse_format_without_conversion(source)?;
        // Only a requested capture reads a copy, and only a current copy holds
        // rows to read.
        if !shard_conversion_capture_requested(destination, shard)? || !current_root(source)? {
            return Ok(DfsStoragePreparation::Ready);
        }
        let source = source.to_owned();
        let authority = self.authority.as_ref().ok_or_else(|| {
            error("retained metadata conversion requires actual native import authority")
        })?;
        if warm_session.is_none() {
            *warm_session = Some(open_session_at_stage(
                destination,
                &source,
                conversion_stage_base_path(destination, shard)?,
            )?);
        }
        let session = warm_session
            .as_mut()
            .expect("initialized per-root conversion session");
        if session.source_root != source {
            session.inventory.verify(&source)?;
            register_source_fence(&source, &session._source_lock)?;
            session.source_root = source.clone();
        }
        let mut processed = 0;
        // Restart reconstruction is bounded by the same request budget. Warm
        // sessions retain the ordinary current projection in memory.
        while processed < budget && session.replayed_events < session.progress.events.records {
            let mut reader =
                sinomo_core::storage::migration::stream::MigrationStreamReader::resume(
                    &session.staged_root.join("events.slog"),
                    &session.replay_cursor,
                )
                .map_err(error)?;
            if reader.header != event_header(session)? {
                return Err(error(
                    "durable conversion event stream changed its source header",
                ));
            }
            let bytes = reader
                .next_record(64 * 1024 * 1024)
                .map_err(error)?
                .ok_or_else(|| error("durable conversion event stream ended before its cursor"))?;
            let event: ConversionEvent =
                sinomo_core::object::serde_ext::from_bytes(&bytes).map_err(error)?;
            validate_replayed_event(session, &event)?;
            apply_event(session, &event)?;
            session.replay_cursor = reader.cursor().clone();
            session.replayed_events += 1;
            processed += 1;
        }
        checkpoint_journal_evidence(session)?;
        if session.replayed_events < session.progress.events.records {
            return Ok(DfsStoragePreparation::Pending {
                processed_records: processed,
            });
        }
        if !session.replay_validated {
            if !matches!(session.progress.phase, Phase::Source)
                && source::next(&session.source_root, &mut session.replay_source)?.is_some()
            {
                return Err(error("conversion event ledger omits actual source rows"));
            }
            if serde_json::to_value(session.progress.source.point()).map_err(error)?
                != serde_json::to_value(session.replay_source.point()).map_err(error)?
            {
                return Err(error(
                    "saved source cursor does not follow verified actual source events",
                ));
            }
            session.replay_validated = true;
        }
        // One lifecycle turn is one durable event batch. No source cursor is
        // acknowledged until its entire bounded stream prefix is synced below.
        // On error the warm session is discarded; restart replays only the
        // saved checkpoint and truncates this private ledger's unacknowledged tail.
        let mut event_batch = if matches!(session.progress.phase, Phase::Build) {
            None
        } else {
            Some(open_event_batch(session)?)
        };
        while processed < budget {
            match session.progress.phase {
                Phase::Source => {
                    let root = session.source_root.clone();
                    let mut cursor = std::mem::take(&mut session.progress.source);
                    let point = cursor.point();
                    if let Some(record) = source::next(&root, &mut cursor)? {
                        append_event(
                            session,
                            ConversionEvent::Source { record, point },
                            event_batch.as_mut().expect("source phase owns its batch"),
                        )?;
                        session.progress.source = cursor;
                        processed += 1;
                    } else {
                        session.progress.source = cursor;
                        checkpoint_journal_evidence(session)?;
                        session.progress.tail_after = session.materialized_through;
                        session.progress.phase = Phase::JournalTail;
                    }
                }
                Phase::JournalTail => {
                    let next = session
                        .journal_sequences
                        .range((
                            std::ops::Bound::Excluded(session.progress.tail_after),
                            std::ops::Bound::Unbounded,
                        ))
                        .next()
                        .copied();
                    if let Some(sequence) = next {
                        if sequence
                            != session
                                .progress
                                .tail_after
                                .checked_add(1)
                                .ok_or_else(|| error("source journal sequence overflow"))?
                        {
                            return Err(error(
                                "retained source journal has an uncovered sequence gap",
                            ));
                        }
                        let entry = read_verified_journal_evidence(
                            &session.staged_root,
                            sequence,
                            &session.journal_frame_digests,
                        )?;
                        append_event(
                            session,
                            ConversionEvent::Tail(entry),
                            event_batch.as_mut().expect("journal phase owns its batch"),
                        )?;
                        session.progress.tail_after = sequence;
                        processed += 1;
                    } else {
                        if session.source_head > session.progress.tail_after {
                            return Err(error("retained journal head names missing source data"));
                        }
                        session.inventory.verify(&session.source_root)?;
                        session.progress.phase = Phase::Build;
                    }
                }
                Phase::Build => break,
            }
        }
        if let Some(mut writer) = event_batch {
            checkpoint_event_batch(session, &mut writer)?;
        }
        if !matches!(session.progress.phase, Phase::Build) {
            return Ok(DfsStoragePreparation::Pending {
                processed_records: processed,
            });
        }
        if processed == budget {
            return Ok(DfsStoragePreparation::Pending {
                processed_records: processed,
            });
        }
        let ids = session.projection.source_file_system_ids()?;
        authority.validate_owned_source(&session.source_root, shard, &ids)?;
        let retained_cut_path = session.staged_root.join("source-cut.json");
        let captured_path = session.staged_root.join("captured-source-cut.json");
        let assignments = if captured_path.is_file() {
            let captured: CapturedSourceCut = read_json(&captured_path)?;
            captured.projection_assignments
        } else if retained_cut_path.is_file() {
            let retained: MetadataSourceCut = read_json(&retained_cut_path)?;
            if retained.source_identity != session.inventory.fingerprint {
                return Err(error("retained blueprint names another source cut"));
            }
            retained.projection_assignments
        } else {
            authority.assignments(&ids)?
        };
        if !assignments.iter().any(|cfg| cfg.shard_id == shard.0) {
            return Err(error(
                "conversion target is absent from the captured native assignments",
            ));
        }
        let actual_source_format = session
            .header
            .get("format_version")
            .map(|value| {
                let format = value
                    .as_u64()
                    .ok_or_else(|| error("actual source header format is not u64"))?;
                u16::try_from(format).map_err(error)
            })
            .transpose()?;
        let captured = CapturedSourceCut {
            source_identity: session.inventory.fingerprint.clone(),
            source_snapshot_fingerprint: session
                .inventory
                .snapshot_fingerprint()
                .unwrap_or(&session.inventory.fingerprint)
                .to_owned(),
            source_format_version: {
                let recorded = if captured_path.is_file() {
                    read_json::<CapturedSourceCut>(&captured_path)?.source_format_version
                } else if retained_cut_path.is_file() {
                    read_json::<MetadataSourceCut>(&retained_cut_path)?.source_format_version
                } else {
                    actual_source_format
                };
                // Older None remains hash-compatible; a recorded Some must be
                // the exact independently reread actual source header fact.
                if recorded.is_some() && recorded != actual_source_format {
                    return Err(error(
                        "captured source format differs from actual verified header",
                    ));
                }
                recorded
            },
            source_exact_prefix: session.source_prefix.clone(),
            source_journal_sequence: session.source_head.max(session.materialized_through),
            source_state_fingerprint: source_state_fingerprint(&session)?,
            file_system_ids: ids.clone(),
            projection_assignments: assignments.clone(),
        };
        if captured_path.is_file() {
            let retained: CapturedSourceCut = read_json(&captured_path)?;
            if retained != captured {
                return Err(error(
                    "source facts changed before target partition/materialization",
                ));
            }
        } else {
            write_json(&captured_path, &captured)?;
        }
        session.projection.bind_scope(shard.clone())?;
        let stage = session.staged_root.clone();
        let digests = &session.journal_frame_digests;
        session
            .projection
            .resolve_deferred(&|seq| read_verified_journal_document(&stage, seq, digests))?;
        if session.captured_unit.is_none() {
            session.captured_unit = Some(Arc::new(canonical_generation::capture_projected_source(session, &captured, shard)?));
        }
        Ok(DfsStoragePreparation::Pending { processed_records: processed })
    }
}
struct SourceCustody {
    fence: std::sync::Weak<File>,
}
static SOURCE_FENCES: std::sync::OnceLock<Mutex<BTreeMap<PathBuf, SourceCustody>>> =
    std::sync::OnceLock::new();
fn register_source_fence(root: &Path, file: &Arc<File>) -> Result<()> {
    let key = root.canonicalize().map_err(error)?;
    SOURCE_FENCES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(key)
        .and_modify(|custody| custody.fence = Arc::downgrade(file))
        .or_insert_with(|| SourceCustody {
            fence: Arc::downgrade(file),
        });
    Ok(())
}
/// Retain the actual converter writer fence across a self or peer stage RPC.
/// The registry carries only weak custody; it cannot manufacture ownership.
pub(crate) fn retain_source_fence(root: &Path) -> Result<Arc<File>> {
    let key = root.canonicalize().map_err(error)?;
    if let Some(file) = SOURCE_FENCES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .and_then(|custody| custody.fence.upgrade())
    {
        return Ok(file);
    }
    let path = root.join("journal/write.lock");
    fs::create_dir_all(
        path.parent()
            .ok_or_else(|| error("source writer fence has no parent"))?,
    )
    .map_err(error)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(error)?;
    match file.try_lock_exclusive() {
        Ok(()) => {}
        Err(source) if source.kind() == std::io::ErrorKind::WouldBlock => {
            return Err(MetadataBackendError::StoragePreparationPending {
                root: key,
                processed_records: 0,
            });
        }
        Err(source) => return Err(error(source)),
    }
    let file = Arc::new(file);
    register_source_fence(root, &file)?;
    Ok(file)
}
fn error(e: impl std::fmt::Display) -> MetadataBackendError {
    MetadataBackendError::Serde(e.to_string())
}
fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    serde_json::from_slice(&fs::read(path).map_err(|source| MetadataBackendError::Io {
        path: path.to_owned(),
        source,
    })?)
    .map_err(error)
}
fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    write_json_checkpoint(path, value).map(|_| ())
}
fn write_json_checkpoint<T: Serialize>(path: &Path, value: &T) -> Result<String> {
    let bytes = serde_json::to_vec(value).map_err(error)?;
    sinomo_core::storage::durable_file::write_file_atomic(
        path,
        &bytes,
        sinomo_core::storage::durable_file::DurableAtomicFileOptions::new("import", "tmp")
            .sync_all(),
    )
    .map_err(error)?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}
const CURRENT_FORMAT: u16 = sinomo_dfs::METADATA_TABLE_SNAPSHOT_FORMAT_VERSION;
const GENERATION: &str = "metadata-generation.sobj";
const SNAPSHOT: &str = "records/tables/snapshot.sobj";
const TABLE_LOGS: [&str; 2] = [
    "records/tables/materialized.checkpoint.slog",
    "records/tables/materialized.slog",
];

/// What one document of a copy declares about its storage format.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Declared {
    Current,
    /// Another storage format, with its number when the document names one.
    Other(Option<u16>),
}

/// The storage format the head of a document declares. A record is written
/// with the metadata record definitions; a generation envelope and a snapshot
/// header are not. A document of an earlier object format carries its storage
/// format where this one carries the object format, and bytes that are no
/// document name no number.
fn declared_format(head: &[u8], record: bool) -> Declared {
    match sinomo_core::object::document_header(head) {
        Ok(header) if header.content_version != CURRENT_FORMAT => {
            Declared::Other(Some(header.content_version))
        }
        Ok(header) if header.shared == record => Declared::Current,
        Err(sinomo_core::object::Error::UnsupportedFormatVersion(format)) => {
            Declared::Other(Some(format))
        }
        _ => Declared::Other(None),
    }
}

/// The first bytes of the file at `path`, which hold a document's head.
fn file_head(path: &Path) -> Result<Option<Vec<u8>>> {
    use std::io::Read as _;
    let file = match File::open(path) {
        Ok(file) => file,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(MetadataBackendError::Io {
                path: path.to_owned(),
                source,
            });
        }
    };
    let mut head = Vec::new();
    file.take(32).read_to_end(&mut head).map_err(error)?;
    Ok(Some(head))
}

/// What the copy at `root` declares in each place that declares a storage
/// format: its generation envelope, its snapshot and the first record of each
/// table log.
fn declarations(root: &Path) -> Result<Vec<Declared>> {
    let mut declared = Vec::new();
    if let Some(head) = file_head(&root.join(GENERATION))? {
        declared.push(declared_format(&head, false));
    }
    let snapshot = root.join(SNAPSHOT);
    if let Some(head) = file_head(&snapshot)? {
        declared.push(
            if sinomo_core::storage::migration::stream::is_stream(&snapshot).map_err(error)? {
                let header = sinomo_core::storage::migration::stream::read_header(&snapshot)
                    .map_err(error)?;
                declared_format(&header, false)
            } else {
                // Every current snapshot is a framed stream.
                match declared_format(&head, false) {
                    Declared::Current => Declared::Other(None),
                    other => other,
                }
            },
        );
    }
    for relative in TABLE_LOGS {
        let path = root.join(relative);
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => return Err(MetadataBackendError::Io { path, source }),
        };
        let record = sinomo_core::storage::durable_file::read_length_prefixed_record(
            &mut file,
            &path,
            sinomo_core::storage::durable_file::DurableRecordReadOptions::new(
                sinomo_core::storage::durable_file::DurableLengthEndian::Little,
            ),
        );
        if let Ok(Some(record)) = record {
            declared.push(declared_format(&record.bytes, true));
        }
    }
    Ok(declared)
}

/// Refuses a copy that holds data and is not in the current storage format:
/// one whose generation envelope, snapshot or table log declares another
/// format, and one that holds records and declares no format. Such a copy has
/// no conversion and is recreated.
pub(crate) fn refuse_format_without_conversion(root: &Path) -> Result<()> {
    let declared = declarations(root)?;
    let format = match declared
        .iter()
        .find(|declared| **declared != Declared::Current)
    {
        Some(Declared::Other(format)) => *format,
        _ if declared.is_empty() && holds_records(root)? => None,
        _ => return Ok(()),
    };
    Err(error(format!(
        "metadata storage at {} is in {}, which has no conversion to format {CURRENT_FORMAT}; this copy must be recreated",
        root.display(),
        format.map_or_else(
            || "a format it does not declare".to_owned(),
            |format| format!("format {format}"),
        ),
    )))
}
/// The storage format of a current copy at `root`; `None` for a copy that
/// holds no rows. A copy in any other format is refused.
pub(crate) fn original_native_root_format(root: &Path) -> Result<Option<u16>> {
    refuse_format_without_conversion(root)?;
    Ok(current_root(root)?.then_some(CURRENT_FORMAT))
}
pub(crate) fn current_root(root: &Path) -> Result<bool> {
    let snapshot_present = root.join(SNAPSHOT).exists();
    let snapshot_current = snapshot_present && snapshot_declares_current(root)?;
    // A normal new replica can materialize current journal/table frames before
    // its first checkpoint snapshot. Read the actual declaration; health is
    // never inferred from a path.
    let mut current = false;
    let mut legacy = false;
    for relative in TABLE_LOGS {
        let path = root.join(relative);
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => return Err(MetadataBackendError::Io { path, source }),
        };
        let length = file.metadata().map_err(error)?.len();
        let record = sinomo_core::storage::durable_file::read_length_prefixed_record(
            &mut file,
            &path,
            sinomo_core::storage::durable_file::DurableRecordReadOptions::new(
                sinomo_core::storage::durable_file::DurableLengthEndian::Little,
            ),
        )
        .map_err(error)?;
        let Some(record) = record else {
            if length != 0 && !snapshot_current {
                return Err(error("metadata table log declaration is incomplete"));
            }
            continue;
        };
        if declared_format(&record.bytes, true) == Declared::Current {
            current = true;
        } else {
            legacy = true;
        }
    }
    if current && legacy
        || snapshot_present && !snapshot_current && current
        || snapshot_current && legacy
    {
        return Err(error(
            "metadata snapshot/log roles declare different storage generations",
        ));
    }
    if !current && !snapshot_current {
        return Ok(false);
    }
    let first_prefix = sinomo_dfs::read_current_metadata_table_log_prefix(root)?;
    Ok(snapshot_current || first_prefix.is_some())
}
/// Whether the copy's snapshot is a framed stream whose header declares the
/// current storage format.
fn snapshot_declares_current(root: &Path) -> Result<bool> {
    let path = root.join(SNAPSHOT);
    if !path.exists() {
        return Ok(false);
    }
    if !sinomo_core::storage::migration::stream::is_stream(&path).map_err(error)? {
        return Ok(false);
    }
    let bytes = sinomo_core::storage::migration::stream::read_header(&path).map_err(error)?;
    if declared_format(&bytes, false) != Declared::Current {
        return Ok(false);
    }
    let header = source_document::decode_original_document(&bytes)?;
    if header.get("format_version").and_then(Value::as_u64) != Some(u64::from(CURRENT_FORMAT)) {
        return Ok(false);
    }
    let proof: DfsMetadataPrefixProof = serde_json::from_value(
        header
            .get("prefix_proof")
            .cloned()
            .ok_or_else(|| error("current metadata header has no prefix"))?,
    )
    .map_err(error)?;
    source_proof::validate(&proof)?;
    if proof.version != 2
        || header
            .get("materialized_through_sequence")
            .and_then(Value::as_u64)
            != Some(proof.journal_sequence)
        || header
            .get("semantic_state_fingerprint")
            .and_then(Value::as_str)
            .is_none()
    {
        return Err(error("invalid current metadata checkpoint header"));
    }
    // Normal DFS performs the full native framing/table validation at mount.
    Ok(true)
}
#[cfg(test)]
fn open_session(destination: &Path, source: &Path, shard: &DfsMetadataShardId) -> Result<Session> {
    open_session_at_stage(destination, source, conversion_stage_base_path(destination, shard)?)
}
fn open_session_at_stage(
    destination: &Path,
    source: &Path,
    staged_root: PathBuf,
) -> Result<Session> {
    let mut session = open_session_shell(destination, source, staged_root)?;
    let progress_path = session.staged_root.join("progress.json");
    if progress_path.exists() {
        let progress: Progress = read_json(&progress_path)?;
        if progress.source.inventory.as_ref() != Some(&session.inventory) {
            return Err(error("resumed conversion names a different source cut"));
        }
        session.progress = progress;
    }
    save_progress(&session)?;
    Ok(session)
}
/// Fresh fenced context for a source replay.
fn open_session_shell(
    destination: &Path,
    source: &Path,
    staged_root: PathBuf,
) -> Result<Session> {
    let lock = retain_source_fence(source)?;
    refuse_format_without_conversion(source)?;
    let inventory = source::discover(source)?;
    fs::create_dir_all(&staged_root).map_err(error)?;
    let progress = Progress {
        source: source::SourceCursor::new(inventory.clone()),
        events: Default::default(),
        phase: Phase::Source,
        tail_after: 0,
    };
    let replay_source = source::SourceCursor::new(inventory.clone());
    Ok(Session {
        captured_unit: None,
        _source_lock: lock,
        source_root: source.to_owned(),
        destination_root: destination.to_owned(),
        staged_root,
        inventory,
        progress,
        replay_cursor: Default::default(),
        replayed_events: 0,
        replay_source,
        replay_tail_after: None,
        replay_validated: false,
        projection: Default::default(),
        header: Default::default(),
        materialized_through: 0,
        source_head: 0,
        source_prefix: None,
        journal_sequences: Default::default(),
        journal_frame_digests: BTreeMap::new(),
        pending_journal_evidence: BTreeMap::new(),
        journal_evidence_dirty: false,
    })
}
fn unversioned_conversion_stage_base_path(
    destination: &Path,
    shard: &DfsMetadataShardId,
) -> Result<PathBuf> {
    let parent = destination
        .parent()
        .ok_or_else(|| error("metadata destination has no parent"))?;
    let key = blake3::hash(&serde_json::to_vec(&(destination, shard)).map_err(error)?)
        .to_hex()
        .to_string();
    Ok(parent.join(".metadata-conversion").join(key))
}
fn conversion_stage_base_path(destination: &Path, shard: &DfsMetadataShardId) -> Result<PathBuf> {
    let base = unversioned_conversion_stage_base_path(destination, shard)?;
    // Completed source replay/candidate receipts belong to their target schema.
    // Preserve them while a new generation imports the actual live source root.
    Ok(base.join(format!(
        "target-format-{}",
        sinomo_dfs::METADATA_TABLE_SNAPSHOT_FORMAT_VERSION
    )))
}

/// Existing filesystem ancestry supplies one physical slot key even before
/// the destination directory exists. No data directory is created here.
fn canonical_destination(destination: &Path) -> Result<PathBuf> {
    let absolute = if destination.is_absolute() {
        destination.to_owned()
    } else {
        std::env::current_dir().map_err(error)?.join(destination)
    };
    let mut ancestor = absolute;
    let mut missing = Vec::new();
    loop {
        match fs::metadata(&ancestor) {
            Ok(metadata) if metadata.is_dir() => break,
            Ok(_) => return Err(error("metadata destination ancestry is not a directory")),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                if fs::symlink_metadata(&ancestor).is_ok() {
                    return Err(error(
                        "metadata destination contains an unresolved symbolic link",
                    ));
                }
                let name = ancestor
                    .file_name()
                    .ok_or_else(|| {
                        error("metadata destination has no resolvable existing ancestor")
                    })?
                    .to_owned();
                missing.push(name);
                if !ancestor.pop() {
                    return Err(error("metadata destination escapes its existing ancestry"));
                }
            }
            Err(source) => {
                return Err(MetadataBackendError::Io {
                    path: ancestor,
                    source,
                });
            }
        }
    }
    let mut resolved = ancestor.canonicalize().map_err(error)?;
    for name in missing.into_iter().rev() {
        resolved.push(name);
    }
    Ok(resolved)
}
fn save_progress(session: &Session) -> Result<()> {
    write_json(
        &session.staged_root.join("progress.json"),
        &session.progress,
    )
}
fn event_header(session: &Session) -> Result<Vec<u8>> {
    #[derive(Serialize)]
    struct Header<'a> {
        schema_version: u16,
        source_fingerprint: &'a str,
        destination_root: &'a Path,
    }
    sinomo_core::object::serde_ext::to_bytes(
        &Header {
            schema_version: 7,
            source_fingerprint: &session.inventory.fingerprint,
            destination_root: &session.destination_root,
        },
        7,
        sinomo_core::object::LengthMode::U32,
    )
    .map_err(error)
}
fn open_event_batch(
    session: &mut Session,
) -> Result<sinomo_core::storage::migration::stream::MigrationStreamWriter> {
    if session.replayed_events != session.progress.events.records {
        return Err(error(
            "source batch cannot skip retained event reconstruction",
        ));
    }
    let writer = sinomo_core::storage::migration::stream::MigrationStreamWriter::resume(
        &session.staged_root.join("events.slog"),
        &event_header(session)?,
        &session.progress.events,
    )
    .map_err(error)?;
    // A new stream has a real header cursor even when this turn finds no rows.
    session.progress.events = writer.cursor().clone();
    session.replay_cursor = writer.cursor().clone();
    Ok(writer)
}
fn append_event(
    session: &mut Session,
    event: ConversionEvent,
    writer: &mut sinomo_core::storage::migration::stream::MigrationStreamWriter,
) -> Result<()> {
    let bytes =
        sinomo_core::object::serde_ext::to_bytes(&event, 7, sinomo_core::object::LengthMode::U32)
            .map_err(error)?;
    writer.append(&bytes).map_err(error)?;
    apply_event(session, &event)?;
    // This cursor is still private to the owned call. checkpoint_event_batch
    // syncs its exact bytes before save_progress makes it restart-visible.
    session.progress.events = writer.cursor().clone();
    session.replay_cursor = writer.cursor().clone();
    session.replayed_events += 1;
    Ok(())
}
fn checkpoint_event_batch(
    session: &mut Session,
    writer: &mut sinomo_core::storage::migration::stream::MigrationStreamWriter,
) -> Result<()> {
    checkpoint_journal_evidence(session)?;
    let durable = writer.checkpoint().map_err(error)?;
    if durable != session.progress.events {
        return Err(error(
            "event batch differs from its exact source progress cursor",
        ));
    }
    save_progress(session)
}

fn validate_replayed_event(session: &mut Session, event: &ConversionEvent) -> Result<()> {
    match event {
        ConversionEvent::Source { point, record } => {
            if session.replay_tail_after.is_some()
                || serde_json::to_value(point.point()).map_err(error)?
                    != serde_json::to_value(session.replay_source.point()).map_err(error)?
            {
                return Err(error(
                    "staged source event changes actual decoder order or position",
                ));
            }
            let actual = source::next(&session.source_root, &mut session.replay_source)?
                .ok_or_else(|| {
                    error("staged source event extends beyond the actual immutable source")
                })?;
            if serde_json::to_value(&actual).map_err(error)?
                != serde_json::to_value(record).map_err(error)?
            {
                return Err(error(
                    "staged source event differs from independently decoded source bytes",
                ));
            }
        }
        ConversionEvent::Tail(entry) => {
            if session.replay_tail_after.is_none()
                && source::next(&session.source_root, &mut session.replay_source)?.is_some()
            {
                return Err(error(
                    "staged journal replay begins before complete actual source discovery",
                ));
            }
            let after = session
                .replay_tail_after
                .unwrap_or(session.materialized_through);
            let sequence = entry
                .get("sequence")
                .and_then(Value::as_u64)
                .ok_or_else(|| error("staged journal replay has no actual sequence"))?;
            if after.checked_add(1) != Some(sequence)
                || read_verified_journal_evidence(
                    &session.staged_root,
                    sequence,
                    &session.journal_frame_digests,
                )? != *entry
            {
                return Err(error(
                    "staged journal replay changes its exact source frame or contiguous cut",
                ));
            }
            session.replay_tail_after = Some(sequence);
        }
    }
    Ok(())
}
fn evidence_path(stage: &Path, sequence: u64) -> PathBuf {
    stage
        .join("journal-evidence")
        .join(format!("{sequence:020}.sobj"))
}
fn read_verified_journal_evidence(
    stage: &Path,
    sequence: u64,
    digests: &BTreeMap<u64, String>,
) -> Result<Value> {
    read_verified_journal_document(stage, sequence, digests).map(|(entry, _)| entry)
}
pub(crate) fn read_verified_journal_document(
    stage: &Path,
    sequence: u64,
    digests: &BTreeMap<u64, String>,
) -> Result<(Value, source_document::SourceRawDocument)> {
    let bytes = fs::read(evidence_path(stage, sequence)).map_err(error)?;
    if digests
        .get(&sequence)
        .is_none_or(|expected| *expected != blake3::hash(&bytes).to_hex().as_str())
    {
        return Err(error(
            "retained staged journal bytes are not the actual captured source frame",
        ));
    }
    let entry = source_document::decode_original_document(&bytes)?;
    Ok((entry, source_document::SourceRawDocument::row(bytes)))
}
fn store_journal_evidence(session: &mut Session, entry: &Value, bytes: &[u8]) -> Result<()> {
    let sequence = entry
        .get("sequence")
        .and_then(Value::as_u64)
        .ok_or_else(|| error("retained journal frame has no sequence"))?;
    let path = evidence_path(&session.staged_root, sequence);
    if let Some((pending, _)) = session.pending_journal_evidence.get(&sequence) {
        if fs::read(pending).map_err(error)? != bytes {
            return Err(error(
                "retained journal has conflicting exact frames at the same slot",
            ));
        }
    } else if path.exists() {
        if fs::read(&path).map_err(error)? != bytes {
            return Err(error(
                "retained journal has conflicting exact frames at the same slot",
            ));
        }
    } else {
        fs::create_dir_all(
            path.parent()
                .ok_or_else(|| error("journal evidence has no parent"))?,
        )
        .map_err(error)?;
        // Unpublished bytes are not evidence. A cancelled/failed turn can leave
        // this uniquely named private file behind; replay never reads it.
        let pending = path.with_extension(format!("{}.pending", sinomo_core::Id::generate()));
        let mut file = sinomo_core::storage::durable_file::create_private_staged_file(&pending)
            .map_err(error)?;
        sinomo_core::storage::io_trace::write_all(&mut file, bytes).map_err(error)?;
        session
            .pending_journal_evidence
            .insert(sequence, (pending, file));
    }
    session.journal_evidence_dirty = true;
    session.journal_sequences.insert(sequence);
    let digest = blake3::hash(bytes).to_hex().to_string();
    if session
        .journal_frame_digests
        .insert(sequence, digest.clone())
        .is_some_and(|old| old != digest)
    {
        return Err(error("actual source journal forks a retained frame digest"));
    }
    session.source_head = session.source_head.max(sequence);
    Ok(())
}
fn checkpoint_journal_evidence(session: &mut Session) -> Result<()> {
    if !session.journal_evidence_dirty {
        return Ok(());
    }
    let mut files = Vec::with_capacity(session.pending_journal_evidence.len());
    for (sequence, (path, file)) in std::mem::take(&mut session.pending_journal_evidence) {
        let synced = sinomo_core::storage::durable_file::sync_private_staged_file(&path, file)
            .map_err(error)?;
        files.push((synced, evidence_path(&session.staged_root, sequence)));
    }
    if files.is_empty() {
        // A previous interrupted batch can have published synced files before
        // its directory barrier failed. Exact bytes alone do not prove names
        // durable, so replay also synchronizes reused canonical names.
        sinomo_core::storage::durable_file::sync_directory(
            &session.staged_root.join("journal-evidence"),
        )
        .map_err(error)?;
    } else {
        sinomo_core::storage::durable_file::install_synced_private_staged_files(&files)
            .map_err(error)?;
    }
    // The journal-evidence directory itself may have been created by this turn.
    sinomo_core::storage::durable_file::sync_directory(&session.staged_root).map_err(error)?;
    session.journal_evidence_dirty = false;
    Ok(())
}
fn apply_event(session: &mut Session, event: &ConversionEvent) -> Result<()> {
    // Projection of a table batch/tail can consume earlier journal documents.
    // Their canonical names must already identify synced exact source bytes.
    if matches!(
        event,
        ConversionEvent::Tail(_)
            | ConversionEvent::Source {
                record: source::SourceRecord::TableBatch { .. },
                ..
            }
    ) {
        checkpoint_journal_evidence(session)?;
    }
    match event {
        ConversionEvent::Source {
            record: source::SourceRecord::SnapshotHeader(value),
            ..
        } => {
            for (key, value) in value
                .as_object()
                .ok_or_else(|| error("retained snapshot header is not a record"))?
            {
                session.header.insert(key.clone(), value.clone());
            }
            if let Some(sequence) = session
                .header
                .get("materialized_through_sequence")
                .and_then(Value::as_u64)
            {
                session.materialized_through = sequence;
                session.source_head = session.source_head.max(sequence);
            }
            if let Some(value) = session.header.get("prefix_proof").filter(|v| !v.is_null()) {
                let proof = serde_json::from_value::<DfsMetadataPrefixProof>(value.clone())
                    .map_err(error)?;
                source_proof::validate(&proof)?;
                if proof.journal_sequence != session.materialized_through {
                    return Err(error(
                        "retained snapshot proof differs from its materialization cut",
                    ));
                }
                session.source_prefix = Some(proof);
                source_ancestry::store_anchor(
                    &session.staged_root,
                    session.source_prefix.as_ref().expect("captured proof"),
                )?;
            }
        }
        ConversionEvent::Source {
            record:
                source::SourceRecord::SnapshotRow {
                    table,
                    row,
                    raw_document,
                },
            ..
        } => session.projection.push_snapshot_row_from_source(
            table,
            row.clone(),
            &raw_document.context()?,
        )?,
        ConversionEvent::Source {
            record:
                source::SourceRecord::LooseRow {
                    family,
                    row,
                    raw_document,
                },
            ..
        } => {
            let family = match family.as_str() {
                "filesystems" => "file_systems",
                "filesystem-objects" => "file_system_objects",
                "visible-commits" => "visible_commits",
                "namespace-transactions" => "namespace_transactions",
                other => other,
            };
            session.projection.push_snapshot_row_from_source(
                &family.replace('-', "_"),
                row.clone(),
                &raw_document.context()?,
            )?;
        }
        ConversionEvent::Source {
            record: source::SourceRecord::JournalFrame { entry, exact_bytes },
            ..
        } => store_journal_evidence(session, entry, exact_bytes)?,
        ConversionEvent::Source {
            record:
                source::SourceRecord::TableBatch {
                    batch,
                    raw_document,
                },
            ..
        } => {
            let sequence = batch
                .get("sequence")
                .and_then(Value::as_u64)
                .ok_or_else(|| error("retained table batch has no sequence"))?;
            let prefix = batch
                .get("prefix_proof")
                .filter(|v| !v.is_null())
                .map(|value| {
                    serde_json::from_value::<DfsMetadataPrefixProof>(value.clone()).map_err(error)
                })
                .transpose()?;
            if let Some(proof) = &prefix {
                source_proof::validate(proof)?;
                if proof.journal_sequence != sequence {
                    return Err(error("retained table batch proof differs from its cut"));
                }
                source_ancestry::store_anchor(&session.staged_root, proof)?;
            }
            let ops = batch
                .get("ops")
                .and_then(Value::as_array)
                .ok_or_else(|| error("retained table batch has no operation list"))?;
            if sequence > session.materialized_through {
                let stage = session.staged_root.clone();
                let digests = &session.journal_frame_digests;
                let source_context = raw_document.context()?;
                for (index, op) in ops.iter().enumerate() {
                    session.projection.apply_table_op_from_source(
                        op.clone(),
                        &source_context,
                        &format!("/ops/{index}"),
                        &|seq| read_verified_journal_document(&stage, seq, digests),
                    )?;
                }
                session.materialized_through = sequence;
                session.source_head = session.source_head.max(sequence);
                session.source_prefix = prefix;
            }
        }
        ConversionEvent::Source {
            record: source::SourceRecord::Evidence { relative, value },
            ..
        } => {
            let directory = session.staged_root.join("source-evidence");
            fs::create_dir_all(&directory).map_err(error)?;
            let key = blake3::hash(relative.to_string_lossy().as_bytes())
                .to_hex()
                .to_string();
            write_json(&directory.join(format!("{key}.json")), &(relative, value))?;
        }
        ConversionEvent::Tail(entry) => {
            let sequence = entry
                .get("sequence")
                .and_then(Value::as_u64)
                .ok_or_else(|| error("retained tail has no sequence"))?;
            let (recorded_entry, raw_document) = read_verified_journal_document(
                &session.staged_root,
                sequence,
                &session.journal_frame_digests,
            )?;
            if recorded_entry != *entry {
                return Err(error(
                    "retained tail differs from its original verified source document",
                ));
            }
            session
                .projection
                .apply_journal_from_source(recorded_entry, &raw_document.context()?)?;
            if let Some(proof) = session.source_prefix.as_ref() {
                let bytes =
                    fs::read(evidence_path(&session.staged_root, sequence)).map_err(error)?;
                let anchor = source_ancestry::retained_anchor(&session.staged_root, sequence)?;
                let extended = source_proof::extend_as(
                    proof,
                    sequence,
                    &bytes,
                    anchor
                        .as_ref()
                        .map_or(proof.version, |anchor| anchor.version),
                )?;
                if anchor.as_ref().is_some_and(|anchor| anchor != &extended) {
                    return Err(error("retained source tail forks its actual prefix anchor"));
                }
                session.source_prefix = Some(extended);
            }
            session.source_head = session.source_head.max(sequence);
        }
    }
    Ok(())
}

fn source_state_fingerprint(session: &Session) -> Result<String> {
    if let Some(prefix) = &session.source_prefix {
        return Ok(prefix.digest.clone());
    }
    if let Some(fingerprint) = session
        .header
        .get("semantic_state_fingerprint")
        .and_then(Value::as_str)
    {
        return Ok(fingerprint.to_owned());
    }
    // Old proof-less sources bind the complete captured image; this remains
    // converter evidence until real native joint activation certifies it.
    Ok(session.inventory.fingerprint.clone())
}
/// Independently decoded immutable source DATA; it grants no authority.
/// An expected identity is checked before verifying the same inventory, exactly
/// as in ordinary source validation. Inspection never creates a source grant.
pub(crate) fn read_retained_source_identity(
    actual_root: &Path,
    expected: Option<(&str, &str)>,
) -> Result<(String, String)> {
    let inventory = source::discover(actual_root)?;
    let snapshot = inventory
        .snapshot_fingerprint()
        .unwrap_or(&inventory.fingerprint);
    if expected.is_some_and(|(identity, expected_snapshot)| {
        inventory.fingerprint != identity || snapshot != expected_snapshot
    }) {
        return Err(error(
            "actual retained source differs from its immutable captured identity",
        ));
    }
    inventory.verify(actual_root)?;
    Ok((inventory.fingerprint.clone(), snapshot.to_owned()))
}
pub(crate) fn validate_retained_source_identity(
    actual_root: &Path,
    expected_source_identity: &str,
    expected_snapshot_fingerprint: &str,
) -> Result<()> {
    read_retained_source_identity(
        actual_root,
        Some((expected_source_identity, expected_snapshot_fingerprint)),
    )
    .map(|_| ())
}

#[cfg(test)]
mod recovery_session_tests {
    use super::*;

    #[test]
    fn source_batch_restarts_from_only_its_acknowledged_checkpoint() {
        use sinomo_core::object::{LengthMode, serde_ext};
        use sinomo_core::storage::migration::stream::{MigrationStreamReader, MigrationStreamWriter};
        let dir = sinomo_testdir::TestDir::new("metadata-event-batch-checkpoint");
        let source = dir.join("source");
        let path = source.join("records/tables/snapshot.sobj");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // A source-format DATA fixture only; this test neither certifies an
        // image nor grants native authority or readiness.
        let header = serde_ext::to_bytes(
            &serde_json::json!({"format_version": CURRENT_FORMAT}),
            CURRENT_FORMAT,
            LengthMode::U32,
        )
        .unwrap();
        drop(MigrationStreamWriter::resume(&path, &header, &Default::default()).unwrap());
        let original = fs::read(&path).unwrap();
        let destination = dir.join("destination");
        let shard = DfsMetadataShardId::new("root");
        let mut session = open_session(&destination, &source, &shard).unwrap();
        let progress_path = session.staged_root.join("progress.json");
        let before = fs::read(&progress_path).unwrap();
        let mut cursor = session.progress.source.clone();
        let point = cursor.point();
        let record = source::next(&source, &mut cursor).unwrap().unwrap();
        let event = ConversionEvent::Source { point, record };
        let bytes = serde_ext::to_bytes(&event, 7, LengthMode::U32).unwrap();
        let mut writer = open_event_batch(&mut session).unwrap();
        append_event(&mut session, event, &mut writer).unwrap();
        session.progress.source = cursor;
        writer.checkpoint().unwrap(); // Crash after event sync, before cursor publication.
        assert_eq!(fs::read(&progress_path).unwrap(), before);
        drop(writer);
        drop(session);

        let mut resumed = open_session(&destination, &source, &shard).unwrap();
        assert_eq!(resumed.progress.events.records, 0);
        let mut writer = open_event_batch(&mut resumed).unwrap();
        assert_eq!(writer.cursor().records, 0);
        let mut cursor = resumed.progress.source.clone();
        let point = cursor.point();
        let record = source::next(&source, &mut cursor).unwrap().unwrap();
        let event = ConversionEvent::Source { point, record };
        assert_eq!(
            serde_ext::to_bytes(&event, 7, LengthMode::U32).unwrap(),
            bytes
        );
        append_event(&mut resumed, event, &mut writer).unwrap();
        resumed.progress.source = cursor;
        checkpoint_event_batch(&mut resumed, &mut writer).unwrap();
        let expected = resumed.progress.events.clone();
        let ledger = resumed.staged_root.join("events.slog");
        drop(writer);
        drop(resumed);
        let recovered = open_session(&destination, &source, &shard).unwrap();
        assert_eq!(recovered.progress.events, expected);
        let mut reader = MigrationStreamReader::open(&ledger).unwrap();
        assert_eq!(reader.next_record(64 * 1024 * 1024).unwrap(), Some(bytes));
        assert_eq!(reader.cursor(), &expected);
        // This is an open conversion ledger, not a finished snapshot stream.
        // Its saved cursor is the boundary; EOF must not fabricate a finish seal.
        assert!(matches!(reader.next_record(64 * 1024 * 1024),
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof));
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(!destination.join("metadata-import-v7.json").exists());
    }

    #[test]
    fn empty_source_batch_acknowledges_only_its_exact_header_cursor() {
        let dir = sinomo_testdir::TestDir::new("metadata-empty-event-batch");
        let source = dir.join("source");
        fs::create_dir(&source).unwrap();
        let destination = dir.join("destination");
        let shard = DfsMetadataShardId::new("root");
        let mut session = open_session(&destination, &source, &shard).unwrap();
        let mut writer = open_event_batch(&mut session).unwrap();
        let expected = writer.cursor().clone();
        assert_eq!(expected.records, 0);
        assert!(expected.offset > 0 && !expected.digest.is_empty());
        checkpoint_event_batch(&mut session, &mut writer).unwrap();
        drop(writer);
        drop(session);
        let mut recovered = open_session(&destination, &source, &shard).unwrap();
        assert_eq!(recovered.progress.events, expected);
        assert_eq!(
            open_event_batch(&mut recovered).unwrap().cursor(),
            &expected
        );
        assert!(
            !destination.exists(),
            "a header checkpoint is not publication"
        );
    }

    #[test]
    fn journal_evidence_batch_restart_preserves_exact_bytes_and_checkpoint_order() {
        let dir = sinomo_testdir::TestDir::new("metadata-journal-evidence-batch");
        let source = dir.join("source");
        fs::create_dir(&source).unwrap();
        let destination = dir.join("destination");
        let shard = DfsMetadataShardId::new("root");
        let mut session = open_session(&destination, &source, &shard).unwrap();
        let progress = session.staged_root.join("progress.json");
        let before = fs::read(&progress).unwrap();
        // Storage-only exact-byte inputs; these neither represent a native
        // authority proof nor pass the source decoder or certify an image.
        let row = serde_json::json!({"sequence":1});
        store_journal_evidence(&mut session, &row, b"first exact frame").unwrap();
        let abandoned = session.pending_journal_evidence[&1].0.clone();
        let canonical = evidence_path(&session.staged_root, 1);
        assert!(!canonical.exists());
        assert!(store_journal_evidence(&mut session, &row, b"conflicting frame").is_err());
        assert_eq!(fs::read(&abandoned).unwrap(), b"first exact frame");
        assert_eq!(fs::read(&progress).unwrap(), before);
        drop(session); // Cancellation before file sync/publication.

        let mut resumed = open_session(&destination, &source, &shard).unwrap();
        assert!(resumed.pending_journal_evidence.is_empty());
        store_journal_evidence(&mut resumed, &row, b"first exact frame").unwrap();
        assert_ne!(resumed.pending_journal_evidence[&1].0, abandoned);
        checkpoint_journal_evidence(&mut resumed).unwrap();
        assert!(resumed.pending_journal_evidence.is_empty());
        assert!(!resumed.journal_evidence_dirty);
        assert_eq!(fs::read(&canonical).unwrap(), b"first exact frame");
        assert_eq!(fs::read(&progress).unwrap(), before);
        drop(resumed); // Crash after evidence publication, before event checkpoint.

        let mut resumed = open_session(&destination, &source, &shard).unwrap();
        assert_eq!(resumed.progress.events.records, 0);
        store_journal_evidence(&mut resumed, &row, b"first exact frame").unwrap();
        assert!(resumed.pending_journal_evidence.is_empty());
        assert!(
            resumed.journal_evidence_dirty,
            "replay must sync reused names too"
        );
        checkpoint_journal_evidence(&mut resumed).unwrap();
        assert!(store_journal_evidence(&mut resumed, &row, b"conflicting frame").is_err());
        assert_eq!(fs::read(&canonical).unwrap(), b"first exact frame");
        assert_eq!(fs::read(&abandoned).unwrap(), b"first exact frame");
        assert_eq!(fs::read(&progress).unwrap(), before);
        assert!(!destination.exists());
    }

    /// The three places of a copy that declare a storage format, each holding
    /// `document`.
    fn declaring_copies(dir: &Path, document: &[u8]) -> [PathBuf; 3] {
        use sinomo_core::storage::migration::stream::MigrationStreamWriter;
        let envelope = dir.join("envelope");
        fs::create_dir_all(&envelope).unwrap();
        fs::write(envelope.join(GENERATION), document).unwrap();
        let snapshot = dir.join("snapshot");
        let path = snapshot.join(SNAPSHOT);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        drop(MigrationStreamWriter::resume(&path, document, &Default::default()).unwrap());
        let log = dir.join("log");
        let path = log.join(TABLE_LOGS[1]);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut record = u32::try_from(document.len())
            .unwrap()
            .to_le_bytes()
            .to_vec();
        record.extend_from_slice(document);
        fs::write(&path, record).unwrap();
        [envelope, snapshot, log]
    }

    #[test]
    fn a_copy_in_a_format_before_the_current_one_is_refused_wherever_it_declares_it() {
        use sinomo_core::object::{LengthMode, serde_ext};
        let dir = sinomo_testdir::TestDir::new("metadata-format-without-conversion");
        for format in [CURRENT_FORMAT - 1, CURRENT_FORMAT - 2, 3] {
            let document = serde_ext::to_bytes(
                &serde_json::json!({"format_version": format}),
                format,
                LengthMode::U32,
            )
            .unwrap();
            for root in declaring_copies(&dir.join(format!("format-{format}")), &document) {
                for refused in [
                    refuse_format_without_conversion(&root),
                    original_native_root_format(&root).map(drop),
                ] {
                    let refused = refused.unwrap_err().to_string();
                    assert!(
                        refused.contains(&format!("format {format},"))
                            && refused.contains(&format!("to format {CURRENT_FORMAT}"))
                            && refused.contains("recreated"),
                        "{}: {refused}",
                        root.display()
                    );
                }
                assert!(!current_root(&root).unwrap_or(false));
            }
        }
    }

    #[test]
    fn a_document_of_an_earlier_object_format_is_refused_with_the_format_it_names() {
        // An earlier object format wrote the storage format after the magic.
        let mut document = b"SOBJ".to_vec();
        document.extend_from_slice(&12u16.to_le_bytes());
        document.extend_from_slice(&[4, 0, 64, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let dir = sinomo_testdir::TestDir::new("metadata-earlier-object-format");
        for root in declaring_copies(dir.path(), &document) {
            let refused = refuse_format_without_conversion(&root)
                .unwrap_err()
                .to_string();
            assert!(
                refused.contains("format 12,") && refused.contains("recreated"),
                "{}: {refused}",
                root.display()
            );
        }
        // Bytes that are no document where one is expected name no format.
        for root in declaring_copies(&dir.join("unreadable"), b"not a document at all") {
            let refused = refuse_format_without_conversion(&root)
                .unwrap_err()
                .to_string();
            assert!(
                refused.contains("a format it does not declare") && refused.contains("recreated"),
                "{}: {refused}",
                root.display()
            );
        }
    }

    #[test]
    fn records_without_a_declared_format_are_refused_and_an_empty_copy_is_not() {
        let dir = sinomo_testdir::TestDir::new("metadata-undeclared-format");
        let absent = dir.join("absent");
        refuse_format_without_conversion(&absent).unwrap();
        assert_eq!(original_native_root_format(&absent).unwrap(), None);
        // What an opener writes before the copy holds any record is no data.
        let opened = dir.join("opened");
        fs::create_dir_all(opened.join("journal/segments")).unwrap();
        fs::create_dir_all(opened.join("records/local-materialization")).unwrap();
        fs::write(opened.join("journal/write.lock"), b"").unwrap();
        fs::write(opened.join(JOURNAL_HEAD), b"head").unwrap();
        fs::write(opened.join(MATERIALIZATION_CURSOR), b"cursor").unwrap();
        refuse_format_without_conversion(&opened).unwrap();
        assert_eq!(original_native_root_format(&opened).unwrap(), None);
        // Loose rows and journal frames of a layout that declares nothing.
        for relative in ["records/objects/row.sobj", "journal/segments/00000000000000000001.slog"] {
            let root = dir.join(relative.replace('/', "-"));
            let path = root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"retained rows").unwrap();
            let refused = refuse_format_without_conversion(&root)
                .unwrap_err()
                .to_string();
            assert!(
                refused.contains("a format it does not declare") && refused.contains("recreated"),
                "{relative}: {refused}"
            );
            assert_eq!(fs::read(&path).unwrap(), b"retained rows");
        }
    }

    #[test]
    fn a_current_copy_is_current_and_is_not_refused() {
        let (mut native, nodes) = sinomo_dfs::test_support::DfsTestRuntime::start_cluster(
            "metadata-current-copy-declaration", 1,
        ).unwrap();
        let current = sinomo_dfs::local_dfs_metadata_shard_path(
            native.data_dir(&nodes[0]), &DfsMetadataShardId::new("root"),
        );
        native.stop_node(&nodes[0]).unwrap();
        refuse_format_without_conversion(&current).unwrap();
        assert!(current_root(&current).unwrap());
        assert_eq!(original_native_root_format(&current).unwrap(), Some(CURRENT_FORMAT));
        assert!(declarations(&current).unwrap().contains(&Declared::Current));
        native.close().unwrap();
    }

    #[test]
    fn actual_source_writer_lock_contention_is_typed_pending_without_capture() {
        let root = sinomo_testdir::TestDir::new("metadata-actual-source-writer-busy");
        let source = root.path().join("source");
        fs::create_dir_all(source.join("journal")).unwrap();
        let lock_path = source.join("journal/write.lock");
        let actual_writer = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        actual_writer.lock_exclusive().unwrap();
        // Model the unpublished file role of the normal atomic head producer.
        // Its contents carry no source or readiness authority.
        let unpublished = source.join(format!("journal/.head.sobj.tmp-{}-0", std::process::id()));
        fs::write(&unpublished, b"unpublished current head").unwrap();
        let result = retain_source_fence(&source);
        assert!(matches!(result,
            Err(MetadataBackendError::StoragePreparationPending { root: pending_root, processed_records: 0 })
            if pending_root == source.canonicalize().unwrap()));
        drop(actual_writer);
        let captured = retain_source_fence(&source).unwrap();
        let competitor = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        assert_eq!(
            competitor.try_lock_exclusive().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(captured);
        competitor.try_lock_exclusive().unwrap();
        drop(competitor);
        // An unlocked stale temporary name is still original DATA.
        assert!(original_source_present(&source).unwrap());
        assert_eq!(fs::read(&unpublished).unwrap(), b"unpublished current head");
    }

    #[test]
    fn source_writer_open_error_is_not_reported_as_pending() {
        let root = sinomo_testdir::TestDir::new("metadata-source-writer-nonlock-error");
        let source = root.path().join("source");
        fs::create_dir_all(source.join("journal/write.lock")).unwrap();
        let result = retain_source_fence(&source);
        assert!(
            matches!(result, Err(MetadataBackendError::Serde(_))),
            "an actual open error stays an error, never a lock/recovery retry grant"
        );
    }

    #[test]
    fn busy_preparation_session_returns_pending_without_waiting_or_releasing_custody() {
        let root = sinomo_testdir::TestDir::new("metadata-conversion-busy-session");
        let source = root.path().join("source");
        fs::create_dir_all(&source).unwrap();
        let destination = canonical_destination(&root.path().join("destination")).unwrap();
        let shard = DfsMetadataShardId::new("current");
        let slot = Arc::new(RootSlot {
            shard: shard.clone(),
            session: Mutex::new(Some(open_session(&destination, &source, &shard).unwrap())),
        });
        let converter = Arc::new(MetadataConverter::default());
        converter
            .roots
            .lock()
            .unwrap()
            .insert(destination.clone(), Arc::clone(&slot));
        let custody = slot.session.lock().unwrap();
        let source_handle = Arc::as_ptr(&custody.as_ref().unwrap()._source_lock);
        let cursor = serde_json::to_value(&custody.as_ref().unwrap().progress).unwrap();
        let checkpoint_path = custody.as_ref().unwrap().staged_root.join("progress.json");
        let checkpoint = fs::read(&checkpoint_path).unwrap();
        let competing = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(source.join("journal/write.lock"))
            .unwrap();
        assert!(competing.try_lock_exclusive().is_err());
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let queued = Arc::clone(&converter);
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            result_tx
                .send(queued.prepare_source(&destination, &source, &shard, 256))
                .unwrap();
        });
        started_rx.recv().unwrap();
        let result = result_rx.recv_timeout(std::time::Duration::from_secs(1));
        assert!(
            custody.is_some(),
            "contention cannot discard the active source cursor"
        );
        assert!(
            competing.try_lock_exclusive().is_err(),
            "source custody must remain held"
        );
        // Drain the worker even on the old blocking implementation before asserting.
        drop(custody);
        worker.join().unwrap();
        assert!(
            matches!(
                result,
                Ok(Ok(DfsStoragePreparation::Pending {
                    processed_records: 0
                }))
            ),
            "a competing owner must receive honest no-progress Pending, not wait: {result:?}"
        );
        let retained = slot.session.lock().unwrap();
        let retained = retained
            .as_ref()
            .expect("the original owned session is retained");
        assert_eq!(Arc::as_ptr(&retained._source_lock), source_handle);
        assert_eq!(serde_json::to_value(&retained.progress).unwrap(), cursor);
        assert_eq!(fs::read(&checkpoint_path).unwrap(), checkpoint);
        assert!(competing.try_lock_exclusive().is_err());
    }

    #[test]
    fn poisoned_projection_is_discarded_before_releasing_source_custody() {
        let root = sinomo_testdir::TestDir::new("metadata-conversion-poisoned-session");
        let source = root.path().join("source");
        fs::create_dir_all(&source).unwrap();
        let destination = root.path().join("destination");
        let shard = DfsMetadataShardId::new("current");
        let slot = Arc::new(RootSlot {
            shard: shard.clone(),
            session: Mutex::new(Some(open_session(&destination, &source, &shard).unwrap())),
        });
        let queued = Arc::clone(&slot);
        assert!(
            std::thread::spawn(move || {
                let mut state = queued.try_lock_session().unwrap();
                state.as_mut().unwrap().replayed_events = 11;
                panic!("unwind after partial scratch projection");
            })
            .join()
            .is_err()
        );
        let lock_path = source.join("journal/write.lock");
        let competing = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        assert!(
            competing.try_lock_exclusive().is_err(),
            "source custody must survive until the poisoned state is discarded"
        );
        let state = slot.try_lock_session().unwrap();
        assert!(
            state.is_none(),
            "a queued caller must not receive the partial projection"
        );
        assert!(!slot.session.is_poisoned());
        competing.try_lock_exclusive().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_directory_aliases_share_one_stable_slot() {
        let root = sinomo_testdir::TestDir::new("metadata-conversion-alias-slot");
        let (native, nodes) = sinomo_dfs::test_support::DfsTestRuntime::start_cluster(
            "metadata-conversion-current-alias-slot", 1,
        ).unwrap();
        let shard = DfsMetadataShardId::new("root");
        let destination = sinomo_dfs::local_dfs_metadata_shard_path(
            native.data_dir(&nodes[0]), &shard,
        );
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(destination.parent().unwrap(), &alias).unwrap();
        let aliased = alias.join("root");
        let physical = canonical_destination(&destination).unwrap();
        assert_eq!(physical, canonical_destination(&aliased).unwrap());
        let converter = Arc::new(MetadataConverter::default());
        // Actual native genesis needs no conversion. Preparation establishes
        // the slot without fabricating source data or a Ready callback.
        assert_eq!(
            converter.prepare_source(&destination, &destination, &shard, 1).unwrap(),
            DfsStoragePreparation::Ready
        );
        let slot = Arc::clone(converter.roots.lock().unwrap().get(&physical).unwrap());
        let owner = slot.session.lock().unwrap();
        let queued = Arc::clone(&converter);
        let queued_alias = aliased.clone();
        let queued_shard = shard.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            tx.send(queued.prepare_source(&queued_alias, &queued_alias, &queued_shard, 1))
                .unwrap();
        });
        let waiting = rx.recv_timeout(std::time::Duration::from_secs(1));
        // Always drain the old blocking implementation before failing a test.
        drop(owner);
        worker.join().unwrap();
        assert!(
            matches!(
                waiting,
                Ok(Ok(DfsStoragePreparation::Pending {
                    processed_records: 0
                }))
            ),
            "an alias must yield without claiming progress while the owner is active: {waiting:?}"
        );
        for path in [&aliased, &destination] {
            assert_eq!(
                converter.prepare_source(path, path, &shard, 1).unwrap(),
                DfsStoragePreparation::Ready,
                "the same bounded lifecycle must finish after the owner releases its turn"
            );
            let slots = converter.roots.lock().unwrap();
            assert_eq!(slots.len(), 1);
            assert!(Arc::ptr_eq(slots.get(&physical).unwrap(), &slot));
        }
        assert!(slot.session.lock().unwrap().is_none());
        drop(slot);
        drop(converter);
        native.close().unwrap();
    }
}

#[cfg(test)]
mod native_source_fenced_inspection_tests {
    use super::*;

    #[test]
    fn current_prefix_ancestry_reads_actual_frames_while_its_source_writer_is_retained() {
        use sinomo_dfs::test_support::DfsTestRuntime;
        let name = "native-source-fenced-prefix-inspection";
        let node = DfsTestRuntime::ordered_node_ids(name, 1).remove(0);
        let mut native = DfsTestRuntime::new(name, node.clone()).unwrap();
        native.start_nodes().unwrap();
        let mut client = native.client(&node).unwrap();
        let shard = DfsMetadataShardId::new("services");
        let root = native.data_dir(&node).dfs_dir().join("metadata/services");
        let physical_prefix = || {
            let current = sinomo_dfs::LocalSobjMetadataBackend::open_for_inspection(
                shard.clone(),
                root.clone(),
            )
            .unwrap();
            sinomo_dfs::DfsMetadataBackend::metadata_prefix_proof(&current, &shard)
                .unwrap()
                .unwrap()
        };
        client
            .posix_write_file(
                "/services/source-fenced-inspection",
                b"first",
                sinomo_dfs::DfsWriteOptions::replicated_eventual(vec![node.clone()]),
            )
            .unwrap();
        let anchor = physical_prefix();
        client
            .posix_write_file(
                "/services/source-fenced-inspection",
                b"second",
                sinomo_dfs::DfsWriteOptions::replicated_eventual(vec![node.clone()]),
            )
            .unwrap();
        let current = physical_prefix();
        assert!(current.journal_sequence > anchor.journal_sequence);
        // SAME converter primitive, actual file and Main-generated frame chain.
        // The inspection must not try to acquire this OS writer a second time.
        let fence = retain_source_fence(&root).unwrap();
        assert_eq!(
            sinomo_dfs::inspect_metadata_prefix_descendant(&root, &shard, &anchor).unwrap(),
            Some(current.clone()),
        );
        let mut fork = anchor.clone();
        fork.digest = format!(
            "dfs-metadata-prefix-v2:blake3:{}",
            blake3::hash(b"foreign anchor").to_hex()
        );
        assert!(
            sinomo_dfs::inspect_metadata_prefix_descendant(&root, &shard, &fork)
                .unwrap()
                .is_none()
        );
        assert!(
            !matches!(
                sinomo_dfs::inspect_metadata_prefix_descendant(
                    &root,
                    &DfsMetadataShardId::new("foreign-shard"),
                    &anchor,
                ),
                Ok(Some(_))
            ),
            "a foreign shard cannot establish current ancestry"
        );
        let segments = root.join("journal/segments");
        let segment = std::fs::read_dir(&segments)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().and_then(|ext| ext.to_str()) == Some("slog"))
            .expect("actual normal journal segment");
        let hidden = segment.with_extension("source-test-held");
        std::fs::rename(&segment, &hidden).unwrap();
        let missing = sinomo_dfs::inspect_metadata_prefix_descendant(&root, &shard, &anchor);
        std::fs::rename(&hidden, &segment).unwrap();
        assert!(
            !matches!(missing, Ok(Some(_))),
            "missing actual suffix bytes cannot prove ancestry"
        );
        assert_eq!(
            sinomo_dfs::inspect_metadata_prefix_descendant(&root, &shard, &anchor).unwrap(),
            Some(current),
        );
        drop(fence);
        drop(client);
        native.close().unwrap();
    }
}

/// Write an immutable conversion checkpoint once; a later write must carry
/// the same bytes.
pub(crate) fn write_immutable_checkpoint(path: &Path, value: &impl Serialize) -> Result<()> {
    if path.exists() {
        if fs::read(path).map_err(error)? != serde_json::to_vec(value).map_err(error)? {
            return Err(error("immutable conversion checkpoint changed"));
        }
        return Ok(());
    }
    write_json_checkpoint(path, value).map(|_| ())
}

/// Intent naming a shard whose own copy its per-shard conversion captures.
const SHARD_CONVERSION_CAPTURE: &str = "shard-conversion-capture.json";

impl MetadataConverter {
    /// Capture `shard`'s local copy at `destination` for its per-shard
    /// conversion, on the node that converts the shard. The same converter
    /// session replays the copy under its writer fence and keeps the fence
    /// while the session is warm; the capture intent makes a current-format
    /// copy a source. A copy in another storage format is refused.
    pub(crate) fn capture_shard_conversion_source(
        &self, destination: &Path, shard: &DfsMetadataShardId, file_system_id: &DfsFileSystemId, budget: usize,
    ) -> Result<(DfsStoragePreparation, Option<Arc<canonical_generation::CapturedMetadataUnit>>)> {
        let authority = self.authority.as_ref().ok_or_else(|| error("shard conversion requires its actual import owner"))?;
        let destination = canonical_destination(destination)?;
        authority.validate_owned_source(&destination, shard, std::slice::from_ref(file_system_id))?;
        let stage = conversion_stage_base_path(&destination, shard)?;
        fs::create_dir_all(&stage).map_err(error)?;
        let captured = stage.join("captured-unit.json");
        if captured.exists() {
            let original: canonical_generation::CapturedMetadataUnit = read_json(&captured)?;
            original.validate()?;
        }
        write_immutable_checkpoint(&stage.join(SHARD_CONVERSION_CAPTURE), file_system_id)?;
        self.capture_metadata_unit_progress(&destination, &destination, shard, budget)
    }

    /// End the capture of `destination` once its shard's storage is Active:
    /// drop the warm session with its source fence and remove the capture
    /// intent, so the activated image is never read as a new source. The
    /// captured evidence stays in the conversion stage.
    pub(crate) fn finish_shard_conversion_capture(&self, destination: &Path, shard: &DfsMetadataShardId) -> Result<()> {
        let destination = canonical_destination(destination)?;
        let slot = self.roots.lock().map_err(error)?.get(&destination).cloned();
        if let Some(slot) = slot {
            let mut session = slot.try_lock_session().ok_or_else(|| MetadataBackendError::StoragePreparationPending {
                root: destination.clone(), processed_records: 0,
            })?;
            session.take();
        }
        sinomo_core::storage::durable_file::remove_file_if_exists_and_sync_parent(
            &conversion_stage_base_path(&destination, shard)?.join(SHARD_CONVERSION_CAPTURE),
        ).map(|_| ()).map_err(error)
    }
}

/// Whether a per-shard conversion's capture intent names `destination`.
fn shard_conversion_capture_requested(destination: &Path, shard: &DfsMetadataShardId) -> Result<bool> {
    Ok(conversion_stage_base_path(destination, shard)?.join(SHARD_CONVERSION_CAPTURE).is_file())
}

/// Where the converter records its capture of the local copy at
/// `destination`: the session stage's `captured-unit.json`. The file is
/// written once, when the bounded source replay completes, and is not
/// rewritten afterwards.
pub(crate) fn shard_capture_path(destination: &Path, shard: &DfsMetadataShardId) -> Result<PathBuf> {
    let destination = canonical_destination(destination)?;
    Ok(conversion_stage_base_path(&destination, shard)?.join("captured-unit.json"))
}

#[cfg(test)]
mod count_native_frame_tests {
    use super::*;
    #[test]
    fn count_replay_rejects_changed_captured_native_frame_without_touching_original() {
        let directory = sinomo_testdir::TestDir::new("count-native-frame-provenance");
        let source_root = directory.join("source");
        let stage = directory.join("stage");
        let shard = DfsMetadataShardId::new("root");
        let writer = sinomo_dfs::DfsMetadataCandidateWriter::open_generation(
            &source_root,
            sinomo_dfs::DfsMetadataGenerationIdentity {
                file_system_id: sinomo_dfs::sifs_file_system_id(),
                shard_id: shard.clone(),
                generation: "original-native-frame".into(),
                origin: sinomo_dfs::DfsMetadataGenerationOrigin::StorageTransition {
                    transition_id: "original-frame-data".into(),
                },
            },
        ).unwrap();
        let prefix = source_proof::conversion_base(0, "original-frame", "empty-current-data");
        writer.write(Default::default(), prefix.clone()).unwrap();
        let payload = sinomo_dfs::DfsPreparedOperationPayload::for_metadata_effects(
            sinomo_dfs::DfsPreparedOperationScope { file_system_id: sinomo_dfs::sifs_file_system_id(),
                shard_id: shard, owner_epoch: 1, operation_id: "original-native-frame".into() },
            Vec::new(), Vec::new(), vec![sinomo_dfs::DfsPreparedMetadataEffect::PutFileSystem {
                file_system: sinomo_dfs::DfsFileSystem::sifs(sinomo_core::node::NodeId::from_legacy_named("original-frame-owner").unwrap()),
            }], time::OffsetDateTime::UNIX_EPOCH,
        ).unwrap();
        let (record, prefix) = writer.prepare(payload, &prefix).unwrap();
        writer.commit(record, &prefix, time::OffsetDateTime::UNIX_EPOCH).unwrap();
        drop(writer);
        let inventory = source::discover(&source_root).unwrap();
        let mut cursor = source::SourceCursor::new(inventory.clone());
        let mut frames = 0;
        while let Some(record) = source::next(&source_root, &mut cursor).unwrap() {
            let source::SourceRecord::JournalFrame { entry, exact_bytes } = record else { continue; };
            let sequence = entry["sequence"].as_u64().unwrap();
            let path = evidence_path(&stage, sequence);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, &exact_bytes).unwrap();
            let digests = BTreeMap::from([(sequence, blake3::hash(&exact_bytes).to_hex().to_string())]);
            assert_eq!(read_verified_journal_document(&stage, sequence, &digests).unwrap().0, entry);
            let mut changed = exact_bytes.clone();
            let last = changed.len() - 1; changed[last] ^= 1;
            fs::write(&path, changed).unwrap();
            assert!(read_verified_journal_document(&stage, sequence, &digests).is_err());
            inventory.verify(&source_root).unwrap();
            frames += 1;
        }
        assert_eq!(frames, 2, "real Prepare and Commit raw frames must both be checked");
    }
}

/// Bounded, read-only presence classification for the owner dispatcher. It
/// neither takes a source fence nor hashes/replays DATA. False means the known
/// metadata trees are empty; an exhausted probe is conservatively retained DATA.
pub(crate) fn original_source_present(root: &Path) -> Result<bool> {
    source_files_present(root, true)
}
/// Whether the shard's copy at `destination` holds data or a generation of
/// its own, so that its per-shard conversion has a copy to read.
pub(crate) fn shard_copy_present(destination: &Path) -> Result<bool> {
    Ok(original_source_present(destination)?
        || sinomo_dfs::inspect_metadata_storage_generation(destination).is_ok())
}
/// [`original_source_present`] without the journal head and the
/// materialization cursor, which an opener writes before the copy holds any
/// record.
fn holds_records(root: &Path) -> Result<bool> {
    source_files_present(root, false)
}
fn source_files_present(root: &Path, bookkeeping: bool) -> Result<bool> {
    for name in ["metadata-import-v7.json", "metadata-candidate-v7.json"] {
        match fs::symlink_metadata(root.join(name)) {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
            Err(source) => return Err(MetadataBackendError::Io { path: root.join(name), source }),
        }
    }
    let mut pending = vec![(root.join("records"), 0usize), (root.join("journal"), 0usize)];
    let mut budget = 64usize;
    while let Some((directory, depth)) = pending.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => return Err(MetadataBackendError::Io { path: directory, source }),
        };
        for entry in entries {
            if budget == 0 { return Ok(true); }
            budget -= 1;
            let entry = entry.map_err(error)?;
            let path = entry.path();
            let kind = entry.file_type().map_err(error)?;
            if kind.is_dir() {
                if depth >= 4 { return Ok(true); }
                pending.push((path, depth + 1));
            } else if entry.file_name() != "write.lock"
                && (bookkeeping
                    || (path != root.join(JOURNAL_HEAD) && path != root.join(MATERIALIZATION_CURSOR)))
            {
                // Even malformed or zero-length persisted records are retained
                // evidence, not permission to invent a fresh native generation.
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// True only for an empty physical unit with no original scope checkpoint.
/// This is not Ready or birth authority: the caller may report ReplicaUnreadable
/// so the core's existing authenticated snapshot repair can own the missing copy.
pub(crate) fn original_unit_absent(root: &Path, shard: &DfsMetadataShardId) -> Result<bool> {
    let canonical = canonical_destination(root)?;
    let root = canonical.as_path();
    fn present(path: &Path) -> Result<bool> {
        match fs::symlink_metadata(path) {
            Ok(_) => Ok(true),
            Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(source) => Err(MetadataBackendError::Io { path: path.to_owned(), source }),
        }
    }
    if present(&root.join(GENERATION))?
        || present(&unversioned_conversion_stage_base_path(root, shard)?)? {
        return Ok(false);
    }
    let mut has_bookkeeping = false;
    let mut directories = vec![(root.to_owned(), 0usize)];
    let mut remaining = 64usize;
    while let Some((directory, depth)) = directories.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => return Err(MetadataBackendError::Io { path: directory, source }),
        };
        for entry in entries {
            if remaining == 0 { return Ok(false); }
            remaining -= 1;
            let entry = entry.map_err(error)?;
            let path = entry.path();
            let kind = entry.file_type().map_err(error)?;
            if kind.is_dir() {
                if directory == root && !matches!(entry.file_name().to_str(), Some("records" | "journal")) {
                    return Ok(false);
                }
                if depth >= 5 { return Ok(false); }
                directories.push((path, depth + 1));
            } else if kind.is_file() && (path == root.join(MATERIALIZATION_CURSOR)
                || path == root.join(JOURNAL_HEAD)) {
                has_bookkeeping = true;
            } else if path != root.join("journal/write.lock") || !kind.is_file()
                || entry.metadata().map_err(error)?.len() != 0 {
                return Ok(false);
            }
        }
    }
    if has_bookkeeping {
        // An opener can write an empty head hint or a zero cursor before the
        // copy receives its image. A foreign, advanced or unreadable one
        // stays with the copy's owner.
        return Ok(root.file_name().and_then(|name| name.to_str()) == Some(shard.0.as_str())
            && matches!(only_empty_bookkeeping(root, shard), Ok(true))
            && !present(&root.join(GENERATION))?);
    }
    Ok(true)
}
const JOURNAL_HEAD: &str = "journal/head.sobj";
const MATERIALIZATION_CURSOR: &str = "records/local-materialization/cursor.sobj";

/// Whether the journal head and the materialization cursor of the copy at
/// `root`, where present, record that nothing was written: a head whose next
/// sequence is 1 and a cursor of `shard` at sequence 0. The copy's writer
/// fence is held while they are read.
fn only_empty_bookkeeping(root: &Path, shard: &DfsMetadataShardId) -> Result<bool> {
    let _source_fence = retain_source_fence(root)?;
    let read = |relative: &str| -> Result<Option<Value>> {
        match fs::read(root.join(relative)) {
            Ok(bytes) => source_document::decode_original_document(&bytes).map(Some),
            Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(cause) => Err(error(cause)),
        }
    };
    let head = read(JOURNAL_HEAD)?.is_none_or(|head| {
        head.as_object().is_some_and(|fields| {
            fields.len() == 1 && fields.get("next_sequence").and_then(Value::as_u64) == Some(1)
        })
    });
    let cursor = read(MATERIALIZATION_CURSOR)?.is_none_or(|cursor| {
        cursor.as_object().is_some_and(|fields| {
            fields.len() == 2
                && fields.get("last_sequence").and_then(Value::as_u64) == Some(0)
                && fields.get("shard_id").and_then(Value::as_str) == Some(shard.0.as_str())
        })
    });
    Ok(head && cursor)
}

#[cfg(test)]
mod original_unit_absence_tests {
    use super::*;
    #[test]
    fn missing_replica_is_distinct_from_retained_or_ambiguous_source() {
        let directory = sinomo_testdir::TestDir::new("original-metadata-unit-absence");
        let root = directory.join("metadata/users");
        let shard = DfsMetadataShardId::new("users");
        assert!(original_unit_absent(&root, &shard).unwrap());
        fs::create_dir_all(root.join("journal/segments")).unwrap();
        fs::write(root.join("journal/write.lock"), b"").unwrap();
        assert!(original_unit_absent(&root, &shard).unwrap());
        let cursor = root.join("records/local-materialization/cursor.sobj");
        fs::create_dir_all(cursor.parent().unwrap()).unwrap();
        for (name, sequence, absent) in [("users", 0, true), ("other", 0, false), ("users", 1, false)] {
            let bytes = sinomo_core::object::serde_ext::to_bytes(
                &serde_json::json!({"shard_id": name, "last_sequence": sequence}),
                1, sinomo_core::object::LengthMode::U32,
            ).unwrap();
            fs::write(&cursor, &bytes).unwrap();
            assert_eq!(original_unit_absent(&root, &shard).unwrap(), absent);
            assert_eq!(fs::read(&cursor).unwrap(), bytes);
        }
        fs::write(&cursor, b"unreadable").unwrap();
        assert!(!original_unit_absent(&root, &shard).unwrap());
        fs::remove_file(&cursor).unwrap();
        let head = root.join("journal/head.sobj");
        for (next_sequence, absent) in [(1, true), (2, false)] {
            let bytes = sinomo_core::object::serde_ext::to_bytes(
                &serde_json::json!({"next_sequence": next_sequence}), 1, sinomo_core::object::LengthMode::U32,
            ).unwrap();
            fs::write(&head, &bytes).unwrap();
            assert_eq!(original_unit_absent(&root, &shard).unwrap(), absent);
            assert_eq!(fs::read(&head).unwrap(), bytes);
        }
        fs::remove_file(&head).unwrap();
        fs::write(root.join("journal/write.lock"), b"unknown retained bytes").unwrap();
        assert!(!original_unit_absent(&root, &shard).unwrap());
        fs::write(root.join("journal/write.lock"), b"").unwrap();
        fs::write(root.join("journal/segments/retained.sobj"), b"unreadable original").unwrap();
        assert!(!original_unit_absent(&root, &shard).unwrap());
        fs::remove_file(root.join("journal/segments/retained.sobj")).unwrap();
        fs::write(root.join("metadata-generation.sobj"), b"invalid current identity").unwrap();
        assert!(!original_unit_absent(&root, &shard).unwrap());
        fs::remove_file(root.join("metadata-generation.sobj")).unwrap();
        let stage = unversioned_conversion_stage_base_path(&root, &shard).unwrap();
        fs::create_dir_all(&stage).unwrap();
        assert!(!original_unit_absent(&root, &shard).unwrap());
        fs::remove_dir(&stage).unwrap();
        assert!(original_unit_absent(&root, &shard).unwrap());
    }
}
