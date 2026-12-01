//! The control plane stores only signed references to encrypted data. A vault
//! signature binds the KV key's creation revision and next version: overwriting
//! or recreating the key through a generic KV writer cannot replay an old grant.
use crate::{Error, ItemRef, PlacementExt, ReplicaStore, Result, Revision};
use ring::signature::{self, KeyPair};
use serde::{Deserialize, Serialize};
use sinomo_core::{
    ClusterMemberRecord, Id,
    kv::{KvCompare, KvEntry, KvOp, KvTxn, KvTxnRequest},
    node::cluster_member_key,
    service::ClusterAccess,
};

pub(crate) trait ItemRefExt {
    fn new(store: &ReplicaStore) -> Result<ItemRef>;
    fn key(&self) -> String;
}
impl ItemRefExt for ItemRef {
    fn new(store: &ReplicaStore) -> Result<Self> {
        Ok(Self {
            item: Id::generate(),
            owner_key: store
                .signer()?
                .public_key()
                .as_ref()
                .try_into()
                .map_err(|_| Error::Crypto)?,
        })
    }

    fn key(&self) -> String {
        format!(
            "/vault/items/{}/{}",
            blake3::Hash::from_bytes(self.owner_key).to_hex(),
            self.item
        )
    }
}

#[derive(Serialize, Deserialize)]
struct Head {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cleanup_manager: Option<sinomo_api::vault::withdrawal::Manager>,
    cluster: Id,
    reference: ItemRef,
    creation: u64,
    version: u64,
    revision: Option<Revision>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    removals: Vec<sinomo_api::vault::withdrawal::Removal>,
}

#[derive(Serialize, Deserialize)]
struct SignedHead {
    head: Head,
    #[serde(with = "serde_bytes")]
    signature: Vec<u8>,
}

impl Head {
    fn message(&self) -> Result<Vec<u8>> {
        serde_json::to_vec(&(
            if self
                .revision
                .as_ref()
                .is_some_and(|r| r.withdrawal.is_some())
                || !self.removals.is_empty()
            {
                "sinomo.vault.head.v2"
            } else {
                "sinomo.vault.head.v1"
            },
            self,
        ))
        .map_err(|_| Error::Invalid)
    }
}

fn verify_head(entry: &KvEntry, cluster: &Id, reference: &ItemRef) -> Result<Head> {
    let signed: SignedHead = entry.decode().map_err(|_| Error::Stale)?;
    let mut head = signed.head;
    if entry.key != reference.key()
        || head.reference != *reference
        || &head.cluster != cluster
        || head.version != entry.version.0
        || head.creation != entry.create_revision.0
        || entry.lease_id.is_some()
    {
        return Err(Error::Stale);
    }
    signature::UnparsedPublicKey::new(&signature::ED25519, reference.owner_key)
        .verify(&head.message()?, &signed.signature)
        .map_err(|_| Error::Denied)?;
    if let Some(revision) = &head.revision {
        let p = &revision.placement;
        if p.owner_key != reference.owner_key
            || p.cluster != *cluster
            || p.item != reference.item
            || p.revision != head.version
        {
            return Err(Error::Stale);
        }
        p.validate()?;
    }
    if let Some(p) = head.revision.as_mut().and_then(|r| r.withdrawal.as_mut()) {
        for c in &head.removals {
            let floor = p.purge_floors.entry(c.node.clone()).or_default();
            *floor = (*floor).max(c.through);
        }
    }
    Ok(head)
}

pub(crate) async fn reserve(cluster: &dyn ClusterAccess, reference: &ItemRef) -> Result<KvEntry> {
    let key = reference.key();
    let txn = KvTxn {
        compares: vec![KvCompare::Missing { key: key.clone() }],
        success: vec![KvOp::put_serde(key.clone(), &"reserved", None).map_err(|_| Error::Invalid)?],
        failure: vec![],
    };
    let commit = cluster
        .kv_commit_compact_async(KvTxnRequest::generated(txn))
        .await
        .map_err(|_| Error::Stale)?;
    let response = commit.txn_response.ok_or(Error::Stale)?;
    if !response.succeeded {
        return Err(Error::Stale);
    }
    let entry = cluster
        .kv_get_authoritative_async(&key)
        .await
        .map_err(|_| Error::Stale)?
        .value
        .ok_or(Error::Stale)?;
    if entry.create_revision != response.revision || entry.version.0 != 1 {
        return Err(Error::Stale);
    }
    Ok(entry)
}

/// Publish only after local durable acceptance. A tombstone requires no reachable holder.
pub(crate) async fn publish(
    cluster: &dyn ClusterAccess,
    cluster_id: &Id,
    reference: &ItemRef,
    predecessor: &KvEntry,
    signer: &signature::Ed25519KeyPair,
    revision: Option<Revision>,
) -> Result<()> {
    publish_with_renewal(
        cluster,
        cluster_id,
        reference,
        predecessor,
        signer,
        revision,
        None,
    )
    .await
}

pub(crate) async fn publish_with_renewal(
    cluster: &dyn ClusterAccess,
    cluster_id: &Id,
    reference: &ItemRef,
    predecessor: &KvEntry,
    signer: &signature::Ed25519KeyPair,
    revision: Option<Revision>,
    expected_renewal: Option<&KvEntry>,
) -> Result<()> {
    let retired = if revision.is_none() {
        policy_state(cluster, cluster_id, reference).await?.1
    } else {
        None
    };
    let txn = prepare_checked(
        cluster_id,
        reference,
        predecessor,
        signer,
        revision,
        expected_renewal,
        retired.as_ref(),
    )?;
    let result = cluster
        .kv_commit_compact_async(KvTxnRequest::generated(txn))
        .await
        .map_err(|_| Error::Stale)?;
    if result.txn_response.is_some_and(|r| r.succeeded) {
        Ok(())
    } else {
        Err(Error::Stale)
    }
}
pub(crate) fn prepare_publish(
    cluster_id: &Id,
    reference: &ItemRef,
    predecessor: &KvEntry,
    signer: &signature::Ed25519KeyPair,
    revision: Option<Revision>,
    expected_renewal: Option<&KvEntry>,
) -> Result<KvTxn> {
    prepare_checked(
        cluster_id,
        reference,
        predecessor,
        signer,
        revision,
        expected_renewal,
        None,
    )
}
pub(super) fn prepare_checked(
    cluster_id: &Id,
    reference: &ItemRef,
    predecessor: &KvEntry,
    signer: &signature::Ed25519KeyPair,
    revision: Option<Revision>,
    expected_renewal: Option<&KvEntry>,
    retired: Option<&Revision>,
) -> Result<KvTxn> {
    if signer.public_key().as_ref() != reference.owner_key || predecessor.key != reference.key() {
        return Err(Error::Denied);
    }
    let version = predecessor.version.0.checked_add(1).ok_or(Error::Stale)?;
    if revision.as_ref().is_some_and(|r| {
        r.placement.revision != version
            || r.placement.cluster != *cluster_id
            || r.placement.item != reference.item
    }) {
        return Err(Error::Stale);
    }
    let old = if predecessor.version.0 > 1 {
        let old = verify_head(predecessor, cluster_id, reference)?;
        if old.revision.is_none() {
            return Err(Error::Stale);
        }
        Some(old)
    } else {
        None
    };
    let mut revision = revision;
    let previous = old.as_ref().and_then(|h| h.revision.as_ref());
    let observed = retired
        .and_then(|r| r.withdrawal.as_ref())
        .map(|p| p.withdrawn.clone())
        .or_else(|| {
            revision
                .as_mut()
                .and_then(|r| r.withdrawal.as_mut())
                .map(|p| std::mem::take(&mut p.withdrawn))
        })
        .unwrap_or_default();
    let mut removals = old.as_ref().map(|h| h.removals.clone()).unwrap_or_default();
    if let Some(prev) = previous {
        if prev.withdrawal.is_some() && revision.as_ref().is_some_and(|r| r.withdrawal.is_none()) {
            return Err(Error::Denied);
        }
        for (node, recipient) in &prev.placement.recipients {
            if revision
                .as_ref()
                .and_then(|r| r.placement.recipients.get(node))
                != Some(recipient)
                || prev
                    .withdrawal
                    .as_ref()
                    .and_then(|p| p.replicas.get(node))
                    .is_some_and(|id| observed.contains_key(id))
            {
                let id = prev
                    .withdrawal
                    .as_ref()
                    .and_then(|p| p.replicas.get(node))
                    .cloned()
                    .unwrap_or_else(Id::generate);
                removals.retain(|c| &c.node != node || &c.recipient != recipient);
                removals.push(sinomo_api::vault::withdrawal::Removal {
                    id,
                    node: node.clone(),
                    recipient: recipient.clone(),
                    through: prev.placement.revision,
                });
            }
        }
    }
    if let Some(next) = revision.as_mut() {
        crate::claims::carry(predecessor, previous, next)?;
        crate::withdrawal::carry(predecessor, previous, next)?;
    }
    let claims = revision
        .as_ref()
        .map(|r| r.claims.clone())
        .unwrap_or_default();
    let renewable = revision.as_ref().is_some_and(|r| r.renewal.is_some());
    let cleanup_manager = if revision.is_none() {
        previous.and_then(|r| r.withdrawal.as_ref()?.manager.clone())
    } else {
        None
    };
    let head = Head {
        cleanup_manager,
        cluster: cluster_id.clone(),
        reference: reference.clone(),
        creation: predecessor.create_revision.0,
        version,
        revision,
        removals,
    };
    let signature = signer.sign(&head.message()?).as_ref().to_vec();
    let key = reference.key();
    let signed = SignedHead { head, signature };
    let mut txn = KvTxn {
        compares: vec![KvCompare::ModifyRevisionEquals {
            key: key.clone(),
            revision: predecessor.modify_revision,
        }],
        success: vec![KvOp::put_serde(key, &signed, None).map_err(|_| Error::Invalid)?],
        failure: vec![],
    };
    if renewable {
        let slot = crate::renewal::slot_key(reference, version);
        txn.compares.push(KvCompare::Missing { key: slot.clone() });
        txn.success.push(
            KvOp::put_serde(slot, &crate::renewal::Slot::Initial, None)
                .map_err(|_| Error::Invalid)?,
        );
    }
    crate::claims::initialize(&mut txn, reference, &claims)?;
    if let Some(next) = &signed.head.revision {
        crate::withdrawal::initialize(&mut txn, reference, next)?;
    }
    if let Some(prev) = previous {
        crate::withdrawal::fence(&mut txn, predecessor, prev, &observed)?;
    }

    if previous.is_some_and(|r| r.renewal.is_some()) {
        txn.success.push(KvOp::Delete {
            key: crate::renewal::slot_key(reference, predecessor.version.0),
        });
    }
    if let Some(expected) = expected_renewal {
        txn.compares.push(KvCompare::ModifyRevisionEquals {
            key: expected.key.clone(),
            revision: expected.modify_revision,
        });
    }
    Ok(txn)
}


/// Resolve head, executor and authenticated request origin at one quorum barrier.
pub(crate) async fn resolve(
    cluster: &dyn ClusterAccess,
    cluster_id: &Id,
    reference: &ItemRef,
    local_node: &Id,
    peer: Option<(&Id, &str)>,
) -> Result<(KvEntry, Revision)> {
    let mut keys = vec![reference.key(), cluster_member_key(local_node)];
    if let Some((id, _)) = peer
        && id != local_node
    {
        keys.push(cluster_member_key(id));
    }
    let mut rows = cluster
        .kv_get_authoritative_exact_set_async(keys)
        .await
        .map_err(|_| Error::Stale)?
        .value
        .into_iter();
    let entry = rows.next().flatten().ok_or(Error::Stale)?;
    let mut revision = verify_head(&entry, cluster_id, reference)?
        .revision
        .ok_or(Error::Denied)?;
    let member = |entry: Option<Option<KvEntry>>, node: &Id| -> Result<ClusterMemberRecord> {
        let row = entry.flatten().ok_or(Error::Denied)?;
        let m: ClusterMemberRecord = row.decode().map_err(|_| Error::Denied)?;
        if m.cluster_id != *cluster_id
            || m.node_id != *node
            || !m.state.is_authorized()
            || row.key != cluster_member_key(node)
        {
            return Err(Error::Denied);
        }
        Ok(m)
    };
    let local = member(rows.next(), local_node)?;
    let holder = revision
        .placement
        .recipients
        .get(local_node)
        .ok_or(Error::Denied)?;
    if local.node_public_key != holder.member_key {
        return Err(Error::Denied);
    }
    if let Some((node, key)) = peer {
        let origin = if node == local_node {
            local
        } else {
            member(rows.next(), node)?
        };
        if origin.node_public_key != key {
            return Err(Error::Denied);
        }
    }
    crate::withdrawal::observe(cluster, &entry, &mut revision).await?;
    crate::withdrawal::effective(cluster, &mut revision).await?;
    if !revision.placement.recipients.contains_key(local_node) {
        return Err(Error::Denied);
    }
    Ok((entry, revision))
}

pub(crate) async fn validate_recipients(
    cluster: &dyn ClusterAccess,
    cluster_id: &Id,
    recipients: &std::collections::BTreeMap<Id, crate::Recipient>,
) -> Result<()> {
    recipient_fences(cluster, cluster_id, recipients)
        .await
        .map(|_| ())
}

pub(super) async fn recipient_fences(
    cluster: &dyn ClusterAccess,
    cluster_id: &Id,
    recipients: &std::collections::BTreeMap<Id, crate::Recipient>,
) -> Result<Vec<KvCompare>> {
    if recipients.is_empty() || recipients.len() > crate::crypto::MAX_RECIPIENTS {
        return Err(Error::InvalidRecipient);
    }
    let keys = recipients.keys().map(cluster_member_key).collect();
    let rows = cluster
        .kv_get_authoritative_exact_set_async(keys)
        .await
        .map_err(|_| Error::Stale)?
        .value;
    if rows.len() != recipients.len() {
        return Err(Error::Denied);
    }
    let mut fences = Vec::with_capacity(rows.len());
    for ((node, recipient), row) in recipients.iter().zip(rows) {
        use base64::Engine as _;
        let key = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(&recipient.member_key)
            .map_err(|_| Error::Denied)?;
        signature::UnparsedPublicKey::new(&signature::ED25519, key)
            .verify(
                &recipient
                    .enrollment_message(cluster_id, node)
                    .map_err(|_| Error::Invalid)?,
                &recipient.enrollment_signature,
            )
            .map_err(|_| Error::Denied)?;
        let row = row.ok_or(Error::Denied)?;
        let member: ClusterMemberRecord = row.decode().map_err(|_| Error::Denied)?;
        if row.key != cluster_member_key(node)
            || member.cluster_id != *cluster_id
            || &member.node_id != node
            || !member.state.is_authorized()
            || member.node_public_key != recipient.member_key
        {
            return Err(Error::Denied);
        }
        fences.push(crate::cutover::at_revision(&row));
    }
    Ok(fences)
}

/// Report only existence of references already known to the caller. A locked or
/// remote holder does not require reauthentication. Corrupt evidence is unavailable.
pub(crate) async fn binding_status(
    cluster: &dyn ClusterAccess,
    id: &Id,
    refs: &[ItemRef],
) -> Result<Vec<sinomo_api::vault::provider::BindingStatus>> {
    use sinomo_api::vault::provider::BindingStatus::*;
    if refs.len() > 256 {
        return Err(Error::Invalid);
    }
    let rows = cluster
        .kv_get_authoritative_exact_set_async(refs.iter().map(ItemRefExt::key).collect())
        .await
        .map_err(|_| Error::Stale)?
        .value;
    if rows.len() != refs.len() {
        return Err(Error::Stale);
    }
    Ok(refs
        .iter()
        .zip(rows)
        .map(|(r, row)| match row {
            None => Missing,
            Some(e) => match verify_head(&e, id, r) {
                Ok(h) if h.revision.is_some() => Present,
                Ok(_) => Missing,
                Err(_) => Unavailable,
            },
        })
        .collect())
}

pub(crate) async fn current(
    cluster: &dyn ClusterAccess,
    cluster_id: &Id,
    reference: &ItemRef,
) -> Result<Revision> {
    current_binding(cluster, cluster_id, reference)
        .await?
        .ok_or(Error::Denied)
}
pub(crate) async fn current_binding(
    cluster: &dyn ClusterAccess,
    cluster_id: &Id,
    reference: &ItemRef,
) -> Result<Option<Revision>> {
    let row = cluster
        .kv_get_authoritative_async(&reference.key())
        .await
        .map_err(|_| Error::Stale)?
        .value
        .ok_or(Error::Stale)?;
    let mut revision = verify_head(&row, cluster_id, reference)?.revision;
    if let Some(r) = &mut revision {
        crate::withdrawal::observe(cluster, &row, r).await?;
        crate::withdrawal::effective(cluster, r).await?;
    }
    Ok(revision)
}

/// Discovery supplies candidates only. Each record must verify against its own
/// address and a fresh exact-set read still gates acceptance or execution.
pub(crate) async fn heads(
    cluster: &dyn ClusterAccess,
    cluster_id: &Id,
) -> Result<Vec<(ItemRef, Option<Revision>)>> {
    let rows = cluster
        .kv_range_prefix_complete_authoritative_async("/vault/items/".into())
        .await
        .map_err(|_| Error::Stale)?
        .value;
    let mut result = Vec::new();
    for row in rows {
        if let Ok(candidate) = row.decode::<SignedHead>() {
            let reference = candidate.head.reference;
            if let Ok(head) = verify_head(&row, cluster_id, &reference) {
                result.push((reference, head.revision));
            }
        }
    }
    Ok(result)
}

pub(super) fn retired_manager(
    head: &KvEntry,
    cluster: &Id,
    r: &ItemRef,
) -> Result<Option<sinomo_api::vault::withdrawal::Manager>> {
    Ok(verify_head(head, cluster, r)?.cleanup_manager)
}
pub(super) async fn policy_state(
    db: &dyn ClusterAccess,
    cluster: &Id,
    r: &ItemRef,
) -> Result<(
    KvEntry,
    Option<Revision>,
    Vec<sinomo_api::vault::withdrawal::Removal>,
)> {
    let entry = db
        .kv_get_authoritative_async(&r.key())
        .await
        .map_err(|_| Error::Stale)?
        .value
        .ok_or(Error::Stale)?;
    let mut h = verify_head(&entry, cluster, r)?;
    if let Some(rev) = &mut h.revision {
        crate::withdrawal::observe(db, &entry, rev).await?;
        h.removals.extend(crate::withdrawal::removed(rev));
    }
    Ok((entry, h.revision, h.removals))
}

pub(crate) async fn revision_floor(
    cluster: &dyn ClusterAccess,
    cluster_id: &Id,
    reference: &ItemRef,
    node: &Id,
) -> Result<Option<u64>> {
    let row = cluster
        .kv_get_authoritative_async(&reference.key())
        .await
        .map_err(|_| Error::Stale)?
        .value
        .ok_or(Error::Stale)?;
    let head = verify_head(&row, cluster_id, reference)?;
    Ok((!head
        .revision
        .is_some_and(|r| r.placement.recipients.contains_key(node)))
    .then_some(head.version))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sinomo_core::kv::{KvRevision, KvVersion};

    #[test]
    fn generic_writers_cannot_restore_a_previously_signed_head() {
        let root = tempfile::tempdir().unwrap();
        let mut store = ReplicaStore::new(&sinomo_core::local::SinomoDataDir::new(root.path()));
        store.initialize(b"authority fixture").unwrap();
        let reference = ItemRef::new(&store).unwrap();
        let cluster = Id::generate();
        let head = Head {
            cleanup_manager: None,
            cluster: cluster.clone(),
            reference: reference.clone(),
            creation: 11,
            version: 2,
            revision: None,
            removals: vec![],
        };
        let signature = store
            .signer()
            .unwrap()
            .sign(&head.message().unwrap())
            .as_ref()
            .to_vec();
        let mut entry = KvEntry {
            key: reference.key(),
            value: sinomo_core::kv::encode_kv_value(&SignedHead { head, signature }).unwrap(),
            create_revision: KvRevision(11),
            modify_revision: KvRevision(15),
            version: KvVersion(2),
            lease_id: None,
        };
        assert!(verify_head(&entry, &cluster, &reference).is_ok());
        entry.version = KvVersion(3);
        assert!(verify_head(&entry, &cluster, &reference).is_err());
        entry.version = KvVersion(2);
        entry.create_revision = KvRevision(18);
        assert!(verify_head(&entry, &cluster, &reference).is_err());
        entry.create_revision = KvRevision(11);
        assert!(verify_head(&entry, &Id::generate(), &reference).is_err());
        let mut forged: SignedHead = entry.decode().unwrap();
        forged.head.version = 3;
        entry.value = sinomo_core::kv::encode_kv_value(&forged).unwrap();
        entry.version = KvVersion(3);
        assert!(verify_head(&entry, &cluster, &reference).is_err());
    }
}

pub(crate) fn is_tombstone(entry: &KvEntry, cluster: &Id, reference: &ItemRef) -> Result<bool> {
    Ok(verify_head(entry, cluster, reference)?.revision.is_none())
}

pub(crate) fn verify_recovery_tombstone(
    source: &KvEntry,
    cluster: &Id,
    reference: &ItemRef,
    raw: &[u8],
) -> Result<()> {
    let mut next = source.clone();
    next.version.0 = next.version.0.checked_add(1).ok_or(Error::Stale)?;
    next.value = raw.to_vec();
    if verify_head(&next, cluster, reference)?.revision.is_some() {
        return Err(Error::Denied);
    }
    Ok(())
}

/// Source nodes for operator-reviewed use grants. Custody is checked separately
/// against the signed enrollment of each explicitly approved recipient.
pub(crate) async fn grant_nodes(
    cluster: &dyn ClusterAccess,
    cluster_id: &Id,
    local: &Id,
    member_key: &str,
) -> Result<Vec<sinomo_api::vault::GrantNode>> {
    let members = cluster
        .kv_range_prefix_complete_authoritative_async("/cluster/members/".into())
        .await
        .map_err(|_| Error::Stale)?
        .value;
    let mut nodes = Vec::new();
    for entry in members {
        let member: ClusterMemberRecord = entry.decode().map_err(|_| Error::Stale)?;
        if &member.cluster_id == cluster_id
            && member.state.is_authorized()
            && entry.key == cluster_member_key(&member.node_id)
            && !member.node_public_key.is_empty()
        {
            nodes.push(sinomo_api::vault::GrantNode {
                node: member.node_id,
                name: member.display_name,
                member_key: member.node_public_key,
            });
        }
    }
    if !nodes
        .iter()
        .any(|n| &n.node == local && n.member_key == member_key)
    {
        return Err(Error::Denied);
    }
    nodes.sort_by(|a, b| (&a.name, &a.node).cmp(&(&b.name, &b.node)));
    Ok(nodes)
}
