use crate::{
    ReplicaStore, Recipient,
    service::{VaultService, renewal_test_service},
    renewal::tests::Authority,
};
use sinomo_core::{
    Id, ClusterBootstrapState, ClusterMemberRecord,
    local::SinomoDataDir,
    network::ClusterPaths,
    node::{cluster_member_key, load_or_create_main_node_identity},
};
use std::sync::Arc;
pub(crate) struct Node {
    _root: tempfile::TempDir,
    pub(crate) node: Id,
    pub(crate) local: Recipient,
    pub(crate) store: ReplicaStore,
    pub(crate) service: VaultService,
}
pub(crate) fn node(db: Arc<Authority>, cluster: &Id) -> Node {
    let root = tempfile::tempdir().unwrap();
    let data = SinomoDataDir::new(root.path());
    let identity = load_or_create_main_node_identity(&data.root()).unwrap();
    let node = Id::generate();
    let at = time::OffsetDateTime::UNIX_EPOCH;
    let member = ClusterMemberRecord::local_voter(
        cluster.clone(),
        node.clone(),
        "fixture",
        identity.public_key.clone(),
        at,
    );
    db.0.lock()
        .unwrap()
        .put_serde(cluster_member_key(&node), &member, None)
        .unwrap();
    sinomo_core::cluster::write_cluster_state(
        &ClusterPaths::new(&data),
        &ClusterBootstrapState {
            cluster_id: cluster.clone(),
            cluster_name: "recovery".into(),
            local_node_id: node.clone(),
            local_node_display_name: "fixture".into(),
            term: 1,
            kv_revision: 1,
            members: vec![member],
            initialized_at: at,
            updated_at: at,
        },
    )
    .unwrap();
    let mut store = ReplicaStore::new(&data);
    let wrapping_key = store.initialize(b"synthetic local passphrase").unwrap();
    store.enroll(cluster, &node, &identity.public_key).unwrap();
    let mut local = Recipient {
        wrapping_key,
        member_key: identity.public_key.clone(),
        enrollment_signature: vec![],
    };
    local.enrollment_signature = identity
        .key_pair()
        .unwrap()
        .sign(&local.enrollment_message(cluster, &node).unwrap())
        .as_ref()
        .to_vec();
    let mut live = ReplicaStore::new(&data);
    live.unlock(b"synthetic local passphrase").unwrap();
    let mut service = renewal_test_service(
        data,
        live,
        Arc::new(|_, _| panic!("unexpected upstream credential refresh")),
    );
    service.cluster = Some(db);
    Node {
        _root: root,
        node,
        local,
        store,
        service,
    }
}
