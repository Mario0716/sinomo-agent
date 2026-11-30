use super::*;
use crate::{Recipient, Placement, service::renewal_test_service};
use sinomo_core::{ClusterMemberRecord, local::SinomoDataDir, kv::*, service::ServiceError};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

#[derive(Default)]
pub(crate) struct Authority(pub(crate) Mutex<InProcessKvStore>);
type Reply<'a, T> = Pin<Box<dyn Future<Output = std::result::Result<T, ServiceError>> + Send + 'a>>;
fn proof(revision: KvRevision) -> KvAuthorityProof {
    KvAuthorityProof {
        term: 1,
        commit_index: revision.0,
        revision,
        basis: KvAuthorityBasis::CurrentTermQuorum {
            voter_acks: 1,
            required_quorum: 1,
        },
    }
}
impl ClusterAccess for Authority {
    fn kv_get_local(
        &self,
        _: &str,
    ) -> std::result::Result<KvLocalRead<Option<KvEntry>>, ServiceError> {
        panic!("local read cannot authorize refresh")
    }
    fn kv_range_prefix_local(
        &self,
        _: &str,
    ) -> std::result::Result<KvLocalRead<Vec<KvEntry>>, ServiceError> {
        panic!("local read cannot authorize refresh")
    }
    fn kv_get_authoritative_async<'a>(
        &'a self,
        key: &'a str,
    ) -> Reply<'a, KvAuthoritativeRead<Option<KvEntry>>> {
        Box::pin(async move {
            let db = self.0.lock().unwrap();
            Ok(KvAuthoritativeRead {
                value: db.get(key).cloned(),
                authority: proof(db.revision()),
            })
        })
    }
    fn kv_get_authoritative_exact_set_async<'a>(
        &'a self,
        keys: Vec<String>,
    ) -> Reply<'a, KvAuthoritativeRead<Vec<Option<KvEntry>>>> {
        Box::pin(async move {
            let db = self.0.lock().unwrap();
            Ok(KvAuthoritativeRead {
                value: keys.iter().map(|k| db.get(k).cloned()).collect(),
                authority: proof(db.revision()),
            })
        })
    }
    fn kv_range_prefix_authoritative_async<'a>(
        &'a self,
        _: String,
    ) -> Reply<'a, KvAuthoritativeRead<Vec<KvEntry>>> {
        panic!("unexpected scan")
    }
    fn kv_commit_async<'a>(&'a self, request: KvTxnRequest) -> Reply<'a, ClusterKvTxnCommitResult> {
        Box::pin(async move {
            let digest = kv_command_digest(&KvCommand::Txn(request.txn.clone()))?;
            let mut db = self.0.lock().unwrap();
            let result = db.txn(request.txn)?;
            Ok(ClusterKvTxnCommitResult {
                request_id: request.request_id,
                command_digest: digest,
                snapshot: db.snapshot()?,
                authority: proof(result.revision),
                txn_response: Some(result),
                replayed_committed_request: false,
            })
        })
    }
}
struct Fixture {
    _root: tempfile::TempDir,
    service: VaultService,
    db: Authority,
    local: Id,
    cluster: Id,
    reference: ItemRef,
    base: Revision,
    head: KvEntry,
    key: String,
}
impl Fixture {
    async fn new(refresher: Arc<crate::CredentialRefresher>) -> Self {
        let root = tempfile::tempdir().unwrap();
        let data = SinomoDataDir::new(root.path());
        let db = Authority::default();
        let node = Id::generate();
        let cluster = Id::generate();
        let key = load_or_create_main_node_identity(&data.root())
            .unwrap()
            .public_key;
        db.0.lock()
            .unwrap()
            .put_serde(
                sinomo_core::node::cluster_member_key(&node),
                &ClusterMemberRecord::local_voter(
                    cluster.clone(),
                    node.clone(),
                    "holder",
                    key.clone(),
                    time::OffsetDateTime::UNIX_EPOCH,
                ),
                None,
            )
            .unwrap();
        let mut store = ReplicaStore::new(&data);
        let recipient = Recipient {
            wrapping_key: store.initialize(b"fixture").unwrap(),
            member_key: key.clone(),
            enrollment_signature: vec![],
        };
        store.enroll(&cluster, &node, &key).unwrap();
        let reference = ItemRef::new(&store).unwrap();
        let predecessor = authority::reserve(&db, &reference).await.unwrap();
        let placement = Placement {
            cluster: cluster.clone(),
            item: reference.item.clone(),
            owner_key: reference.owner_key,
            revision: 2,
            recipients: [(node.clone(), recipient)].into(),
        };
        let (base, envelope) = placement
            .encrypt(&Item {
                module_owner: None,
                label: "subscription".into(),
                value: SecretValue::new("old".into()),
                renewal: Some(vault::RenewalProtocol::Codex),
                grants: Default::default(),
            })
            .unwrap();
        store.accept(&node, &base, &envelope).unwrap();
        authority::publish(
            &db,
            &cluster,
            &reference,
            &predecessor,
            &store.signer().unwrap(),
            Some(base.clone()),
        )
        .await
        .unwrap();
        let (head, _) = authority::resolve(&db, &cluster, &reference, &node, None)
            .await
            .unwrap();
        Self {
            _root: root,
            service: renewal_test_service(data, store, refresher),
            db,
            local: node,
            cluster,
            reference,
            base,
            head,
            key,
        }
    }
}
#[tokio::test]
async fn concurrent_refresh_consumes_the_upstream_token_once_and_survives_restart() {
    let count = Arc::new(AtomicUsize::new(0));
    let counter = count.clone();
    let f = Fixture::new(Arc::new(move |_, token| {
        assert_eq!(token.expose_secret(), "old");
        counter.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            tokio::task::yield_now().await;
            Ok(SecretValue::new("new".into()))
        })
    }))
    .await;
    let (slot, old) = f
        .service
        .effective_token(&f.db, &f.reference, &f.local, &f.head, &f.base, None)
        .await
        .unwrap();
    let attempt = || {
        f.service.renew(
            &f.db,
            &f.reference,
            &f.head,
            &f.base,
            &slot,
            &old,
            &f.local,
            &f.key,
            &f.local,
        )
    };
    let (first, second) = tokio::join!(attempt(), attempt());
    assert_ne!(first.is_ok(), second.is_ok());
    assert_eq!(count.load(Ordering::SeqCst), 1);
    {
        let mut live = f.service.live.lock().unwrap();
        live.store.lock();
        live.store = ReplicaStore::new(&f.service.data);
        live.store.unlock(b"fixture").unwrap();
    }
    assert_eq!(
        f.service
            .effective_token(&f.db, &f.reference, &f.local, &f.head, &f.base, None)
            .await
            .unwrap()
            .1
            .expose_secret(),
        "new"
    );
}
#[tokio::test]
async fn revoked_epoch_rejects_a_late_refresh() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    let enter = entered.clone();
    let done = finish.clone();
    let f = Fixture::new(Arc::new(move |_, _| {
        let done = done.clone();
        enter.notify_one();
        Box::pin(async move {
            done.notified().await;
            Ok(SecretValue::new("late".into()))
        })
    }))
    .await;
    let (slot, old) = f
        .service
        .effective_token(&f.db, &f.reference, &f.local, &f.head, &f.base, None)
        .await
        .unwrap();
    let (_, result) = tokio::join!(
        async {
            entered.notified().await;
            let signer = f.service.live.lock().unwrap().store.signer().unwrap();
            authority::publish(&f.db, &f.cluster, &f.reference, &f.head, &signer, None)
                .await
                .unwrap();
            finish.notify_one();
        },
        f.service.renew(
            &f.db,
            &f.reference,
            &f.head,
            &f.base,
            &slot,
            &old,
            &f.local,
            &f.key,
            &f.local
        )
    );
    assert!(result.is_err());
    assert!(
        authority::resolve(&f.db, &f.cluster, &f.reference, &f.local, None)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn interrupted_refresh_can_only_finish_from_its_durable_receipt() {
    let f = Fixture::new(Arc::new(|_, _| {
        panic!("recovery submitted a second refresh")
    }))
    .await;
    let (initial, _) = f
        .service
        .effective_token(&f.db, &f.reference, &f.local, &f.head, &f.base, None)
        .await
        .unwrap();
    let op = Id::generate();
    f.service
        .write_slot(
            &f.db,
            &f.reference,
            &f.head,
            &f.base,
            &initial,
            State::Refreshing {
                operation: op.clone(),
            },
            &f.local,
        )
        .await
        .unwrap();
    assert!(matches!(
        f.service
            .effective_token(&f.db, &f.reference, &f.local, &f.head, &f.base, None)
            .await,
        Err(Error::RefreshPending)
    ));
    let item = Item {
        module_owner: None,
        renewal: f.base.renewal,
        label: String::new(),
        grants: Default::default(),
        value: SecretValue::new("recovered fixture".into()),
    };
    let (revision, envelope) = f.base.placement.encrypt(&item).unwrap();
    {
        let mut live = f.service.live.lock().unwrap();
        live.store
            .accept_with_refresh_receipt(&f.local, &revision, &envelope, Some(&op))
            .unwrap();
        live.store = ReplicaStore::new(&f.service.data);
        live.store.unlock(b"fixture").unwrap();
    }
    let (_, token) = f
        .service
        .effective_token(&f.db, &f.reference, &f.local, &f.head, &f.base, None)
        .await
        .unwrap();
    assert_eq!(token.expose_secret(), "recovered fixture");
}

#[tokio::test]
async fn lost_upstream_reply_requires_reconnection() {
    let f = Fixture::new(Arc::new(|_, _| {
        Box::pin(async { Err(CredentialEffectError::Uncertain) })
    }))
    .await;
    let (initial, token) = f
        .service
        .effective_token(&f.db, &f.reference, &f.local, &f.head, &f.base, None)
        .await
        .unwrap();
    assert!(matches!(
        f.service
            .renew(
                &f.db,
                &f.reference,
                &f.head,
                &f.base,
                &initial,
                &token,
                &f.local,
                &f.key,
                &f.local
            )
            .await,
        Err(Error::UnknownOutcome)
    ));
    assert!(matches!(
        f.service
            .effective_token(&f.db, &f.reference, &f.local, &f.head, &f.base, None)
            .await,
        Err(Error::Reauthenticate)
    ));
}
