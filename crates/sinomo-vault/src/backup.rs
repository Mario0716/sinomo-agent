//! An owner signs both the backup and a tombstone for each exact source version.
//! A recovery transaction retires those originals while publishing grantless
//! replacements. This keeps a rotating token under a single authority.
use crate::{
    Error, Item, ItemRef, Placement, PlacementExt, Recipient, ReplicaStore, Result, SecretValue,
    authority::{self, ItemRefExt},
    service::VaultService,
};
use age::x25519;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::signature::{self, KeyPair};
use serde::{Deserialize, Serialize};
use sinomo_core::{
    Id,
    kv::{KvCompare, KvEntry, KvOp, KvTxn, KvTxnRequest},
    node::cluster_member_key,
    service::ClusterAccess,
};
use zeroize::Zeroizing;
use std::collections::BTreeSet;

const LIMIT: usize = 6 * 1024 * 1024;
#[derive(Serialize, Deserialize)]
struct RestoreReceipt {
    node: Id,
    target: ItemRef,
}

#[derive(Serialize, Deserialize)]
struct Backup {
    format: u8,
    cluster: Id,
    id: Id,
    owner: [u8; 32],
    records: Vec<Record>,
}
#[derive(Serialize, Deserialize)]
struct Record {
    source: ItemRef,
    head: u64,
    token: Option<u64>,
    tombstone: String,
    item: Item,
}
#[derive(Serialize, Deserialize)]
struct Signed {
    backup: Backup,
    signature: Vec<u8>,
}
fn message(body: &Backup) -> Result<Zeroizing<Vec<u8>>> {
    serde_json::to_vec(&("sinomo.vault.recovery.v1", body))
        .map(Zeroizing::new)
        .map_err(|_| Error::Invalid)
}
fn stamp(e: &KvEntry) -> KvCompare {
    KvCompare::ModifyRevisionEquals {
        key: e.key.clone(),
        revision: e.modify_revision,
    }
}
impl VaultService {
    pub(crate) async fn export_archive(
        &self,
        db: &dyn ClusterAccess,
        store: &ReplicaStore,
        mut refs: Vec<ItemRef>,
        recipient: &str,
    ) -> Result<String> {
        let recipient: x25519::Recipient =
            recipient.parse().map_err(|_| Error::InvalidRecipient)?;
        let (cluster, node) = self.local_ids()?;
        let signer = store.signer()?;
        let owner = signer
            .public_key()
            .as_ref()
            .try_into()
            .map_err(|_| Error::Crypto)?;
        if refs.is_empty() {
            refs = authority::heads(db, &cluster)
                .await?
                .into_iter()
                .filter_map(|(r, head)| (r.owner_key == owner && head.is_some()).then_some(r))
                .collect();
        }
        let mut seen = BTreeSet::new();
        let mut records = Vec::new();
        let mut observed = Vec::new();
        let mut size = 0usize;
        for r in refs {
            if r.owner_key != owner || !seen.insert(r.key()) {
                return Err(Error::Denied);
            }
            let (head, rev) = authority::resolve(db, &cluster, &r, &node, None).await?;
            observed.push((head.key.clone(), head.modify_revision));
            let mut item = store.item(&node, &rev)?;
            let token = if rev.renewal.is_some() {
                let (slot, value) = self
                    .effective_token(db, &r, &node, &head, &rev, Some(store))
                    .await?;
                observed.push((slot.key, slot.modify_revision));
                item.value = value;
                Some(slot.modify_revision.0)
            } else {
                None
            };
            item.grants.clear();
            if let Some(owner) = item.module_owner.as_mut()
                && let Some(recipient) = &owner.isolated_recipient
                && !owner.recovery_sealed
            {
                let key: x25519::Recipient =
                    recipient.parse().map_err(|_| Error::InvalidRecipient)?;
                let bytes = Zeroizing::new(
                    STANDARD
                        .decode(item.value.expose_secret())
                        .map_err(|_| Error::Crypto)?,
                );
                item.value = SecretValue::new(
                    STANDARD.encode(age::encrypt(&key, &bytes).map_err(|_| Error::Crypto)?),
                );
                owner.recovery_sealed = true;
            }
            size = size
                .checked_add(item.value.expose_secret().len())
                .ok_or(Error::Invalid)?;
            if size > LIMIT {
                return Err(Error::BackupLimit);
            }
            let retire = authority::prepare_publish(&cluster, &r, &head, &signer, None, None)?;
            let Some(KvOp::Put { value, .. }) = retire.success.first() else {
                return Err(Error::Invalid);
            };
            records.push(Record {
                source: r,
                head: head.modify_revision.0,
                token,
                tombstone: STANDARD.encode(value),
                item,
            });
        }
        if records.is_empty() {
            return Err(Error::MissingRevision);
        }
        // Prove that all of the exported values coexisted at a single read barrier.
        let rows = db
            .kv_get_authoritative_exact_set_async(
                observed.iter().map(|(key, _)| key.clone()).collect(),
            )
            .await
            .map_err(|_| Error::Stale)?
            .value;
        if rows.len() != observed.len()
            || rows.iter().zip(&observed).any(|(entry, (key, revision))| {
                entry
                    .as_ref()
                    .is_none_or(|e| &e.key != key || &e.modify_revision != revision)
            })
        {
            return Err(Error::SourceChanged);
        }
        let backup = Backup {
            format: 1,
            cluster,
            id: Id::generate(),
            owner,
            records,
        };
        let sig = signer.sign(&message(&backup)?);
        let bytes = Zeroizing::new(
            serde_json::to_vec(&Signed {
                backup,
                signature: sig.as_ref().into(),
            })
            .map_err(|_| Error::Invalid)?,
        );
        if bytes.len() > LIMIT {
            return Err(Error::BackupLimit);
        }
        Ok(STANDARD.encode(age::encrypt(&recipient, &bytes).map_err(|_| Error::Crypto)?))
    }
    pub(crate) async fn restore_archive(
        &self,
        db: &dyn ClusterAccess,
        store: &ReplicaStore,
        approved: &Id,
        local: Recipient,
        archive: &str,
        recovery: &SecretValue,
    ) -> Result<Vec<(ItemRef, ItemRef)>> {
        let (cluster, node) = self.local_ids()?;
        if &node != approved || archive.len() > LIMIT * 2 {
            return Err(Error::Denied);
        }
        store.check_enrollment(&cluster, &node, &local.member_key)?;
        let recipients = [(node.clone(), local.clone())].into();
        authority::validate_recipients(db, &cluster, &recipients).await?;
        let member = db
            .kv_get_authoritative_async(&cluster_member_key(&node))
            .await
            .map_err(|_| Error::Stale)?
            .value
            .ok_or(Error::Denied)?;
        let membership: sinomo_core::ClusterMemberRecord =
            member.decode().map_err(|_| Error::Denied)?;
        if membership.node_id != node
            || membership.cluster_id != cluster
            || membership.node_public_key != local.member_key
            || !membership.state.is_authorized()
        {
            return Err(Error::Denied);
        }
        let key: x25519::Identity = recovery
            .expose_secret()
            .trim()
            .parse()
            .map_err(|_| Error::Crypto)?;
        let encrypted = STANDARD.decode(archive).map_err(|_| Error::Crypto)?;
        let raw = Zeroizing::new(age::decrypt(&key, &encrypted).map_err(|_| Error::Crypto)?);
        if raw.len() > LIMIT {
            return Err(Error::BackupLimit);
        }
        let signed: Signed = serde_json::from_slice(&raw).map_err(|_| Error::Crypto)?;
        let b = signed.backup;
        if b.format != 1 || b.cluster != cluster || b.records.is_empty() {
            return Err(Error::Denied);
        }
        signature::UnparsedPublicKey::new(&signature::ED25519, b.owner)
            .verify(&message(&b)?, &signed.signature)
            .map_err(|_| Error::Crypto)?;
        let signer = store.signer()?;
        let mut tx = KvTxn {
            compares: vec![stamp(&member)],
            success: vec![],
            failure: vec![],
        };
        let mut mapped = Vec::new();
        let mut seen = BTreeSet::new();
        let mut staged = Vec::new();
        for mut record in b.records {
            let old = &record.source;
            if old.owner_key != b.owner || !record.item.grants.is_empty() || !seen.insert(old.key())
            {
                return Err(Error::Invalid);
            }
            let source = db
                .kv_get_authoritative_async(&old.key())
                .await
                .map_err(|_| Error::Stale)?
                .value
                .ok_or(Error::Stale)?;
            let tag = format!("/vault/recoveries/{}/{}", b.id, old.item);
            let target = if let Some(owner) = record.item.module_owner.as_mut() {
                let permit = store.module_permit(&owner.module)?;
                let module = sinomo_module::parse_native_dylib_module_id(&owner.module)
                    .map_err(|_| Error::Denied)?;
                let image = sinomo_module::read_native_dylib_module_loader_state(
                    &self.data.root(),
                    &module,
                )
                .map_err(|_| Error::Stale)?
                .ok_or(Error::Denied)?;
                if image.content_hash != permit.artifact {
                    return Err(Error::Denied);
                }
                if permit.recipient != owner.isolated_recipient
                    && owner.isolated_recipient.is_some()
                {
                    return Err(Error::Denied);
                }
                owner.namespace = permit.namespace.clone();
                store.module_reference(
                    &permit.namespace,
                    owner.original_name.as_deref().unwrap_or(&record.item.label),
                    true,
                )?
            } else {
                store.restore_reference(&b.id, old)?
            };
            if target == *old {
                return Err(Error::RecoveryTarget);
            }
            if let Some(receipt) = db
                .kv_get_authoritative_async(&tag)
                .await
                .map_err(|_| Error::Stale)?
                .value
            {
                let prior: RestoreReceipt = receipt.decode().map_err(|_| Error::Stale)?;
                if (prior.node != node || prior.target != target)
                    || !authority::is_tombstone(&source, &cluster, old)?
                {
                    return Err(Error::Stale);
                }
                authority::resolve(db, &cluster, &target, &node, None).await?;
                mapped.push((old.clone(), target));
                continue;
            }
            if source.modify_revision.0 != record.head {
                return Err(Error::SourceChanged);
            }
            let original = authority::current(db, &cluster, old).await?;
            if original.renewal != record.item.renewal {
                return Err(Error::Stale);
            }
            let tombstone = STANDARD
                .decode(record.tombstone)
                .map_err(|_| Error::Crypto)?;
            authority::verify_recovery_tombstone(&source, &cluster, old, &tombstone)?;
            if let Some(version) = record.token {
                let key = crate::renewal::slot_key(old, original.placement.revision);
                let entry = db
                    .kv_get_authoritative_async(&key)
                    .await
                    .map_err(|_| Error::Stale)?
                    .value
                    .ok_or(Error::Stale)?;
                if entry.modify_revision.0 != version {
                    return Err(Error::SourceChanged);
                }
                tx.compares.push(stamp(&entry));
                tx.success.push(KvOp::Delete { key });
            } else if original.renewal.is_some() {
                return Err(Error::Invalid);
            }
            let pending = match db
                .kv_get_authoritative_async(&target.key())
                .await
                .map_err(|_| Error::Stale)?
                .value
            {
                Some(head) if head.version.0 == 1 => head,
                Some(_) => return Err(Error::RecoveryTarget),
                None => authority::reserve(db, &target).await?,
            };
            let placement = Placement {
                cluster: cluster.clone(),
                owner_key: target.owner_key,
                item: target.item.clone(),
                revision: 2,
                recipients: recipients.clone(),
            };
            let (rev, envelope) = placement.encrypt(&record.item)?;
            staged.push((rev.clone(), envelope));
            let update =
                authority::prepare_publish(&cluster, &target, &pending, &signer, Some(rev), None)?;
            tx.compares.extend(update.compares);
            tx.success.extend(update.success);
            tx.compares
                .extend([stamp(&source), KvCompare::Missing { key: tag.clone() }]);
            tx.success.push(KvOp::Put {
                key: old.key(),
                value: tombstone,
                lease_id: None,
            });
            tx.success.push(
                KvOp::put_serde(
                    tag,
                    &RestoreReceipt {
                        node: node.clone(),
                        target: target.clone(),
                    },
                    None,
                )
                .map_err(|_| Error::Invalid)?,
            );
            mapped.push((old.clone(), target));
        }
        if !tx.success.is_empty() {
            for (rev, envelope) in &staged {
                if let Err(error) = store.accept(&node, rev, envelope) {
                    for (r, _) in &staged {
                        store.discard_staged(r)?;
                    }
                    return Err(error);
                }
            }
            let result = db
                .kv_commit_compact_async(KvTxnRequest::generated(tx))
                .await
                .map_err(|_| Error::UnknownOutcome)?;
            match result.txn_response {
                Some(r) if r.succeeded => (),
                Some(_) => {
                    for (r, _) in &staged {
                        store.discard_staged(r)?;
                    }
                    return Err(Error::SourceChanged);
                }
                None => return Err(Error::UnknownOutcome),
            }
            self.wake.notify_one();
        }
        Ok(mapped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use age::secrecy::ExposeSecret;
    use crate::{renewal::tests::Authority, service::renewal_test_service, UseGrant};
    use sinomo_api::vault::{RenewalProtocol, records::GrantLifetime};
    use sinomo_core::{
        ClusterBootstrapState, ClusterMemberRecord, local::SinomoDataDir, network::ClusterPaths,
        node::load_or_create_main_node_identity,
    };
    use std::sync::Arc;
    struct Node {
        _root: tempfile::TempDir,
        node: Id,
        local: Recipient,
        store: ReplicaStore,
        service: VaultService,
    }
    fn node(db: Arc<Authority>, cluster: &Id) -> Node {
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
            Arc::new(|_, _| panic!("backup cannot refresh an upstream credential")),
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
    async fn create(db: &Authority, cluster: &Id, n: &Node) -> ItemRef {
        let source = ItemRef::new(&n.store).unwrap();
        let pending = authority::reserve(db, &source).await.unwrap();
        let placement = Placement {
            cluster: cluster.clone(),
            item: source.item.clone(),
            owner_key: source.owner_key,
            revision: 2,
            recipients: [(n.node.clone(), n.local.clone())].into(),
        };
        let grant = UseGrant {
            lifetime: GrantLifetime::Ongoing,
            workload: "component/fixture".into(),
            source_node: n.node.clone(),
            source_member_key: n.local.member_key.clone(),
            operation: "provider.codex.chat".into(),
            destination: "https://provider.invalid".into(),
        };
        let (base, envelope) = placement
            .encrypt(&Item {
                record: None,
                module_owner: None,
                renewal: Some(RenewalProtocol::Codex),
                label: "private backup label".into(),
                value: SecretValue::new("synthetic-refresh-value".into()),
                grants: [grant].into(),
            })
            .unwrap();
        n.store.accept(&n.node, &base, &envelope).unwrap();
        authority::publish(
            db,
            cluster,
            &source,
            &pending,
            &n.store.signer().unwrap(),
            Some(base),
        )
        .await
        .unwrap();
        source
    }
    #[tokio::test]
    async fn replacement_needs_an_independent_key_and_live_approval_and_retires_exactly_one_refresh_authority()
     {
        let db = Arc::new(Authority::default());
        let cluster = Id::generate();
        let a = node(db.clone(), &cluster);
        let b = node(db.clone(), &cluster);
        let source = create(&db, &cluster, &a).await;
        let recovery = x25519::Identity::generate();
        let archive = a
            .service
            .export_archive(
                db.as_ref(),
                &a.store,
                vec![source.clone()],
                &recovery.to_public().to_string(),
            )
            .await
            .unwrap();
        assert!(
            !STANDARD
                .decode(&archive)
                .unwrap()
                .windows(23)
                .any(|b| b == b"synthetic-refresh-value")
        );
        let password = SecretValue::new(recovery.to_string().expose_secret().into());
        let restore = |approved, pass| {
            b.service.restore_archive(
                db.as_ref(),
                &b.store,
                approved,
                b.local.clone(),
                &archive,
                pass,
            )
        };
        let wrong = SecretValue::new(
            x25519::Identity::generate()
                .to_string()
                .expose_secret()
                .into(),
        );
        assert!(restore(&b.node, &wrong).await.is_err());
        assert!(restore(&a.node, &password).await.is_err());
        assert!(
            authority::current(db.as_ref(), &cluster, &source)
                .await
                .is_ok()
        );
        let membership_key = cluster_member_key(&b.node);
        let saved =
            db.0.lock()
                .unwrap()
                .get(&membership_key)
                .unwrap()
                .decode::<ClusterMemberRecord>()
                .unwrap();
        db.0.lock().unwrap().delete(&membership_key).unwrap();
        assert!(restore(&b.node, &password).await.is_err());
        db.0.lock()
            .unwrap()
            .put_serde(membership_key, &saved, None)
            .unwrap();
        let mut corrupted = STANDARD.decode(&archive).unwrap();
        let end = corrupted.len() - 1;
        corrupted[end] ^= 1;
        assert!(
            b.service
                .restore_archive(
                    db.as_ref(),
                    &b.store,
                    &b.node,
                    b.local.clone(),
                    &STANDARD.encode(corrupted),
                    &password
                )
                .await
                .is_err()
        );
        let map = restore(&b.node, &password).await.unwrap();
        assert_eq!(map, restore(&b.node, &password).await.unwrap());
        let target = &map[0].1;
        assert!(matches!(
            authority::current(db.as_ref(), &cluster, &source).await,
            Err(Error::Denied)
        ));
        let (head, base) = authority::resolve(db.as_ref(), &cluster, target, &b.node, None)
            .await
            .unwrap();
        assert_eq!(base.placement.recipients.len(), 1);
        let item = b.store.item(&b.node, &base).unwrap();
        assert!(item.grants.is_empty());
        let (_, token) = b
            .service
            .effective_token(db.as_ref(), target, &b.node, &head, &base, Some(&b.store))
            .await
            .unwrap();
        assert_eq!(token.expose_secret(), "synthetic-refresh-value");
        assert!(
            authority::resolve(db.as_ref(), &cluster, target, &a.node, None)
                .await
                .is_err()
        );
    }
    #[tokio::test]
    async fn revocation_blocks_bulk_restore_without_retiring_any_other_original() {
        let db = Arc::new(Authority::default());
        let cluster = Id::generate();
        let a = node(db.clone(), &cluster);
        let b = node(db.clone(), &cluster);
        let keep = create(&db, &cluster, &a).await;
        let revoke = create(&db, &cluster, &a).await;
        let recovery = x25519::Identity::generate();
        let archive = a
            .service
            .export_archive(
                db.as_ref(),
                &a.store,
                vec![keep.clone(), revoke.clone()],
                &recovery.to_public().to_string(),
            )
            .await
            .unwrap();
        let (head, _) = authority::resolve(db.as_ref(), &cluster, &revoke, &a.node, None)
            .await
            .unwrap();
        authority::publish(
            db.as_ref(),
            &cluster,
            &revoke,
            &head,
            &a.store.signer().unwrap(),
            None,
        )
        .await
        .unwrap();
        let secret = SecretValue::new(recovery.to_string().expose_secret().into());
        assert!(
            b.service
                .restore_archive(
                    db.as_ref(),
                    &b.store,
                    &b.node,
                    b.local.clone(),
                    &archive,
                    &secret
                )
                .await
                .is_err()
        );
        assert!(
            authority::current(db.as_ref(), &cluster, &keep)
                .await
                .is_ok()
        );
    }
    #[tokio::test]
    async fn a_backup_cannot_replace_a_newer_upstream_refresh() {
        let db = Arc::new(Authority::default());
        let cluster = Id::generate();
        let mut a = node(db.clone(), &cluster);
        let b = node(db.clone(), &cluster);
        let reference = create(&db, &cluster, &a).await;
        let recovery = x25519::Identity::generate();
        let archive = a
            .service
            .export_archive(
                db.as_ref(),
                &a.store,
                vec![reference.clone()],
                &recovery.to_public().to_string(),
            )
            .await
            .unwrap();
        a.service.refresher =
            Arc::new(|_, _| Box::pin(async { Ok(SecretValue::new("new refresh state".into())) }));
        let (head, base) = authority::resolve(db.as_ref(), &cluster, &reference, &a.node, None)
            .await
            .unwrap();
        let (slot, old) = a
            .service
            .effective_token(db.as_ref(), &reference, &a.node, &head, &base, None)
            .await
            .unwrap();
        a.service
            .renew(
                db.as_ref(),
                &reference,
                &head,
                &base,
                &slot,
                &old,
                &a.node,
                &a.local.member_key,
                &a.node,
            )
            .await
            .unwrap();
        let pass = SecretValue::new(recovery.to_string().expose_secret().into());
        assert!(matches!(
            b.service
                .restore_archive(
                    db.as_ref(),
                    &b.store,
                    &b.node,
                    b.local.clone(),
                    &archive,
                    &pass
                )
                .await,
            Err(Error::SourceChanged)
        ));
        assert_eq!(
            a.service
                .effective_token(db.as_ref(), &reference, &a.node, &head, &base, None)
                .await
                .unwrap()
                .1
                .expose_secret(),
            "new refresh state"
        );
    }
    #[tokio::test]
    async fn recovery_preserves_the_isolated_modules_private_recipient_and_requires_new_image_approval()
     {
        let db = Arc::new(Authority::default());
        let cluster = Id::generate();
        let a = node(db.clone(), &cluster);
        let b = node(db.clone(), &cluster);
        let module = "module.fixture";
        let name = "application-key";
        let isolated = x25519::Identity::generate();
        let recipient = isolated.to_public().to_string();
        let digest = format!("blake3:{}", "4".repeat(64));
        a.store
            .approve_module(module, &digest, Some(recipient.clone()), None)
            .unwrap();
        let owner = a.store.module_permit(module).unwrap();
        let source = a
            .store
            .module_reference(&owner.namespace, name, true)
            .unwrap();
        let reserve = authority::reserve(db.as_ref(), &source).await.unwrap();
        let placement = Placement {
            owner_key: source.owner_key,
            item: source.item.clone(),
            cluster: cluster.clone(),
            revision: 2,
            recipients: [(a.node.clone(), a.local.clone())].into(),
        };
        let private = b"independent private module bytes";
        let item = Item {
            label: name.into(),
            grants: Default::default(),
            record: None,
            renewal: None,
            value: SecretValue::new(STANDARD.encode(private)),
            module_owner: Some(sinomo_api::vault::ModuleOwner {
                module: module.into(),
                namespace: owner.namespace,
                original_name: Some(name.into()),
                isolated_recipient: Some(recipient.clone()),
                recovery_sealed: false,
            }),
        };
        let (base, raw) = placement.encrypt(&item).unwrap();
        a.store.accept(&a.node, &base, &raw).unwrap();
        authority::publish(
            db.as_ref(),
            &cluster,
            &source,
            &reserve,
            &a.store.signer().unwrap(),
            Some(base),
        )
        .await
        .unwrap();
        let recovery = x25519::Identity::generate();
        let password = SecretValue::new(recovery.to_string().expose_secret().into());
        let archive = a
            .service
            .export_archive(
                db.as_ref(),
                &a.store,
                vec![source.clone()],
                &recovery.to_public().to_string(),
            )
            .await
            .unwrap();
        let raw = age::decrypt(&recovery, &STANDARD.decode(&archive).unwrap()).unwrap();
        assert!(!raw.windows(private.len()).any(|window| window == private));
        assert!(
            !std::str::from_utf8(&raw)
                .unwrap()
                .contains(&STANDARD.encode(private))
        );
        assert!(
            b.service
                .restore_archive(
                    db.as_ref(),
                    &b.store,
                    &b.node,
                    b.local.clone(),
                    &archive,
                    &password
                )
                .await
                .is_err()
        );
        let image = sinomo_module::NativeDylibModuleLoaderState {
            module_id: sinomo_module::parse_native_dylib_module_id(module).unwrap(),
            artifact_id: None,
            content_hash: digest.clone(),
            replaces_content_hash: None,
            cache_key: "fixture/module".into(),
            library_name: "fixture.so".into(),
            platform_triple: "fixture".into(),
            native_abi_version: 2,
            interface_version: "1.0.0".into(),
            activated_at: "fixture".into(),
            source: "fixture".into(),
        };
        sinomo_module::write_native_dylib_module_loader_state(&b.service.data.root(), &image)
            .unwrap();
        b.store
            .approve_module(module, &digest, Some(recipient), None)
            .unwrap();
        let mapped = b
            .service
            .restore_archive(
                db.as_ref(),
                &b.store,
                &b.node,
                b.local.clone(),
                &archive,
                &password,
            )
            .await
            .unwrap();
        let permit = b.store.module_permit(module).unwrap();
        let target = b
            .store
            .module_reference(&permit.namespace, name, false)
            .unwrap();
        assert_eq!(target, mapped[0].1);
        let (_, base) = authority::resolve(db.as_ref(), &cluster, &target, &b.node, None)
            .await
            .unwrap();
        let restored = b.store.item(&b.node, &base).unwrap();
        assert!(restored.module_owner.unwrap().recovery_sealed);
        assert_eq!(
            age::decrypt(
                &isolated,
                &STANDARD.decode(restored.value.expose_secret()).unwrap()
            )
            .unwrap(),
            private
        );
    }
}
