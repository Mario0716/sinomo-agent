//! Portable copies of unpublished items. Restore authority is confined to the
//! destination's private SQLite store; it never retires or publishes a source.
use crate::{Error, Item, ItemRef, ReplicaStore, Result, SecretValue, recovery_archive};
use ring::signature::KeyPair;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sinomo_api::vault::{OperatorReply, RestorePreview, RestorePreviewItem, records::RecordKind};
use sinomo_core::Id;
use std::collections::BTreeSet;

const DOMAIN: &str = "sinomo.vault.local-recovery.v1";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Archive {
    owner: [u8; 32],
    records: Vec<Record>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    source: Id,
    kind: Option<RecordKind>,
    label: String,
    value: SecretValue,
}

fn has_table(db: &Connection, name: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
        [name],
        |r| r.get(0),
    )?)
}

impl ReplicaStore {
    pub fn export_local_archive(
        &self,
        references: Vec<ItemRef>,
        recipient: &str,
    ) -> Result<Vec<u8>> {
        self.check_host()?;
        let recipient = recipient.parse().map_err(|_| Error::InvalidRecipient)?;
        let signer = self.signer()?;
        let owner = signer
            .public_key()
            .as_ref()
            .try_into()
            .map_err(|_| Error::Crypto)?;
        let mut db = self.connect(false)?;
        let tx = db.transaction()?;
        if !has_table(&tx, "local_records")? {
            return Err(Error::NoLocalItems);
        }
        let mut records = Vec::new();
        let mut seen = BTreeSet::new();
        let mut size = 0;
        let mut append = |r: ItemRef| -> Result<()> {
            if !seen.insert(r.item.clone()) {
                return Err(Error::Invalid);
            }
            let (_, item) = self.local_item(&tx, &r)?;
            Self::require_unpublished(&tx, &r)?;
            if item.module_owner.is_some() || item.renewal.is_some() || !item.grants.is_empty() {
                return Err(Error::Denied);
            }
            let record = Record {
                source: r.item,
                kind: item.record,
                label: item.label,
                value: item.value,
            };
            size +=
                zeroize::Zeroizing::new(serde_json::to_vec(&record).map_err(|_| Error::Invalid)?)
                    .len();
            if size > recovery_archive::LIMIT {
                return Err(Error::BackupLimit);
            }
            records.push(record);
            Ok(())
        };
        if references.is_empty() {
            let mut query = tx.prepare("SELECT reference FROM local_records ORDER BY reference")?;
            for row in query.query_map([], |r| r.get::<_, String>(0))? {
                append(ItemRef::parse(&row?).ok_or(Error::Crypto)?)?;
            }
        } else {
            for reference in references {
                append(reference)?;
            }
        }
        if records.is_empty() {
            return Err(Error::NoLocalItems);
        }
        tx.commit()?;
        recovery_archive::seal(DOMAIN, Archive { owner, records }, &signer, &recipient)
    }

    /// With no approval, return a read-only preview. Confirmation verifies the
    /// same archive, destination and import receipts inside the write transaction.
    #[cfg(test)]
    pub fn restore_local_archive(
        &self,
        ciphertext: &[u8],
        key: &SecretValue,
        approval: Option<[u8; 32]>,
    ) -> Result<OperatorReply> {
        let owner = self
            .signer()?
            .public_key()
            .as_ref()
            .try_into()
            .map_err(|_| Error::Crypto)?;
        let node = Self::local_library_id(&owner);
        self.import_legacy_archive(ciphertext, key, approval, &node, &node)
    }

    #[cfg(any(feature = "service", test))]
    pub(crate) fn import_legacy_archive(
        &self,
        ciphertext: &[u8],
        key: &SecretValue,
        approval: Option<[u8; 32]>,
        cluster: &Id,
        node: &Id,
    ) -> Result<OperatorReply> {
        self.check_host()?;
        let archive: Archive =
            recovery_archive::open(DOMAIN, ciphertext, key, |a: &Archive| a.owner)?;
        if archive.records.is_empty() {
            return Err(Error::Invalid);
        }
        let owner_key = self
            .signer()?
            .public_key()
            .as_ref()
            .try_into()
            .map_err(|_| Error::Crypto)?;
        let fingerprint = *blake3::hash(ciphertext).as_bytes();
        let mut db = self.connect(false)?;
        let tx = db.transaction_with_behavior(if approval.is_some() {
            TransactionBehavior::Immediate
        } else {
            TransactionBehavior::Deferred
        })?;
        let receipts = has_table(&tx, "local_restore_receipts")?;
        let local_items = has_table(&tx, "local_records")?;
        let publications = has_table(&tx, "local_publications")?;
        let mut seen = BTreeSet::new();
        let mut items = Vec::new();
        let mut pending = Vec::new();
        let mut same_confirmation = approval.is_some();
        for record in archive.records {
            if !seen.insert(record.source.clone()) {
                return Err(Error::Invalid);
            }
            let source = ItemRef {
                owner_key: archive.owner,
                item: record.source,
            };
            let mut hash = blake3::Hasher::new_keyed(self.storage_key()?);
            hash.update(&fingerprint);
            hash.update(source.item.as_str().as_bytes());
            let replacement = ItemRef {
                owner_key,
                item: Id::derived(DOMAIN, hash.finalize().as_bytes()),
            };
            let target = replacement.encode();
            let receipt: Option<[u8; 32]> = if receipts {
                tx.query_row(
                    "SELECT review FROM local_restore_receipts WHERE reference=?1",
                    [&target],
                    |r| r.get(0),
                )
                .optional()?
            } else {
                None
            };
            let staged: bool = local_items
                && tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM local_records WHERE reference=?1)",
                    [&target],
                    |r| r.get(0),
                )?;
            let already_restored = receipt.is_some() && !staged;
            same_confirmation &= receipt.is_some() && receipt == approval;
            let item = Item {
                label: record.label,
                record: record.kind,
                value: record.value,
                grants: Default::default(),
                renewal: None,
                module_owner: None,
            };
            if receipt.is_none() {
                if staged {
                    return Err(Error::RecoveryTarget);
                }
                if publications {
                    Self::require_unpublished(&tx, &replacement)?;
                }
                // Validate before displaying the plan, including per-item size and record shape.
                if approval.is_some() {
                    pending.push((target, self.seal_local(&replacement, 1, &item)?));
                } else {
                    Self::encode_local(&item)?;
                }
            }
            items.push(RestorePreviewItem {
                label: item.label,
                source,
                replacement,
                already_restored,
            });
        }
        let review = *blake3::keyed_hash(
            self.storage_key()?,
            &serde_json::to_vec(&(
                "sinomo.vault.cluster-import-review.v1",
                cluster,
                fingerprint,
                &node,
                &items,
            ))
            .map_err(|_| Error::Invalid)?,
        )
        .as_bytes();
        let Some(approved) = approval else {
            return Ok(OperatorReply {
                restore_preview: Some(RestorePreview {
                    node: node.clone(),
                    review,
                    items,
                }),
                ..Default::default()
            });
        };
        if approved != review && !same_confirmation {
            return Err(Error::RestoreReviewChanged);
        }
        if !pending.is_empty() {
            Self::ensure_local_tables(&tx)?;
            tx.execute_batch("CREATE TABLE IF NOT EXISTS local_restore_receipts(reference TEXT PRIMARY KEY, review BLOB NOT NULL CHECK(length(review)=32)) WITHOUT ROWID;")?;
            for (target, sealed) in pending {
                tx.execute(
                    "INSERT INTO local_records(reference,revision,sealed) VALUES(?1,1,?2)",
                    params![target, sealed],
                )?;
                tx.execute(
                    "INSERT INTO local_restore_receipts(reference,review) VALUES(?1,?2)",
                    params![target, review.as_slice()],
                )?;
            }
        }
        tx.commit()?;
        Ok(OperatorReply {
            restored: items
                .into_iter()
                .map(|i| (i.source, i.replacement))
                .collect(),
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use age::secrecy::ExposeSecret;
    use sinomo_api::vault::{ItemEdit, OperatorCommand};
    use sinomo_core::local::SinomoDataDir;
    fn store() -> (tempfile::TempDir, ReplicaStore) {
        let dir = tempfile::tempdir().unwrap();
        let mut s = ReplicaStore::new(&SinomoDataDir::new(dir.path()));
        s.initialize(b"synthetic local passphrase").unwrap();
        (dir, s)
    }
    fn note(store: &ReplicaStore, label: &str) -> ItemRef {
        store
            .manage_local(OperatorCommand::Create {
                item: Item {
                    label: label.into(),
                    value: SecretValue::new(format!("{label}-private-fixture")),
                    record: Some(RecordKind::Note),
                    renewal: None,
                    module_owner: None,
                    grants: Default::default(),
                },
                recipients: Default::default(),
            })
            .unwrap()
            .reference
            .unwrap()
    }
    fn identity() -> (SecretValue, String) {
        let id = age::x25519::Identity::generate();
        (
            SecretValue::new(id.to_string().expose_secret().to_owned()),
            id.to_public().to_string(),
        )
    }

    #[test]
    fn preview_is_read_only_and_only_the_reviewed_archive_and_destination_can_commit() {
        let (_a, source) = store();
        let (dest_dir, dest) = store();
        let (_c, other) = store();
        let first = note(&source, "included");
        let _other = note(&source, "excluded");
        let (key, recipient) = identity();
        let archive = source
            .export_local_archive(vec![first.clone()], &recipient)
            .unwrap();
        let b = source.export_local_archive(vec![], &recipient).unwrap();
        assert!(!archive.windows(b"included".len()).any(|s| s == b"included"));
        let unchanged = std::fs::read(dest_dir.path().join("vault/replica.sqlite")).unwrap();
        let preview = dest
            .restore_local_archive(&archive, &key, None)
            .unwrap()
            .restore_preview
            .unwrap();
        assert_eq!(preview.items.len(), 1);
        assert_eq!(preview.items[0].source, first);
        assert_ne!(preview.items[0].replacement, first);
        assert!(!preview.items[0].already_restored);
        assert!(matches!(
            dest.restore_local_archive(&archive, &identity().0, None),
            Err(Error::Crypto)
        ));
        let mut damaged = archive.clone();
        *damaged.last_mut().unwrap() ^= 1;
        assert!(dest.restore_local_archive(&damaged, &key, None).is_err());
        assert!(matches!(
            dest.restore_local_archive(&b, &key, Some(preview.review)),
            Err(Error::RestoreReviewChanged)
        ));
        assert!(matches!(
            other.restore_local_archive(&archive, &key, Some(preview.review)),
            Err(Error::RestoreReviewChanged)
        ));
        assert_eq!(
            unchanged,
            std::fs::read(dest_dir.path().join("vault/replica.sqlite")).unwrap()
        );

        let applied = dest
            .restore_local_archive(&archive, &key, Some(preview.review))
            .unwrap();
        let target = applied.restored[0].1.clone();
        assert_eq!(target, preview.items[0].replacement);
        let entries = dest.manage_local(OperatorCommand::List).unwrap().items;
        assert_eq!(entries.len(), 1);
        assert!(entries[0].holders.is_empty() && entries[0].grants.is_empty());
        assert_eq!(
            dest.manage_local(OperatorCommand::Reveal {
                reference: target.clone()
            })
            .unwrap()
            .revealed
            .unwrap()
            .expose_secret(),
            "included-private-fixture"
        );
        dest.manage_local(OperatorCommand::Edit {
            reference: target.clone(),
            change: ItemEdit::Rotate(SecretValue::new("edited".into())),
        })
        .unwrap();
        let repeat = dest
            .restore_local_archive(&archive, &key, Some(preview.review))
            .unwrap();
        assert_eq!(applied.restored, repeat.restored);
        assert_eq!(
            dest.manage_local(OperatorCommand::Reveal {
                reference: target.clone()
            })
            .unwrap()
            .revealed
            .unwrap()
            .expose_secret(),
            "edited"
        );
        dest.manage_local(OperatorCommand::Delete {
            reference: target.clone(),
        })
        .unwrap();
        let again = dest
            .restore_local_archive(&archive, &key, None)
            .unwrap()
            .restore_preview
            .unwrap();
        assert!(again.items[0].already_restored);
        dest.restore_local_archive(&archive, &key, Some(again.review))
            .unwrap();
        assert!(
            dest.manage_local(OperatorCommand::List)
                .unwrap()
                .items
                .is_empty()
        );
        assert_eq!(
            source
                .manage_local(OperatorCommand::List)
                .unwrap()
                .items
                .len(),
            2
        );
    }

    #[test]
    fn interrupted_batch_has_no_partial_items_or_receipts_and_pending_sources_are_excluded() {
        let (_a, source) = store();
        let (dir, dest) = store();
        let one = note(&source, "one");
        let two = note(&source, "two");
        let (key, pubkey) = identity();
        let archive = source.export_local_archive(vec![], &pubkey).unwrap();
        let before = dest
            .restore_local_archive(&archive, &key, None)
            .unwrap()
            .restore_preview
            .unwrap();
        let db = dest.local_db().unwrap();
        db.execute_batch("CREATE TRIGGER reject_second BEFORE INSERT ON local_records WHEN (SELECT count(*) FROM local_records)>0 BEGIN SELECT RAISE(ABORT,'interrupted'); END;").unwrap();
        assert!(
            dest.restore_local_archive(&archive, &key, Some(before.review))
                .is_err()
        );
        assert!(!has_table(&db, "local_restore_receipts").unwrap());
        assert!(
            dest.manage_local(OperatorCommand::List)
                .unwrap()
                .items
                .is_empty()
        );
        db.execute_batch("DROP TRIGGER reject_second").unwrap();
        drop(db);
        drop(dest);
        let mut reopened = ReplicaStore::new(&SinomoDataDir::new(dir.path()));
        reopened.unlock(b"synthetic local passphrase").unwrap();
        assert_eq!(
            reopened
                .restore_local_archive(&archive, &key, Some(before.review))
                .unwrap()
                .restored
                .len(),
            2
        );
        source
            .local_db()
            .unwrap()
            .execute(
                "INSERT INTO local_publications(reference,sealed) VALUES(?1,X'00')",
                [two.encode()],
            )
            .unwrap();
        assert!(matches!(
            source.export_local_archive(vec![], &pubkey),
            Err(Error::PublicationPending)
        ));
        assert!(source.export_local_archive(vec![two], &pubkey).is_err());
        assert!(
            source
                .export_local_archive(vec![one.clone(), one.clone()], &pubkey)
                .is_err()
        );
        assert!(source.export_local_archive(vec![one], &pubkey).is_ok());
    }
    #[test]
    fn scope_and_signature_are_checked_before_presenting_imported_records() {
        let (_src, source) = store();
        let (_dst, dest) = store();
        let owner = source.signer().unwrap();
        let (identity, recipient) = identity();
        let make_archive = || Archive {
            owner: owner.public_key().as_ref().try_into().unwrap(),
            records: vec![Record {
                source: Id::generate(),
                kind: None,
                label: "fixture".into(),
                value: SecretValue::new("synthetic".into()),
            }],
        };
        let recipient = recipient.parse().unwrap();
        let wrong_scope = recovery_archive::seal(
            "sinomo.vault.recovery.v1",
            make_archive(),
            &owner,
            &recipient,
        )
        .unwrap();
        let wrong_owner =
            recovery_archive::seal(DOMAIN, make_archive(), &dest.signer().unwrap(), &recipient)
                .unwrap();
        for ciphertext in [wrong_scope, wrong_owner] {
            assert!(matches!(
                dest.restore_local_archive(&ciphertext, &identity, None),
                Err(Error::Crypto)
            ));
        }
        assert!(!has_table(&dest.connect(false).unwrap(), "local_records").unwrap());
    }

    #[test]
    fn concurrent_confirmations_return_the_same_committed_copies() {
        let (_src, source) = store();
        let (destination, dest) = store();
        let (identity, pubkey) = identity();
        note(&source, "first");
        note(&source, "second");
        let ciphertext = source.export_local_archive(vec![], &pubkey).unwrap();
        let preview = dest
            .restore_local_archive(&ciphertext, &identity, None)
            .unwrap()
            .restore_preview
            .unwrap();
        let run = || {
            let mut reopened = ReplicaStore::new(&SinomoDataDir::new(destination.path()));
            reopened.unlock(b"synthetic local passphrase").unwrap();
            reopened
                .restore_local_archive(&ciphertext, &identity, Some(preview.review))
                .unwrap()
                .restored
        };
        std::thread::scope(|threads| {
            let other = threads.spawn(run);
            assert_eq!(run(), other.join().unwrap());
        });
        assert_eq!(
            dest.manage_local(OperatorCommand::List)
                .unwrap()
                .items
                .len(),
            2
        );
    }
}
