//! A record submission is admitted once under its host-issued receipt. Quorum
//! stores only its executor and opaque identities. The exact recipient and
//! outcome stay in the executor's encrypted store.
use crate::{
    authority, claims, Error, ItemRef, ReplicaStore, Result, Revision, UseGrant,
    service::VaultService,
};
use ring::signature::KeyPair;
use serde::{Deserialize, Serialize};
use sinomo_api::vault::{
    self,
    records::{AuditQuery, GrantLifetime, RecordOutcome, RecordReceipt, ReceiptEvidence},
};
use sinomo_core::{
    Id,
    kv::{KvCompare, KvEntry, KvOp, KvRequestId, KvTxnRequest},
    service::ClusterAccess,
};
use std::time::Duration;

mod store;
#[cfg(test)]
mod tests;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Admission {
    reference: ItemRef,
    executor: Id,
    member_key: String,
    attempt: Id,
}

fn admission_key(receipt: &Id) -> String {
    format!("/vault/record-receipts/{receipt}")
}

async fn admission(db: &dyn ClusterAccess, receipt: &Id) -> Result<Option<Admission>> {
    let key = admission_key(receipt);
    let row = db
        .kv_get_authoritative_async(&key)
        .await
        .map_err(|_| Error::Stale)?
        .value;
    row.map(|entry| {
        if entry.key != key || entry.version.0 != 1 || entry.lease_id.is_some() {
            return Err(Error::Stale);
        }
        entry.decode().map_err(|_| Error::Stale)
    })
    .transpose()
}

#[derive(Serialize, Deserialize)]
struct StoredRecord {
    reference: ItemRef,
    origin: Id,
    executor: Id,
    workload: String,
    operation: String,
    updated: i64,
    receipt: RecordReceipt,
    attempt: Id,
    origin_key: String,
    endpoint: String,
    /// A later regrant cannot authorize a lookup using the earlier permission.
    permit: Option<Id>,
    head_revision: u64,
}

impl VaultService {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn submit_record(
        &self,
        db: &dyn ClusterAccess,
        head: &KvEntry,
        rev: &Revision,
        item: &crate::Item,
        grant: &UseGrant,
        identity: &vault::EffectIdentity,
        origin_key: &str,
        action: &vault::VaultAction,
        guard: &vault::CredentialGuard<'_>,
    ) -> Result<serde_json::Value> {
        let vault::VaultAction::Record {
            invocation,
            binding,
            ..
        } = action
        else {
            return Err(Error::Invalid);
        };
        let (endpoint, _) = binding.recipient().ok_or(Error::Invalid)?;
        let unknown = || Error::RecordUnknown(invocation.clone());
        if admission(db, invocation).await?.is_some() {
            return Err(unknown());
        }
        let once = match &grant.lifetime {
            GrantLifetime::Once(id) => Some(id),
            _ => None,
        };
        let mut tx = match claims::admission(db, &identity.item, head, rev, once, invocation).await
        {
            Ok(tx) => tx,
            Err(error) => {
                return if admission(db, invocation).await?.is_some() {
                    Err(unknown())
                } else {
                    Err(error)
                };
            }
        };
        let key = admission_key(invocation);
        let holder = rev
            .placement
            .recipients
            .get(&identity.node)
            .ok_or(Error::Denied)?;
        let home = Admission {
            reference: identity.item.clone(),
            executor: identity.node.clone(),
            member_key: holder.member_key.clone(),
            attempt: Id::generate(),
        };
        tx.compares.push(KvCompare::Missing { key: key.clone() });
        tx.success
            .push(KvOp::put_serde(key, &home, None).map_err(|_| Error::Invalid)?);
        // A repeated commit reply only licenses the worker whose fresh attempt won.
        let id = KvRequestId(Id::derived(
            "sinomo.vault.record-admission.v1",
            invocation.as_str().as_bytes(),
        ));
        let reply = db
            .kv_commit_compact_async(KvTxnRequest::new(id, tx))
            .await
            .map_err(|_| unknown())?
            .txn_response
            .ok_or_else(unknown)?;
        if !reply.succeeded {
            return if admission(db, invocation).await?.is_some() {
                Err(unknown())
            } else {
                Err(Error::Denied)
            };
        }
        if admission(db, invocation)
            .await
            .map_err(|_| unknown())?
            .as_ref()
            != Some(&home)
        {
            return Err(unknown());
        }

        let permit = rev.withdrawal.as_ref().and_then(|p| {
            p.grants
                .iter()
                .filter(|g| !p.withdrawn.contains_key(&g.id))
                .zip(&item.grants)
                .find(|(_, g)| *g == grant)
                .map(|(p, _)| p.id.clone())
        });
        if rev.withdrawal.is_some() && permit.is_none() {
            return Err(Error::Denied);
        }
        let mut record = StoredRecord {
            updated: crate::audit::now(),
            reference: identity.item.clone(),
            origin: identity.source.clone(),
            executor: identity.node.clone(),
            workload: identity.workload.clone(),
            operation: binding.operation.name().into(),
            receipt: RecordReceipt::unknown(invocation),
            attempt: home.attempt.clone(),
            origin_key: origin_key.into(),
            endpoint: endpoint.to_owned(),
            head_revision: head.modify_revision.0,
            permit,
        };
        self.live
            .lock()
            .map_err(|_| unknown())?
            .store
            .begin_record(&record)
            .map_err(|_| unknown())?;
        let dispatch_guard = || -> vault::CredentialGuardFuture<'_> {
            Box::pin(async {
                if admission(db, invocation).await.ok().flatten().as_ref() != Some(&home) {
                    return Err(vault::CredentialEffectError::Invalid);
                }
                guard().await
            })
        };
        let result = self
            .executor
            .execute_checked(identity, action, &item.value, &dispatch_guard)
            .await;
        let outcome = match &result {
            Ok(value)
                if value.get("receipt").and_then(|v| v.as_str()) != Some(invocation.as_str()) =>
            {
                return Err(unknown());
            }
            Ok(value)
                if binding.operation == vault::records::RecordOperation::Submit
                    && value.get("accepted").and_then(|v| v.as_bool()) == Some(false) =>
            {
                RecordOutcome::NotApplied
            }
            Ok(_) => RecordOutcome::Completed,
            Err(vault::CredentialEffectError::Invalid) => RecordOutcome::NotApplied,
            Err(_) => return Err(unknown()),
        };
        let durable = self
            .live
            .lock()
            .map_err(|_| unknown())?
            .store
            .finish_record(&mut record, outcome, ReceiptEvidence::Executor)
            .map_err(|_| unknown())?;
        if durable.outcome != outcome {
            return Err(unknown());
        }
        result.map_err(|_| Error::RecordNotApplied(invocation.clone()))
    }

    pub(super) async fn reconcile_record(
        &self,
        db: &dyn ClusterAccess,
        store: &ReplicaStore,
        r: &ItemRef,
        receipt: &Id,
    ) -> Result<RecordReceipt> {
        let signer = store.signer()?;
        if signer.public_key().as_ref() != r.owner_key {
            return Err(Error::Denied);
        }
        let (cluster, local) = self.local_ids()?;
        let Some(home) = admission(db, receipt).await? else {
            return Ok(RecordReceipt::unknown(receipt));
        };
        if home.reference != *r {
            return Ok(RecordReceipt::unknown(receipt));
        }
        if home.executor == local {
            return self
                .receipt_on_holder(db, Some(store), r, receipt, &home)
                .await;
        }
        let current = authority::current(db, &cluster, r).await;
        if !current.is_ok_and(|rev| {
            rev.placement
                .recipients
                .get(&home.executor)
                .is_some_and(|holder| holder.member_key == home.member_key)
        }) {
            return Ok(RecordReceipt::unknown(receipt));
        }
        crate::withdrawal::current_member(db, &cluster, &home.executor, &home.member_key).await?;
        let mut query = AuditQuery {
            reference: r.clone(),
            receipt: Some(receipt.clone()),
            cluster: cluster.clone(),
            origin: local,
            executor: home.executor.clone(),
            at: crate::audit::now(),
            nonce: Id::generate(),
            signature: vec![],
        };
        query.signature = signer
            .sign(&query.message().map_err(|_| Error::Invalid)?)
            .as_ref()
            .to_vec();
        let reply: RecordReceipt = self
            .protected_rpc(
                &home.executor,
                vault::records::RECONCILE,
                query,
                Duration::from_secs(12),
            )
            .await
            .unwrap_or_else(|_| RecordReceipt::unknown(receipt));
        if reply.receipt != *receipt
            || (reply.outcome == RecordOutcome::Unknown) != reply.evidence.is_none()
        {
            return Err(Error::Denied);
        }
        crate::withdrawal::current_member(db, &cluster, &home.executor, &home.member_key).await?;
        Ok(reply)
    }
    pub(super) async fn reconcile_peer(
        &self,
        db: &dyn ClusterAccess,
        query: AuditQuery,
        peer: &Id,
        key: &str,
    ) -> Result<RecordReceipt> {
        self.verify_audit_query(db, &query, peer, key).await?;
        let receipt = query.receipt.as_ref().ok_or(Error::Invalid)?;
        let Some(home) = admission(db, receipt).await? else {
            return Ok(RecordReceipt::unknown(receipt));
        };
        self.receipt_on_holder(db, None, &query.reference, receipt, &home)
            .await
    }
    async fn receipt_on_holder(
        &self,
        db: &dyn ClusterAccess,
        operator: Option<&ReplicaStore>,
        r: &ItemRef,
        receipt: &Id,
        home: &Admission,
    ) -> Result<RecordReceipt> {
        let (cluster, local) = self.local_ids()?;
        if home.executor != local || home.reference != *r {
            return Err(Error::Denied);
        }
        let read = |s: &ReplicaStore| {
            s.check_enrollment(&cluster, &local, &home.member_key)?;
            s.stored_record(r, receipt)
        };
        let record = if let Some(store) = operator {
            read(store)?
        } else {
            read(&self.live.lock().map_err(|_| Error::Storage)?.store)?
        };
        let Some(mut record) = record else {
            return Ok(RecordReceipt::unknown(receipt));
        };
        if record.attempt != home.attempt || record.reference != *r {
            return Err(Error::Denied);
        }
        if record.receipt.outcome != RecordOutcome::Unknown {
            return Ok(record.receipt);
        }
        let guard = || -> vault::CredentialGuardFuture<'_> {
            Box::pin(async {
                let deny = |_| vault::CredentialEffectError::Invalid;
                let (head, rev) = authority::resolve(
                    db,
                    &cluster,
                    r,
                    &local,
                    Some((&record.origin, &record.origin_key)),
                )
                .await
                .map_err(deny)?;
                let authorized = match &record.permit {
                    Some(id) => rev.withdrawal.as_ref().is_some_and(|p| {
                        p.grants.iter().any(|g| &g.id == id) && !p.withdrawn.contains_key(id)
                    }),
                    None => head.modify_revision.0 == record.head_revision,
                };
                if !authorized || rev.placement.recipients[&local].member_key != home.member_key {
                    return Err(vault::CredentialEffectError::Invalid);
                }
                if let Some(s) = operator {
                    s.check_enrollment(&cluster, &local, &home.member_key)
                } else {
                    self.live
                        .lock()
                        .map_err(|_| vault::CredentialEffectError::Unavailable)?
                        .store
                        .check_enrollment(&cluster, &local, &home.member_key)
                }
                .map_err(deny)
            })
        };
        let outcome = self
            .executor
            .record_status(&record.endpoint, receipt, &guard)
            .await;
        if outcome == RecordOutcome::Unknown {
            return Ok(record.receipt);
        }
        if let Some(s) = operator {
            s.finish_record(&mut record, outcome, ReceiptEvidence::Recipient)
        } else {
            self.live
                .lock()
                .map_err(|_| Error::Storage)?
                .store
                .finish_record(&mut record, outcome, ReceiptEvidence::Recipient)
        }
    }
}
