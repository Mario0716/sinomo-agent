//! Durable handoff from an operator's local record to a signed cluster item.
use crate::{
    authority::{self, ItemRefExt},
    crypto,
    service::VaultService,
    Error, ItemRef, Placement, Recipient, ReplicaStore, Result, Revision,
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sinomo_api::vault::{self, PublicationReview};
use sinomo_core::{
    Id,
    kv::{KvCompare, KvOp, KvTxn, KvTxnRequest},
    service::ClusterAccess,
};
use std::{collections::BTreeMap, time::Duration};
use zeroize::Zeroizing;

#[derive(Serialize, Deserialize)]
struct Handoff {
    review: PublicationReview,
    proof: Id,
    stage: Option<(Revision, Vec<u8>)>,
}

impl ReplicaStore {
    fn handoff(&self, db: &Connection, r: &ItemRef) -> Result<Option<Handoff>> {
        let raw: Option<Vec<u8>> = db
            .query_row(
                "SELECT sealed FROM local_publications WHERE reference=?1",
                [r.encode()],
                |row| row.get(0),
            )
            .optional()?;
        raw.map(|bytes| {
            let plain = crypto::open(
                self.storage_key()?,
                format!("sinomo.vault.publish.v1/{}", r.encode()).as_bytes(),
                &bytes,
            )?;
            let h: Handoff = serde_json::from_slice(&plain).map_err(|_| Error::Crypto)?;
            if h.review.reference != *r {
                return Err(Error::Crypto);
            }
            Ok(h)
        })
        .transpose()
    }
    fn save_handoff(&self, db: &Connection, h: &Handoff) -> Result<()> {
        let r = h.review.reference.encode();
        let plain = Zeroizing::new(serde_json::to_vec(h).map_err(|_| Error::Invalid)?);
        let sealed = crypto::seal(
            self.storage_key()?,
            format!("sinomo.vault.publish.v1/{r}").as_bytes(),
            &plain,
        )?;
        db.execute("INSERT INTO local_publications(reference,sealed) VALUES(?1,?2) ON CONFLICT(reference) DO UPDATE SET sealed=excluded.sealed",params![r,sealed])?;
        Ok(())
    }
    fn stage_publication(&self, review: &PublicationReview) -> Result<Handoff> {
        let mut db = self.local_db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(h) = self.handoff(&tx, &review.reference)? {
            return if h.review == *review {
                Ok(h)
            } else {
                Err(Error::ReviewChanged)
            };
        }
        let (version, item) = self.local_item(&tx, &review.reference)?;
        if version != review.revision || item.label != review.label {
            return Err(Error::ReviewChanged);
        }
        let placement = Placement {
            owner_key: review.reference.owner_key,
            cluster: review.cluster.clone(),
            item: review.reference.item.clone(),
            revision: 2,
            recipients: review.holders.clone(),
        };
        let h = Handoff {
            review: review.clone(),
            proof: Id::generate(),
            stage: Some(self.encrypt_owned(&placement, &item, None)?),
        };
        self.save_handoff(&tx, &h)?;
        tx.commit()?;
        Ok(h)
    }
    fn finish_publication(&self, mut h: Handoff) -> Result<()> {
        let mut db = self.local_db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM local_records WHERE reference=?1",
            [h.review.reference.encode()],
        )?;
        h.stage = None;
        self.save_handoff(&tx, &h)?;
        tx.commit()?;
        Ok(())
    }
}

impl VaultService {
    pub(super) async fn migrate_local_records(
        &self,
        cluster: &dyn ClusterAccess,
        store: &ReplicaStore,
        local: &Recipient,
    ) -> Result<()> {
        // Existing handoffs retain their reviewed recipients and retry identity.
        // Unpublished records keep their original holder, reference and grants.
        let refs = {
            let db = store.connect(false)?;
            if !db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='local_records')", [], |row| row.get::<_, bool>(0))? {
                return Ok(());
            }
            let mut query = db.prepare("SELECT reference FROM local_records ORDER BY reference")?;
            query
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for encoded in refs {
            let reference = ItemRef::parse(&encoded).ok_or(Error::Crypto)?;
            let review = self
                .publication_review(cluster, store, &reference, &[], local)
                .await?;
            self.publish_local(cluster, store, review, local).await?;
        }
        Ok(())
    }

    pub(super) async fn publication_review(
        &self,
        db: &dyn ClusterAccess,
        store: &ReplicaStore,
        r: &ItemRef,
        extra: &[Id],
        local: &Recipient,
    ) -> Result<PublicationReview> {
        let (cluster, node) = self.local_ids()?;
        let saved = store.handoff(&store.local_db()?, r)?;
        if let Some(h) = saved {
            if h.review.cluster != cluster
                || h.review.owner_node != node
                || (!extra.is_empty() && extra.iter().any(|id| !h.review.holders.contains_key(id)))
            {
                return Err(Error::ReviewChanged);
            }
            return Ok(h.review);
        }
        let (revision, item) = store.local_item(&store.local_db()?, r)?;
        if extra.len() >= crypto::MAX_RECIPIENTS {
            return Err(Error::InvalidRecipient);
        }
        let mut holders = BTreeMap::from([(node.clone(), local.clone())]);
        for id in extra {
            if !holders.contains_key(id) {
                let recipient = self
                    .protected_rpc(
                        id,
                        vault::ENROLLMENT,
                        cluster.clone(),
                        Duration::from_secs(4),
                    )
                    .await?;
                holders.insert(id.clone(), recipient);
            }
        }
        authority::validate_recipients(db, &cluster, &holders).await?;
        Ok(PublicationReview {
            reference: r.clone(),
            label: item.label,
            revision,
            cluster,
            owner_node: node,
            holders,
        })
    }

    pub(super) async fn publish_local(
        &self,
        db: &dyn ClusterAccess,
        store: &ReplicaStore,
        review: PublicationReview,
        local: &Recipient,
    ) -> Result<()> {
        let (cluster, node) = self.local_ids()?;
        if review.cluster != cluster
            || review.owner_node != node
            || review.holders.get(&node) != Some(local)
        {
            return Err(Error::ReviewChanged);
        }
        let prior = store.handoff(&store.local_db()?, &review.reference)?;
        if prior.as_ref().is_some_and(|h| h.review != review) {
            return Err(Error::ReviewChanged);
        }
        let h = match prior {
            Some(h) => h,
            None => {
                authority::validate_recipients(db, &cluster, &review.holders).await?;
                store.stage_publication(&review)?
            }
        };
        let Some((revision, envelope)) = &h.stage else {
            return Ok(());
        };
        let r = &review.reference;
        let key = publication_key(r, &h.proof);
        let committed = || async {
            let row = db
                .kv_get_authoritative_async(&key)
                .await
                .map_err(|_| Error::Stale)?
                .value;
            match row {
                None => Ok(false),
                Some(row)
                    if row.version.0 == 1
                        && row.lease_id.is_none()
                        && row.decode::<Id>().ok().as_ref() == Some(&h.proof) =>
                {
                    Ok(true)
                }
                Some(_) => Err(Error::Stale),
            }
        };
        if !committed().await? {
            let fences = authority::recipient_fences(db, &cluster, &review.holders).await?;
            let entry = db
                .kv_get_authoritative_async(&r.key())
                .await
                .map_err(|_| Error::Stale)?
                .value;
            let head = match entry {
                Some(e)
                    if e.version.0 == 1
                        && e.lease_id.is_none()
                        && e.decode::<String>().as_deref().ok() == Some("reserved") =>
                {
                    e
                }
                None => authority::reserve(db, r).await?,
                _ if committed().await? => return store.finish_publication(h),
                _ => return Err(Error::Stale),
            };
            store.accept(&node, revision, envelope)?;
            let mut tx = authority::prepare_publish(
                &cluster,
                r,
                &head,
                &store.signer()?,
                Some(revision.clone()),
                None,
            )?;
            tx.compares.extend(fences);
            tx.compares.push(KvCompare::Missing { key: key.clone() });
            tx.success
                .push(KvOp::put_serde(key.clone(), &h.proof, None).map_err(|_| Error::Invalid)?);
            let _ = db
                .kv_commit_compact_async(KvTxnRequest::generated(tx))
                .await;
            if !committed().await? {
                return Err(Error::UnknownOutcome);
            }
        }
        store.finish_publication(h)?;
        self.wake.notify_one();
        Ok(())
    }
}

fn publication_key(r: &ItemRef, proof: &Id) -> String {
    let opaque = blake3::derive_key("sinomo.vault.publication-key.v1", proof.as_str().as_bytes());
    format!(
        "/vault/local-publications/{}/{}",
        r.encode(),
        blake3::Hash::from_bytes(opaque).to_hex()
    )
}
impl VaultService {
    pub(super) async fn cancel_publication(
        &self,
        db: &dyn ClusterAccess,
        store: &ReplicaStore,
        r: &ItemRef,
    ) -> Result<()> {
        let mut local = store.local_db()?;
        let Some(h) = store.handoff(&local, r)? else {
            return Ok(());
        };
        let (cluster, node) = self.local_ids()?;
        if h.review.cluster != cluster || h.review.owner_node != node {
            return Err(Error::Denied);
        }
        if h.stage.is_none() {
            return Ok(());
        }
        let key = publication_key(r, &h.proof);
        let cancelled = Id::derived(
            "cancel",
            blake3::derive_key(
                "sinomo.vault.cancel-publication.v1",
                h.proof.as_str().as_bytes(),
            ),
        );
        let tx = KvTxn {
            compares: vec![KvCompare::Missing { key: key.clone() }],
            success: vec![
                KvOp::put_serde(key.clone(), &cancelled, None).map_err(|_| Error::Invalid)?,
            ],
            failure: vec![],
        };
        let _ = db
            .kv_commit_compact_async(KvTxnRequest::generated(tx))
            .await;
        let row = db
            .kv_get_authoritative_async(&key)
            .await
            .map_err(|_| Error::Stale)?
            .value
            .ok_or(Error::UnknownOutcome)?;
        if row.version.0 != 1 || row.lease_id.is_some() {
            return Err(Error::Stale);
        }
        let winner: Id = row.decode().map_err(|_| Error::Stale)?;
        if winner == h.proof {
            return store.finish_publication(h);
        }
        if winner != cancelled {
            return Err(Error::Stale);
        }
        // Losing the admission marker cannot restore local authority over an existing cluster item.
        if db
            .kv_get_authoritative_async(&r.key())
            .await
            .map_err(|_| Error::Stale)?
            .value
            .is_some_and(|head| {
                head.version.0 != 1
                    || head.lease_id.is_some()
                    || head.decode::<String>().as_deref().ok() != Some("reserved")
            })
        {
            return Err(Error::Stale);
        }
        let tx = local.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !store
            .handoff(&tx, r)?
            .is_some_and(|current| current.proof == h.proof)
        {
            return Err(Error::ReviewChanged);
        }
        let (v, item) = store.local_item(&tx, r)?;
        let next = v.checked_add(1).ok_or(Error::Invalid)?;
        tx.execute(
            "UPDATE local_records SET revision=?1,sealed=?2 WHERE reference=?3",
            params![
                i64::try_from(next).map_err(|_| Error::Invalid)?,
                store.seal_local(r, next, &item)?,
                r.encode()
            ],
        )?;
        tx.execute(
            "DELETE FROM local_publications WHERE reference=?1",
            [r.encode()],
        )?;
        tx.commit()?;
        if let Some((revision, _)) = h.stage {
            store.discard_staged(&revision)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{test_nodes::node, renewal::tests::Authority};
    use sinomo_api::vault::{Item, ItemEdit, SecretValue, OperatorCommand, records::RecordKind};
    #[tokio::test]
    async fn publication_binds_the_version_and_holders_and_recovers_after_interruption() {
        let db = std::sync::Arc::new(Authority::default());
        let cluster = Id::generate();
        let a = node(db.clone(), &cluster);
        let b = node(db.clone(), &cluster);
        let make = || {
            a.store
                .manage_local(OperatorCommand::Create {
                    item: Item {
                        label: "personal".into(),
                        value: SecretValue::new("synthetic private value".into()),
                        record: Some(RecordKind::Note),
                        grants: Default::default(),
                        renewal: None,
                        module_owner: None,
                    },
                    recipients: Default::default(),
                })
                .unwrap()
                .reference
                .unwrap()
        };
        let r = make();
        let review = a
            .service
            .publication_review(db.as_ref(), &a.store, &r, &[], &a.local)
            .await
            .unwrap();
        assert!(
            db.kv_get_authoritative_async(&r.key())
                .await
                .unwrap()
                .value
                .is_none()
        );
        a.store
            .manage_local(OperatorCommand::Edit {
                reference: r.clone(),
                change: ItemEdit::Rename("edited".into()),
            })
            .unwrap();
        assert!(matches!(
            a.service
                .publish_local(db.as_ref(), &a.store, review, &a.local)
                .await,
            Err(Error::ReviewChanged)
        ));
        let mut review = a
            .service
            .publication_review(db.as_ref(), &a.store, &r, &[], &a.local)
            .await
            .unwrap();
        review.holders.insert(b.node.clone(), b.local.clone());
        a.store.stage_publication(&review).unwrap();
        assert!(matches!(
            a.store.manage_local(OperatorCommand::Reveal {
                reference: r.clone()
            }),
            Err(Error::PublicationPending)
        ));
        a.service
            .cancel_publication(db.as_ref(), &a.store, &r)
            .await
            .unwrap();
        assert!(
            a.store
                .manage_local(OperatorCommand::Reveal {
                    reference: r.clone()
                })
                .is_ok()
        );
        assert!(matches!(
            a.service
                .publish_local(db.as_ref(), &a.store, review, &a.local)
                .await,
            Err(Error::ReviewChanged)
        ));
        let mut review = a
            .service
            .publication_review(db.as_ref(), &a.store, &r, &[], &a.local)
            .await
            .unwrap();
        review.holders.insert(b.node.clone(), b.local.clone());
        a.store.stage_publication(&review).unwrap();
        let mut reopened = ReplicaStore::new(&a.service.data);
        reopened.unlock(b"synthetic local passphrase").unwrap();
        a.service
            .publish_local(db.as_ref(), &reopened, review.clone(), &a.local)
            .await
            .unwrap();
        a.service
            .publish_local(db.as_ref(), &reopened, review, &a.local)
            .await
            .unwrap();
        let rev = authority::current(db.as_ref(), &cluster, &r).await.unwrap();
        assert_eq!(rev.placement.revision, 2);
        assert_eq!(rev.placement.recipients.len(), 2);
        assert!(
            reopened
                .manage_local(OperatorCommand::List)
                .unwrap()
                .items
                .is_empty()
        );
        assert!(
            reopened
                .manage_local(OperatorCommand::Reveal {
                    reference: r.clone()
                })
                .is_err()
        );
        assert_eq!(
            reopened.item(&a.node, &rev).unwrap().value.expose_secret(),
            "synthetic private value"
        );
    }
}
