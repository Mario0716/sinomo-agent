//! The single-round replicated write commit on the native test runtime: a
//! prepared change that names its content holders before they answer, the
//! content carried with it, and the commit point every primary that commits
//! the change re-establishes. Each test is one case of the
//! `dfs-single-round-write-commit` model: its witnesses and its negative
//! controls.

use super::commit_native_tests::{
    catch_up, directory, durable_prefix, fail_journal_calls, hold_replies, primary, raise_n,
    release, shard_root, shrink, switched_with_kv_voters,
};
use super::takeover_driver_native_tests::{event_log, keep_with_paths, lose};
use super::takeover_loss_native_tests::{record_from, wait_until};
use super::takeover_native_tests::shard_id_of;
use super::*;
use crate::single_round::{content_store_holds, prepared_write_holders};
use crate::test_runtime::{FaultAction, FaultRule, Partition, RpcOrigin, executor};
use crate::test_support::DfsTestRuntime;
use crate::{DfsMetadataBackend as _, DfsPreparedOperationRecord, DfsPreparedOperationStatus};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// The bound on every wait a test makes for an event.
const EVENT_BOUND: Duration = Duration::from_secs(90);

const STAGE_ROUTES: [&str; 2] = [
    crate::DFS_DATA_STAGE_BLOB_ROUTE,
    crate::DFS_DATA_STAGE_PATCH_ROUTE,
];

const JOURNAL_ROUTES: [&str; 2] = [
    crate::DFS_METADATA_JOURNAL_BATCH_ROUTE,
    crate::DFS_DATA_METADATA_JOURNAL_BATCH_ROUTE,
];

/// A three-member shard on the write-set protocol that accepts content W of
/// 2, with `/services/single` on every member.
fn shard(name: &str) -> (DfsTestRuntime, DfsMetadataShardConfig) {
    let (runtime, config) = switched_with_kv_voters(name, Some((2, 3)));
    raise_n(&runtime, &config, 2);
    {
        let mut service = primary(&runtime);
        directory(&mut service, "/services/single");
    }
    for member in &config.replica_node_ids {
        catch_up(&runtime, &config, member);
    }
    (runtime, config)
}

/// W of 2 on exactly `holders`, waiting for the commit.
fn options(holders: &[&NodeId]) -> crate::DfsWriteOptions {
    let holders = holders
        .iter()
        .map(|holder| (*holder).clone())
        .collect::<Vec<_>>();
    let mut policy = crate::DfsReplicationPolicy::new(2, 2).unwrap();
    policy.required_node_ids = holders.clone();
    crate::DfsWriteOptions {
        policy,
        replica_candidates: holders,
        wait_for_commit: true,
        foreground_replica_repair: false,
    }
}

/// One write through `node`'s client, the path a mounted writer takes.
fn write(
    runtime: &DfsTestRuntime,
    node: &NodeId,
    path: &str,
    bytes: &[u8],
    options: crate::DfsWriteOptions,
    operation: &str,
) -> Result<crate::DfsStat, crate::DfsPosixError> {
    runtime
        .client(node)
        .unwrap()
        .posix_write_file_with_operation_id(path, bytes, options, operation)
}

/// One write on the primary's own shard service, which returns what the
/// publication boundary answered instead of following the record.
fn write_at_authority(
    runtime: &DfsTestRuntime,
    config: &DfsMetadataShardConfig,
    path: &str,
    bytes: &[u8],
    options: crate::DfsWriteOptions,
    operation: &str,
) -> Result<crate::DfsStat, crate::DfsPosixError> {
    crate::runtime_host::with_daemon_dfs_exact_shard_service(
        runtime.data_dir(&config.primary_node_id),
        &runtime.runtime_handle(),
        config,
        operation,
        |service| service.posix_write_file_with_operation_id(path, bytes, options, operation),
    )
    .map_err(crate::DfsPosixError::Dfs)?
}

/// One write from `node`'s client on its own thread, bounded by `budget`.
fn write_from(
    runtime: &DfsTestRuntime,
    node: &NodeId,
    path: &'static str,
    bytes: &'static [u8],
    options: crate::DfsWriteOptions,
    operation: &'static str,
    budget: Duration,
) -> mpsc::Receiver<Result<crate::DfsStat, crate::DfsPosixError>> {
    let data_dir = runtime.data_dir(node).clone();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut client =
            crate::runtime_host::open_dfs_runtime_service(&data_dir, Some(executor().handle()))
                .expect("the requester opens its client");
        client.set_transport_operation_deadline(Some(Instant::now() + budget));
        let _ = sender.send(client.posix_write_file_with_operation_id(
            path, bytes, options, operation,
        ));
    });
    receiver
}

/// The prepared changes `node`'s copy holds for the write `operation`.
fn changes(
    runtime: &DfsTestRuntime,
    node: &NodeId,
    config: &DfsMetadataShardConfig,
    operation: &str,
) -> Vec<DfsPreparedOperationRecord> {
    crate::LocalSobjMetadataBackend::open_for_inspection(
        shard_id_of(config),
        shard_root(runtime, node, config),
    )
    .and_then(|backend| backend.export_table_snapshot())
    .map(|snapshot| snapshot.tables.prepared_operations_v7)
    .unwrap_or_default()
    .into_iter()
    .filter(|record| {
        record
            .terminal_intent
            .as_ref()
            .is_some_and(|intent| intent.operation_id.as_deref() == Some(operation))
    })
    .collect()
}

/// The one prepared change `node` holds for `operation`.
fn change(
    runtime: &DfsTestRuntime,
    node: &NodeId,
    config: &DfsMetadataShardConfig,
    operation: &str,
) -> DfsPreparedOperationRecord {
    let mut found = changes(runtime, node, config, operation);
    assert_eq!(found.len(), 1, "{node} holds one change for {operation}");
    found.remove(0)
}

/// Whether `node`'s content store durably holds the content `record` names.
fn holds_content(
    runtime: &DfsTestRuntime,
    node: &NodeId,
    record: &DfsPreparedOperationRecord,
) -> bool {
    let write = prepared_write_holders(&record.payload).expect("a content write");
    let store = crate::LocalContentStore::open_for_inspection(
        runtime.data_dir(node).root().join("dfs/content"),
    );
    content_store_holds(
        &store,
        &write.object_id,
        &write.version,
        &write.content_hash,
    )
}

/// The calls `from` started to `to` on one of `routes` in the current
/// observation window.
fn calls(runtime: &DfsTestRuntime, from: &NodeId, to: &NodeId, routes: &[&str]) -> usize {
    runtime
        .rpc_observations()
        .iter()
        .filter(|call| {
            call.source == *from && call.target == *to && routes.contains(&call.route.as_str())
        })
        .map(|call| call.call_id)
        .collect::<BTreeSet<_>>()
        .len()
}

/// `path` read through `reader`'s client: its stat and bytes.
fn read(runtime: &DfsTestRuntime, reader: &NodeId, path: &str) -> (crate::DfsStat, Vec<u8>) {
    let mut client = runtime.client(reader).unwrap();
    let started = Instant::now();
    loop {
        match (
            client.posix_stat_distributed(path),
            client.posix_read_file_distributed(path),
        ) {
            (Ok(stat), Ok(bytes)) => return (stat, bytes),
            (stat, bytes) => assert!(
                started.elapsed() < EVENT_BOUND,
                "{path} is readable: {stat:?} {bytes:?}"
            ),
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The named holders of `record` and those it named before they confirmed.
fn named(record: &DfsPreparedOperationRecord) -> (BTreeSet<NodeId>, BTreeSet<NodeId>) {
    let write = prepared_write_holders(&record.payload).expect("a content write");
    (write.holders.into_iter().collect(), write.planned)
}

fn unknown_missing(
    outcome: &Result<crate::DfsStat, crate::DfsPosixError>,
) -> Option<(usize, usize, Vec<NodeId>)> {
    match outcome {
        Err(crate::DfsPosixError::Dfs(crate::DfsError::MetadataCommitOutcomeUnknown {
            cause:
                crate::DfsCommitOutcomeUnknownCause::AcknowledgementsMissing {
                    required,
                    acknowledged,
                    missing,
                },
            ..
        })) => Some((*required, *acknowledged, missing.clone())),
        _ => None,
    }
}

/// Model witness `MemberHolderCommitsInOneExchange`: the second holder is a
/// write-set member. It receives the content and the frames in one message,
/// no content transfer precedes the prepared change, and its acknowledgement
/// is its content confirmation.
#[test]
fn native_single_round_carries_content_with_the_change_to_a_member_holder() {
    let (runtime, config) = shard("native-single-round-member");
    let p = config.primary_node_id.clone();
    let b = config.replica_node_ids[0].clone();
    let c = config.replica_node_ids[1].clone();
    runtime.checkpoint_rpc_observation_window().unwrap();
    let path = "/services/single/member.bin";
    let operation = "single-round-member";
    let stat = write(
        &runtime,
        &p,
        path,
        b"one exchange to a member holder",
        options(&[&p, &b]),
        operation,
    )
    .expect("the write commits in one exchange");
    for member in [&b, &c] {
        assert_eq!(
            calls(&runtime, &p, member, &STAGE_ROUTES),
            0,
            "no content transfer to {member} precedes the prepared change"
        );
        assert!(
            calls(&runtime, &p, member, &JOURNAL_ROUTES) >= 1,
            "{member} is sent the prepared change"
        );
    }
    let record = change(&runtime, &p, &config, operation);
    assert_eq!(record.status, DfsPreparedOperationStatus::Committed);
    let (holders, planned) = named(&record);
    assert_eq!(holders, [p.clone(), b.clone()].into_iter().collect());
    assert_eq!(
        planned,
        [b.clone()].into_iter().collect(),
        "the change named B before B had answered"
    );
    assert!(holds_content(&runtime, &p, &record));
    assert!(
        holds_content(&runtime, &b, &record),
        "the member holder stored the content it acknowledged"
    );
    assert!(
        !holds_content(&runtime, &c, &record),
        "a member the change does not name receives frames only"
    );
    let (read_stat, bytes) = read(&runtime, &c, path);
    assert_eq!(read_stat.version, stat.version);
    assert_eq!(bytes, b"one exchange to a member holder");
    runtime.close().unwrap();
}

/// Model witness `OutsideHolderCommitsInOneExchange`: the second holder is
/// outside the write set. It is sent the content alone, in parallel with the
/// frames the members get, and the commit waits for its confirmation.
#[test]
fn native_single_round_sends_content_alone_to_a_holder_outside_the_write_set() {
    let (runtime, config) = shard("native-single-round-outside");
    let p = config.primary_node_id.clone();
    let b = config.replica_node_ids[0].clone();
    let c = config.replica_node_ids[1].clone();
    shrink(&runtime, &config, &c, 2);
    runtime.checkpoint_rpc_observation_window().unwrap();
    let path = "/services/single/outside.bin";
    let operation = "single-round-outside";
    let stat = write(
        &runtime,
        &p,
        path,
        b"one exchange to an outside holder",
        options(&[&p, &c]),
        operation,
    )
    .expect("the write commits in one exchange");
    assert_eq!(
        calls(&runtime, &p, &c, &STAGE_ROUTES),
        1,
        "the outside holder is sent the content once"
    );
    assert_eq!(
        calls(&runtime, &p, &b, &STAGE_ROUTES),
        0,
        "a member that is not a holder is sent no content"
    );
    assert!(calls(&runtime, &p, &b, &JOURNAL_ROUTES) >= 1);
    let record = change(&runtime, &p, &config, operation);
    assert_eq!(record.status, DfsPreparedOperationStatus::Committed);
    let (holders, planned) = named(&record);
    assert_eq!(holders, [p.clone(), c.clone()].into_iter().collect());
    assert_eq!(planned, [c.clone()].into_iter().collect());
    assert!(holds_content(&runtime, &c, &record));
    assert!(!holds_content(&runtime, &b, &record));
    let (read_stat, bytes) = read(&runtime, &b, path);
    assert_eq!(read_stat.version, stat.version);
    assert_eq!(bytes, b"one exchange to an outside holder");
    runtime.close().unwrap();
}

/// Negative control `AcknowledgeWithoutContent`, at the member: a member a
/// prepared change names a holder persists the frames but withholds its
/// acknowledgement while it lacks the content, acknowledges once the content
/// arrives with the change, and keeps answering for itself on a repeated
/// acknowledgement. A member the change does not name acknowledges from the
/// frames alone.
#[test]
fn native_named_member_refuses_without_content_and_acknowledges_once_it_is_sent() {
    let (runtime, config) = shard("native-single-round-refusal");
    let p = config.primary_node_id.clone();
    let b = config.replica_node_ids[0].clone();
    let c = config.replica_node_ids[1].clone();
    // The change and its content never reach B: the write stays prepared.
    fail_journal_calls(&runtime, &config, &b);
    let operation = "single-round-refusal";
    let bytes = b"content the named member does not hold yet";
    let outcome = write_at_authority(
        &runtime,
        &config,
        "/services/single/refusal.bin",
        bytes,
        options(&[&p, &b]),
        operation,
    );
    assert!(
        unknown_missing(&outcome).is_some_and(|(_, _, missing)| missing == vec![b.clone()]),
        "a change its named member has not acknowledged stays prepared: {outcome:?}"
    );
    runtime.clear_faults();
    let record = change(&runtime, &p, &config, operation);
    assert_eq!(record.status, DfsPreparedOperationStatus::Prepared);
    assert!(!holds_content(&runtime, &b, &record));
    let named_write = prepared_write_holders(&record.payload).unwrap();
    let shard_id = shard_id_of(&config);
    let current = record_from(&runtime, &config, &p).shard;
    let ask = |member: &NodeId, label: &str, frames: bool, carried: bool| {
        let service = primary(&runtime);
        let backend = service.metadata_backend().unwrap();
        let prefix = backend.metadata_prefix_proof(&shard_id).unwrap().unwrap();
        let held = durable_prefix(&runtime, member, &config)
            .map_or(0, |prefix| prefix.journal_sequence);
        let journal_frames = if frames && held < prefix.journal_sequence {
            let batch = backend
                .journal_batch_for_shard_since_limited(&shard_id, held, 64, usize::MAX)
                .unwrap()
                .expect("the primary's journal past the member's head");
            assert_eq!(batch.next_after_sequence, prefix.journal_sequence);
            backend.journal_frames_for_batch(&batch).unwrap()
        } else {
            Vec::new()
        };
        let probe = crate::DfsMetadataAuthorityProbe {
            probe_id: label.into(),
            expected_shard: current.clone(),
            operation: crate::DfsMetadataAuthorityOperation::PreparedOperation {
                operation_id: record.digest.operation_id.clone(),
                file_system_id: record.digest.file_system_id.clone(),
                shard_id: record.digest.shard_id.clone(),
                owner_epoch: record.digest.owner_epoch,
                prepare_sequence: record.digest.prepare_sequence,
                payload_digest: record.digest.payload_digest.clone(),
            },
            prepared_prefix: prefix.clone(),
            holder_content: carried.then(|| crate::DfsPreparedHolderContent {
                object_id: named_write.object_id.clone(),
                version: named_write.version.clone(),
                content_hash: named_write.content_hash.clone(),
                bytes: bytes::Bytes::from_static(bytes),
            }),
        };
        let command = crate::DfsMetadataJournalBatchCommand {
            request_id: label.into(),
            source_node_id: Some(p.clone()),
            file_system_id: Some(config.file_system_id.clone()),
            authority_epoch: Some(current.epoch),
            verify_prefix_only: false,
            prefix_probe: None,
            authority_probe: Some(probe.clone()),
            durable_replication: None,
            batch: crate::DfsMetadataJournalFrameBatch {
                shard_id: shard_id.clone(),
                next_after_sequence: prefix.journal_sequence,
                journal_frames,
            },
        };
        drop(service);
        let response = crate::decode_dfs_metadata_journal_batch_rpc_response(
            &runtime
                .rpc_request(
                    &p,
                    member,
                    crate::dfs_metadata_journal_batch_rpc_request(&command).unwrap(),
                    Duration::from_secs(30),
                )
                .unwrap(),
        )
        .unwrap();
        (
            response,
            crate::service_replica::metadata_authority_probe_confirmation_id(&probe),
        )
    };
    let (refused, _) = ask(&b, "single-round-refusal-frames", true, false);
    assert_eq!(
        refused.result.rejection_code(),
        Some(crate::DfsMetadataRejectionCode::HolderContentMissing),
        "a named holder without the content acknowledges nothing: {refused:?}"
    );
    assert_eq!(refused.verified_authority_probe_id, None);
    // The frames are durable on the member all the same: an empty
    // confirmation finds the change there and is refused for the content.
    let (refused_again, _) = ask(&b, "single-round-refusal-confirmation", false, false);
    assert_eq!(
        refused_again.result.rejection_code(),
        Some(crate::DfsMetadataRejectionCode::HolderContentMissing),
        "a repeated acknowledgement is refused the same way: {refused_again:?}"
    );
    let (acknowledged, confirmation) = ask(&b, "single-round-refusal-content", false, true);
    assert_eq!(
        acknowledged.result,
        crate::DfsMetadataJournalBatchResult::Applied,
        "the content arrives with the change: {acknowledged:?}"
    );
    assert!(confirmation.is_some());
    assert_eq!(acknowledged.verified_authority_probe_id, confirmation);
    assert!(holds_content(&runtime, &b, &record));
    let (repeated, confirmation) = ask(&b, "single-round-refusal-repeat", false, false);
    assert_eq!(repeated.result, crate::DfsMetadataJournalBatchResult::Applied);
    assert_eq!(repeated.verified_authority_probe_id, confirmation);
    let (unnamed, confirmation) = ask(&c, "single-round-refusal-unnamed", false, false);
    assert_eq!(
        unnamed.result,
        crate::DfsMetadataJournalBatchResult::Applied,
        "a member the change does not name acknowledges the frames: {unnamed:?}"
    );
    assert_eq!(unnamed.verified_authority_probe_id, confirmation);
    assert!(!holds_content(&runtime, &c, &record));
    // The same operation id now commits the same change.
    write(
        &runtime,
        &p,
        "/services/single/refusal.bin",
        bytes,
        options(&[&p, &b]),
        operation,
    )
    .expect("the retry commits the prepared change");
    assert_eq!(
        change(&runtime, &p, &config, operation).digest,
        record.digest
    );
    runtime.close().unwrap();
}

/// A recovering primary sends the prepared change again without the content,
/// as recovery always has. The member the change names answers that it lacks
/// the content, the primary sends it once, and the change commits: no
/// acknowledgement stands in for content the member does not hold.
#[test]
fn native_recovering_primary_sends_the_content_again_to_a_member_that_lacks_it() {
    let (mut runtime, config) = shard("native-single-round-resend");
    let p = config.primary_node_id.clone();
    let b = config.replica_node_ids[0].clone();
    let c = config.replica_node_ids[1].clone();
    // The change and its content never reach B: the write stays prepared.
    fail_journal_calls(&runtime, &config, &b);
    let path = "/services/single/resend.bin";
    let operation = "single-round-resend";
    let bytes = b"content its named member is sent again";
    let outcome = write_at_authority(&runtime, &config, path, bytes, options(&[&p, &b]), operation);
    assert!(
        unknown_missing(&outcome).is_some_and(|(_, _, missing)| missing == vec![b.clone()]),
        "{outcome:?}"
    );
    runtime.clear_faults();
    let record = change(&runtime, &p, &config, operation);
    assert_eq!(record.status, DfsPreparedOperationStatus::Prepared);
    assert!(!holds_content(&runtime, &b, &record));
    // A restarted primary keeps no memory of what it sent to whom.
    runtime.stop_node(&p).unwrap();
    runtime.checkpoint_rpc_observation_window().unwrap();
    runtime.reopen_node(p.clone()).unwrap();
    let stat = write(&runtime, &p, path, bytes, options(&[&p, &b]), operation)
        .expect("the same operation id commits after the restart");
    assert_eq!(
        calls(&runtime, &p, &b, &STAGE_ROUTES),
        0,
        "the content travels with the prepared change, not as a staged transfer"
    );
    assert!(
        calls(&runtime, &p, &b, &[crate::DFS_DATA_METADATA_JOURNAL_BATCH_ROUTE]) >= 1,
        "the member's refusal is answered with the content"
    );
    let committed = change(&runtime, &p, &config, operation);
    assert_eq!(committed.digest, record.digest);
    assert_eq!(committed.status, DfsPreparedOperationStatus::Committed);
    assert!(
        holds_content(&runtime, &b, &committed),
        "the member acknowledged only once it held the content"
    );
    let (read_stat, read_bytes) = read(&runtime, &c, path);
    assert_eq!(read_stat.version, stat.version);
    assert_eq!(read_bytes, bytes);
    runtime.close().unwrap();
}

/// Negative control `CommitWithoutHolder` and witness
/// `UnconfirmedOutsideHolderLeavesChangePrepared`: every write-set member
/// acknowledged, but the named holder outside the write set did not confirm.
/// The change stays prepared and invisible; the retry under the same
/// operation id sends the content again and commits that same change.
#[test]
fn native_commit_waits_for_the_named_holder_outside_the_write_set() {
    let (runtime, config) = shard("native-single-round-unconfirmed");
    let p = config.primary_node_id.clone();
    let b = config.replica_node_ids[0].clone();
    let c = config.replica_node_ids[1].clone();
    shrink(&runtime, &config, &c, 2);
    for route in STAGE_ROUTES {
        runtime.install_fault(FaultRule {
            source: Some(p.clone()),
            target: Some(c.clone()),
            route: Some(route.into()),
            call_id: None,
            origin: None,
            remaining_hits: 32,
            action: FaultAction::BudgetExhausted,
        });
    }
    let path = "/services/single/unconfirmed.bin";
    let operation = "single-round-unconfirmed";
    let bytes = b"content its outside holder has not confirmed";
    let outcome = write_at_authority(&runtime, &config, path, bytes, options(&[&p, &c]), operation);
    assert_eq!(
        unknown_missing(&outcome),
        Some((2, 1, vec![c.clone()])),
        "W named holders must confirm, whatever the members acknowledged: {outcome:?}"
    );
    let record = change(&runtime, &p, &config, operation);
    assert_eq!(record.status, DfsPreparedOperationStatus::Prepared);
    assert_eq!(
        changes(&runtime, &b, &config, operation)
            .first()
            .map(|held| (held.digest.clone(), held.status)),
        Some((record.digest.clone(), DfsPreparedOperationStatus::Prepared)),
        "the member holds and acknowledged the change"
    );
    assert!(!holds_content(&runtime, &c, &record));
    {
        let mut service = primary(&runtime);
        assert!(
            service.lookup_sifs_path(path).unwrap().is_none(),
            "a change without its holders' confirmation is not visible"
        );
    }
    runtime.clear_faults();
    let stat = write(&runtime, &p, path, bytes, options(&[&p, &c]), operation)
        .expect("the retry supplies the bytes and commits");
    let committed = change(&runtime, &p, &config, operation);
    assert_eq!(committed.digest, record.digest);
    assert_eq!(committed.status, DfsPreparedOperationStatus::Committed);
    assert!(holds_content(&runtime, &c, &committed));
    let (read_stat, read_bytes) = read(&runtime, &b, path);
    assert_eq!(read_stat.version, stat.version);
    assert_eq!(read_bytes, bytes);
    runtime.close().unwrap();
}

/// Model witness `RestartedPrimaryCommitsAcknowledgedChangeAgain`: the
/// primary stops between the members' acknowledgements. After its restart
/// the same operation id commits the change it prepared, once, with the
/// member holder confirming its content again.
#[test]
fn native_restarted_primary_commits_the_change_it_prepared() {
    let (mut runtime, config) = shard("native-single-round-restart");
    let p = config.primary_node_id.clone();
    let b = config.replica_node_ids[0].clone();
    let c = config.replica_node_ids[1].clone();
    // C stores the change, but its answer never reaches the primary.
    let gate = hold_replies(&runtime, &config, &c);
    let path = "/services/single/restart.bin";
    let operation = "single-round-restart";
    let bytes: &'static [u8] = b"content of a change its primary crashed over";
    let first = write_from(
        &runtime,
        &p,
        path,
        bytes,
        options(&[&p, &b]),
        operation,
        Duration::from_secs(4),
    )
    .recv_timeout(EVENT_BOUND)
    .expect("the caller's budget ends the first attempt");
    assert!(
        first.is_err(),
        "a change a member has not acknowledged is not answered: {first:?}"
    );
    let record = change(&runtime, &p, &config, operation);
    assert_eq!(record.status, DfsPreparedOperationStatus::Prepared);
    wait_until("the member holder stores the change", &runtime, &[&b], || {
        changes(&runtime, &b, &config, operation)
            .first()
            .is_some_and(|held| held.digest == record.digest)
    });
    assert!(holds_content(&runtime, &b, &record));
    runtime.stop_node(&p).unwrap();
    release(&gate);
    runtime.clear_faults();
    runtime.reopen_node(p.clone()).unwrap();
    let stat = write(&runtime, &p, path, bytes, options(&[&p, &b]), operation)
        .expect("the same operation id commits after the restart");
    let committed = change(&runtime, &p, &config, operation);
    assert_eq!(
        committed.digest, record.digest,
        "the restarted primary commits the change it prepared, not another"
    );
    assert_eq!(committed.status, DfsPreparedOperationStatus::Committed);
    let (read_stat, read_bytes) = read(&runtime, &c, path);
    assert_eq!(read_stat.version, stat.version);
    assert_eq!(read_bytes, bytes);
    runtime.close().unwrap();
}

/// Witness `SuccessorConfirmsOutsideHolderBeforeCommit`, on the restart path:
/// the primary restarts over a change whose holder outside the write set
/// already stored the content. Recovery asks that holder, which confirms
/// without a second transfer, and commits.
#[test]
fn native_recovery_asks_the_holder_outside_the_write_set_before_it_commits() {
    let (mut runtime, config) = shard("native-single-round-ask");
    let p = config.primary_node_id.clone();
    let b = config.replica_node_ids[0].clone();
    let c = config.replica_node_ids[1].clone();
    shrink(&runtime, &config, &c, 2);
    // B stores the change, but its answer never reaches the primary.
    let gate = hold_replies(&runtime, &config, &b);
    runtime.checkpoint_rpc_observation_window().unwrap();
    let path = "/services/single/ask.bin";
    let operation = "single-round-ask";
    let bytes: &'static [u8] = b"content its outside holder already stored";
    let first = write_from(
        &runtime,
        &p,
        path,
        bytes,
        options(&[&p, &c]),
        operation,
        Duration::from_secs(4),
    )
    .recv_timeout(EVENT_BOUND)
    .expect("the caller's budget ends the first attempt");
    assert!(first.is_err(), "{first:?}");
    let record = change(&runtime, &p, &config, operation);
    assert_eq!(record.status, DfsPreparedOperationStatus::Prepared);
    wait_until("the outside holder stores the content", &runtime, &[&c], || {
        holds_content(&runtime, &c, &record)
    });
    let sent_before = calls(&runtime, &p, &c, &STAGE_ROUTES);
    assert_eq!(sent_before, 1, "the content went to its holder once");
    runtime.stop_node(&p).unwrap();
    release(&gate);
    runtime.clear_faults();
    runtime.reopen_node(p.clone()).unwrap();
    let stat = write(&runtime, &p, path, bytes, options(&[&p, &c]), operation)
        .expect("the same operation id commits after the restart");
    assert!(
        calls(&runtime, &p, &c, &STAGE_ROUTES) > sent_before,
        "the recovering primary asks the holder outside the write set"
    );
    let committed = change(&runtime, &p, &config, operation);
    assert_eq!(committed.digest, record.digest);
    assert_eq!(committed.status, DfsPreparedOperationStatus::Committed);
    let (read_stat, read_bytes) = read(&runtime, &b, path);
    assert_eq!(read_stat.version, stat.version);
    assert_eq!(read_bytes, bytes);
    runtime.close().unwrap();
}

/// A required member the change names is removed from the write set before
/// it confirms. W of the named holders is enough: the change commits with
/// the holders that confirmed, and the receipt it sealed for the member that
/// never held the content is withdrawn with the commit, so that member is
/// repair work and not a recorded copy.
#[test]
fn native_named_member_removed_before_it_confirms_does_not_hold_the_write_back() {
    let (runtime, config) = shard("native-single-round-removed");
    let p = config.primary_node_id.clone();
    let b = config.replica_node_ids[0].clone();
    let c = config.replica_node_ids[1].clone();
    // Neither the change nor its content reaches C, and no repair restores
    // its copy while the test looks at what the commit recorded.
    fail_journal_calls(&runtime, &config, &c);
    for route in STAGE_ROUTES
        .into_iter()
        .chain([crate::DFS_DATA_REPAIR_REPLICA_ROUTE])
    {
        runtime.install_fault(FaultRule {
            source: Some(p.clone()),
            target: Some(c.clone()),
            route: Some(route.into()),
            call_id: None,
            origin: None,
            remaining_hits: 32,
            action: FaultAction::BudgetExhausted,
        });
    }
    let path = "/services/single/removed.bin";
    let operation = "single-round-removed";
    let bytes = b"content a removed member never received";
    let all = crate::DfsWriteOptions {
        policy: crate::DfsReplicationPolicy::new(2, 3).unwrap(),
        replica_candidates: vec![p.clone(), b.clone(), c.clone()],
        wait_for_commit: true,
        foreground_replica_repair: false,
    };
    let outcome = write_at_authority(&runtime, &config, path, bytes, all.clone(), operation);
    assert!(
        unknown_missing(&outcome).is_some_and(|(_, _, missing)| missing == vec![c.clone()]),
        "a required member has not acknowledged: {outcome:?}"
    );
    let record = change(&runtime, &p, &config, operation);
    let (holders, planned) = named(&record);
    assert_eq!(
        holders,
        [p.clone(), b.clone(), c.clone()].into_iter().collect(),
        "every desired replica that is a required member is named"
    );
    assert_eq!(planned, [b.clone(), c.clone()].into_iter().collect());
    shrink(&runtime, &config, &c, 2);
    let stat = write(&runtime, &p, path, bytes, all, operation)
        .expect("W named holders confirmed: the same change commits");
    let committed = change(&runtime, &p, &config, operation);
    assert_eq!(committed.digest, record.digest);
    assert_eq!(committed.status, DfsPreparedOperationStatus::Committed);
    assert!(holds_content(&runtime, &b, &committed));
    assert!(!holds_content(&runtime, &c, &committed));
    let tables = crate::LocalSobjMetadataBackend::open_for_inspection(
        shard_id_of(&config),
        shard_root(&runtime, &p, &config),
    )
    .and_then(|backend| backend.export_table_snapshot())
    .unwrap()
    .tables;
    let recorded = tables
        .receipts
        .iter()
        .filter(|receipt| {
            receipt.receipt.object_id == stat.object_id
                && receipt.receipt.committed_version == stat.version
        })
        .map(|receipt| receipt.replica_node_id.clone())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        recorded,
        [p.clone(), b.clone()].into_iter().collect(),
        "no receipt stands for the member that never confirmed"
    );
    let (read_stat, read_bytes) = read(&runtime, &b, path);
    assert_eq!(read_stat.version, stat.version);
    assert_eq!(read_bytes, bytes);
    assert!(!read_stat.current_locations.contains(&c));
    runtime.clear_faults();
    runtime.close().unwrap();
}

/// Wait until a member has taken the shard over from `p`.
fn taken_over(
    runtime: &DfsTestRuntime,
    config: &DfsMetadataShardConfig,
    p: &NodeId,
    b: &NodeId,
    c: &NodeId,
) -> NodeId {
    let started = Instant::now();
    loop {
        let record = record_from(runtime, config, b).shard;
        if record.primary_node_id != *p {
            return record.primary_node_id;
        }
        assert!(
            started.elapsed() < EVENT_BOUND,
            "a member takes over:\n{}",
            event_log(runtime, &[b, c])
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Model witness `SuccessorCommitsAcknowledgedChange`: the primary committed
/// and answered, and is lost before any member learned of the commit. The
/// member that takes over holds the prepared change and commits it with the
/// same effects, without the old primary and without a second transfer.
#[test]
fn native_successor_commits_an_acknowledged_change_without_the_old_primary() {
    let (runtime, config) = shard("native-single-round-successor");
    let p = config.primary_node_id.clone();
    let b = config.replica_node_ids[0].clone();
    let c = config.replica_node_ids[1].clone();
    let path = "/services/single/successor.bin";
    let base = write(&runtime, &c, path, b"before", options(&[&p, &b]), "single-round-base")
        .expect("the base version commits");
    for member in [&b, &c] {
        catch_up(&runtime, &config, member);
    }
    keep_with_paths(&runtime, &config, &[&b, &c]);
    let operation = "single-round-successor";
    let intent_id = crate::intent::stable_write_intent_id(&c, &base.object_id, operation);
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let captured = Arc::new(Mutex::new(Vec::new()));
    for member in [&b, &c] {
        for route in JOURNAL_ROUTES {
            runtime.install_fault(FaultRule {
                source: Some(p.clone()),
                target: Some(member.clone()),
                route: Some(route.into()),
                call_id: None,
                origin: Some(RpcOrigin::RegisteredHost),
                remaining_hits: 32,
                action: FaultAction::PauseExactWriteCommitPublication {
                    operation_id: format!("write:{intent_id}"),
                    gate: Arc::clone(&gate),
                    captured: Arc::clone(&captured),
                },
            });
        }
    }
    let bytes = b"content the old primary acknowledged";
    let stat = write(&runtime, &c, path, bytes, options(&[&p, &b]), operation)
        .expect("the primary commits and answers");
    for member in [&b, &c] {
        assert_eq!(
            changes(&runtime, member, &config, operation)
                .first()
                .map(|held| held.status),
            Some(DfsPreparedOperationStatus::Prepared),
            "{member} holds the change but not its commit"
        );
    }
    runtime.partition_node(
        &p,
        Partition {
            kv: true,
            dfs: true,
        },
    );
    lose(&runtime, &[&b, &c], &p);
    let successor = taken_over(&runtime, &config, &p, &b, &c);
    wait_until(
        "the successor commits the change it holds",
        &runtime,
        &[&b, &c],
        || {
            changes(&runtime, &successor, &config, operation)
                .iter()
                .any(|held| held.status == DfsPreparedOperationStatus::Committed)
        },
    );
    // B holds the content itself; the old primary's copy is cut off.
    let (read_stat, read_bytes) = read(&runtime, &b, path);
    assert_eq!(
        read_stat.version, stat.version,
        "{successor} commits the version the caller was answered"
    );
    assert_eq!(read_bytes, bytes);
    let again = write(&runtime, &c, path, bytes, options(&[&p, &b]), operation)
        .expect("the same operation id is answered from its commit");
    assert_eq!(again.version, stat.version);
    runtime.clear_faults();
    release(&gate);
    runtime.close().unwrap();
}

/// Model witness `SuccessorCommitsChangeTheCallerNeverSawSucceed`: every
/// member acknowledged, but the primary is lost before it commits. The
/// member that takes over commits the change; the caller's retry under the
/// same operation id is answered from that commit.
#[test]
fn native_successor_commits_a_change_its_caller_never_saw_succeed() {
    let (runtime, config) = shard("native-single-round-unanswered");
    let p = config.primary_node_id.clone();
    let b = config.replica_node_ids[0].clone();
    let c = config.replica_node_ids[1].clone();
    let path = "/services/single/unanswered.bin";
    let base = write(&runtime, &c, path, b"before", options(&[&p, &b]), "single-round-base")
        .expect("the base version commits");
    for member in [&b, &c] {
        catch_up(&runtime, &config, member);
    }
    keep_with_paths(&runtime, &config, &[&b, &c]);
    let operation = "single-round-unanswered";
    let intent_id = crate::intent::stable_write_intent_id(&c, &base.object_id, operation);
    let prepare = format!("write:{intent_id}");
    let hold = crate::metadata_backend::prepared_operation::hold_prepared_commit(
        &[shard_root(&runtime, &p, &config)],
        &prepare,
    );
    let bytes: &'static [u8] = b"content of a change its caller never saw succeed";
    let first = write_from(
        &runtime,
        &c,
        path,
        bytes,
        options(&[&p, &b]),
        operation,
        Duration::from_secs(4),
    )
    .recv_timeout(EVENT_BOUND)
    .expect("the caller's budget ends the first attempt");
    assert!(first.is_err(), "the primary cannot commit: {first:?}");
    wait_until(
        "both members hold the prepared change",
        &runtime,
        &[&b, &c],
        || {
            [&b, &c].into_iter().all(|member| {
                changes(&runtime, member, &config, operation)
                    .first()
                    .is_some_and(|held| held.status == DfsPreparedOperationStatus::Prepared)
            })
        },
    );
    let record = change(&runtime, &b, &config, operation);
    assert!(holds_content(&runtime, &b, &record));
    runtime.partition_node(
        &p,
        Partition {
            kv: true,
            dfs: true,
        },
    );
    lose(&runtime, &[&b, &c], &p);
    let successor = taken_over(&runtime, &config, &p, &b, &c);
    drop(hold);
    let started = Instant::now();
    let stat = loop {
        match write(&runtime, &c, path, bytes, options(&[&p, &b]), operation) {
            Ok(stat) => break stat,
            Err(error) => assert!(
                started.elapsed() < EVENT_BOUND,
                "the retry is answered by {successor}: {error:?}\n{}",
                event_log(&runtime, &[&b, &c])
            ),
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(
        stat.version,
        crate::intent::stable_write_target_version(&c, &base.object_id, operation)
    );
    let committed = changes(&runtime, &successor, &config, operation);
    assert!(
        committed
            .iter()
            .any(|held| held.status == DfsPreparedOperationStatus::Committed),
        "the successor committed the change it held: {:?}",
        committed
            .iter()
            .map(|held| (&held.digest.operation_id, held.status))
            .collect::<Vec<_>>()
    );
    let (read_stat, read_bytes) = read(&runtime, &b, path);
    assert_eq!(read_stat.version, stat.version);
    assert_eq!(read_bytes, bytes);
    runtime.close().unwrap();
}

/// The intent a commit's unknown outcome names.
fn unknown_intent(outcome: &Result<crate::DfsStat, crate::DfsPosixError>) -> String {
    match outcome {
        Err(crate::DfsPosixError::Dfs(crate::DfsError::MetadataCommitOutcomeUnknown {
            operation_id,
            ..
        })) => operation_id
            .strip_prefix("write:")
            .expect("a write's prepared change")
            .to_string(),
        other => panic!("the commit is held: {other:?}"),
    }
}

/// Negative control `AbortAfterSend`: once its prepared change may have
/// reached a participant, a write is not aborted by its primary alone. The
/// abort resolves the change by committing it and answers with that commit.
#[test]
fn native_abort_after_the_change_was_sent_resolves_it_by_commit() {
    let (runtime, config) = shard("native-single-round-abort-sent");
    let p = config.primary_node_id.clone();
    let b = config.replica_node_ids[0].clone();
    let c = config.replica_node_ids[1].clone();
    let path = "/services/single/abort-sent.bin";
    let operation = "single-round-abort-sent";
    let bytes = b"content of a change that was sent";
    let root = shard_root(&runtime, &p, &config);
    let (refused, resolved, intent_id) = crate::runtime_host::with_daemon_dfs_exact_shard_service(
        runtime.data_dir(&p),
        &runtime.runtime_handle(),
        &config,
        operation,
        |service| {
            // The commit of whatever this call prepares is held: every
            // member acknowledges, and the change stays prepared.
            let hold = Arc::new(Mutex::new(None));
            let (held, held_root) = (Arc::clone(&hold), root.clone());
            crate::service_commit::BEFORE_CREATE_PREPARE.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |payload| {
                    *held.lock().unwrap() = Some(
                        crate::metadata_backend::prepared_operation::hold_prepared_commit(
                            std::slice::from_ref(&held_root),
                            &payload.operation_id,
                        ),
                    );
                }));
            });
            let first = service.posix_write_file_with_operation_id(
                path,
                bytes,
                options(&[&p, &b]),
                operation,
            );
            let intent_id = unknown_intent(&first);
            let refused = service.abort_pending_write(&intent_id);
            drop(hold.lock().unwrap().take());
            let resolved = service.abort_pending_write(&intent_id);
            (refused, resolved, intent_id)
        },
    )
    .unwrap();
    assert!(
        matches!(
            &refused,
            Err(error) if error.is_commit_outcome_unknown()
        ),
        "a change that may have reached a member is not aborted: {refused:?}"
    );
    for member in [&p, &b, &c] {
        let held = changes(&runtime, member, &config, operation);
        assert!(
            held.iter()
                .all(|record| record.status != DfsPreparedOperationStatus::Aborted),
            "{member} holds no aborted change: {:?}",
            held.iter().map(|record| record.status).collect::<Vec<_>>()
        );
    }
    let resolved = resolved.expect("the abort is answered with the commit");
    assert_eq!(resolved.intent_id, intent_id);
    assert_eq!(resolved.state, crate::DfsWriteIntentState::Committed);
    let (_, read_bytes) = read(&runtime, &c, path);
    assert_eq!(read_bytes, bytes);
    runtime.close().unwrap();
}

/// Model witness `AbortBeforeSend`: a prepared change that reached no
/// participant is still aborted by its primary alone. The shard's write set
/// is the primary, which is the write's only holder, so nothing is sent.
#[test]
fn native_abort_before_the_change_was_sent_aborts_it() {
    let (runtime, config) = switched_with_kv_voters("native-single-round-abort-unsent", None);
    let p = config.primary_node_id.clone();
    {
        let mut service = primary(&runtime);
        directory(&mut service, "/services/single");
    }
    for member in &config.replica_node_ids {
        catch_up(&runtime, &config, member);
    }
    for member in config.replica_node_ids.iter().rev() {
        shrink(&runtime, &config, member, 1);
    }
    let path = "/services/single/abort-unsent.bin";
    let operation = "single-round-abort-unsent";
    let root = shard_root(&runtime, &p, &config);
    let (aborted, intent_id) = crate::runtime_host::with_daemon_dfs_exact_shard_service(
        runtime.data_dir(&p),
        &runtime.runtime_handle(),
        &config,
        operation,
        |service| {
            let hold = Arc::new(Mutex::new(None));
            let (held, held_root) = (Arc::clone(&hold), root.clone());
            crate::service_commit::BEFORE_CREATE_PREPARE.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |payload| {
                    *held.lock().unwrap() = Some(
                        crate::metadata_backend::prepared_operation::hold_prepared_commit(
                            std::slice::from_ref(&held_root),
                            &payload.operation_id,
                        ),
                    );
                }));
            });
            let first = service.posix_write_file_with_operation_id(
                path,
                b"content of a change that reached no one",
                crate::DfsWriteOptions {
                    policy: crate::DfsReplicationPolicy::new(1, 1).unwrap(),
                    replica_candidates: vec![p.clone()],
                    wait_for_commit: true,
                    foreground_replica_repair: false,
                },
                operation,
            );
            let intent_id = unknown_intent(&first);
            let aborted = service.abort_pending_write(&intent_id);
            drop(hold.lock().unwrap().take());
            (aborted, intent_id)
        },
    )
    .unwrap();
    let aborted = aborted.expect("a change that reached no participant is aborted");
    assert_eq!(aborted.intent_id, intent_id);
    assert_eq!(aborted.state, crate::DfsWriteIntentState::Aborted);
    assert_eq!(
        change(&runtime, &p, &config, operation).status,
        DfsPreparedOperationStatus::Aborted
    );
    {
        let mut service = primary(&runtime);
        assert!(service.lookup_sifs_path(path).unwrap().is_none());
    }
    runtime.close().unwrap();
}

/// Mixed versions: while one metadata member does not advertise the
/// single-round write commit, the primary names a holder only after that
/// holder confirmed. The staged transfer runs unchanged.
#[test]
fn native_a_member_without_the_capability_keeps_the_staged_transfer() {
    let (runtime, config) = shard("native-single-round-mixed");
    let p = config.primary_node_id.clone();
    let b = config.replica_node_ids[0].clone();
    let c = config.replica_node_ids[1].clone();
    runtime
        .withhold_single_round_write_commit_capability(&c)
        .unwrap();
    runtime.checkpoint_rpc_observation_window().unwrap();
    let path = "/services/single/mixed.bin";
    let operation = "single-round-mixed";
    let bytes = b"content staged before its change is prepared";
    let stat = write(&runtime, &p, path, bytes, options(&[&p, &b]), operation)
        .expect("the staged write commits");
    assert_eq!(
        calls(&runtime, &p, &b, &STAGE_ROUTES),
        1,
        "the content is staged on its holder first"
    );
    let record = change(&runtime, &p, &config, operation);
    assert_eq!(record.status, DfsPreparedOperationStatus::Committed);
    let (holders, planned) = named(&record);
    assert_eq!(holders, [p.clone(), b.clone()].into_iter().collect());
    assert!(
        planned.is_empty(),
        "every named holder confirmed before the change was prepared"
    );
    let (read_stat, read_bytes) = read(&runtime, &c, path);
    assert_eq!(read_stat.version, stat.version);
    assert_eq!(read_bytes, bytes);
    runtime.close().unwrap();
}

/// Content that does not fit one message keeps its staged transfer and joins
/// the same commit point: its holder confirmed before the change named it,
/// and that holder's acknowledgement still answers for its content.
#[test]
fn native_content_larger_than_one_message_keeps_the_staged_transfer() {
    let (runtime, config) = shard("native-single-round-large");
    let p = config.primary_node_id.clone();
    let b = config.replica_node_ids[0].clone();
    let c = config.replica_node_ids[1].clone();
    runtime.checkpoint_rpc_observation_window().unwrap();
    let path = "/services/single/large.bin";
    let operation = "single-round-large";
    let bytes = vec![0x5a_u8; crate::DFS_SINGLE_ROUND_CONTENT_MAX_BYTES as usize + 1];
    let stat = write(&runtime, &p, path, &bytes, options(&[&p, &b]), operation)
        .expect("the staged write commits");
    assert_eq!(
        calls(&runtime, &p, &b, &STAGE_ROUTES),
        1,
        "larger content is transferred to its holder first"
    );
    let record = change(&runtime, &p, &config, operation);
    assert_eq!(record.status, DfsPreparedOperationStatus::Committed);
    let (_, planned) = named(&record);
    assert!(planned.is_empty());
    assert!(holds_content(&runtime, &b, &record));
    let (read_stat, read_bytes) = read(&runtime, &c, path);
    assert_eq!(read_stat.version, stat.version);
    assert_eq!(read_bytes, bytes);
    runtime.close().unwrap();
}
