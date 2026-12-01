//! Durable local purge floors and identity-bound cleanup acknowledgments.
use super::*;
use crate::service::VaultService;
use sinomo_core::node::load_or_create_main_node_identity;
#[derive(Serialize, Deserialize)]
struct CleanupReceipt {
    #[serde(with = "serde_bytes")]
    signature: Vec<u8>,
}
fn cleanup_key(r: &ItemRef, c: &Removal) -> String {
    format!("/vault/cleanup/{}/{}/{}", r.encode(), c.id, c.through)
}
fn cleanup_message(cluster: &Id, r: &ItemRef, c: &Removal) -> Result<Vec<u8>> {
    encode(&("sinomo.vault.purged.v2", cluster, r, c))
}
pub(super) async fn confirmed(
    db: &dyn ClusterAccess,
    cluster: &Id,
    r: &ItemRef,
    c: &Removal,
) -> Result<bool> {
    let key = cleanup_key(r, c);
    let Some(entry) = db
        .kv_get_authoritative_async(&key)
        .await
        .map_err(|_| Error::Stale)?
        .value
    else {
        return Ok(false);
    };
    let receipt: CleanupReceipt = entry.decode().map_err(|_| Error::Stale)?;
    if entry.key != key || entry.lease_id.is_some() {
        return Err(Error::Stale);
    }
    verify_member(
        &c.recipient.member_key,
        &cleanup_message(cluster, r, c)?,
        &receipt.signature,
    )?;
    Ok(true)
}

impl VaultService {
    pub(crate) async fn cleanup_status(
        &self,
        db: &dyn ClusterAccess,
        cluster: &Id,
        r: &ItemRef,
        removals: &[Removal],
    ) -> Result<Vec<CleanupStatus>> {
        let mut rows = Vec::new();
        for c in removals {
            rows.push(CleanupStatus {
                confirmed: confirmed(db, cluster, r, c).await?,
                removal: c.clone(),
            });
        }
        Ok(rows)
    }
    pub(crate) async fn purge_removal(
        &self,
        db: &dyn ClusterAccess,
        cluster: &Id,
        r: &ItemRef,
        c: &Removal,
    ) -> Result<()> {
        // Repeat the local check even if a previously installed database acknowledged
        // cleanup. A restored snapshot must establish its own durable purge floor.
        let identity =
            load_or_create_main_node_identity(&self.data.root()).map_err(|_| Error::Crypto)?;
        let same_device = {
            let live = self.live.lock().map_err(|_| Error::Storage)?;
            live.store.purge_through(r, c.through)?;
            identity.public_key == c.recipient.member_key
                && live.store.public_key()? == c.recipient.wrapping_key
                && live
                    .store
                    .check_enrollment(cluster, &c.node, &identity.public_key)
                    .is_ok()
        };
        if !same_device || confirmed(db, cluster, r, c).await? {
            return Ok(());
        }
        let member = db
            .kv_get_authoritative_async(&cluster_member_key(&c.node))
            .await
            .map_err(|_| Error::Stale)?
            .value
            .ok_or(Error::Denied)?;
        let m: ClusterMemberRecord = member.decode().map_err(|_| Error::Denied)?;
        if m.node_id != c.node
            || m.node_public_key != identity.public_key
            || m.cluster_id != *cluster
            || !m.state.is_authorized()
        {
            return Ok(());
        }
        let key = cleanup_key(r, c);
        let receipt = CleanupReceipt {
            signature: identity
                .key_pair()
                .map_err(|_| Error::Crypto)?
                .sign(&cleanup_message(cluster, r, c)?)
                .as_ref()
                .to_vec(),
        };
        commit(
            db,
            KvTxn {
                compares: vec![
                    stamp(member.key, member.modify_revision.0),
                    KvCompare::Missing { key: key.clone() },
                ],
                success: vec![KvOp::put_serde(key, &receipt, None).map_err(|_| Error::Invalid)?],
                failure: vec![],
            },
        )
        .await
    }
}
