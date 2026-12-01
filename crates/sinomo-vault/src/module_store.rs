//! Private, authenticated mappings from an operator-approved module to the item
//! references it created. Neither a label nor a caller-supplied item ID is authority.
use crate::{crypto, Error, ItemRef, ReplicaStore, Result, authority::ItemRefExt};
use ring::signature::KeyPair;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sinomo_core::Id;
use zeroize::Zeroizing;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Permit {
    pub module: String,
    pub artifact: String,
    pub namespace: Id,
    pub recipient: Option<String>,
}
impl Permit {
    pub(crate) fn principal(&self) -> String {
        format!("module-vault/{}/{}", self.module, self.namespace)
    }
}

pub(crate) struct RestoreTarget {
    tag: [u8; 32],
    pub reference: ItemRef,
}

impl ReplicaStore {
    fn module_tag(&self, name: &impl Serialize) -> Result<[u8; 32]> {
        let input = Zeroizing::new(
            serde_json::to_vec(&("sinomo.vault.module-index.v1", name))
                .map_err(|_| Error::Invalid)?,
        );
        Ok(*blake3::keyed_hash(self.storage_key()?, &input).as_bytes())
    }
    fn module_index(&self) -> Result<rusqlite::Connection> {
        let db = self.connect(false)?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS module_index (tag BLOB PRIMARY KEY, sealed BLOB NOT NULL) WITHOUT ROWID;")?;
        Ok(db)
    }
    fn module_decode<T: DeserializeOwned>(&self, tag: &[u8; 32], raw: &[u8]) -> Result<T> {
        serde_json::from_slice(&crypto::open(self.storage_key()?, tag, raw)?)
            .map_err(|_| Error::Crypto)
    }
    fn module_encode(&self, tag: &[u8; 32], value: &impl Serialize) -> Result<Vec<u8>> {
        let bytes = Zeroizing::new(serde_json::to_vec(value).map_err(|_| Error::Invalid)?);
        crypto::seal(self.storage_key()?, tag, &bytes)
    }
    pub(crate) fn module_permit(&self, module: &str) -> Result<Permit> {
        let tag = self.module_tag(&("permit", module))?;
        let data = self.read_index(&tag)?.ok_or(Error::Denied)?;
        self.module_decode(&tag, &data)
    }
    pub(crate) fn approve_module(
        &self,
        module: &str,
        artifact: &str,
        recipient: Option<String>,
        previous: Option<&str>,
    ) -> Result<()> {
        if module.is_empty()
            || module.len() > 160
            || !artifact
                .strip_prefix("blake3:")
                .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(Error::Invalid);
        }
        if let Some(key) = &recipient {
            key.parse::<age::x25519::Recipient>()
                .map_err(|_| Error::InvalidRecipient)?;
        }
        let tag = self.module_tag(&("permit", module))?;
        let mut db = self.module_index()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<Vec<u8>> = tx
            .query_row(
                "SELECT sealed FROM module_index WHERE tag=?1",
                [tag.as_slice()],
                |r| r.get(0),
            )
            .optional()?;
        let old = existing
            .map(|raw| self.module_decode::<Permit>(&tag, &raw))
            .transpose()?;
        if old
            .as_ref()
            .is_some_and(|p| p.artifact == artifact && p.recipient == recipient)
        {
            return Ok(());
        }
        let namespace = match (previous, old) {
            (None, _) => Id::generate(),
            (Some(hash), Some(p)) if p.artifact == hash && p.recipient == recipient => p.namespace,
            _ => return Err(Error::SourceChanged),
        };
        let policy = Permit {
            namespace,
            module: module.into(),
            artifact: artifact.into(),
            recipient,
        };
        tx.execute("INSERT INTO module_index VALUES(?1,?2) ON CONFLICT(tag) DO UPDATE SET sealed=excluded.sealed",params![tag.as_slice(),self.module_encode(&tag,&policy)?])?;
        tx.commit()?;
        Ok(())
    }
    pub(crate) fn revoke_module(&self, module: &str) -> Result<()> {
        let tag = self.module_tag(&("permit", module))?;
        self.module_index()?
            .execute("DELETE FROM module_index WHERE tag=?1", [tag.as_slice()])?;
        Ok(())
    }
    pub(crate) fn module_reference(
        &self,
        namespace: &Id,
        name: &str,
        create: bool,
    ) -> Result<ItemRef> {
        if name.is_empty() || name.len() > 512 {
            return Err(Error::Invalid);
        }
        let tag = self.module_tag(&("item", namespace, name))?;
        self.indexed_reference(tag, create)
    }
    fn read_index(&self, tag: &[u8; 32]) -> Result<Option<Vec<u8>>> {
        let db = self.connect(false)?;
        if !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='module_index')",
            [],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(None);
        }
        Ok(db
            .query_row(
                "SELECT sealed FROM module_index WHERE tag=?1",
                [tag.as_slice()],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub(crate) fn restore_target(
        &self,
        backup: &Id,
        source: &ItemRef,
        module: Option<(&Id, &str)>,
    ) -> Result<RestoreTarget> {
        let tag = match module {
            Some((namespace, name)) => {
                if name.is_empty() || name.len() > 512 {
                    return Err(Error::Invalid);
                }
                self.module_tag(&("item", namespace, name))?
            }
            None => self.module_tag(&("restored-item", backup, source))?,
        };
        // Respect mappings created by previous releases. A new recovery address is
        // reproducible on this vault without reserving a local or cluster entry.
        let reference = match self.read_index(&tag)? {
            Some(raw) => self.module_decode(&tag, &raw)?,
            None => ItemRef {
                item: Id::derived("sinomo.vault.restore-target.v1", tag),
                owner_key: self
                    .signer()?
                    .public_key()
                    .as_ref()
                    .try_into()
                    .map_err(|_| Error::Crypto)?,
            },
        };
        Ok(RestoreTarget { tag, reference })
    }
    pub(crate) fn bind_restore_target(&self, target: &RestoreTarget) -> Result<()> {
        if self.insert_reference(target.tag, &target.reference)? != target.reference {
            return Err(Error::RestoreReviewChanged);
        }
        Ok(())
    }
    fn indexed_reference(&self, tag: [u8; 32], create: bool) -> Result<ItemRef> {
        if let Some(raw) = self.read_index(&tag)? {
            return self.module_decode(&tag, &raw);
        }
        if !create {
            return Err(Error::Denied);
        }
        self.insert_reference(tag, &ItemRef::new(self)?)
    }
    fn insert_reference(&self, tag: [u8; 32], reference: &ItemRef) -> Result<ItemRef> {
        let mut db = self.module_index()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(raw) = tx
            .query_row(
                "SELECT sealed FROM module_index WHERE tag=?1",
                [tag.as_slice()],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()?
        {
            return self.module_decode(&tag, &raw);
        }
        tx.execute(
            "INSERT INTO module_index VALUES(?1,?2)",
            params![tag.as_slice(), self.module_encode(&tag, reference)?],
        )?;
        tx.commit()?;
        Ok(reference.clone())
    }

    pub(crate) fn consume_module_challenge(&self, namespace: &Id, name: &str) -> Result<()> {
        let tag = self.module_tag(&("redeemed", namespace, name))?;
        let installed = self.module_index()?.execute(
            "INSERT OR IGNORE INTO module_index VALUES(?1,?2)",
            params![tag.as_slice(), self.module_encode(&tag, &true)?],
        )?;
        if installed == 1 {
            Ok(())
        } else {
            Err(Error::Reauthenticate)
        }
    }
    pub(crate) fn open_module_input(&self, encrypted: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
        if encrypted.len() > crate::MAX_RECORD_BYTES {
            return Err(Error::Invalid);
        }
        let identity = &self.keys.as_ref().ok_or(Error::Locked)?.identity;
        age::decrypt(identity, encrypted)
            .map(Zeroizing::new)
            .map_err(|_| Error::Crypto)
    }
}
