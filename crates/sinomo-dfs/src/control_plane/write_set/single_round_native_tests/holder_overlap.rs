use super::*;

/// Stop the replica process after just one of the two durable operations.
/// Its retry opens the same journal and content store under the original id.
#[test]
fn native_holder_prepare_crash_between_flushes() {
    use crate::single_round::{HOLDER_SYNC_HOOK, HolderSyncPoint};
    use sinomo_core::local::SinomoDataDir;
    use std::process::{Command, Stdio};

    const CHILD: &str = "SINOMO_TEST_SINGLE_ROUND_CRASH_INPUT";
    const MODE: &str = "SINOMO_TEST_SINGLE_ROUND_CRASH_SIDE";

    #[derive(serde::Serialize, serde::Deserialize)]
    struct Input {
        data: std::path::PathBuf,
        shard: DfsMetadataShardConfig,
        write_set: Option<crate::DfsMetadataShardWriteSet>,
        member: NodeId,
        command: crate::DfsMetadataJournalBatchCommand,
    }
    impl Input {
        fn deliver(
            &self,
            command: crate::DfsMetadataJournalBatchCommand,
        ) -> crate::DfsMetadataJournalBatchResponse {
            crate::process_cluster_dfs_metadata_journal_batch_with_replica_context_for_test(
                &SinomoDataDir::new(self.data.clone()),
                &self.shard.primary_node_id,
                command,
                crate::DfsMetadataReplicaShardContext {
                    namespace_catalog: None,
                    local_node_id: self.member.clone(),
                    shard: self.shard.clone(),
                    pending_membership_handoff: None,
                    write_set: self.write_set.clone(),
                },
            )
            .unwrap()
        }
    }
    if let Some(input) = std::env::var_os(CHILD) {
        let input: Input = serde_json::from_slice(&std::fs::read(input).unwrap()).unwrap();
        HOLDER_SYNC_HOOK.set(Some(|point| {
            let content_first = std::env::var(MODE).unwrap() == "content";
            match (content_first, point) {
                (true, HolderSyncPoint::BeforeJournal)
                | (false, HolderSyncPoint::BeforeContent) => loop {
                    std::thread::park();
                },
                (true, HolderSyncPoint::AfterContent) | (false, HolderSyncPoint::AfterJournal) => {
                    std::process::exit(73)
                }
                _ => {}
            }
        }));
        panic!(
            "replica returned without exercising the fresh overlap: {:?}",
            input.deliver(input.command.clone())
        );
    }

    for side in ["content", "journal"] {
        let label = format!("native-holder-prepare-crash-{side}");
        let (mut runtime, config) = shard(&label);
        let primary = &config.primary_node_id;
        let member = &config.replica_node_ids[0];
        let path = "/services/single/crash.bin";
        let bytes = b"one exact write across both crash windows";
        let record = change_its_named_member_never_received(&runtime, &config, path, &label, bytes);
        let cut = record_from(&runtime, &config, primary);
        runtime.stop_node(member).unwrap();
        let (command, confirmation) = probe_command(
            &runtime,
            &config,
            member,
            &record,
            &label,
            true,
            Some(bytes),
        );
        let cut_epoch = cut.shard.epoch;
        let mut input = Input {
            data: runtime.data_dir(member).root(),
            write_set: cut.write_set_state().switched().cloned(),
            shard: cut.shard,
            member: member.clone(),
            command,
        };
        // Align the durable prefix to the actual prepare's predecessor. A
        // catch-up batch has deliberately serial persistence.
        let batch = &mut input.command.batch;
        let prepare = batch
            .journal_frames
            .pop()
            .expect("member lacks the hidden preparation");
        assert_eq!(prepare.sequence, record.digest.prepare_sequence);
        if let Some(last) = batch.journal_frames.last() {
            let older = crate::DfsMetadataJournalFrameBatch {
                shard_id: batch.shard_id.clone(),
                next_after_sequence: last.sequence,
                journal_frames: std::mem::take(&mut batch.journal_frames),
            };
            let replay = crate::metadata_replication::dfs_metadata_durable_journal_batch_command(
                primary,
                member,
                &config.file_system_id,
                cut_epoch,
                older,
                false,
            );
            assert_eq!(
                input.deliver(replay).result,
                crate::DfsMetadataJournalBatchResult::Applied
            );
        }
        input.command.batch.journal_frames.push(prepare);
        let dir = sinomo_testdir::TestDir::new(&label);
        let input_path = dir.path().join("input.json");
        std::fs::write(&input_path, serde_json::to_vec(&input).unwrap()).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "control_plane::write_set::single_round_native_tests::holder_overlap::native_holder_prepare_crash_between_flushes", "--nocapture"])
            .env(CHILD, &input_path).env(MODE, side)
            .stdout(Stdio::null()).spawn().unwrap();
        let deadline = Instant::now() + EVENT_BOUND;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("replica missed the {side}-first crash boundary");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(status.code(), Some(73));
        assert_eq!(holds_content(&runtime, member, &record), side == "content");
        let mut ask = input.command.clone();
        ask.batch.journal_frames.clear();
        let probe = ask.authority_probe.as_mut().unwrap();
        probe.holder_content = None;
        probe.holder_statement = true;
        let before_retry = input.deliver(ask);
        if side == "journal" {
            assert_eq!(
                before_retry.result,
                crate::DfsMetadataJournalBatchResult::Applied
            );
            assert!(before_retry.holder_content_missing);
            // Incorrect carried bytes cannot turn the journal witness into a content receipt.
            let mut bad = input.command.clone();
            let probe = bad.authority_probe.as_mut().unwrap();
            probe.holder_statement = true;
            probe.holder_content.as_mut().unwrap().bytes = bytes::Bytes::from_static(b"wrong");
            let bad = input.deliver(bad);
            assert_eq!(bad.result, crate::DfsMetadataJournalBatchResult::Applied);
            assert!(bad.holder_content_missing);
        } else {
            assert_ne!(
                before_retry.result,
                crate::DfsMetadataJournalBatchResult::Applied
            );
            assert!(before_retry.verified_authority_probe_id.is_none());
            crate::metadata_journal::fail_replayed_frame_append_after_segments_for_test(1);
            let failed = input.deliver(input.command.clone());
            assert_ne!(failed.result, crate::DfsMetadataJournalBatchResult::Applied);
            assert!(failed.verified_authority_probe_id.is_none());
        }
        for _ in 0..2 {
            let ack = input.deliver(input.command.clone());
            assert_eq!(ack.result, crate::DfsMetadataJournalBatchResult::Applied);
            assert_eq!(ack.verified_authority_probe_id, confirmation);
            assert!(!ack.holder_content_missing);
        }
        assert!(holds_content(&runtime, member, &record));
        runtime.reopen_node(member.clone()).unwrap();
        let stat = write(
            &runtime,
            primary,
            path,
            bytes,
            options(&[primary, member]),
            &label,
        )
        .unwrap();
        let committed = change(&runtime, primary, &config, &label);
        assert_eq!(committed.digest, record.digest);
        assert_eq!(committed.status, DfsPreparedOperationStatus::Committed);
        let (read_stat, data) = read(&runtime, member, path);
        assert_eq!(stat.version, read_stat.version);
        assert_eq!(data, bytes);
        runtime.close().unwrap();
    }
}
