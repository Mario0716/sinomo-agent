//! Publish verified provider references and the writer floor in one Raft decision.
use crate::{
    authority::{self, ItemRefExt},
    service::VaultService,
    Error, ReplicaStore, Result,
};
use sinomo_api::vault::{self, ItemRef, ProviderBinding, VerifyProviderBinding};
use sinomo_core::{
    Id, ClusterMemberRecord,
    kv::{
        self, ClusterKvRaftConfigRecord, KvCompare, KvEntry, KvRequestId, KvRevision, KvTxnRequest,
    },
    node::cluster_member_key,
    service::ClusterAccess,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use serde_json::{json, Value};

pub(super) const PROVIDERS: &str = "/config/lm/providers";

pub(super) fn document(entry: Option<&KvEntry>) -> Result<Value> {
    let Some(entry) = entry else {
        return Ok(json!({"key":"lm.providers","value":{"accounts":[]},"updated_at":""}));
    };
    let value: Value = entry.decode().map_err(|_| Error::Invalid)?;
    document_value(value)
}
pub(super) fn document_value(value: Value) -> Result<Value> {
    if value.get("key").is_some() {
        if value["key"] != "lm.providers" || !value["value"].is_object() {
            return Err(Error::Invalid);
        }
        Ok(value)
    } else if value.is_object() {
        Ok(json!({"key":"lm.providers","value":value,"updated_at":""}))
    } else {
        Err(Error::Invalid)
    }
}
pub(super) fn account_identity(account: &Value) -> Result<(String, String)> {
    let name = account.get("account").and_then(Value::as_str);
    let provider = account
        .get("provider")
        .and_then(Value::as_str)
        .ok_or(Error::Invalid)?;
    let provider = sinomo_api::lm::normalize_model_provider(provider).ok_or(Error::Invalid)?;
    Ok((
        provider,
        sinomo_api::lm::normalize_provider_account_name(name),
    ))
}
fn clean_document(mut source: Value, bindings: &[ProviderBinding]) -> Result<Value> {
    let mut remaining = BTreeMap::new();
    for binding in bindings {
        if remaining
            .insert((binding.provider.clone(), binding.account.clone()), binding)
            .is_some()
        {
            return Err(Error::Invalid);
        }
    }
    let mut seen = BTreeSet::new();
    if let Some(accounts) = source["value"].get_mut("accounts") {
        for account in accounts.as_array_mut().ok_or(Error::Invalid)? {
            let id = account_identity(account)?;
            if !seen.insert(id.clone()) {
                return Err(Error::Invalid);
            }
            let fields = account.as_object_mut().ok_or(Error::Invalid)?;
            match fields.remove("api_key") {
                None | Some(Value::Null) => (),
                Some(Value::String(value)) if value.is_empty() => (),
                Some(Value::String(value)) => {
                    drop(zeroize::Zeroizing::new(value));
                    let binding = remaining.remove(&id).ok_or(Error::MissingBinding)?;
                    if fields.get("credential_ref").is_some_and(|v| {
                        !v.is_null() && v.as_str() != Some(&binding.reference.encode())
                    }) {
                        return Err(Error::SourceChanged);
                    }
                    fields.insert("credential_ref".into(), binding.reference.encode().into());
                }
                _ => return Err(Error::Invalid),
            }
        }
    }
    if !remaining.is_empty() {
        return Err(Error::SourceChanged);
    }
    Ok(source)
}

fn verify_published(doc: &Value, bindings: &[ProviderBinding]) -> Result<()> {
    clean_document(doc.clone(), &[])?;
    for b in bindings {
        if !doc["value"]["accounts"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|a| {
                account_identity(a).ok() == Some((b.provider.clone(), b.account.clone()))
                    && a["credential_ref"].as_str() == Some(&b.reference.encode())
            })
        {
            return Err(Error::SourceChanged);
        }
    }
    Ok(())
}
async fn current(cluster: &dyn ClusterAccess, key: &str) -> Result<Option<KvEntry>> {
    cluster
        .kv_get_authoritative_async(key)
        .await
        .map_err(|_| Error::Stale)
        .map(|r| r.value)
}
impl VaultService {
    pub(crate) async fn verify_provider_binding(
        &self,
        cluster: &dyn ClusterAccess,
        request: &VerifyProviderBinding,
        signer: Option<(&Id, &str)>,
        operator: Option<&ReplicaStore>,
    ) -> Result<KvRevision> {
        let (cluster_id, node) = self.local_ids()?;
        let binding = &request.binding;
        if node != binding.holder || cluster_id != request.cluster {
            return Err(Error::Denied);
        }
        let source = current(cluster, PROVIDERS)
            .await?
            .ok_or(Error::SourceChanged)?;
        if source.modify_revision.0 != request.source_revision {
            return Err(Error::SourceChanged);
        }
        let source = document(Some(&source))?;
        let mut matches = source["value"]["accounts"]
            .as_array()
            .ok_or(Error::SourceChanged)?
            .iter()
            .filter(|v| {
                account_identity(v).ok().as_ref()
                    == Some(&(binding.provider.clone(), binding.account.clone()))
            });
        let account = matches.next().ok_or(Error::SourceChanged)?;
        if matches.next().is_some() {
            return Err(Error::Invalid);
        }
        let value = account["api_key"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(Error::SourceChanged)?;
        let (head, revision) =
            authority::resolve(cluster, &cluster_id, &binding.reference, &node, signer).await?;
        let check = |store: &ReplicaStore| -> Result<()> {
            store.check_enrollment(
                &cluster_id,
                &node,
                &revision.placement.recipients[&node].member_key,
            )?;
            let item = store.item(&node, &revision)?;
            if !constant_time_equal(value.as_bytes(), item.value.expose_secret().as_bytes()) {
                return Err(Error::SourceChanged);
            }
            Ok(())
        };
        if let Some(store) = operator {
            check(store)?;
        } else {
            check(&self.live.lock().map_err(|_| Error::Storage)?.store)?;
        }
        Ok(head.modify_revision)
    }

    pub(crate) async fn bind_retained_provider(
        &self,
        cluster: &dyn ClusterAccess,
        store: &ReplicaStore,
        provider: &str,
        account: &str,
        reference: &ItemRef,
        legacy: bool,
        expected: Option<&crate::SecretValue>,
    ) -> Result<bool> {
        let (cluster_id, node) = self.local_ids()?;
        let rows = cluster
            .kv_get_authoritative_exact_set_async(vec![
                PROVIDERS.into(),
                kv::VAULT_WRITER_FLOOR_KEY.into(),
                cluster_member_key(&node),
            ])
            .await
            .map_err(|_| Error::Stale)?
            .value;
        let [Some(source), Some(floor), Some(member)] = rows.as_slice() else {
            return Err(Error::LegacyWriter);
        };
        if floor.decode::<kv::RaftWriterProtocol>().ok() != Some(kv::RaftWriterProtocol::VaultV1) {
            return Err(Error::Stale);
        }
        let (head, base) = authority::resolve(cluster, &cluster_id, reference, &node, None).await?;
        let holder = base.placement.recipients.get(&node).ok_or(Error::Denied)?;
        store.check_enrollment(&cluster_id, &node, &holder.member_key)?;
        let item = store.item(&node, &base)?;
        let tag_data = serde_json::to_vec(&(
            "sinomo.vault.file-retirement.v1",
            &cluster_id,
            provider,
            account,
            reference,
            legacy,
        ))
        .map_err(|_| Error::Invalid)?;
        let tag = blake3::keyed_hash(store.storage_key()?, &tag_data);
        let marker_key = format!("/vault/migrations/{}", tag.to_hex());
        let published = current(cluster, &marker_key).await?;
        let db = store.connect(false)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS retired_sources(tag BLOB PRIMARY KEY) WITHOUT ROWID;",
        )?;
        let completed: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM retired_sources WHERE tag=?1)",
            [tag.as_bytes().as_slice()],
            |row| row.get(0),
        )?;
        if let Some(expected) = expected {
            if !constant_time_equal(
                item.value.expose_secret().as_bytes(),
                expected.expose_secret().as_bytes(),
            ) {
                return Err(Error::SourceChanged);
            }
        } else if !completed {
            return Err(Error::SourceChanged);
        }
        drop(db);
        // Require a usable current token before retiring the only recoverable file.
        if base.renewal.is_some() {
            self.effective_token(cluster, reference, &node, &head, &base, Some(store))
                .await?;
        }
        let mut doc = clean_document(document(Some(source))?, &[])?;
        if (published.is_some() || completed || expected.is_none())
            && !doc["value"]["accounts"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|a| {
                    account_identity(a).ok() == Some((provider.into(), account.into()))
                        && a["credential_ref"].as_str() == Some(&reference.encode())
                })
        {
            return Err(Error::SourceChanged);
        }
        let accounts = doc["value"]
            .as_object_mut()
            .ok_or(Error::Invalid)?
            .entry("accounts")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or(Error::Invalid)?;
        let id = (provider.to_owned(), account.to_owned());
        if let Some(row) = accounts
            .iter_mut()
            .find(|v| account_identity(v).ok().as_ref() == Some(&id))
        {
            if row["credential_ref"]
                .as_str()
                .is_some_and(|r| r != reference.encode())
            {
                return Err(Error::SourceChanged);
            }
            row["credential_ref"] = reference.encode().into();
        } else {
            accounts.push(json!({"provider":provider,"account":account,"credential_ref":reference.encode(),"enabled":true}));
        }
        let complete = accounts
            .iter()
            .filter(|a| account_identity(a).is_ok_and(|(p, _)| p == provider))
            .all(|a| {
                a["credential_ref"]
                    .as_str()
                    .and_then(ItemRef::parse)
                    .is_some()
            });
        let mut tx = KvTxnRequest::generated(kv::KvTxn {
            compares: [source, floor, member, &head]
                .into_iter()
                .map(|e| KvCompare::ModifyRevisionEquals {
                    key: e.key.clone(),
                    revision: e.modify_revision,
                })
                .collect(),
            success: vec![kv::KvOp::put_serde(PROVIDERS, &doc, None).map_err(|_| Error::Invalid)?],
            failure: vec![],
        });
        if let Some(entry) = published {
            tx.txn.compares.push(at_revision(&entry));
        } else {
            tx.txn.compares.push(KvCompare::Missing {
                key: marker_key.clone(),
            });
            tx.txn
                .success
                .push(kv::KvOp::put_serde(marker_key, &true, None).map_err(|_| Error::Invalid)?);
        }
        let result = cluster
            .kv_commit_compact_async(tx)
            .await
            .map_err(|_| Error::UnknownOutcome)?;
        if !result.txn_response.is_some_and(|r| r.succeeded) {
            return Err(Error::SourceChanged);
        }
        if complete {
            store.connect(false)?.execute(
                "INSERT OR IGNORE INTO retired_sources VALUES(?1)",
                [tag.as_bytes().as_slice()],
            )?;
        }
        Ok(complete)
    }

    pub(crate) async fn cutover_local(
        &self,
        cluster: &dyn ClusterAccess,
        store: &ReplicaStore,
        legacy: bool,
        bindings: Vec<ProviderBinding>,
    ) -> Result<()> {
        let (id, node) = self.local_ids()?;
        let floor = current(cluster, kv::VAULT_WRITER_FLOOR_KEY)
            .await?
            .ok_or(Error::LegacyWriter)?;
        if floor.decode::<kv::RaftWriterProtocol>().ok() != Some(kv::RaftWriterProtocol::VaultV1) {
            return Err(Error::LegacyWriter);
        }
        let config = current(cluster, PROVIDERS).await?.ok_or(Error::Stale)?;
        let mut cluster_doc = clean_document(document(Some(&config))?, &[])?;
        let key = sinomo_config::ConfigKey::new("lm.providers").map_err(|_| Error::Invalid)?;
        let path = if legacy {
            std::path::PathBuf::from("config/models.json")
        } else {
            std::path::PathBuf::from("configs").join(key.local_relative_path())
        };
        let source = sinomo_core::storage::durable_file::read_optional_object_file_bytes(
            &self.data.root().join(&path),
            16 * 1024 * 1024,
        )
        .map_err(|_| Error::Storage)?;
        let Some(bytes) = source else {
            // The legacy alias can already have been removed by a completed attempt.
            if !legacy {
                return Err(Error::SourceChanged);
            }
            let existing = sinomo_core::storage::durable_file::read_optional_object_file_bytes(
                &self
                    .data
                    .root()
                    .join("configs")
                    .join(key.local_relative_path()),
                16 * 1024 * 1024,
            )
            .map_err(|_| Error::Storage)?
            .ok_or(Error::SourceChanged)?;
            let current =
                document_value(serde_json::from_slice(&existing).map_err(|_| Error::Invalid)?)?;
            verify_published(&current, &bindings)?;
            return verify_published(&cluster_doc, &bindings);
        };
        let bytes = zeroize::Zeroizing::new(bytes);
        let doc = document_value(serde_json::from_slice(&bytes).map_err(|_| Error::Invalid)?)?;
        if verify_published(&doc, &bindings).is_ok() {
            return verify_published(&cluster_doc, &bindings);
        }
        let cleaned = clean_document(doc.clone(), &bindings)?;
        let member = current(cluster, &cluster_member_key(&node))
            .await?
            .ok_or(Error::Denied)?;
        let mut comparisons = vec![
            at_revision(&member),
            at_revision(&config),
            at_revision(&floor),
        ];
        let mut success = Vec::new();
        for binding in &bindings {
            if binding.holder != node {
                return Err(Error::Denied);
            }
            let (head, revision) =
                authority::resolve(cluster, &id, &binding.reference, &node, None).await?;
            let account = doc["value"]["accounts"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|a| {
                    account_identity(a).ok()
                        == Some((binding.provider.clone(), binding.account.clone()))
                })
                .ok_or(Error::SourceChanged)?;
            let expected = account["api_key"].as_str().ok_or(Error::Invalid)?;
            if !constant_time_equal(
                store
                    .item(&node, &revision)?
                    .value
                    .expose_secret()
                    .as_bytes(),
                expected.as_bytes(),
            ) {
                return Err(Error::SourceChanged);
            }
            comparisons.push(at_revision(&head));
            let identity = serde_json::to_vec(&(
                "sinomo.vault.local-provider.v1",
                &id,
                &node,
                legacy,
                &binding.reference,
                &binding.provider,
                &binding.account,
            ))
            .map_err(|_| Error::Invalid)?;
            let marker = format!(
                "/vault/migrations/{}",
                blake3::keyed_hash(store.storage_key()?, &identity).to_hex()
            );
            if let Some(existing) = current(cluster, &marker).await? {
                verify_published(&cluster_doc, std::slice::from_ref(binding))?;
                comparisons.push(at_revision(&existing));
            } else {
                merge_local_binding(&mut cluster_doc, &cleaned, binding)?;
                comparisons.push(KvCompare::Missing {
                    key: marker.clone(),
                });
                success.push(kv::KvOp::put_serde(marker, &true, None).map_err(|_| Error::Invalid)?);
            }
        }
        success
            .push(kv::KvOp::put_serde(PROVIDERS, &cluster_doc, None).map_err(|_| Error::Invalid)?);
        let tx = KvTxnRequest::generated(kv::KvTxn {
            compares: comparisons,
            success,
            failure: vec![],
        });
        let result = cluster
            .kv_commit_compact_async(tx)
            .await
            .map_err(|_| Error::UnknownOutcome)?;
        if !result.txn_response.is_some_and(|r| r.succeeded) {
            return Err(Error::SourceChanged);
        }
        sinomo_config::publish_retained_local(&self.data, &key, &path, &bytes, &cleaned["value"])
            .map_err(|_| Error::SourceChanged)
    }

    fn sign_writer_vote(
        &self,
        local: &Id,
        digest: &[u8; 32],
        key: &str,
    ) -> Result<kv::VaultVoterAttestation> {
        let identity = sinomo_core::node::load_or_create_main_node_identity(&self.data.root())
            .map_err(|_| Error::Crypto)?;
        if identity.public_key != key {
            return Err(Error::Denied);
        }
        Ok(kv::VaultVoterAttestation {
            voter: local.clone(),
            signature: identity
                .key_pair()
                .map_err(|_| Error::Crypto)?
                .sign(&kv::vault_voter_signing_message(digest))
                .as_ref()
                .to_vec(),
        })
    }
    pub(crate) async fn confirm_writer_upgrade(
        &self,
        cluster: &dyn ClusterAccess,
        peer: &Id,
        key: &str,
        query: vault::WriterApprovalRequest,
    ) -> Result<kv::VaultVoterAttestation> {
        let (id, local) = self.local_ids()?;
        if query.cluster != id || query.voter != local {
            return Err(Error::Denied);
        }
        let rows = cluster
            .kv_get_authoritative_exact_set_async(vec![
                cluster_member_key(peer),
                cluster_member_key(&local),
                kv::cluster_kv_raft_config_key(),
            ])
            .await
            .map_err(|_| Error::Stale)?
            .value;
        let [Some(origin), Some(holder), Some(config)] = rows.as_slice() else {
            return Err(Error::Denied);
        };
        let origin: ClusterMemberRecord = origin.decode().map_err(|_| Error::Denied)?;
        let holder: ClusterMemberRecord = holder.decode().map_err(|_| Error::Denied)?;
        let config: ClusterKvRaftConfigRecord = config.decode().map_err(|_| Error::Stale)?;
        if origin.cluster_id != id
            || &origin.node_id != peer
            || origin.node_public_key != key
            || !origin.state.is_authorized()
            || holder.cluster_id != id
            || holder.node_id != local
            || !holder.state.is_authorized()
            || config.cluster_id != id
            || !config.voters.contains(&local)
        {
            return Err(Error::Denied);
        }
        let confirmed: bool = self
            .protected_rpc(
                peer,
                vault::CONFIRM,
                vault::ConfirmUse {
                    operation_id: query.operation,
                    digest: query.digest,
                },
                Duration::from_secs(4),
            )
            .await?;
        if !confirmed {
            return Err(Error::Denied);
        }
        self.sign_writer_vote(&local, &query.digest, &holder.node_public_key)
    }
    pub(crate) async fn cutover(
        &self,
        cluster: &dyn ClusterAccess,
        store: &ReplicaStore,
        bindings: Vec<ProviderBinding>,
    ) -> Result<()> {
        let (cluster_id, local) = self.local_ids()?;
        let config_key = kv::cluster_kv_raft_config_key();
        let rows = cluster
            .kv_get_authoritative_exact_set_async(vec![
                config_key,
                PROVIDERS.into(),
                kv::VAULT_WRITER_FLOOR_KEY.into(),
            ])
            .await
            .map_err(|_| Error::Stale)?
            .value;
        let [Some(config), source, floor] = rows.as_slice() else {
            return Err(Error::Stale);
        };
        let original = document(source.as_ref())?;
        if let Some(floor) = floor {
            if floor
                .decode::<kv::RaftWriterProtocol>()
                .map_err(|_| Error::Stale)?
                != kv::RaftWriterProtocol::VaultV1
            {
                return Err(Error::Stale);
            }
            clean_document(original.clone(), &[])?;
            for b in bindings {
                let matched = original["value"]["accounts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|a| {
                        account_identity(a).ok() == Some((b.provider.clone(), b.account.clone()))
                            && a["credential_ref"].as_str() == Some(&b.reference.encode())
                    });
                if !matched {
                    return Err(Error::SourceChanged);
                }
            }
            return Ok(());
        }
        let clean = clean_document(original, &bindings)?;
        let configuration: ClusterKvRaftConfigRecord = config.decode().map_err(|_| Error::Stale)?;
        if configuration.cluster_id != cluster_id || configuration.voters.is_empty() {
            return Err(Error::Stale);
        }
        let mut observed = BTreeMap::new();
        let mut voters = BTreeMap::new();
        for voter in &configuration.voters {
            let key = cluster_member_key(voter);
            let row = current(cluster, &key).await?.ok_or(Error::Denied)?;
            let member: ClusterMemberRecord = row.decode().map_err(|_| Error::Denied)?;
            if member.cluster_id != cluster_id
                || &member.node_id != voter
                || !member.state.is_authorized()
            {
                return Err(Error::Denied);
            }
            observed.insert(key, row.modify_revision);
            voters.insert(voter.clone(), member.node_public_key);
        }
        for binding in bindings {
            let member_key = cluster_member_key(&binding.holder);
            let member = current(cluster, &member_key).await?.ok_or(Error::Denied)?;
            let m: ClusterMemberRecord = member.decode().map_err(|_| Error::Denied)?;
            if m.cluster_id != cluster_id || m.node_id != binding.holder || !m.state.is_authorized()
            {
                return Err(Error::Denied);
            }
            if observed
                .insert(member_key, member.modify_revision)
                .is_some_and(|r| r != member.modify_revision)
            {
                return Err(Error::SourceChanged);
            }
            let request = VerifyProviderBinding {
                cluster: cluster_id.clone(),
                source_revision: source
                    .as_ref()
                    .ok_or(Error::SourceChanged)?
                    .modify_revision
                    .0,
                binding,
            };
            let revision: KvRevision = if request.binding.holder == local {
                self.verify_provider_binding(cluster, &request, None, Some(store))
                    .await?
            } else {
                self.protected_rpc(
                    &request.binding.holder,
                    vault::VERIFY_PROVIDER,
                    request.clone(),
                    Duration::from_secs(10),
                )
                .await?
            };
            let key = request.binding.reference.key();
            if observed.insert(key, revision).is_some() {
                return Err(Error::Invalid);
            }
        }
        let mut txn = kv::vault_cutover_transaction(
            config,
            source.as_ref(),
            kv::encode_kv_value(&clean).map_err(|_| Error::Invalid)?,
            observed
                .into_iter()
                .map(|(key, revision)| KvCompare::ModifyRevisionEquals { key, revision })
                .collect(),
        )
        .map_err(|_| Error::Invalid)?;
        let digest = kv::vault_cutover_digest(&cluster_id, &txn).map_err(|_| Error::Invalid)?;
        let mut proofs = Vec::with_capacity(voters.len());
        for (voter, key) in &voters {
            if voter == &local {
                proofs.push(self.sign_writer_vote(&local, &digest, key)?);
            } else {
                let operation = Id::generate();
                self.arm_confirmation(
                    operation.clone(),
                    voter,
                    key,
                    digest,
                    Duration::from_secs(8),
                )?;
                let query = vault::WriterApprovalRequest {
                    cluster: cluster_id.clone(),
                    voter: voter.clone(),
                    operation: operation.clone(),
                    digest,
                };
                let result = self
                    .protected_rpc(voter, vault::WRITER_APPROVE, query, Duration::from_secs(7))
                    .await;
                self.pending
                    .lock()
                    .map_err(|_| Error::Storage)?
                    .remove(&operation);
                proofs.push(result.map_err(|_| Error::LegacyWriter)?);
            }
        }
        kv::attach_vault_voter_attestations(&mut txn, proofs).map_err(|_| Error::Invalid)?;
        let encoded = kv::encode_kv_value(&txn).map_err(|_| Error::Invalid)?;
        let id = KvRequestId::derived("sinomo.vault.cutover.v1", blake3::hash(&encoded).as_bytes());
        let result = cluster
            .kv_commit_compact_async(KvTxnRequest::new(id, txn))
            .await
            .map_err(|_| Error::UnknownOutcome)?;
        if result.txn_response.is_some_and(|r| r.succeeded) {
            Ok(())
        } else {
            Err(Error::SourceChanged)
        }
    }
}
fn constant_time_equal(left: &[u8], right: &[u8]) -> bool {
    use subtle::ConstantTimeEq;
    bool::from(left.ct_eq(right))
}

pub(super) fn at_revision(entry: &KvEntry) -> KvCompare {
    KvCompare::ModifyRevisionEquals {
        key: entry.key.clone(),
        revision: entry.modify_revision,
    }
}

fn merge_local_binding(
    cluster_doc: &mut Value,
    cleaned: &Value,
    binding: &ProviderBinding,
) -> Result<()> {
    let rows = cluster_doc["value"]
        .as_object_mut()
        .ok_or(Error::Invalid)?
        .entry("accounts")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or(Error::Invalid)?;
    let account_id = (binding.provider.clone(), binding.account.clone());
    if let Some(row) = rows
        .iter_mut()
        .find(|row| account_identity(row).ok().as_ref() == Some(&account_id))
    {
        if row["credential_ref"]
            .as_str()
            .is_some_and(|r| r != binding.reference.encode())
        {
            return Err(Error::SourceChanged);
        }
        row["credential_ref"] = binding.reference.encode().into();
    } else {
        let imported = cleaned["value"]["accounts"]
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|row| account_identity(row).ok().as_ref() == Some(&account_id))
            })
            .ok_or(Error::Invalid)?;
        rows.push(imported.clone());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_import_preserves_account_options_and_cannot_replace_another_binding() {
        let binding = ProviderBinding {
            provider: "openai".into(),
            account: "work".into(),
            holder: Id::generate(),
            reference: ItemRef {
                owner_key: [1; 32],
                item: Id::generate(),
            },
        };
        let source = json!({"value":{"accounts":[{"provider":"openai","account":"work","credential_ref":binding.reference.encode(),"default_model":"local"}]}});
        let mut clustered = json!({"value":{"accounts":[{"provider":"openai","account":"work","default_model":"cluster"}]}});
        merge_local_binding(&mut clustered, &source, &binding).unwrap();
        assert_eq!(
            clustered["value"]["accounts"][0]["default_model"],
            "cluster"
        );
        assert_eq!(
            clustered["value"]["accounts"][0]["credential_ref"],
            binding.reference.encode()
        );
        let mut empty = json!({"value":{}});
        merge_local_binding(&mut empty, &source, &binding).unwrap();
        assert_eq!(empty, source);
        clustered["value"]["accounts"][0]["credential_ref"] = "another binding".into();
        assert!(matches!(
            merge_local_binding(&mut clustered, &source, &binding),
            Err(Error::SourceChanged)
        ));
    }
}
