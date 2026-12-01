//! Admission of the node-local DFS records: pins, maintenance cursors and
//! mounted mutation state. A root is current once it carries the marker of
//! the current format. Any other root, with no marker or with the marker of
//! the format before, receives that marker when no record below it was
//! written before the current format, which includes a root that holds no
//! record yet. A record written before the current format has no conversion
//! and is refused. Each record's own reader validates its content.
use sinomo_core::object::{Error as DocumentError, document_header};
use sinomo_core::storage::durable_file::{DurableAtomicFileOptions, write_file_atomic};
use sinomo_dfs::{DfsStoragePreparation, MetadataBackendError};
use std::fs;
use std::io::Read;
use std::path::Path;

type Result<T> = std::result::Result<T, MetadataBackendError>;
const MARKER: &str = "local-state-converted-v8";
/// The marker's content below a root of the current format.
const MARKER_BYTES: &[u8] = b"dfs-local-state-v9\n";
/// The marker's content below a root of the format before the current one.
const EARLIER_MARKER_BYTES: &[u8] = b"dfs-local-state-converted-v8\n";
/// The directories of node-local records below the DFS root, and whether a
/// `.json` file below them is a record written before the current format.
const RECORD_DIRECTORIES: [(&str, bool); 4] = [
    ("pins", false),
    ("anti-entropy-cursors", true),
    ("metadata-replication-cursors", true),
    ("mounted-mutation-outbox", false),
];
/// More bytes than the head of a document: its magic, metadata and length.
const DOCUMENT_HEAD_BYTES: u64 = 32;
fn error(value: impl std::fmt::Display) -> MetadataBackendError {
    MetadataBackendError::Serde(format!("local DFS storage: {value}"))
}
/// Whether `root` is absent or carries the marker of the current format. A
/// root with no marker, or with the marker of the format before, is not
/// current. A marker of any other content is an error.
pub(crate) fn current(root: &Path) -> Result<bool> {
    if !root.exists() { return Ok(true); }
    let marker = root.join(MARKER);
    if !marker.exists() { return Ok(false); }
    let bytes = bounded_read(&marker)?;
    if bytes == MARKER_BYTES { return Ok(true); }
    if bytes == EARLIER_MARKER_BYTES { return Ok(false); }
    Err(error(format!("marker {} is malformed", marker.display())))
}
#[derive(Default)]
pub(crate) struct LocalStateConverter;
impl LocalStateConverter {
    /// Ready once `root` is current. Any other root receives the marker of
    /// the current format, in place of the marker of the format before when
    /// it carries one, when no record below it was written before the current
    /// format. That check reads the head of every record once and is not
    /// divided by `_budget`.
    pub(crate) fn prepare(&self, root: &Path, _budget: usize) -> Result<DfsStoragePreparation> {
        if current(root)? {
            return Ok(DfsStoragePreparation::Ready);
        }
        for (name, json_is_earlier) in RECORD_DIRECTORIES {
            let directory = root.join(name);
            match fs::symlink_metadata(&directory) {
                Ok(metadata) if metadata.is_dir() => {
                    require_current_records(root, &directory, json_is_earlier)?;
                }
                Ok(_) => {
                    return Err(error(format!(
                        "{} is not a directory",
                        directory.display()
                    )));
                }
                Err(failed) if failed.kind() == std::io::ErrorKind::NotFound => {}
                Err(failed) => return Err(error(failed)),
            }
        }
        write_file_atomic(
            &root.join(MARKER),
            MARKER_BYTES,
            DurableAtomicFileOptions::new(MARKER, "tmp").sync_all(),
        )
        .map_err(error)?;
        Ok(DfsStoragePreparation::Ready)
    }
}
fn bounded_read(path: &Path) -> Result<Vec<u8>> {
    if fs::metadata(path).map_err(error)?.len() > 16 * 1024 * 1024 {
        return Err(error(format!("{} exceeds 16 MiB", path.display())));
    }
    fs::read(path).map_err(error)
}
/// Refuses `directory` when a file below it is a record written before the
/// current format: a `.sobj` file that is an earlier document or, where
/// `json_is_earlier`, a `.json` file. Lock files and the other files a node
/// keeps beside its records are no records, and neither is an entry removed
/// while its directory is read. An entry that is neither a file nor a
/// directory cannot be examined and is refused.
fn require_current_records(root: &Path, directory: &Path, json_is_earlier: bool) -> Result<()> {
    let mut pending = vec![directory.to_owned()];
    while let Some(next) = pending.pop() {
        let entries = match fs::read_dir(&next) {
            Ok(entries) => entries,
            Err(failed) if failed.kind() == std::io::ErrorKind::NotFound => continue,
            Err(failed) => return Err(error(failed)),
        };
        for entry in entries {
            let entry = entry.map_err(error)?;
            let path = entry.path();
            let kind = entry.file_type().map_err(error)?;
            if kind.is_dir() {
                pending.push(path);
                continue;
            }
            if !kind.is_file() {
                return Err(error(format!(
                    "{} is neither a file nor a directory",
                    path.display()
                )));
            }
            let earlier = match path.extension().and_then(|extension| extension.to_str()) {
                Some("sobj") => earlier_document(&path)?,
                Some("json") => json_is_earlier,
                _ => false,
            };
            if earlier {
                return Err(error(format!(
                    "{} holds {}, which was written before the current format; earlier formats have no conversion, so this node's local state must be recreated",
                    root.display(),
                    path.strip_prefix(root).unwrap_or(&path).display()
                )));
            }
        }
    }
    Ok(())
}
/// Whether the file at `path` is a document written before the current
/// format: its first bytes carry another magic or format version than a
/// document of the current format does. A file removed since its directory
/// was read is no document.
fn earlier_document(path: &Path) -> Result<bool> {
    let mut head = Vec::new();
    match fs::File::open(path) {
        Ok(file) => file
            .take(DOCUMENT_HEAD_BYTES)
            .read_to_end(&mut head)
            .map_err(error)?,
        Err(failed) if failed.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(failed) => return Err(error(failed)),
    };
    Ok(matches!(
        document_header(&head),
        Err(DocumentError::InvalidMagic | DocumentError::UnsupportedFormatVersion(_))
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sinomo_core::object::{LengthMode, serde_ext};
    use sinomo_dfs::{DfsAntiEntropyCursorRecord, DfsPinMode, DfsPinRecord, LocalDfsPinStore};
    use time::OffsetDateTime;

    /// The first bytes of a document of format version 1.
    const EARLIER_DOCUMENT: &[u8] = b"SOBJ\x01\x00\x04\x00\x10\x00\x00\x00\x00\x00\x00\x00";

    fn prepare(root: &Path) -> Result<DfsStoragePreparation> {
        LocalStateConverter.prepare(root, sinomo_dfs::DFS_STORAGE_PREPARATION_RECORD_BUDGET)
    }

    #[test]
    fn a_root_that_holds_no_record_receives_its_marker() {
        let dir = sinomo_testdir::TestDir::new("local-state-no-record");
        let root = dir.path().join("dfs");
        assert_eq!(prepare(&root).unwrap(), DfsStoragePreparation::Ready);
        assert!(!root.exists(), "an absent root stays absent");
        // What a node creates below its root before its first record.
        let outbox = root.join("mounted-mutation-outbox");
        fs::create_dir_all(outbox.join("sessions")).unwrap();
        fs::create_dir_all(outbox.join("operations")).unwrap();
        fs::write(outbox.join("outbox.lock"), b"").unwrap();
        assert!(!current(&root).unwrap());
        assert_eq!(prepare(&root).unwrap(), DfsStoragePreparation::Ready);
        assert_eq!(fs::read(root.join(MARKER)).unwrap(), MARKER_BYTES);
        assert!(current(&root).unwrap());
        assert_eq!(prepare(&root).unwrap(), DfsStoragePreparation::Ready);
    }

    #[test]
    fn records_of_the_current_format_are_admitted_without_a_marker() {
        let dir = sinomo_testdir::TestDir::new("local-state-current-records");
        let root = dir.path().join("dfs");
        let file_system_id = sinomo_dfs::sifs_file_system_id();
        let pin = DfsPinRecord {
            file_system_id: file_system_id.clone(),
            path: "/users/pinned".into(),
            object_id: None,
            pinned_by_node_id: sinomo_core::node::NodeId::generate(),
            mode: DfsPinMode::Content,
            created_at: OffsetDateTime::UNIX_EPOCH,
        };
        LocalDfsPinStore::new(root.join("pins"))
            .put_pin(&pin)
            .unwrap();
        let cursor = root.join("anti-entropy-cursors").join("sifs.sobj");
        fs::create_dir_all(cursor.parent().unwrap()).unwrap();
        fs::write(
            &cursor,
            serde_ext::to_bytes(
                &DfsAntiEntropyCursorRecord {
                    file_system_id,
                    next_cursor: None,
                },
                1,
                LengthMode::U32,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(prepare(&root).unwrap(), DfsStoragePreparation::Ready);
        assert!(current(&root).unwrap());
        assert_eq!(
            LocalDfsPinStore::new(root.join("pins"))
                .list_pins(None)
                .unwrap(),
            vec![pin]
        );
    }

    #[test]
    fn a_record_written_before_the_current_format_is_refused() {
        for (directory, name, bytes) in [
            ("pins", "earlier-pin.sobj", EARLIER_DOCUMENT),
            (
                "mounted-mutation-outbox/operations/operation",
                "state.sobj",
                EARLIER_DOCUMENT,
            ),
            ("anti-entropy-cursors", "earlier-cursor.json", b"{}".as_slice()),
            (
                "metadata-replication-cursors/peer",
                "root.json",
                b"{}".as_slice(),
            ),
        ] {
            let dir = sinomo_testdir::TestDir::new("local-state-earlier-record");
            let root = dir.path().join("dfs");
            let record = root.join(directory).join(name);
            fs::create_dir_all(record.parent().unwrap()).unwrap();
            fs::write(&record, bytes).unwrap();
            let refusal = prepare(&root).unwrap_err().to_string();
            assert!(
                refusal.contains(name) && refusal.contains("written before the current format"),
                "{refusal}"
            );
            assert!(!root.join(MARKER).exists());
            assert!(!current(&root).unwrap());
            assert_eq!(fs::read(&record).unwrap(), bytes);
        }
    }

    fn earlier_pin(root: &Path) -> std::path::PathBuf {
        let record = root.join("pins").join("earlier-pin.sobj");
        fs::create_dir_all(record.parent().unwrap()).unwrap();
        fs::write(&record, EARLIER_DOCUMENT).unwrap();
        record
    }

    #[test]
    fn a_marker_of_the_format_before_is_replaced_when_the_root_holds_no_record() {
        let dir = sinomo_testdir::TestDir::new("local-state-earlier-marker");
        let root = dir.path().join("dfs");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(MARKER), EARLIER_MARKER_BYTES).unwrap();
        assert!(!current(&root).unwrap());
        assert_eq!(prepare(&root).unwrap(), DfsStoragePreparation::Ready);
        assert_eq!(fs::read(root.join(MARKER)).unwrap(), MARKER_BYTES);
        assert!(current(&root).unwrap());
    }

    #[test]
    fn a_marker_of_the_format_before_does_not_admit_an_earlier_record() {
        let dir = sinomo_testdir::TestDir::new("local-state-earlier-marker-record");
        let root = dir.path().join("dfs");
        let record = earlier_pin(&root);
        fs::write(root.join(MARKER), EARLIER_MARKER_BYTES).unwrap();
        let refusal = prepare(&root).unwrap_err().to_string();
        assert!(
            refusal.contains("earlier-pin.sobj")
                && refusal.contains("written before the current format"),
            "{refusal}"
        );
        assert_eq!(fs::read(root.join(MARKER)).unwrap(), EARLIER_MARKER_BYTES);
        assert!(!current(&root).unwrap());
        assert_eq!(fs::read(&record).unwrap(), EARLIER_DOCUMENT);
    }

    #[test]
    fn a_current_marker_is_ready_without_examining_records() {
        let dir = sinomo_testdir::TestDir::new("local-state-current-marker");
        let root = dir.path().join("dfs");
        // A record the examination refuses shows that none takes place.
        let record = earlier_pin(&root);
        fs::write(root.join(MARKER), MARKER_BYTES).unwrap();
        assert!(current(&root).unwrap());
        assert_eq!(prepare(&root).unwrap(), DfsStoragePreparation::Ready);
        assert_eq!(fs::read(root.join(MARKER)).unwrap(), MARKER_BYTES);
        assert_eq!(fs::read(&record).unwrap(), EARLIER_DOCUMENT);
    }

    #[test]
    fn a_marker_of_any_other_content_is_an_error() {
        let dir = sinomo_testdir::TestDir::new("local-state-malformed-marker");
        let root = dir.path().join("dfs");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(MARKER), b"dfs-local-state\n").unwrap();
        assert!(current(&root).is_err());
        assert!(prepare(&root).is_err());
        assert_eq!(fs::read(root.join(MARKER)).unwrap(), b"dfs-local-state\n");
    }
}
