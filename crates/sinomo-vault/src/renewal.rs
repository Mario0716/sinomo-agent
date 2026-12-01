//! A renewable secret has one mutable token slot per owner-signed policy revision.
//! The slot starts in the transaction that publishes the policy. Only an approved
//! holder can sign a later slot version. Token rotation never edits grants.
use crate::{
    authority::{self, ItemRefExt},
    service::VaultService,
    Error, Item, ItemRef, PlacementExt, ReplicaStore, Result, Revision, SecretValue,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::signature;
use serde::{Serialize, Deserialize};
use sinomo_api::vault::{self, CredentialEffectError};
use sinomo_core::{
    Id,
    kv::{KvCompare, KvEntry, KvOp, KvTxn, KvTxnRequest},
    node::load_or_create_main_node_identity,
    service::ClusterAccess,
};
use std::time::Duration;

pub(crate) fn slot_key(reference: &ItemRef, epoch: u64) -> String {
    format!(
        "/vault/renewals/{}/{}/{epoch}",
        blake3::Hash::from_bytes(reference.owner_key).to_hex(),
        reference.item
    )
}
#[derive(Serialize, Deserialize)]
pub(crate) enum Slot {
    Initial,
    Signed {
        claim: Claim,
        #[serde(with = "serde_bytes")]
        signature: Vec<u8>,
    },
}
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Claim {
    cluster: Id,
    reference: ItemRef,
    policy_revision: u64,
    creation: u64,
    version: u64,
    signer: Id,
    state: State,
}
#[derive(Clone, Serialize, Deserialize)]
enum State {
    Refreshing { operation: Id },
    Ready { revision: Revision },
    Reconnect,
}
fn message(claim: &Claim) -> Result<Vec<u8>> {
    serde_json::to_vec(&("sinomo.vault.token-slot.v1", claim)).map_err(|_| Error::Invalid)
}

async fn read_slot(
    cluster: &dyn ClusterAccess,
    reference: &ItemRef,
    head: &KvEntry,
    base: &Revision,
) -> Result<(KvEntry, Option<State>)> {
    read_slot_inner(cluster, reference, head, base, false).await
}
async fn read_slot_inner(
    cluster: &dyn ClusterAccess,
    reference: &ItemRef,
    head: &KvEntry,
    base: &Revision,
    rewrap: bool,
) -> Result<(KvEntry, Option<State>)> {
    let key = slot_key(reference, base.placement.revision);
    let rows = cluster
        .kv_get_authoritative_exact_set_async(vec![reference.key(), key.clone()])
        .await
        .map_err(|_| Error::Stale)?
        .value;
    let [Some(live), Some(entry)] = rows.as_slice() else {
        return Err(Error::Stale);
    };
    if live != head
        || entry.key != key
        || entry.lease_id.is_some()
        || head.modify_revision.0.checked_add(1) != Some(entry.create_revision.0)
    {
        return Err(Error::Stale);
    }
    let state = match entry.decode::<Slot>().map_err(|_| Error::Stale)? {
        Slot::Initial if entry.version.0 == 1 => None,
        Slot::Signed {
            claim,
            signature: proof,
        } if entry.version.0 > 1 => {
            if claim.cluster != base.placement.cluster
                || claim.reference != *reference
                || claim.policy_revision != base.placement.revision
                || claim.creation != entry.create_revision.0
                || claim.version != entry.version.0
            {
                return Err(Error::Stale);
            }
            let holder = base
                .placement
                .recipients
                .get(&claim.signer)
                .ok_or(Error::Denied)?;
            let public = URL_SAFE_NO_PAD
                .decode(&holder.member_key)
                .map_err(|_| Error::Denied)?;
            signature::UnparsedPublicKey::new(&signature::ED25519, public)
                .verify(&message(&claim)?, &proof)
                .map_err(|_| Error::Denied)?;
            if rewrap
                && base
                    .withdrawal
                    .as_ref()
                    .and_then(|p| {
                        p.replicas
                            .get(&claim.signer)
                            .and_then(|id| p.withdrawn.get(id))
                    })
                    .is_some_and(|v| entry.modify_revision.0 >= *v)
            {
                return Err(Error::Denied);
            }
            if let State::Ready { revision } = &claim.state
                && (revision.renewal != base.renewal
                    || (revision.placement != base.placement
                        && !(rewrap
                            && revision.placement.cluster == base.placement.cluster
                            && revision.placement.item_ref() == base.placement.item_ref()
                            && revision.placement.revision == base.placement.revision
                            && revision
                                .placement
                                .recipients
                                .iter()
                                .all(|(n, r)| base.placement.recipients.get(n) == Some(r)))))
            {
                return Err(Error::Stale);
            }
            Some(claim.state)
        }
        _ => return Err(Error::Stale),
    };
    Ok((entry.clone(), state))
}

impl VaultService {
    pub(super) async fn rewrap_token(
        &self,
        db: &dyn ClusterAccess,
        head: &KvEntry,
        base: &Revision,
        placement: &crate::Placement,
        node: &Id,
    ) -> Result<KvTxn> {
        let r = base.placement.item_ref();
        let (slot, state) = read_slot_inner(db, &r, head, base, true).await?;
        let state = match state {
            None => {
                return Ok(KvTxn {
                    compares: vec![
                        KvCompare::ModifyRevisionEquals {
                            key: slot.key,
                            revision: slot.modify_revision,
                        },
                        KvCompare::ModifyRevisionEquals {
                            key: head.key.clone(),
                            revision: head.modify_revision,
                        },
                    ],
                    success: vec![],
                    failure: vec![],
                });
            }
            Some(State::Ready { revision }) => {
                let live = self.live.lock().map_err(|_| Error::Storage)?;
                let (next, bytes) = live.store.rewrap(node, &revision, placement)?;
                live.store.accept(node, &next, &bytes)?;
                State::Ready { revision: next }
            }
            Some(State::Refreshing { .. } | State::Reconnect) => State::Reconnect,
        };
        self.token_transaction(db, &r, head, base, &slot, state, node)
            .await
    }
    async fn write_slot(
        &self,
        cluster: &dyn ClusterAccess,
        reference: &ItemRef,
        head: &KvEntry,
        base: &Revision,
        previous: &KvEntry,
        state: State,
        local: &Id,
    ) -> Result<()> {
        let tx = self
            .token_transaction(cluster, reference, head, base, previous, state, local)
            .await?;
        let receipt = cluster
            .kv_commit_compact_async(KvTxnRequest::generated(tx))
            .await
            .map_err(|_| Error::UnknownOutcome)?;
        if receipt.txn_response.is_some_and(|r| r.succeeded) {
            Ok(())
        } else {
            Err(Error::Stale)
        }
    }
    async fn token_transaction(
        &self,
        cluster: &dyn ClusterAccess,
        reference: &ItemRef,
        head: &KvEntry,
        base: &Revision,
        previous: &KvEntry,
        state: State,
        local: &Id,
    ) -> Result<KvTxn> {
        let identity =
            load_or_create_main_node_identity(&self.data.root()).map_err(|_| Error::Crypto)?;
        if base.placement.recipients.get(local).map(|h| &h.member_key) != Some(&identity.public_key)
        {
            return Err(Error::Denied);
        }
        let membership_key = sinomo_core::node::cluster_member_key(local);
        let membership = cluster
            .kv_get_authoritative_async(&membership_key)
            .await
            .map_err(|_| Error::Stale)?
            .value
            .ok_or(Error::Denied)?;
        let member: sinomo_core::ClusterMemberRecord =
            membership.decode().map_err(|_| Error::Denied)?;
        if member.cluster_id != base.placement.cluster
            || &member.node_id != local
            || !member.state.is_authorized()
            || member.node_public_key != identity.public_key
        {
            return Err(Error::Denied);
        }
        let claim = Claim {
            cluster: base.placement.cluster.clone(),
            reference: reference.clone(),
            policy_revision: base.placement.revision,
            creation: previous.create_revision.0,
            version: previous.version.0.checked_add(1).ok_or(Error::Invalid)?,
            signer: local.clone(),
            state,
        };
        let proof = identity
            .key_pair()
            .map_err(|_| Error::Crypto)?
            .sign(&message(&claim)?)
            .as_ref()
            .to_vec();
        let mut tx = KvTxn {
            compares: vec![
                KvCompare::ModifyRevisionEquals {
                    key: reference.key(),
                    revision: head.modify_revision,
                },
                KvCompare::ModifyRevisionEquals {
                    key: membership_key,
                    revision: membership.modify_revision,
                },
                KvCompare::ModifyRevisionEquals {
                    key: previous.key.clone(),
                    revision: previous.modify_revision,
                },
            ],
            success: vec![
                KvOp::put_serde(
                    previous.key.clone(),
                    &Slot::Signed {
                        claim,
                        signature: proof,
                    },
                    None,
                )
                .map_err(|_| Error::Invalid)?,
            ],
            failure: vec![],
        };
        crate::withdrawal::fence(
            &mut tx,
            head,
            base,
            &base
                .withdrawal
                .as_ref()
                .map(|p| p.withdrawn.clone())
                .unwrap_or_default(),
        )?;
        Ok(tx)
    }

    pub(crate) async fn fetch_renewal(
        &self,
        cluster: &dyn ClusterAccess,
        reference: &ItemRef,
        peer: &Id,
        member_key: &str,
    ) -> Result<serde_bytes::ByteBuf> {
        let (cluster_id, local) = self.local_ids()?;
        let (head, base) = authority::resolve(
            cluster,
            &cluster_id,
            reference,
            &local,
            Some((peer, member_key)),
        )
        .await?;
        if base
            .placement
            .recipients
            .get(peer)
            .is_none_or(|r| r.member_key != member_key)
        {
            return Err(Error::Denied);
        }
        let (_, Some(State::Ready { revision })) =
            read_slot(cluster, reference, &head, &base).await?
        else {
            return Err(Error::MissingRevision);
        };
        let live = self.live.lock().map_err(|_| Error::Storage)?;
        live.store.check_enrollment(
            &cluster_id,
            &local,
            &base.placement.recipients[&local].member_key,
        )?;
        live.store.envelope(&revision).map(Into::into)
    }

    pub(crate) async fn effective_token(
        &self,
        cluster: &dyn ClusterAccess,
        reference: &ItemRef,
        local: &Id,
        head: &KvEntry,
        base: &Revision,
        operator: Option<&ReplicaStore>,
    ) -> Result<(KvEntry, SecretValue)> {
        let (mut slot, mut state) = read_slot(cluster, reference, head, base).await?;
        if let Some(State::Refreshing { operation }) = &state {
            let receipt = if let Some(s) = operator {
                s.refresh_receipt(operation)?
            } else {
                self.live
                    .lock()
                    .map_err(|_| Error::Storage)?
                    .store
                    .refresh_receipt(operation)?
            };
            if let Some(revision) = receipt {
                if revision.placement != base.placement || revision.renewal != base.renewal {
                    return Err(Error::Stale);
                }
                self.write_slot(
                    cluster,
                    reference,
                    head,
                    base,
                    &slot,
                    State::Ready { revision },
                    local,
                )
                .await?;
                (slot, state) = read_slot(cluster, reference, head, base).await?;
            }
        }
        let revision = match state {
            None => base.clone(),
            Some(State::Ready { revision }) => revision,
            Some(State::Refreshing { .. }) => return Err(Error::RefreshPending),
            Some(State::Reconnect) => return Err(Error::Reauthenticate),
        };
        let read = |store: &ReplicaStore| -> Result<SecretValue> {
            store.check_enrollment(
                &base.placement.cluster,
                local,
                &base.placement.recipients[local].member_key,
            )?;
            Ok(store.item(local, &revision)?.value)
        };
        let current = if let Some(store) = operator {
            read(store)
        } else {
            read(&self.live.lock().map_err(|_| Error::Storage)?.store)
        };
        match current {
            Ok(value) => return Ok((slot, value)),
            Err(Error::MissingRevision) => (),
            Err(e) => return Err(e),
        }
        for node in base.placement.recipients.keys().filter(|n| *n != local) {
            let Ok(raw): Result<serde_bytes::ByteBuf> = self
                .protected_rpc(
                    node,
                    vault::FETCH_RENEWAL,
                    reference.clone(),
                    Duration::from_secs(4),
                )
                .await
            else {
                continue;
            };
            let (now, status) = read_slot(cluster, reference, head, base).await?;
            if now.modify_revision != slot.modify_revision
                || !matches!(status,Some(State::Ready{revision:r}) if r==revision)
            {
                return Err(Error::Stale);
            }
            let accept = |store: &ReplicaStore| -> Result<SecretValue> {
                store.check_enrollment(
                    &base.placement.cluster,
                    local,
                    &base.placement.recipients[local].member_key,
                )?;
                store.accept(local, &revision, &raw)?;
                read(store)
            };
            let value = if let Some(store) = operator {
                accept(store)?
            } else {
                accept(&self.live.lock().map_err(|_| Error::Storage)?.store)?
            };
            return Ok((slot, value));
        }
        Err(Error::Unavailable)
    }

    pub(crate) async fn wait_token(
        &self,
        cluster: &dyn ClusterAccess,
        reference: &ItemRef,
        local: &Id,
        head: &KvEntry,
        base: &Revision,
    ) -> Result<(KvEntry, SecretValue)> {
        let mut changed = self.changes.subscribe();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            match self
                .effective_token(cluster, reference, local, head, base, None)
                .await
            {
                Err(Error::RefreshPending) => (),
                result => return result,
            }
            if !matches!(
                tokio::time::timeout_at(deadline, changed.changed()).await,
                Ok(Ok(()))
            ) {
                return self
                    .effective_token(cluster, reference, local, head, base, None)
                    .await;
            }
        }
    }

    pub(crate) async fn renew(
        &self,
        cluster: &dyn ClusterAccess,
        reference: &ItemRef,
        head: &KvEntry,
        base: &Revision,
        slot: &KvEntry,
        token: &SecretValue,
        origin: &Id,
        key: &str,
        local: &Id,
    ) -> Result<()> {
        let (live, checked) = authority::resolve(
            cluster,
            &base.placement.cluster,
            reference,
            local,
            Some((origin, key)),
        )
        .await?;
        if &live != head || &checked != base {
            return Err(Error::Denied);
        }
        let protocol = base.renewal.ok_or(Error::Reauthenticate)?;
        let op = Id::generate();
        self.write_slot(
            cluster,
            reference,
            head,
            base,
            slot,
            State::Refreshing {
                operation: op.clone(),
            },
            local,
        )
        .await?;
        let (reserved, state) = read_slot(cluster, reference, head, base).await?;
        if !matches!(state,Some(State::Refreshing{operation}) if operation==op) {
            return Err(Error::Stale);
        }
        let check = || {
            self.live
                .lock()
                .map_err(|_| Error::Storage)?
                .store
                .check_enrollment(
                    &base.placement.cluster,
                    local,
                    &base.placement.recipients[local].member_key,
                )
        };
        check()?;
        let (live, checked) = authority::resolve(
            cluster,
            &base.placement.cluster,
            reference,
            local,
            Some((origin, key)),
        )
        .await?;
        if &live != head || &checked != base {
            return Err(Error::Denied);
        }
        let new_token = match (self.refresher)(protocol, token).await {
            Ok(value) => value,
            Err(error) => {
                // A rotated upstream token cannot be recovered by replaying the old one.
                self.write_slot(
                    cluster,
                    reference,
                    head,
                    base,
                    &reserved,
                    State::Reconnect,
                    local,
                )
                .await?;
                return Err(effect_error(error));
            }
        };
        let item = Item {
            record: None,
            module_owner: None,
            renewal: Some(protocol),
            value: new_token,
            label: String::new(),
            grants: Default::default(),
        };
        let (revision, envelope) = base.placement.encrypt(&item)?;
        {
            let replica = self.live.lock().map_err(|_| Error::Storage)?;
            replica.store.check_enrollment(
                &base.placement.cluster,
                local,
                &base.placement.recipients[local].member_key,
            )?;
            replica
                .store
                .accept_with_refresh_receipt(local, &revision, &envelope, Some(&op))?;
        }
        self.write_slot(
            cluster,
            reference,
            head,
            base,
            &reserved,
            State::Ready { revision },
            local,
        )
        .await?;
        self.live
            .lock()
            .map_err(|_| Error::Storage)?
            .store
            .forget_refresh_receipt(&op)?;
        Ok(())
    }
}
pub(crate) fn effect_error(e: CredentialEffectError) -> Error {
    match e {
        CredentialEffectError::Invalid => Error::Invalid,
        CredentialEffectError::Unavailable => Error::Unavailable,
        CredentialEffectError::Uncertain => Error::UnknownOutcome,
        CredentialEffectError::Upstream(code) => Error::Upstream(code),
        CredentialEffectError::RefreshRequired
        | CredentialEffectError::ReauthenticationRequired => Error::Reauthenticate,
    }
}

#[cfg(test)]
#[path = "renewal_tests.rs"]
pub(crate) mod tests;
