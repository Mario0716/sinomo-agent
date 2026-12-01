//! A surviving holder can publish fresh ciphertext for the remaining recipients.
//! The owner commitment binds the unchanged private content across each rewrap.
use super::*;
use crate::service::VaultService;
use sinomo_core::node::load_or_create_main_node_identity;
#[derive(Serialize, Deserialize)]
struct Rewrap {
    node: Id,
    digest: [u8; 32],
    #[serde(with = "serde_bytes")]
    proof: Vec<u8>,
}
fn rekey_key(r: &Revision, ids: &[Id]) -> Result<String> {
    Ok(format!(
        "/vault/rekeys/{}/{}/{}",
        r.placement.item_ref().encode(),
        r.placement.revision,
        blake3::hash(&encode(ids)?).to_hex()
    ))
}
fn rekey_message(r: &Revision, ids: &[Id], node: &Id, digest: &[u8; 32]) -> Result<Vec<u8>> {
    encode(&(
        "sinomo.vault.rewrap.v2",
        &r.placement.cluster,
        r.placement.item_ref(),
        r.placement.revision,
        r.ciphertext_digest,
        ids,
        node,
        digest,
    ))
}
fn ordered_removed(r: &Revision) -> Vec<Id> {
    let mut ids = Vec::new();
    if let Some(p) = &r.withdrawal {
        for id in p.replicas.values() {
            if let Some(seq) = p.withdrawn.get(id) {
                ids.push((*seq, id.clone()));
            }
        }
    }
    ids.sort();
    ids.into_iter().map(|(_, id)| id).collect()
}
async fn rewrapped(db: &dyn ClusterAccess, r: &Revision, ids: &[Id]) -> Result<Option<Revision>> {
    if ids.is_empty() {
        return Ok(Some(r.clone()));
    }
    let key = rekey_key(r, ids)?;
    let Some(row) = db
        .kv_get_authoritative_async(&key)
        .await
        .map_err(|_| Error::Stale)?
        .value
    else {
        return Ok(None);
    };
    if row.key != key || row.version.0 != 1 || row.lease_id.is_some() {
        return Err(Error::Stale);
    }
    let proof: Rewrap = row.decode().map_err(|_| Error::Stale)?;
    let mut next = r.clone();
    let p = next.withdrawal.as_mut().ok_or(Error::Invalid)?;
    next.placement
        .recipients
        .retain(|n, _| p.replicas.get(n).is_some_and(|id| !ids.contains(id)));
    let signer = next
        .placement
        .recipients
        .get(&proof.node)
        .ok_or(Error::Denied)?;
    verify_member(
        &signer.member_key,
        &rekey_message(r, ids, &proof.node, &proof.digest)?,
        &proof.proof,
    )?;
    p.rekeyed = true;
    next.ciphertext_digest = proof.digest;
    Ok(Some(next))
}

pub(crate) async fn effective(db: &dyn ClusterAccess, r: &mut Revision) -> Result<()> {
    if pending(r) {
        *r = rewrapped(db, r, &ordered_removed(r))
            .await?
            .ok_or(Error::RekeyPending)?;
    }
    Ok(())
}

impl VaultService {
    pub(crate) async fn rekey(
        &self,
        db: &dyn ClusterAccess,
        head: &KvEntry,
        r: &Revision,
        node: &Id,
    ) -> Result<Revision> {
        let ids = ordered_removed(r);
        if let Some(v) = rewrapped(db, r, &ids).await? {
            return Ok(v);
        }
        let p = r.withdrawal.as_ref().ok_or(Error::Invalid)?;
        let mut placement = r.placement.clone();
        placement
            .recipients
            .retain(|n, _| p.replicas.get(n).is_some_and(|id| !ids.contains(id)));
        let recipient = placement.recipients.get(node).ok_or(Error::Denied)?;
        let members =
            authority::recipient_fences(db, &placement.cluster, &placement.recipients).await?;
        let identity =
            load_or_create_main_node_identity(&self.data.root()).map_err(|_| Error::Crypto)?;
        if identity.public_key != recipient.member_key {
            return Err(Error::Denied);
        }
        // A surviving holder may have received only the previous rewrap, after
        // another holder had already been removed in this content revision.
        let mut staged = None;
        for size in (0..ids.len()).rev() {
            let Some(old) = rewrapped(db, r, &ids[..size]).await? else {
                continue;
            };
            let live = self.live.lock().map_err(|_| Error::Storage)?;
            live.store
                .check_enrollment(&placement.cluster, node, &identity.public_key)?;
            match live.store.rewrap(node, &old, &placement) {
                Ok((mut next, bytes)) => {
                    next.withdrawal.as_mut().ok_or(Error::Invalid)?.rekeyed = true;
                    live.store.accept(node, &next, &bytes)?;
                    staged = Some(next);
                    break;
                }
                Err(Error::MissingRevision) => (),
                Err(e) => return Err(e),
            }
        }
        let next = staged.ok_or(Error::MissingRevision)?;
        let key = rekey_key(r, &ids)?;
        let proof = Rewrap {
            node: node.clone(),
            digest: next.ciphertext_digest,
            proof: identity
                .key_pair()
                .map_err(|_| Error::Crypto)?
                .sign(&rekey_message(r, &ids, node, &next.ciphertext_digest)?)
                .as_ref()
                .to_vec(),
        };
        let mut tx = if r.renewal.is_some() {
            self.rewrap_token(db, head, r, &placement, node).await?
        } else {
            KvTxn {
                compares: vec![stamp(head.key.clone(), head.modify_revision.0)],
                success: vec![],
                failure: vec![],
            }
        };
        fence(&mut tx, head, r, &p.withdrawn)?;
        tx.compares.extend(members);
        tx.compares.push(KvCompare::Missing { key: key.clone() });
        tx.success
            .push(KvOp::put_serde(key, &proof, None).map_err(|_| Error::Invalid)?);
        commit(db, tx).await?;
        self.wake.notify_one();
        Ok(next)
    }
}
