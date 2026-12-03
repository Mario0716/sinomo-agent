//! Produce a resize from the captured, immutable base without a file-sized allocation.
use super::*;
use crate::service_write::DfsWriteBody;
use crate::{NetworkedDfsRangeReadOutcome, content_store::INLINE_BLOB_SMALL_LIMIT_BYTES};

const COPY_CHUNK: usize = 64 * 1024;
const ZEROES: [u8; COPY_CHUNK] = [0; COPY_CHUNK];

impl<T: DfsMessageTransport> NetworkedDfsService<T> {
    pub(super) fn truncate_body(
        &mut self,
        object: &DfsObjectMetadata,
        path: &str,
        len: u64,
    ) -> Result<DfsWriteBody> {
        if len <= INLINE_BLOB_SMALL_LIMIT_BYTES {
            let mut bytes = Vec::with_capacity(len as usize);
            self.copy_truncate_content(object, path, len, |part| {
                bytes.extend_from_slice(part);
                Ok(())
            })?;
            return Ok(DfsWriteBody::Bytes(bytes));
        }
        let store = self.content.clone();
        store
            .check_dense_staging_capacity(len)
            .map_err(DfsError::from)?;
        let mut stage = store
            .begin_quarantined_blob_ingest(len, None)
            .map_err(DfsError::from)?;
        self.copy_truncate_content(object, path, len, |part| {
            stage.write_chunk(part).map_err(DfsError::from)?;
            Ok(())
        })?;
        Ok(DfsWriteBody::Quarantined(
            stage.finish_quarantined().map_err(DfsError::from)?,
        ))
    }

    fn copy_truncate_content(
        &mut self,
        object: &DfsObjectMetadata,
        path: &str,
        len: u64,
        mut append: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut offset = 0;
        let mut base_size = object.content_size_bytes;
        // Keep an exact local stream open for the whole retained prefix.
        // A nonholder fetches bounded ranges of the same immutable version.
        let mut local = None;
        if len != 0
            && base_size != Some(0)
            && let crate::service_state::NetworkedDfsReadStreamOutcome::Found(stream) =
                self.open_local_object_metadata_stream_with_state(object)?
        {
            if base_size.is_some_and(|size| size != stream.total_size_bytes) {
                return Err(DfsPosixError::Conflict {
                    path: path.into(),
                    reason: "resize base size differs from its manifest".into(),
                });
            }
            base_size = Some(stream.total_size_bytes);
            local = Some((
                stream.reader,
                vec![0; len.min(stream.total_size_bytes).min(COPY_CHUNK as u64) as usize],
            ));
        }
        while offset < len {
            self.check_cancelled("staging a file resize")?;
            if self
                .transport
                .operation_deadline()
                .is_some_and(|end| Instant::now() >= end)
            {
                return Err(DfsError::Cancelled {
                    operation: "staging a file resize",
                }
                .into());
            }
            let chunk = (len - offset).min(COPY_CHUNK as u64) as usize;
            if base_size.is_some_and(|size| offset >= size) {
                append(&ZEROES[..chunk])?;
                offset += chunk as u64;
                continue;
            }
            if let Some((reader, buffer)) = &mut local {
                let kept =
                    (base_size.expect("local stream length") - offset).min(chunk as u64) as usize;
                reader
                    .read_exact(&mut buffer[..kept])
                    .map_err(|error| DfsError::ContentStore {
                        message: error.to_string(),
                    })?;
                append(&buffer[..kept])?;
                offset += kept as u64;
                continue;
            }
            let outcome = self.read_immutable_object_metadata_range_or_fetch_remote_without_cache(
                object, offset, chunk,
            )?;
            let data = match outcome {
                NetworkedDfsRangeReadOutcome::Found { data, .. } => data,
                NetworkedDfsRangeReadOutcome::PendingReplication { .. }
                | NetworkedDfsRangeReadOutcome::NotConfirmed { .. } => {
                    return Err(DfsError::Busy {
                        path: path.to_owned(),
                    }
                    .into());
                }
                NetworkedDfsRangeReadOutcome::NotFound => {
                    return Err(DfsPosixError::NotFound {
                        path: path.to_owned(),
                    });
                }
            };
            if data.object_id != object.object_id
                || data.version != object.version
                || object
                    .content_hash
                    .as_ref()
                    .is_some_and(|hash| data.content_hash.as_ref() != Some(hash))
                || data.offset != offset
                || base_size.is_some_and(|size| size != data.total_size_bytes)
                || data.total_size_bytes < offset
                || data.bytes.len() as u64 != (data.total_size_bytes - offset).min(chunk as u64)
            {
                return Err(DfsPosixError::Conflict {
                    path: path.to_owned(),
                    reason: "resize did not read the exact base version range".into(),
                });
            }
            base_size = Some(data.total_size_bytes);
            append(&data.bytes)?;
            offset += data.bytes.len() as u64;
        }
        Ok(())
    }
}
