//! A one-use slot can be consumed only at its original creation revision.
//! Keeping its original anchor across policy edits prevents a later rotation or
//! generic delete/recreate from making a consumed grant available again.
use crate::{Error, ItemRef, Result, Revision, authority::ItemRefExt};
use sinomo_api::vault::records::ClaimSlot;
use sinomo_core::{
    Id,
    kv::{KvCompare, KvEntry, KvOp, KvTxn, KvTxnRequest},
    service::ClusterAccess,
};

fn key(reference: &ItemRef, id: &Id) -> String {
    format!(
        "/vault/claims/{}/{}/{id}",
        blake3::Hash::from_bytes(reference.owner_key).to_hex(),
        reference.item
    )
}
fn creation(head: &KvEntry, revision: &Revision, id: &Id) -> Result<u64> {
    let mut ordinal = 1 + u64::from(revision.renewal.is_some());
    for slot in &revision.claims {
        if &slot.id == id {
            return slot
                .creation
                .or_else(|| head.modify_revision.0.checked_add(ordinal))
                .ok_or(Error::Invalid);
        }
        if slot.creation.is_none() {
            ordinal += 1;
        }
    }
    Err(Error::Denied)
}
pub(crate) fn carry(
    head: &KvEntry,
    previous: Option<&Revision>,
    next: &mut Revision,
) -> Result<()> {
    for slot in &mut next.claims {
        slot.creation =
            if let Some(old) = previous.filter(|r| r.claims.iter().any(|s| s.id == slot.id)) {
                Some(creation(head, old, &slot.id)?)
            } else {
                None
            };
    }
    Ok(())
}
pub(crate) fn initialize(tx: &mut KvTxn, reference: &ItemRef, slots: &[ClaimSlot]) -> Result<()> {
    for slot in slots.iter().filter(|s| s.creation.is_none()) {
        let key = key(reference, &slot.id);
        tx.compares.push(KvCompare::Missing { key: key.clone() });
        tx.success
            .push(KvOp::put_serde(key, &true, None).map_err(|_| Error::Invalid)?);
    }
    Ok(())
}
pub(crate) async fn available(
    cluster: &dyn ClusterAccess,
    reference: &ItemRef,
    head: &KvEntry,
    base: &Revision,
    id: &Id,
) -> Result<KvEntry> {
    let key = key(reference, id);
    let rows = cluster
        .kv_get_authoritative_exact_set_async(vec![reference.key(), key.clone()])
        .await
        .map_err(|_| Error::Stale)?
        .value;
    let [Some(current), Some(slot)] = rows.as_slice() else {
        return Err(Error::Denied);
    };
    if current != head
        || slot.key != key
        || slot.lease_id.is_some()
        || slot.create_revision.0 != creation(head, base, id)?
        || slot.version.0 != 1
        || slot.decode::<bool>().ok() != Some(true)
    {
        return Err(Error::Denied);
    }
    Ok(slot.clone())
}
pub(crate) async fn reserve(
    cluster: &dyn ClusterAccess,
    reference: &ItemRef,
    head: &KvEntry,
    base: &Revision,
    id: &Id,
    invocation: &Id,
) -> Result<()> {
    let transaction = admission(cluster, reference, head, base, Some(id), invocation).await?;
    let tx = KvTxnRequest::new(
        sinomo_core::kv::KvRequestId(invocation.clone()),
        transaction,
    );
    let receipt = cluster
        .kv_commit_compact_async(tx)
        .await
        .map_err(|_| Error::UnknownOutcome)?;
    if receipt.txn_response.is_some_and(|r| r.succeeded) {
        Ok(())
    } else {
        Err(Error::Denied)
    }
}

pub(super) async fn admission(
    cluster: &dyn ClusterAccess,
    reference: &ItemRef,
    head: &KvEntry,
    base: &Revision,
    one_use: Option<&Id>,
    invocation: &Id,
) -> Result<KvTxn> {
    let mut transaction = KvTxn {
        compares: vec![KvCompare::ModifyRevisionEquals {
            key: reference.key(),
            revision: head.modify_revision,
        }],
        success: vec![],
        failure: vec![],
    };
    if let Some(id) = one_use {
        let slot = available(cluster, reference, head, base, id).await?;
        transaction.compares.push(KvCompare::ModifyRevisionEquals {
            key: slot.key.clone(),
            revision: slot.modify_revision,
        });
        transaction
            .success
            .push(KvOp::put_serde(slot.key, invocation, None).map_err(|_| Error::Invalid)?);
    }
    crate::withdrawal::fence(
        &mut transaction,
        head,
        base,
        &base
            .withdrawal
            .as_ref()
            .map(|p| p.withdrawn.clone())
            .unwrap_or_default(),
    )?;
    Ok(transaction)
}
