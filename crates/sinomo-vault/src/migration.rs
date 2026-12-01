//! Durable import before replacing a legacy provider reference. The source is
//! owned by the importer; a vault acknowledgment alone never deletes it.
use crate::{
    Error, Item, ItemRef, Placement, Recipient, ReplicaStore, Result, Revision,
    authority::{self, ItemRefExt},
    crypto,
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sinomo_api::vault::ProviderImportSource;
use sinomo_core::{Id, kv::KvEntry, service::ClusterAccess};
use std::collections::BTreeMap;
use zeroize::Zeroizing;

#[derive(Serialize, Deserialize)]
struct Prepared {
    fingerprint: [u8; 32],
    reference: ItemRef,
    revision: Revision,
    #[serde(with = "serde_bytes")]
    envelope: Vec<u8>,
}

fn private_hash<T: Serialize>(key: &[u8; 32], context: &str, input: &T) -> Result<[u8; 32]> {
    let encoded =
        Zeroizing::new(serde_json::to_vec(&(context, input)).map_err(|_| Error::Invalid)?);
    Ok(*blake3::keyed_hash(key, &encoded).as_bytes())
}

impl ReplicaStore {
    pub(super) fn purge_imports(
        &self,
        db: &rusqlite::Connection,
        r: &ItemRef,
        floor: u64,
    ) -> Result<()> {
        if !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='provider_imports')",
            [],
            |q| q.get::<_, bool>(0),
        )? {
            return Ok(());
        }
        let mut query = db.prepare("SELECT slot,prepared FROM provider_imports")?;
        let mut remove = vec![];
        for row in query.query_map([], |q| {
            Ok((q.get::<_, Vec<u8>>(0)?, q.get::<_, Vec<u8>>(1)?))
        })? {
            let (slot, sealed) = row?;
            let p: Prepared =
                serde_json::from_slice(&crypto::open(self.storage_key()?, &slot, &sealed)?)
                    .map_err(|_| Error::Crypto)?;
            if &p.reference == r && p.revision.placement.revision <= floor {
                remove.push(slot);
            }
        }
        for slot in remove {
            db.execute_batch(
                "CREATE TABLE IF NOT EXISTS retired_imports(slot BLOB PRIMARY KEY) WITHOUT ROWID",
            )?;
            db.execute("INSERT OR IGNORE INTO retired_imports VALUES(?1)", [&slot])?;
            db.execute("DELETE FROM provider_imports WHERE slot=?1", [&slot])?;
        }
        Ok(())
    }
    fn prepare_import(
        &self,
        cluster: &Id,
        source: &ProviderImportSource,
        item: &Item,
        recipients: BTreeMap<Id, Recipient>,
    ) -> Result<([u8; 32], Prepared)> {
        let key = self.storage_key()?;
        let slot = private_hash(key, "sinomo.vault.import.source.v1", &(cluster, source))?;
        let fingerprint = private_hash(key, "sinomo.vault.import.value.v1", &(item, &recipients))?;
        let mut db = self.connect(false)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS provider_imports (
            slot BLOB PRIMARY KEY, prepared BLOB NOT NULL, anchor INTEGER
        ) WITHOUT ROWID;",
        )?;
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='retired_imports')",
            [],
            |q| q.get::<_, bool>(0),
        )? && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM retired_imports WHERE slot=?1)",
            [slot.as_slice()],
            |q| q.get::<_, bool>(0),
        )? {
            return Err(Error::SourceChanged);
        }
        let existing: Option<Vec<u8>> = tx
            .query_row(
                "SELECT prepared FROM provider_imports WHERE slot=?1",
                [slot.as_slice()],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(existing) = existing {
            let bytes = crypto::open(key, &slot, &existing)?;
            let prepared: Prepared = serde_json::from_slice(&bytes).map_err(|_| Error::Crypto)?;
            if prepared.fingerprint != fingerprint {
                return Err(Error::SourceChanged);
            }
            return Ok((slot, prepared));
        }
        let reference = ItemRef::new(self)?;
        let placement = Placement {
            owner_key: reference.owner_key,
            cluster: cluster.clone(),
            item: reference.item.clone(),
            revision: 2,
            recipients,
        };
        let (revision, envelope) = self.encrypt_owned(&placement, item, None)?;
        let prepared = Prepared {
            fingerprint,
            reference,
            revision,
            envelope,
        };
        let encoded = Zeroizing::new(serde_json::to_vec(&prepared).map_err(|_| Error::Invalid)?);
        let ciphertext = crypto::seal(key, &slot, &encoded)?;
        tx.execute(
            "INSERT INTO provider_imports(slot,prepared) VALUES(?1,?2)",
            params![slot.as_slice(), ciphertext],
        )?;
        tx.commit()?;
        Ok((slot, prepared))
    }

    fn pin_anchor(&self, slot: &[u8; 32], entry: &KvEntry) -> Result<()> {
        let creation = i64::try_from(entry.create_revision.0).map_err(|_| Error::Invalid)?;
        let changed = self.connect(false)?.execute(
            "UPDATE provider_imports SET anchor=?2 WHERE slot=?1 AND (anchor IS NULL OR anchor=?2)",
            params![slot.as_slice(), creation],
        )?;
        if changed == 1 {
            Ok(())
        } else {
            Err(Error::Stale)
        }
    }

    pub(crate) async fn import_provider(
        &self,
        authority: &dyn ClusterAccess,
        cluster: &Id,
        local: &Id,
        source: &ProviderImportSource,
        item: &Item,
        recipients: BTreeMap<Id, Recipient>,
    ) -> Result<ItemRef> {
        authority::validate_recipients(authority, cluster, &recipients).await?;
        let (slot, prepared) = self.prepare_import(cluster, source, item, recipients)?;
        let reference = &prepared.reference;
        let existing = authority
            .kv_get_authoritative_async(&reference.key())
            .await
            .map_err(|_| Error::Stale)?
            .value;
        let entry = match existing {
            Some(entry) => entry,
            None => authority::reserve(authority, reference).await?,
        };
        // A generic KV writer cannot delete and recreate the slot to resurrect
        // a previously removed item, even when the original file was retained.
        self.pin_anchor(&slot, &entry)?;
        if entry.version.0 == 1 {
            self.accept(local, &prepared.revision, &prepared.envelope)?;
            authority::publish(
                authority,
                cluster,
                reference,
                &entry,
                &self.signer()?,
                Some(prepared.revision.clone()),
            )
            .await?;
        }
        let (_, current) = authority::resolve(authority, cluster, reference, local, None).await?;
        if current != prepared.revision {
            return Err(Error::SourceChanged);
        }
        // Verify the durable local value under the published head before the
        // importer can replace configuration or retire the source file.
        self.item(local, &current)?;
        Ok(prepared.reference)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SecretValue;
    use sinomo_api::vault::ProviderImportLocation;
    #[test]
    fn interrupted_import_keeps_one_randomized_envelope_and_detects_changed_input() {
        let tmp = tempfile::tempdir().unwrap();
        let data = sinomo_core::local::SinomoDataDir::new(tmp.path());
        let mut store = ReplicaStore::new(&data);
        let key = store.initialize(b"migration fixture").unwrap();
        let cluster = Id::generate();
        let holders: BTreeMap<_, _> = [(
            Id::generate(),
            Recipient {
                member_key: "fixture".into(),
                wrapping_key: key,
                enrollment_signature: vec![],
            },
        )]
        .into();
        let source = ProviderImportSource {
            provider: "deepseek".into(),
            account: "work".into(),
            location: ProviderImportLocation::ClusterAccount,
        };
        let mut item = Item {
            record: None,
            module_owner: None,
            renewal: None,
            label: "work".into(),
            value: SecretValue::new("fixture-api-key".into()),
            grants: Default::default(),
        };
        let (slot, first) = store
            .prepare_import(&cluster, &source, &item, holders.clone())
            .unwrap();
        drop(store);
        let mut reopened = ReplicaStore::new(&data);
        reopened.unlock(b"migration fixture").unwrap();
        let (second_slot, second) = reopened
            .prepare_import(&cluster, &source, &item, holders.clone())
            .unwrap();
        assert_eq!(slot, second_slot);
        assert_eq!(first.reference, second.reference);
        assert_eq!(first.envelope, second.envelope);
        item.value = SecretValue::new("replacement".into());
        assert!(matches!(
            reopened.prepare_import(&cluster, &source, &item, holders),
            Err(Error::SourceChanged)
        ));
    }
}
