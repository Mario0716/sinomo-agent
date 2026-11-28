//! A writer cut short after preparing, as a driver that yields to foreground
//! work is, leaves its body prepared over the rows it writes. Publication
//! finishes that body before preparing another over those rows, and a
//! successor computed before it took effect is computed again from the rows
//! it left, so the next writer of the rows is not refused for having read
//! them first. One test per kind of producer.

use super::*;

/// `node`'s copy of `shard`, opened for inspection.
fn copy_of(
    runtime: &crate::test_runtime::DfsTestRuntime,
    node: &NodeId,
    shard: &str,
) -> crate::DfsMetadataTableSnapshot {
    let shard = crate::DfsMetadataShardId::new(shard);
    let root = crate::local_dfs_metadata_shard_path(runtime.data_dir(node), &shard);
    crate::LocalSobjMetadataBackend::open_for_inspection(shard, root)
        .unwrap()
        .export_table_snapshot()
        .unwrap()
}

/// The row at `path` in `node`'s copy of `shard`.
fn row(
    runtime: &crate::test_runtime::DfsTestRuntime,
    node: &NodeId,
    shard: &str,
    path: &str,
) -> DfsObjectMetadata {
    copy_of(runtime, node, shard)
        .tables
        .objects
        .into_iter()
        .find(|object| object.path == path && object.kind != DfsObjectKind::Tombstone)
        .unwrap()
}

/// A directory with two files under it.
fn tree(service: &mut NetworkedDfsService<DfsNodeTransport>, writer: &NodeId, path: &str) {
    service.posix_mkdir_all(path).unwrap();
    for name in ["a", "b"] {
        service
            .posix_write_file(
                &format!("{path}/{name}"),
                name.as_bytes(),
                DfsWriteOptions::replicated_eventual(vec![writer.clone()]),
            )
            .unwrap();
    }
}

type Held = Option<(
    String,
    crate::metadata_backend::prepared_operation::PreparedCommitHold,
)>;

/// Holds the commit of the first metadata publication on `node` that writes
/// `object_id`, once its body is prepared: its writer is cut short, and the
/// body stays prepared until the hold is dropped.
struct CutShort {
    _hook: Box<dyn std::any::Any>,
    held: Arc<Mutex<Held>>,
}

impl CutShort {
    fn first_write_of(
        runtime: &crate::test_runtime::DfsTestRuntime,
        node: &NodeId,
        shard: &str,
        object_id: &DfsObjectId,
    ) -> Self {
        let shard_root = crate::local_dfs_metadata_shard_path(
            runtime.data_dir(node),
            &crate::DfsMetadataShardId::new(shard),
        );
        let held: Arc<Mutex<Held>> = Arc::default();
        let armed = Arc::new(AtomicBool::new(true));
        let hook = crate::runtime_host::install_daemon_dfs_pre_dispatch_test_hook(
            runtime.data_dir(node),
            Arc::new({
                let held = Arc::clone(&held);
                let object_id = object_id.clone();
                move |point, _, _| {
                    let crate::runtime_host::DaemonDfsPreDispatchTestPoint::BeforeMetadataEffectPrepare {
                        payload,
                    } = point
                    else {
                        return Ok(());
                    };
                    if payload.metadata_effects.iter().any(|effect| {
                        matches!(effect, crate::DfsPreparedMetadataEffect::PutObject { object }
                            if object.object_id == object_id)
                    }) && armed.swap(false, Ordering::SeqCst)
                    {
                        *held.lock().unwrap() = Some((
                            payload.operation_id.clone(),
                            crate::metadata_backend::prepared_operation::hold_prepared_commit(
                                std::slice::from_ref(&shard_root),
                                &payload.operation_id,
                            ),
                        ));
                    }
                    Ok(())
                }
            }),
        );
        Self {
            _hook: Box::new(hook),
            held,
        }
    }

    /// The held body's operation id, its commit released: the body is still
    /// prepared, and the next writer of its rows meets it.
    fn release(&self, service: &NetworkedDfsService<DfsNodeTransport>) -> String {
        let (operation_id, hold) = self
            .held
            .lock()
            .unwrap()
            .take()
            .expect("the cut-short write was prepared");
        assert_eq!(
            status(service, &operation_id),
            Some(DfsPreparedOperationStatus::Prepared)
        );
        drop(hold);
        operation_id
    }
}

fn status(
    service: &NetworkedDfsService<DfsNodeTransport>,
    operation_id: &str,
) -> Option<DfsPreparedOperationStatus> {
    service
        .metadata_backend()
        .unwrap()
        .prepared_operation_record(operation_id)
        .unwrap()
        .map(|record| record.status)
}

/// Setattr: a chmod after a cut-short chmod of the same file is computed
/// from the row the first one left.
#[test]
fn a_setattr_after_a_cut_short_setattr_of_its_file_is_computed_from_its_row() {
    let mut cluster = sifs_two_primary_cluster("predecessor-finished-setattr");
    let users = cluster.users_primary_node.clone();
    let replica = cluster.replica_node.clone();
    tree(&mut cluster.replica, &replica, "/users/setattr");
    let runtime = &cluster._runtime;
    let file = row(runtime, &users, "users", "/users/setattr/a");
    let cut_short = CutShort::first_write_of(runtime, &users, "users", &file.object_id);
    let first = runtime
        .with_main_maintenance_service(&users, |service| {
            assert!(service.posix_set_mode("/users/setattr/a", 0o600).is_err());
            let first = cut_short.release(service);
            let stat = service
                .posix_set_mode("/users/setattr/a", 0o640)
                .expect("the second chmod is computed from the row the first left");
            assert_eq!(stat.mode & 0o7777, 0o640);
            assert_eq!(
                status(service, &first),
                Some(DfsPreparedOperationStatus::Committed)
            );
            first
        })
        .unwrap();
    assert!(!first.is_empty());
    let after = row(runtime, &users, "users", "/users/setattr/a");
    assert_eq!(after.mode & 0o7777, 0o640);
    assert_ne!(after.version, file.version);
    cluster.close();
}

/// Access time: a recorded access after a cut-short one of the same file is
/// set on the row the first one left.
#[test]
fn an_access_time_after_a_cut_short_one_is_set_on_its_row() {
    let mut cluster = sifs_two_primary_cluster("predecessor-finished-atime");
    let users = cluster.users_primary_node.clone();
    let replica = cluster.replica_node.clone();
    tree(&mut cluster.replica, &replica, "/users/atime");
    let runtime = &cluster._runtime;
    let file = row(runtime, &users, "users", "/users/atime/a");
    let cut_short = CutShort::first_write_of(runtime, &users, "users", &file.object_id);
    runtime
        .with_main_maintenance_service(&users, |service| {
            assert!(
                service
                    .record_posix_access_local(&file.object_id, &file.path)
                    .is_err()
            );
            let first = cut_short.release(service);
            service
                .record_posix_access_local(&file.object_id, &file.path)
                .expect("the second access is set on the row the first left");
            assert_eq!(
                status(service, &first),
                Some(DfsPreparedOperationStatus::Committed)
            );
        })
        .unwrap();
    let after = row(runtime, &users, "users", "/users/atime/a");
    assert!(after.accessed_at_unix_nanos > file.accessed_at_unix_nanos);
    cluster.close();
}

/// Namespace transaction: a mkdir, and an unlink, in a directory after a
/// cut-short touch of it are planned from the directory's row as the touch
/// left it.
#[test]
fn a_namespace_change_after_a_cut_short_touch_of_its_parent_is_planned_from_its_row() {
    let mut cluster = sifs_two_primary_cluster("predecessor-finished-namespace");
    let users = cluster.users_primary_node.clone();
    let replica = cluster.replica_node.clone();
    tree(&mut cluster.replica, &replica, "/users/namespace");
    let runtime = &cluster._runtime;
    let dir = row(runtime, &users, "users", "/users/namespace");
    for change in ["mkdir", "unlink"] {
        let cut_short = CutShort::first_write_of(runtime, &users, "users", &dir.object_id);
        runtime
            .with_main_maintenance_service(&users, |service| {
                assert!(
                    service
                        .posix_touch_directory_modified("/users/namespace")
                        .is_err()
                );
                let touch = cut_short.release(service);
                match change {
                    "mkdir" => {
                        service
                            .posix_mkdir("/users/namespace/made")
                            .expect("the mkdir is planned from the row the touch left");
                    }
                    _ => {
                        service
                            .posix_unlink("/users/namespace/a")
                            .expect("the unlink is planned from the row the touch left");
                    }
                }
                assert_eq!(
                    status(service, &touch),
                    Some(DfsPreparedOperationStatus::Committed)
                );
            })
            .unwrap();
    }
    let objects = copy_of(runtime, &users, "users").tables.objects;
    let live = |path: &str| {
        objects
            .iter()
            .any(|object| object.path == path && object.kind != DfsObjectKind::Tombstone)
    };
    assert!(live("/users/namespace/made"));
    assert!(!live("/users/namespace/a"));
    assert!(live("/users/namespace/b"));
    cluster.close();
}

/// Write receipt: a receipt withdrawal for a file's version after a
/// cut-short chmod of the file is computed from the row the chmod left,
/// which names another version: the withdrawal of the old version's receipt
/// has nothing left to withdraw.
#[test]
fn a_receipt_withdrawal_after_a_cut_short_setattr_is_computed_from_its_row() {
    let mut cluster = sifs_two_primary_cluster("predecessor-finished-receipt");
    let users = cluster.users_primary_node.clone();
    let replica = cluster.replica_node.clone();
    tree(&mut cluster.replica, &replica, "/users/receipt");
    let runtime = &cluster._runtime;
    let file = row(runtime, &users, "users", "/users/receipt/a");
    let location = file
        .current_locations
        .first()
        .expect("the written file has a location")
        .clone();
    let cut_short = CutShort::first_write_of(runtime, &users, "users", &file.object_id);
    runtime
        .with_main_maintenance_service(&users, |service| {
            assert!(service.posix_set_mode("/users/receipt/a", 0o600).is_err());
            let chmod = cut_short.release(service);
            service
                .mark_remote_read_location_missing(
                    &file.object_id,
                    &file.version,
                    &file.content_hash,
                    &location,
                )
                .expect("the withdrawal is computed from the row the chmod left");
            assert_eq!(
                status(service, &chmod),
                Some(DfsPreparedOperationStatus::Committed)
            );
        })
        .unwrap();
    let after = row(runtime, &users, "users", "/users/receipt/a");
    assert_eq!(after.mode & 0o7777, 0o600);
    assert!(after.current_locations.contains(&location));
    cluster.close();
}

/// Background: a recursive clear whose step meets a cut-short touch of its
/// directory is not failed. The step made no change, the job stays Running
/// and runs again, and it completes.
#[test]
fn a_job_step_refused_after_a_cut_short_touch_runs_again_and_completes() {
    let mut cluster = sifs_two_primary_cluster("predecessor-finished-job");
    let users = cluster.users_primary_node.clone();
    let replica = cluster.replica_node.clone();
    tree(&mut cluster.replica, &replica, "/users/clear-me");
    let runtime = &cluster._runtime;
    let dir = row(runtime, &users, "users", "/users/clear-me");
    let cut_short = CutShort::first_write_of(runtime, &users, "users", &dir.object_id);
    let job = runtime
        .with_main_maintenance_service(&users, |service| {
            assert!(
                service
                    .posix_touch_directory_modified("/users/clear-me")
                    .is_err()
            );
            cut_short.release(service);
            let job = service
                .posix_clear_dir_recursive_bounded("/users/clear-me", 0)
                .unwrap();
            let report = service.posix_resume_namespace_jobs_bounded(8, 512).unwrap();
            assert_eq!(report.failed_job_count, 0, "{report:?}");
            job
        })
        .unwrap();
    let status = |runtime: &crate::test_runtime::DfsTestRuntime| {
        copy_of(runtime, &users, "users")
            .tables
            .namespace_jobs
            .into_iter()
            .find(|row| row.job_id == job.job_id)
            .map(|row| row.status)
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    while status(runtime) != Some(DfsNamespaceJobStatus::Completed) {
        assert_ne!(status(runtime), Some(DfsNamespaceJobStatus::Failed));
        assert!(
            Instant::now() < deadline,
            "the job runs again and completes: {:?}",
            status(runtime)
        );
        runtime
            .with_main_maintenance_service(&users, |service| {
                service.posix_resume_namespace_jobs_bounded(8, 512).unwrap();
            })
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));
    }
    cluster.close();
}
