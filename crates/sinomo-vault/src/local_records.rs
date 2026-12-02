//! Operator-only records that have never been published to cluster authority.
use crate::{Error, Item, ItemRef, MAX_RECORD_BYTES, ReplicaStore, Result, crypto, records};
use ring::signature::KeyPair;
#[cfg(test)]
use rusqlite::TransactionBehavior;
use rusqlite::{Connection, OptionalExtension, params};
#[cfg(test)]
use sinomo_api::vault::{ItemSummary, OperatorCommand, OperatorReply};
#[cfg(test)]
use sinomo_core::Id;
use zeroize::Zeroizing;

impl ReplicaStore {
    pub fn initialized(&self) -> Result<bool> {
        self.check_host()?;
        match self.connect(false) {
            Err(Error::NotInitialized) => Ok(false),
            Ok(db) => Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='node_keys')", [], |r|r.get(0))?),
            Err(e) => Err(e),
        }
    }

    pub(crate) fn local_db(&self) -> Result<Connection> {
        let db = self.connect(false)?;
        Self::ensure_local_tables(&db)?;
        Ok(db)
    }

    pub(super) fn ensure_local_tables(db: &Connection) -> Result<()> {
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS local_records (
            reference TEXT PRIMARY KEY, revision INTEGER NOT NULL, sealed BLOB NOT NULL
        ) WITHOUT ROWID; CREATE TABLE IF NOT EXISTS local_publications(reference TEXT PRIMARY KEY, sealed BLOB NOT NULL) WITHOUT ROWID;",
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn local_library_id(owner_key: &[u8; 32]) -> Id {
        Id::derived("sinomo.vault.local-library.v1", owner_key)
    }

    fn local_aad(reference: &ItemRef, version: u64) -> Vec<u8> {
        format!(
            "sinomo.vault.local-item.v1/{}/{version}",
            reference.encode()
        )
        .into_bytes()
    }

    pub(crate) fn seal_local(
        &self,
        reference: &ItemRef,
        version: u64,
        item: &Item,
    ) -> Result<Vec<u8>> {
        let bytes = Self::encode_local(item)?;
        crypto::seal(
            self.storage_key()?,
            &Self::local_aad(reference, version),
            &bytes,
        )
    }

    pub(super) fn encode_local(item: &Item) -> Result<Zeroizing<Vec<u8>>> {
        if item.module_owner.is_some()
            || item.renewal.is_some()
            || !item.grants.is_empty()
            || item.label.trim().is_empty()
            || item.value.expose_secret().is_empty()
        {
            return Err(Error::Invalid);
        }
        records::validate_record(item)?;
        let bytes = Zeroizing::new(serde_json::to_vec(item).map_err(|_| Error::Invalid)?);
        if bytes.len() > MAX_RECORD_BYTES {
            return Err(Error::Invalid);
        }
        Ok(bytes)
    }

    pub(crate) fn local_item(&self, db: &Connection, reference: &ItemRef) -> Result<(u64, Item)> {
        if self.signer()?.public_key().as_ref() != reference.owner_key {
            return Err(Error::Denied);
        }
        let (version, sealed): (i64,Vec<u8>) = db.query_row(
            "SELECT revision,sealed FROM local_records WHERE reference=?1 AND length(sealed)<=?2",
            params![reference.encode(),(MAX_RECORD_BYTES+40) as i64], |r| Ok((r.get(0)?,r.get(1)?))
        ).optional()?.ok_or(Error::Denied)?;
        let version = u64::try_from(version).map_err(|_| Error::Crypto)?;
        let raw = crypto::open(
            self.storage_key()?,
            &Self::local_aad(reference, version),
            &sealed,
        )?;
        Ok((
            version,
            serde_json::from_slice(&raw).map_err(|_| Error::Crypto)?,
        ))
    }

    fn publication_pending(db: &Connection, r: &ItemRef) -> Result<bool> {
        Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM local_publications WHERE reference=?1)",
            [r.encode()],
            |row| row.get(0),
        )?)
    }
    pub(super) fn require_unpublished(db: &Connection, r: &ItemRef) -> Result<()> {
        if Self::publication_pending(db, r)? {
            return Err(Error::PublicationPending);
        }
        Ok(())
    }

    /// This entry point has no cluster data source or path to the replica table.
    #[cfg(test)]
    pub(crate) fn manage_local(&self, command: OperatorCommand) -> Result<OperatorReply> {
        self.check_host()?;
        let owner_key = self
            .signer()?
            .public_key()
            .as_ref()
            .try_into()
            .map_err(|_| Error::Crypto)?;
        let mut db = self.local_db()?;
        let mut reply = OperatorReply::default();
        match command {
            OperatorCommand::Library | OperatorCommand::List => {
                let tx = db.transaction()?;
                let mut q = tx.prepare("SELECT reference FROM local_records ORDER BY reference")?;
                for row in q.query_map([], |r| r.get::<_, String>(0))? {
                    let reference = ItemRef::parse(&row?).ok_or(Error::Crypto)?;
                    let (revision, item) = self.local_item(&tx, &reference)?;
                    reply.items.push(ItemSummary {
                        provider_accounts: Vec::new(),
                        reveal_nodes: vec![],
                        publication_pending: Self::publication_pending(&tx, &reference)?,
                        kind: records::library_kind(&item)?,
                        owned_here: true,
                        reference,
                        revision,
                        label: item.label,
                        module_workload: None,
                        unavailable_once: Default::default(),
                        holders: vec![],
                        grants: vec![],
                    });
                }
                reply.node = Some(Self::local_library_id(&owner_key));
                reply.execution_unlocked = Some(false);
            }
            OperatorCommand::Create { item, recipients } if recipients.is_empty() => {
                let reference = ItemRef {
                    item: Id::generate(),
                    owner_key,
                };
                db.execute(
                    "INSERT INTO local_records VALUES(?1,1,?2)",
                    params![reference.encode(), self.seal_local(&reference, 1, &item)?],
                )?;
                reply.reference = Some(reference);
            }
            OperatorCommand::Edit { reference, change } => {
                let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
                Self::require_unpublished(&tx, &reference)?;
                let (revision, mut item) = self.local_item(&tx, &reference)?;
                records::edit_value(&mut item, change)?;
                let version = revision.checked_add(1).ok_or(Error::Invalid)?;
                tx.execute(
                    "UPDATE local_records SET revision=?1,sealed=?2 WHERE reference=?3",
                    params![
                        i64::try_from(version).map_err(|_| Error::Invalid)?,
                        self.seal_local(&reference, version, &item)?,
                        reference.encode()
                    ],
                )?;
                tx.commit()?;
                reply.reference = Some(reference);
            }
            OperatorCommand::RevealField { reference, field } => {
                let tx = db.transaction()?;
                Self::require_unpublished(&tx, &reference)?;
                reply.revealed = Some(records::reveal_value(
                    self.local_item(&tx, &reference)?.1,
                    Some(&field),
                )?);
            }
            OperatorCommand::Reveal { reference } => {
                let tx = db.transaction()?;
                Self::require_unpublished(&tx, &reference)?;
                reply.revealed = Some(records::reveal_value(
                    self.local_item(&tx, &reference)?.1,
                    None,
                )?)
            }
            OperatorCommand::Delete { reference } if reference.owner_key == owner_key => {
                let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
                Self::require_unpublished(&tx, &reference)?;
                if tx.execute(
                    "DELETE FROM local_records WHERE reference=?1",
                    [reference.encode()],
                )? != 1
                {
                    return Err(Error::Denied);
                }
                tx.commit()?;
            }
            _ => return Err(Error::Denied),
        }
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sinomo_api::vault::{ItemEdit, SecretValue, records::RecordKind};
    use sinomo_core::local::SinomoDataDir;
    #[test]
    fn local_records_survive_restart_without_enrollment_or_replica_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let data = SinomoDataDir::new(dir.path());
        let mut store = ReplicaStore::new(&data);
        assert!(!store.initialized().unwrap());
        store.initialize(b"test private passphrase").unwrap();
        let item = Item {
            label: "private personal record".into(),
            value: SecretValue::new("synthetic local plaintext".into()),
            record: Some(RecordKind::Note),
            grants: Default::default(),
            module_owner: None,
            renewal: None,
        };
        let r = store
            .manage_local(OperatorCommand::Create {
                item,
                recipients: Default::default(),
            })
            .unwrap()
            .reference
            .unwrap();
        let mut store = ReplicaStore::new(&data);
        assert!(store.unlock(b"incorrect").is_err());
        store.unlock(b"test private passphrase").unwrap();
        assert_eq!(
            store.manage_local(OperatorCommand::List).unwrap().items[0].reference,
            r
        );
        store
            .manage_local(OperatorCommand::Edit {
                reference: r.clone(),
                change: ItemEdit::Rename("Revised".into()),
            })
            .unwrap();
        assert_eq!(
            store
                .manage_local(OperatorCommand::Reveal {
                    reference: r.clone()
                })
                .unwrap()
                .revealed
                .unwrap()
                .expose_secret(),
            "synthetic local plaintext"
        );
        assert!(store.manage_local(OperatorCommand::Enroll).is_err());
        let db = store.local_db().unwrap();
        assert_eq!(
            db.query_row("SELECT count(*) FROM revisions", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert!(
            !std::fs::read(data.vault_dir().join("replica.sqlite"))
                .unwrap()
                .windows(25)
                .any(|w| w == b"synthetic local plaintext")
        );
        store
            .manage_local(OperatorCommand::Delete {
                reference: r.clone(),
            })
            .unwrap();
        assert!(
            store
                .manage_local(OperatorCommand::Reveal { reference: r })
                .is_err()
        );
    }
}
