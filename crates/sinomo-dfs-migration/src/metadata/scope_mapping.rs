//! Work a captured copy records that the current operation families must
//! settle before the copy can be converted.
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct RequiredNativeWork {
    pub family: String,
    pub reason: String,
    /// Complete unresolved row; the converter also retains the source archive.
    pub source_row: Value,
}
