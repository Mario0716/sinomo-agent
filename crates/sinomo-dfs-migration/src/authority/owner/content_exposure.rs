//! Admission of the node's content root. A conversion of an older content
//! format kept its checkpoint and its retained sources beside the live root; a
//! node that still carries either is refused like a root of another format.
use super::*;
use crate::content::ContentRoot;

/// Whether sources of an older content format are retained beside the live
/// root. Absence must be observed, not inferred from an inaccessible tree.
pub(super) fn has_retained_sources(data_root: &Path) -> Result<bool> {
    let retained = data_root.join("dfs/.content-retained");
    match std::fs::symlink_metadata(&retained) {
        Ok(metadata) if metadata.file_type().is_dir() => {},
        Ok(_) => return Err(error("retained content source path is not a physical directory")),
        Err(failure) if failure.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(failure) => return Err(error(failure)),
    }
    match std::fs::read_dir(&retained) {
        Ok(mut entries) => Ok(entries.next().transpose().map_err(error)?.is_some()),
        Err(failure) if failure.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(failure) => Err(error(failure)),
    }
}

fn unfinished_conversion(root: &Path, evidence: &Path) -> MetadataBackendError {
    crate::content::refused(root, format_args!("carries an unfinished conversion of an older format ({})", evidence.display()))
}

/// The state in which the content store may open `root`, or the refusal of a
/// node whose content is not wholly of the current format.
pub(super) fn admit(root: &Path) -> Result<ContentRoot> {
    let admitted = crate::content::admit(root)?;
    let data_root = root.parent().and_then(Path::parent).ok_or_else(|| error("content role has no data owner"))?;
    let checkpoint = data_root.join("dfs/.content-conversion-v2/publication.sobj");
    if checkpoint.try_exists().map_err(error)? {
        return Err(unfinished_conversion(root, &checkpoint));
    }
    if has_retained_sources(data_root)? {
        return Err(unfinished_conversion(root, &data_root.join("dfs/.content-retained")));
    }
    Ok(admitted)
}
