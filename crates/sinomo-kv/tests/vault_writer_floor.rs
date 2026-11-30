//! Cold-open, election and replication compatibility at the actual Raft file boundary.
use serde::{Deserialize, Serialize};
use serde_json::json;
use sinomo_kv::*;
use sinomo_node::NodeId;

const PROVIDERS: &str = "/config/lm/providers";
fn id(name: &str) -> NodeId {
    NodeId::from_legacy_named(name).unwrap()
}
fn document(inline: bool) -> Vec<u8> {
    let mut account =
        json!({"provider":"openai","account":"work","credential_ref":"opaque-fixture"});
    if inline {
        account["api_key"] = "synthetic-old-writer-value".into();
    }
    encode_kv_value(
        &json!({"key":"lm.providers","value":{"accounts":[account]},"updated_at":"fixture"}),
    )
    .unwrap()
}
#[derive(Deserialize)]
#[allow(dead_code)]
struct LegacyHardState {
    current_term: u64,
    commit_index: u64,
}
#[derive(Deserialize)]
#[allow(dead_code)]
struct LegacySnapshot {
    kv: KvSnapshot,
}
#[derive(Serialize)]
struct LegacyVote {
    term: u64,
    candidate_id: NodeId,
    last_log_index: u64,
    last_log_term: u64,
}
#[derive(Serialize)]
struct LegacyAppend {
    term: u64,
    leader_id: NodeId,
    prev_log_index: u64,
    prev_log_term: u64,
    entries: Vec<KvLogEntry>,
    leader_commit: u64,
}

#[test]
fn cutover_is_revision_checked_and_a_downgrade_cannot_open_compacted_state_or_win_an_election() {
    let dir = sinomo_testdir::TestDir::new("vault-writer-floor");
    let paths = ClusterKvPaths::new(dir.path());
    let local = id("new-writer");
    let wal = paths.raft_wal_paths(&local);
    let raft = paths.raft_store();
    let mut node = raft.open_node(&local).unwrap();
    node.become_leader(1).unwrap();
    let legacy = KvCommand::Op(KvOp::Put {
        key: PROVIDERS.into(),
        value: document(true),
        lease_id: None,
    });
    let first = node.append_local_command(1, legacy.clone()).unwrap();
    node.commit_to(first.index).unwrap();
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use ring::signature::{Ed25519KeyPair, KeyPair};
    let cluster = id("vault-cluster");
    let other = id("second-voter");
    let voters = [local.clone(), other.clone()];
    let mut keys = Vec::new();
    let mut witnesses = Vec::new();
    for (i, voter) in voters.iter().enumerate() {
        let signer = Ed25519KeyPair::from_seed_unchecked(&[i as u8 + 1; 32]).unwrap();
        let member = sinomo_base::ClusterMemberRecord::local_voter(
            cluster.clone(),
            voter.clone(),
            "fixture",
            URL_SAFE_NO_PAD.encode(signer.public_key().as_ref()),
            time::OffsetDateTime::UNIX_EPOCH,
        );
        let key = sinomo_node::cluster_member_key(voter);
        let entry = node
            .append_local_command(
                1,
                KvCommand::Op(KvOp::put_serde(key.clone(), &member, None).unwrap()),
            )
            .unwrap();
        node.commit_to(entry.index).unwrap();
        witnesses.push(KvCompare::ModifyRevisionEquals {
            key: key.clone(),
            revision: node.store().get(&key).unwrap().modify_revision,
        });
        keys.push(signer);
    }
    let config_key = cluster_kv_raft_config_key();
    let config = ClusterKvRaftConfigRecord {
        cluster_id: cluster.clone(),
        term: 1,
        kv_revision: 0,
        voters: voters.to_vec(),
        learners: vec![],
        non_voting: vec![],
        updated_at: time::OffsetDateTime::UNIX_EPOCH,
    };
    let entry = node
        .append_local_command(
            1,
            KvCommand::Op(KvOp::put_serde(config_key.clone(), &config, None).unwrap()),
        )
        .unwrap();
    node.commit_to(entry.index).unwrap();
    let source = node.store().get(PROVIDERS).unwrap();
    let mut cutover = vault_cutover_transaction(
        node.store().get(&config_key).unwrap(),
        Some(source),
        document(false),
        witnesses,
    )
    .unwrap();
    let before = node.last_log_index();
    assert!(
        node.append_local_command(1, KvCommand::Txn(cutover.clone()))
            .is_err()
    );
    let msg = vault_voter_signing_message(&vault_cutover_digest(&cluster, &cutover).unwrap());
    let proofs: Vec<_> = voters
        .iter()
        .zip(&keys)
        .map(|(voter, key)| VaultVoterAttestation {
            voter: voter.clone(),
            signature: key.sign(&msg).as_ref().to_vec(),
        })
        .collect();
    attach_vault_voter_attestations(&mut cutover, vec![proofs[0].clone()]).unwrap();
    assert!(
        node.append_local_command(1, KvCommand::Txn(cutover.clone()))
            .is_err()
    );
    let mut forged = proofs.clone();
    forged[1].signature = keys[0].sign(&msg).as_ref().to_vec();
    attach_vault_voter_attestations(&mut cutover, forged).unwrap();
    assert!(
        node.append_local_command(1, KvCommand::Txn(cutover.clone()))
            .is_err()
    );
    attach_vault_voter_attestations(&mut cutover, proofs).unwrap();
    let mut changed = cutover.clone();
    if let KvOp::Put { value, .. } = &mut changed.success[0] {
        *value = encode_kv_value(&json!({"key":"lm.providers","value":{"accounts":[]}})).unwrap();
    }
    assert!(
        node.append_local_command(1, KvCommand::Txn(changed))
            .is_err()
    );
    assert_eq!(node.last_log_index(), before);
    assert!(decode_kv_value::<LegacyHardState>(&std::fs::read(&wal.hard_state).unwrap()).is_ok());
    let last = node
        .append_local_command(1, KvCommand::Txn(cutover))
        .unwrap();
    // A follower that has acknowledged the cutover entry can go offline before learning its commit.
    assert!(decode_kv_value::<LegacyHardState>(&std::fs::read(&wal.hard_state).unwrap()).is_err());
    assert!(node.append_local_command(1, legacy.clone()).is_err());
    node.commit_to(last.index).unwrap();
    assert_eq!(node.store().get(PROVIDERS).unwrap().value, document(false));
    assert!(node.store().get(VAULT_WRITER_FLOOR_KEY).is_some());
    let snapshot = node.save_snapshot().unwrap();
    assert!(decode_kv_value::<LegacySnapshot>(&std::fs::read(&wal.snapshot).unwrap()).is_err());
    drop(node);
    let mut reopened = raft.open_node(&local).unwrap();
    assert!(reopened.hard_state().vault_writer_required);
    let term = reopened.hard_state().current_term;
    let before = reopened.last_log_index();
    let voter: RaftRequestVoteRequest = decode_kv_value(
        &encode_kv_value(&LegacyVote {
            term: term + 10,
            candidate_id: id("old"),
            last_log_index: before,
            last_log_term: term,
        })
        .unwrap(),
    )
    .unwrap();
    assert_eq!(voter.writer_protocol, RaftWriterProtocol::Legacy);
    assert!(reopened.request_vote(voter).is_err());
    let old_append: RaftAppendEntriesRequest = decode_kv_value(
        &encode_kv_value(&LegacyAppend {
            term: term + 11,
            leader_id: id("old"),
            prev_log_index: before,
            prev_log_term: term,
            entries: vec![],
            leader_commit: before,
        })
        .unwrap(),
    )
    .unwrap();
    assert!(reopened.append_entries(old_append).is_err());
    assert_eq!(reopened.hard_state().current_term, term);
    assert!(reopened.append_local_command(term, legacy).is_err());
    assert!(
        reopened
            .append_local_command(
                term,
                KvCommand::Op(KvOp::DeletePrefix {
                    prefix: "/cluster".into()
                })
            )
            .is_err()
    );
    assert_eq!(reopened.last_log_index(), before);
    let mut new_replica = raft.open_node(&id("new-replica")).unwrap();
    new_replica.restore_snapshot(snapshot).unwrap();
    assert!(new_replica.hard_state().vault_writer_required);
    assert!(
        decode_kv_value::<LegacyHardState>(&std::fs::read(&new_replica_paths(&paths)).unwrap())
            .is_err()
    );
}
fn new_replica_paths(paths: &ClusterKvPaths) -> std::path::PathBuf {
    paths.raft_wal_paths(&id("new-replica")).hard_state
}

#[test]
fn guarded_configuration_rejects_both_branches_and_secret_value_comparisons() {
    let mut store = InProcessKvStore::new();
    let config_key = cluster_kv_raft_config_key();
    store
        .put_serde(config_key.clone(), &"fixture", None)
        .unwrap();
    let c = store.get(&config_key).unwrap();
    let tx = vault_cutover_transaction(&c, None, document(false), vec![]).unwrap();
    assert!(store.txn(tx).unwrap().succeeded);
    let raw = KvOp::Put {
        key: PROVIDERS.into(),
        value: document(true),
        lease_id: None,
    };
    let unsafe_tx = KvTxn {
        compares: vec![],
        success: vec![],
        failure: vec![raw],
    };
    assert!(store.txn(unsafe_tx).is_err());
    assert!(
        store
            .txn(KvTxn {
                compares: vec![KvCompare::ValueEquals {
                    key: PROVIDERS.into(),
                    value: document(true)
                }],
                success: vec![],
                failure: vec![]
            })
            .is_err()
    );
    assert!(store.delete(VAULT_WRITER_FLOOR_KEY).is_err());
    assert!(
        store
            .put_serde("/config/unrelated", &"allowed", None)
            .is_ok()
    );
}

#[test]
fn a_sealed_sender_cannot_count_votes_or_append_acknowledgments_from_an_old_peer() {
    #[derive(Deserialize)]
    struct LegacyTerm {
        #[allow(dead_code)]
        term: u64,
    }
    let mut vote = RaftRequestVoteRequest {
        writer_protocol: RaftWriterProtocol::VaultV1,
        term: 4,
        candidate_id: id("sealed"),
        last_log_index: 19,
        last_log_term: 4,
    };
    assert!(decode_kv_value::<LegacyTerm>(&encode_kv_value(&vote).unwrap()).is_ok());
    vote.writer_protocol = RaftWriterProtocol::VaultV1Required;
    let sealed_vote = encode_kv_value(&vote).unwrap();
    assert!(decode_kv_value::<LegacyTerm>(&sealed_vote).is_err());
    assert_eq!(
        decode_kv_value::<RaftRequestVoteRequest>(&sealed_vote).unwrap(),
        vote
    );
    let append = RaftAppendEntriesRequest {
        writer_protocol: vote.writer_protocol,
        term: 4,
        leader_id: id("sealed"),
        prev_log_index: 19,
        prev_log_term: 4,
        entries: vec![],
        leader_commit: 19,
    };
    let sealed_append = encode_kv_value(&append).unwrap();
    assert!(decode_kv_value::<LegacyTerm>(&sealed_append).is_err());
    assert_eq!(
        decode_kv_value::<RaftAppendEntriesRequest>(&sealed_append).unwrap(),
        append
    );
}

#[test]
fn a_rotated_source_cannot_be_replaced_by_an_earlier_import() {
    let mut store = InProcessKvStore::new();
    let config_key = cluster_kv_raft_config_key();
    store
        .put_serde(config_key.clone(), &"test voters", None)
        .unwrap();
    store
        .apply_command(KvCommand::Op(KvOp::Put {
            key: PROVIDERS.into(),
            value: document(true),
            lease_id: None,
        }))
        .unwrap();
    let original = store.get(PROVIDERS).unwrap();
    let old = vault_cutover_transaction(
        store.get(&config_key).unwrap(),
        Some(original),
        document(false),
        vec![],
    )
    .unwrap();
    let concurrent=encode_kv_value(&json!({"key":"lm.providers","value":{"accounts":[{"provider":"openai","api_key":"later synthetic credential"}]}})).unwrap();
    store
        .apply_command(KvCommand::Op(KvOp::Put {
            key: PROVIDERS.into(),
            value: concurrent.clone(),
            lease_id: None,
        }))
        .unwrap();
    assert!(!store.txn(old).unwrap().succeeded);
    assert!(store.get(VAULT_WRITER_FLOOR_KEY).is_none());
    assert_eq!(store.get(PROVIDERS).unwrap().value, concurrent);
}
