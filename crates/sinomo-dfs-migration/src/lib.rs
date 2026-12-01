//! Owned incremental storage conversion, outside the current DFS runtime.
mod content;
pub mod namespace_counts;
pub mod authority;
pub use authority::{staged_import_component_factory, storage_preparation_provider};
mod legacy_prepare_codec;
mod legacy_wire;
mod local_state;
mod metadata;

/// The converter's own records, and the leftovers of a content conversion
/// whose presence refuses the content store.
pub fn register_storage_paths(
    layout: &mut sinomo_core::storage::StorageLayout,
) -> Result<(), sinomo_core::storage::StorageContractError> {
    use sinomo_core::storage::StorageRing;
    for (path, reason) in [
        ("dfs/migration-owner", "single migration owner's bounded unit/job references and discovery receipts"),
        ("dfs/.content-conversion-v2", "content publication checkpoint of a format without conversion, which refuses the store"),
        ("dfs/.content-retained", "content generations of a format without conversion, which refuse the store"),
    ] {
        layout.register_escape_path("sinomo-dfs-migration", StorageRing::R1, path, reason)?;
    }
    layout.register_binary(
        "sinomo-dfs-migration",
        StorageRing::R1,
        "dfs/local-state-converted-v8",
    )
}
