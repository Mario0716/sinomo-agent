//! Recover a child plan superseded by an older directory-move driver.

use super::*;

impl<T: DfsMessageTransport> NetworkedDfsService<T> {
    /// The child is already at its destination under another version. Only a
    /// committed checkpoint of this very job can bind that version back to
    /// its original adoption. Normal moves never read past checkpoints.
    pub(super) fn committed_child_adoption_checkpoint(
        &mut self,
        job: &DfsNamespaceJobRecord,
        proposed: &DfsObjectMetadata,
        old_path: &str,
        destination: &DfsObjectMetadata,
    ) -> Result<Option<DfsNamespaceJobRecord>> {
        if job.kind != DfsNamespaceJobKind::RenameDirectoryAcrossShardPrimaries {
            return Ok(None);
        }
        let Some(shard) = self.namespace_job_primary_shard(job)? else {
            return Ok(None);
        };
        let Some(current) = self.namespace_job(&job.job_id)? else {
            return Ok(None);
        };
        let Some(DfsNamespaceJobFrame::CrossShardAdopt {
            moved_object,
            old_path: path,
            ..
        }) = current.pending_frames.last()
        else {
            return Ok(None);
        };
        if current.status != DfsNamespaceJobStatus::Running
            || moved_object != proposed
            || path != old_path
        {
            return Ok(None);
        }
        let shard_id = DfsMetadataShardId::new(shard.shard_id);
        let prefix = format!("namespace-job:{}:", job.job_id);
        let backend = self
            .metadata_backend
            .as_ref()
            .ok_or_else(|| DfsError::Metadata {
                message: "directory move recovery requires the coordinator's durable metadata"
                    .into(),
            })?;
        let mut after = None;
        loop {
            self.check_cancelled("recovering a completed directory move step")?;
            if self
                .transport
                .operation_deadline()
                .is_some_and(|deadline| std::time::Instant::now() >= deadline)
            {
                return Err(DfsError::Cancelled {
                    operation: "recovering a completed directory move step",
                }
                .into());
            }
            let (records, next) =
                backend.prepared_operation_family_page(&shard_id, &prefix, after.as_deref(), 32)?;
            let mut original_plan = None;
            for record in records {
                if record.status != crate::DfsPreparedOperationStatus::Committed {
                    continue;
                }
                for effect in &record.payload.metadata_effects {
                    let crate::DfsPreparedMetadataEffect::PutNamespaceJob { job: saved } = effect
                    else {
                        continue;
                    };
                    if matches_adopted_child(&current, saved, destination)
                        && backend
                            .committed_prepared_operation(&record.digest)?
                            .is_some()
                    {
                        if saved.processed_object_count > current.processed_object_count {
                            return Ok(Some(saved.clone()));
                        }
                        // The original adoption can finish normally even if its
                        // successor had not been checkpointed before shutdown.
                        original_plan = Some(saved.clone());
                    }
                }
            }
            if original_plan.is_some() || next.is_none() {
                return Ok(original_plan);
            }
            after = next;
        }
    }
}

/// The two planners differed only in the version and change time they gave
/// this child. Preserve the job identity, paths, destination and every other
/// frame. An already-committed successor may also carry the adoption's answers.
fn matches_adopted_child(
    current: &DfsNamespaceJobRecord,
    saved: &DfsNamespaceJobRecord,
    target: &DfsObjectMetadata,
) -> bool {
    let Some(last) = saved.pending_frames.last() else {
        return false;
    };
    let (adopted, advanced) = match last {
        DfsNamespaceJobFrame::CrossShardComplete { moved_object, .. }
            if current.processed_object_count.checked_add(1)
                == Some(saved.processed_object_count) =>
        {
            (moved_object, true)
        }
        DfsNamespaceJobFrame::CrossShardAdopt { moved_object, .. }
            if saved.processed_object_count == current.processed_object_count =>
        {
            (moved_object, false)
        }
        _ => return false,
    };
    if adopted.file_system_id != target.file_system_id
        || adopted.object_id != target.object_id
        || adopted.path != target.path
        || adopted.version != target.version
        || adopted.kind != target.kind
    {
        return false;
    }
    let mut expected = current.clone();
    let [
        ..,
        DfsNamespaceJobFrame::CrossShardComplete {
            moved_object: paired,
            old_path: a,
        },
        DfsNamespaceJobFrame::CrossShardAdopt {
            moved_object: planned,
            old_path: b,
            promotion_alias: None,
            ..
        },
    ] = expected.pending_frames.as_mut_slice()
    else {
        return false;
    };
    if a != b || paired != planned || planned.version == adopted.version {
        return false;
    }
    planned.version = adopted.version.clone();
    planned.changed_at_unix_nanos = adopted.changed_at_unix_nanos;
    if planned != adopted {
        return false;
    }
    paired.clone_from(adopted);
    if advanced {
        expected.pending_frames.pop();
        expected.processed_object_count = saved.processed_object_count;
        expected.answer_entries.clone_from(&saved.answer_entries);
    }
    expected.updated_at = saved.updated_at;
    expected == *saved
}
