//! The exact-frame prefix chain of a copy's journal, as the converter checks it.
use super::{MetadataBackendError, Result};
use sinomo_dfs::DfsMetadataPrefixProof;
fn error(message: impl std::fmt::Display) -> MetadataBackendError {
    MetadataBackendError::Serde(message.to_string())
}
fn digest(parts: &[&[u8]]) -> String {
    let mut hash = blake3::Hasher::new();
    hash.update(b"sinomo-dfs-metadata-prefix-proof\0v2\0");
    for part in parts {
        hash.update(&(part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    format!("dfs-metadata-prefix-v2:blake3:{}", hash.finalize().to_hex())
}
/// A prefix proof of the exact-frame chain, the only one a current copy
/// carries.
pub(super) fn validate(proof: &DfsMetadataPrefixProof) -> Result<()> {
    if proof.version != 2
        || proof
            .digest
            .strip_prefix("dfs-metadata-prefix-v2:blake3:")
            .is_none_or(|hash| {
                hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
    {
        return Err(error("invalid retained source prefix proof"));
    }
    Ok(())
}
pub(super) fn extend_as(
    previous: &DfsMetadataPrefixProof,
    sequence: u64,
    exact_frame: &[u8],
    version: u16,
) -> Result<DfsMetadataPrefixProof> {
    validate(previous)?;
    if version != 2 {
        return Err(error("invalid retained prefix version transition"));
    }
    if previous.journal_sequence.checked_add(1) != Some(sequence) {
        return Err(error("retained source journal prefix has a sequence gap"));
    }
    Ok(DfsMetadataPrefixProof {
        version,
        journal_sequence: sequence,
        digest: digest(&[
            b"journal-frame",
            &previous.version.to_be_bytes(),
            &previous.journal_sequence.to_be_bytes(),
            previous.digest.as_bytes(),
            &sequence.to_be_bytes(),
            exact_frame,
        ]),
    })
}
/// A conversion base represents this exact retained source and current
/// projection. It is not an empty genesis; the shard's activation certifies
/// its image.
pub(super) fn conversion_base(
    sequence: u64,
    source_cut: &str,
    converted_projection: &str,
) -> DfsMetadataPrefixProof {
    DfsMetadataPrefixProof {
        version: 2,
        journal_sequence: sequence,
        digest: digest(&[
            b"storage-import-v7",
            source_cut.as_bytes(),
            converted_projection.as_bytes(),
            &sequence.to_be_bytes(),
        ]),
    }
}
