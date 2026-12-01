//! Admission of a content root to the current content store. The store has one
//! format: a root that holds anything else is refused, and nothing here reads
//! or converts another layout.
use serde::Deserialize;
use sinomo_core::object::serde_ext;
use sinomo_core::storage::durable_file;
use sinomo_dfs::{ContentStoreError, LocalContentStore, MetadataBackendError};
use std::fs;
use std::path::Path;

type Result<T> = std::result::Result<T, MetadataBackendError>;
const MARKER: &str = "content-reservations/00/batch-format-v1.sobj";
const MARKER_LIMIT: u64 = 64 * 1024;

/// A content root the current store may open.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ContentRoot {
    /// No root, or a directory without entries: the store initializes it.
    Virgin,
    /// The store's own initialization of this root is in progress.
    Initializing,
    /// A complete store of the current format.
    Current,
}

/// What a root's format marker declares.
enum Marker {
    Absent,
    /// Not a document this version decodes, or one that names no format.
    Unreadable,
    Format(u64),
}

fn error(detail: impl std::fmt::Display) -> MetadataBackendError {
    MetadataBackendError::Serde(format!("content storage: {detail}"))
}
fn io(path: &Path, source: std::io::Error) -> MetadataBackendError {
    MetadataBackendError::Io {
        path: path.to_owned(),
        source,
    }
}
/// The refusal of a root that holds anything other than the current format.
pub(crate) fn refused(root: &Path, state: impl std::fmt::Display) -> MetadataBackendError {
    MetadataBackendError::Serde(format!(
        "content storage at {} {state}, which has no conversion to format {}; this store must be recreated",
        root.display(),
        LocalContentStore::FORMAT_VERSION,
    ))
}
fn marker(root: &Path) -> Result<Marker> {
    #[derive(Deserialize)]
    struct Declared {
        format_version: u64,
    }
    let path = root.join(MARKER);
    match fs::metadata(&path) {
        Err(failure) if failure.kind() == std::io::ErrorKind::NotFound => return Ok(Marker::Absent),
        Err(failure) => return Err(io(&path, failure)),
        Ok(_) => {}
    }
    let bytes = durable_file::read_object_file_bytes(&path, MARKER_LIMIT).map_err(error)?;
    Ok(match serde_ext::from_bytes::<Declared>(&bytes) {
        Ok(declared) => Marker::Format(declared.format_version),
        Err(_) => Marker::Unreadable,
    })
}
/// Whether the store's own initialization intent names this root. An intent
/// this version cannot decode is not one of its initializations.
fn initializing(root: &Path) -> Result<bool> {
    match LocalContentStore::has_current_initialization(root) {
        Ok(pending) => Ok(pending),
        Err(ContentStoreError::Serde(_)) => Ok(false),
        Err(failure) => Err(error(failure)),
    }
}
/// The state in which the store may open `root`, or the refusal of a root that
/// holds data in any other state. Absence is observed, never inferred from an
/// inaccessible path. A marker of the current format over a layout that does
/// not validate is an error.
pub(crate) fn admit(root: &Path) -> Result<ContentRoot> {
    match fs::symlink_metadata(root) {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => return Err(error("managed content root is not a physical directory")),
        Err(failure) if failure.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ContentRoot::Virgin);
        }
        Err(failure) => return Err(io(root, failure)),
    }
    // An initialization writes its marker before the layout the marker names,
    // so its intent is recognized before the marker is read.
    if initializing(root)? {
        return Ok(ContentRoot::Initializing);
    }
    match marker(root)? {
        Marker::Format(version) if version == u64::from(LocalContentStore::FORMAT_VERSION) => {
            LocalContentStore::open_for_inspection(root)
                .validate_current_layout()
                .map_err(error)?;
            Ok(ContentRoot::Current)
        }
        Marker::Format(version) => Err(refused(root, format_args!("is in format {version}"))),
        Marker::Unreadable => Err(refused(root, "carries no current format marker")),
        Marker::Absent => {
            let mut entries = fs::read_dir(root).map_err(|failure| io(root, failure))?;
            match entries.next().transpose().map_err(|failure| io(root, failure))? {
                Some(_) => Err(refused(root, "carries no current format marker")),
                None => Ok(ContentRoot::Virgin),
            }
        }
    }
}

#[cfg(test)]
mod tests;
