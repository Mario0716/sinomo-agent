#[cfg(feature = "service")]
#[path = "module_store.rs"]
pub(crate) mod modules;
#[cfg(feature = "service")]
#[path = "store_unlock.rs"]
mod unlock;
use crate::{Error, Result, crypto};
#[cfg(feature = "service")]
use crate::{Item, MAX_ENVELOPE_BYTES, Revision, RevisionExt};
#[cfg(feature = "service")]
use zeroize::Zeroizing;
#[cfg(feature = "service")]
use ring::signature::KeyPair;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};
#[cfg(feature = "service")]
use rusqlite::params;
use sinomo_core::local::SinomoDataDir;
#[cfg(feature = "service")]
use sinomo_core::Id;
use std::{fs, path::PathBuf, time::Duration};

/// Local custody for one replica. Mutable access is held by the component while
/// changing lock state or accepting a transfer. Persistent rows contain ciphertext.
pub struct ReplicaStore {
    path: PathBuf,
    keys: Option<crypto::Keys>,
    pub(crate) managed: bool,
}

impl ReplicaStore {
    pub fn new(data: &SinomoDataDir) -> Self {
        Self {
            path: data.vault_dir().join("replica.sqlite"),
            keys: None,
            managed: false,
        }
    }

    pub(crate) fn check_host(&self) -> Result<()> {
        let root = self
            .path
            .parent()
            .and_then(|vault| vault.parent())
            .ok_or(Error::Storage)?;
        let policy = sinomo_core::node::LocalNodePermissionStore::new(root)
            .load()
            .map_err(|_| Error::UnsafeHost)?;
        if policy.remote_management_enabled() {
            Err(Error::UnsafeHost)
        } else {
            Ok(())
        }
    }

    pub(crate) fn connect(&self, create: bool) -> Result<Connection> {
        let parent = self.path.parent().ok_or(Error::Storage)?;
        if create {
            fs::create_dir_all(parent).map_err(|_| Error::Storage)?;
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            match options.open(&self.path) {
                Ok(_) => (),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(_) => return Err(Error::Storage),
            }
        } else if !self.path.try_exists().map_err(|_| Error::Storage)? {
            return Err(Error::NotInitialized);
        }
        let db = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch(
            "PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL; PRAGMA temp_store=MEMORY;",
        )?;
        Ok(db)
    }

    pub fn initialize(&mut self, passphrase: &[u8]) -> Result<String> {
        self.initialize_with_format(passphrase, 1)
    }

    /// A private node identity authenticates automatic replicas. A legacy
    /// passphrase-wrapped key never changes format during automatic setup.
    pub fn requires_passphrase(&self) -> Result<bool> {
        if !self.initialized()? {
            return Ok(false);
        }
        match self.connect(false)?.query_row(
            "SELECT format FROM node_keys WHERE id=1",
            [],
            |r| r.get::<_, u32>(0),
        )? {
            1 => Ok(true),
            2 => Ok(false),
            _ => Err(Error::Crypto),
        }
    }

    pub fn node_credential(data: &SinomoDataDir) -> Result<crate::SecretValue> {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        Self::new(data).check_host()?;
        let identity =
            sinomo_core::node::load_main_node_identity(&data.root()).map_err(|_| Error::Crypto)?;
        let signer = identity.key_pair().map_err(|_| Error::Crypto)?;
        let proof = signer.sign(b"sinomo.vault.node-custody.v1");
        Ok(crate::SecretValue::new(
            URL_SAFE_NO_PAD.encode(proof.as_ref()),
        ))
    }

    #[cfg(feature = "service")]
    pub(crate) fn open_managed(
        &mut self,
        data: &SinomoDataDir,
        credential: &crate::SecretValue,
    ) -> Result<()> {
        use subtle::ConstantTimeEq;
        let expected = Self::node_credential(data)?;
        if !bool::from(
            expected
                .expose_secret()
                .as_bytes()
                .ct_eq(credential.expose_secret().as_bytes()),
        ) {
            return Err(Error::Denied);
        }
        match self.initialize_with_format(credential.expose_secret().as_bytes(), 2) {
            Ok(_) => Ok(()),
            Err(Error::AlreadyInitialized) => self
                .unlock(credential.expose_secret().as_bytes())
                .map(|_| ()),
            Err(e) => Err(e),
        }
    }

    fn initialize_with_format(&mut self, passphrase: &[u8], format: u32) -> Result<String> {
        self.check_host()?;
        let keys = crypto::Keys::generate()?;
        let protected = keys.protect(passphrase)?;
        let mut db = self.connect(true)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS node_keys (
                id INTEGER PRIMARY KEY CHECK(id=1), format INTEGER NOT NULL, protected BLOB NOT NULL
            );
            CREATE TABLE IF NOT EXISTS enrollment (id INTEGER PRIMARY KEY CHECK(id=1), sealed BLOB NOT NULL);
            CREATE TABLE IF NOT EXISTS revisions (
                digest BLOB PRIMARY KEY CHECK(length(digest)=32), item TEXT NOT NULL, version INTEGER NOT NULL, sealed BLOB NOT NULL
            ) WITHOUT ROWID;"
        )?;
        if tx.execute(
            "INSERT INTO node_keys VALUES(1,?1,?2) ON CONFLICT(id) DO NOTHING",
            rusqlite::params![format, protected],
        )? != 1
        {
            return Err(Error::AlreadyInitialized);
        }
        tx.commit()?;
        let key = keys.identity.to_public().to_string();
        self.managed = format == 2;
        self.keys = Some(keys);
        Ok(key)
    }

    pub fn unlock(&mut self, passphrase: &[u8]) -> Result<String> {
        self.check_host()?;
        let db = self.connect(false)?;
        let (format, protected): (u32, Vec<u8>) = db.query_row(
            "SELECT format,protected FROM node_keys WHERE id=1 AND format IN (1,2) AND length(protected)<=1024",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?.ok_or(Error::Crypto)?;
        let keys = crypto::Keys::unlock(passphrase, &protected)?;
        self.managed = format == 2;
        let key = keys.identity.to_public().to_string();
        self.keys = Some(keys);
        Ok(key)
    }

    #[cfg(feature = "service")]
    pub(crate) fn is_unlocked(&self) -> bool {
        self.keys.is_some()
    }

    pub fn lock(&mut self) {
        self.keys = None;
    }

    #[cfg(feature = "service")]
    pub(crate) fn enroll(&self, cluster: &Id, node: &Id, member_key: &str) -> Result<()> {
        let keys = self.keys.as_ref().ok_or(Error::Locked)?;
        let binding =
            serde_json::to_vec(&(cluster, node, member_key)).map_err(|_| Error::Invalid)?;
        let sealed = crypto::seal(&keys.storage, b"sinomo.vault.enrollment.v1", &binding)?;
        self.connect(false)?
            .execute("INSERT OR IGNORE INTO enrollment VALUES(1,?1)", [sealed])?;
        self.check_enrollment(cluster, node, member_key)
    }

    #[cfg(feature = "service")]
    pub(crate) fn check_enrollment(&self, cluster: &Id, node: &Id, member_key: &str) -> Result<()> {
        self.check_host()?;
        let keys = self.keys.as_ref().ok_or(Error::Locked)?;
        let sealed: Vec<u8> = self
            .connect(false)?
            .query_row(
                "SELECT sealed FROM enrollment WHERE id=1 AND length(sealed)<=4096",
                [],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(Error::Denied)?;
        let bound = crypto::open(&keys.storage, b"sinomo.vault.enrollment.v1", &sealed)?;
        let requested =
            serde_json::to_vec(&(cluster, node, member_key)).map_err(|_| Error::Invalid)?;
        if *bound != requested {
            return Err(Error::Denied);
        }
        Ok(())
    }

    #[cfg(feature = "service")]
    pub(crate) fn reconcile_floor(&self, node: &Id, r: &Revision) -> Result<()> {
        if let Some(floor) = r.withdrawal.as_ref().and_then(|p| p.purge_floors.get(node)) {
            self.purge_through(&r.placement.item_ref(), *floor)?;
        }
        Ok(())
    }
    #[cfg(feature = "service")]
    pub(crate) fn decrypt_directory(&self, sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
        Ok(Zeroizing::new(
            age::decrypt(&self.keys.as_ref().ok_or(Error::Locked)?.identity, sealed)
                .map_err(|_| Error::Crypto)?,
        ))
    }
    pub(crate) fn storage_key(&self) -> Result<&[u8; 32]> {
        self.keys
            .as_ref()
            .map(|keys| &*keys.storage)
            .ok_or(Error::Locked)
    }

    pub(crate) fn signer(&self) -> Result<ring::signature::Ed25519KeyPair> {
        self.keys.as_ref().ok_or(Error::Locked)?.signer()
    }

    pub fn public_key(&self) -> Result<String> {
        self.keys
            .as_ref()
            .map(|keys| keys.identity.to_public().to_string())
            .ok_or(Error::Locked)
    }

}

#[cfg(feature = "service")]
impl ReplicaStore {
    /// The caller obtains the expected revision and local node ID from the
    /// authority. The sender cannot select them by supplying a transfer body.
    pub(crate) fn accept(&self, node: &Id, revision: &Revision, envelope: &[u8]) -> Result<()> {
        self.accept_with_refresh_receipt(node, revision, envelope, None)
    }
    pub(crate) fn accept_with_refresh_receipt(
        &self,
        node: &Id,
        revision: &Revision,
        envelope: &[u8],
        operation: Option<&Id>,
    ) -> Result<()> {
        let keys = self.keys.as_ref().ok_or(Error::Locked)?;
        self.reconcile_floor(node, revision)?;
        let item = revision.decode(keys, node, envelope)?;
        let sealed = crypto::seal(&keys.storage, &revision.ciphertext_digest, envelope)?;
        // Rewriting the same verified content also repairs a damaged local copy.
        let mut db = self.connect(false)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS purge_floors(item TEXT PRIMARY KEY,epoch INTEGER NOT NULL) WITHOUT ROWID")?;
        let floor: Option<i64> = tx
            .query_row(
                "SELECT epoch FROM purge_floors WHERE item=?1",
                [revision.placement.item_ref().encode()],
                |r| r.get(0),
            )
            .optional()?;
        if floor.is_some_and(|v| v >= 0 && revision.placement.revision <= v as u64) {
            return Err(Error::Stale);
        }
        if revision.withdrawal.is_some()
            && self.signer()?.public_key().as_ref() == revision.placement.owner_key
        {
            self.remember_owner_directory(&tx, revision, &item)?;
        }
        tx.execute(
            "INSERT INTO revisions(digest,item,version,sealed) VALUES(?1,?2,?3,?4)
             ON CONFLICT(digest) DO UPDATE SET sealed=excluded.sealed,item=excluded.item",
            params![
                revision.ciphertext_digest.as_slice(),
                revision.placement.item_ref().encode(),
                i64::try_from(revision.placement.revision).map_err(|_| Error::Invalid)?,
                sealed
            ],
        )?;
        if let Some(operation) = operation {
            tx.execute_batch("CREATE TABLE IF NOT EXISTS refresh_results(operation TEXT PRIMARY KEY, sealed BLOB NOT NULL) WITHOUT ROWID;")?;
            let value = crypto::seal(
                &keys.storage,
                operation.as_str().as_bytes(),
                &serde_json::to_vec(revision).map_err(|_| Error::Invalid)?,
            )?;
            tx.execute(
                "INSERT INTO refresh_results VALUES(?1,?2)",
                params![operation.as_str(), value],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn refresh_receipt(&self, operation: &Id) -> Result<Option<Revision>> {
        let db = self.connect(false)?;
        let present:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='refresh_results')",[],|r|r.get(0))?;
        if !present {
            return Ok(None);
        }
        let sealed: Option<Vec<u8>> = db
            .query_row(
                "SELECT sealed FROM refresh_results WHERE operation=?1",
                [operation.as_str()],
                |r| r.get(0),
            )
            .optional()?;
        sealed
            .map(|s| {
                let plain = crypto::open(self.storage_key()?, operation.as_str().as_bytes(), &s)?;
                serde_json::from_slice(&plain).map_err(|_| Error::Crypto)
            })
            .transpose()
    }
    pub(crate) fn forget_refresh_receipt(&self, operation: &Id) -> Result<()> {
        self.connect(false)?.execute(
            "DELETE FROM refresh_results WHERE operation=?1",
            [operation.as_str()],
        )?;
        Ok(())
    }

    pub(crate) fn envelope(&self, revision: &Revision) -> Result<Vec<u8>> {
        let keys = self.keys.as_ref().ok_or(Error::Locked)?;
        let row: Vec<u8> = self
            .connect(false)?
            .query_row(
                "SELECT sealed FROM revisions WHERE digest=?1 AND item=?2 AND length(sealed)<=?3",
                params![
                    revision.ciphertext_digest.as_slice(),
                    revision.placement.item_ref().encode(),
                    (MAX_ENVELOPE_BYTES + 40) as i64
                ],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(Error::MissingRevision)?;
        let mut envelope = crypto::open(&keys.storage, &revision.ciphertext_digest, &row)?;
        if blake3::hash(&envelope).as_bytes() != &revision.ciphertext_digest {
            return Err(Error::Stale);
        }
        Ok(std::mem::take(&mut *envelope))
    }

    pub(crate) fn discard_staged(&self, revision: &Revision) -> Result<()> {
        self.connect(false)?.execute(
            "DELETE FROM revisions WHERE digest=?1",
            [revision.ciphertext_digest.as_slice()],
        )?;
        Ok(())
    }

    pub(crate) fn rewrap(
        &self,
        node: &Id,
        base: &Revision,
        placement: &crate::Placement,
    ) -> Result<(Revision, Vec<u8>)> {
        use crate::PlacementExt;
        let content = base.open_content(
            self.keys.as_ref().ok_or(Error::Locked)?,
            node,
            &self.envelope(base)?,
        )?;
        let (mut next, bytes) = placement.seal_item(&content.item, content.nonce)?;
        next.withdrawal = base.withdrawal.clone();
        Ok((next, bytes))
    }
    pub(crate) fn item(&self, node: &Id, revision: &Revision) -> Result<Item> {
        self.reconcile_floor(node, revision)?;
        let envelope = self.envelope(revision)?;
        revision.decode(self.keys.as_ref().ok_or(Error::Locked)?, node, &envelope)
    }

    pub(crate) fn purge_retained_copy(&self, item: &crate::ItemRef, version: u64) -> Result<()> {
        let exists: bool = self.connect(false)?.query_row(
            "SELECT EXISTS(SELECT 1 FROM revisions WHERE item=?1 AND version<=?2)",
            params![
                item.encode(),
                i64::try_from(version).map_err(|_| Error::Invalid)?
            ],
            |r| r.get(0),
        )?;
        if exists {
            self.purge_through(item, version)?;
        }
        Ok(())
    }

    pub(crate) fn purge_through(&self, item: &crate::ItemRef, version: u64) -> Result<()> {
        let version = i64::try_from(version).map_err(|_| Error::Invalid)?;
        let mut db = self.connect(false)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS purge_floors(item TEXT PRIMARY KEY,epoch INTEGER NOT NULL) WITHOUT ROWID")?;
        let prior: Option<i64> = tx
            .query_row(
                "SELECT epoch FROM purge_floors WHERE item=?1",
                [item.encode()],
                |r| r.get(0),
            )
            .optional()?;
        if prior.is_some_and(|v| v >= version) {
            return Ok(());
        }
        self.purge_imports(&tx, item, version as u64)?;
        tx.execute("INSERT INTO purge_floors VALUES(?1,?2) ON CONFLICT(item) DO UPDATE SET epoch=excluded.epoch WHERE excluded.epoch>epoch",params![item.encode(),version])?;
        tx.execute(
            "DELETE FROM revisions WHERE item=?1 AND version<=?2",
            params![item.encode(), version],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn purge(&self, item: &crate::ItemRef) -> Result<()> {
        self.connect(false)?
            .execute("DELETE FROM revisions WHERE item=?1", [item.encode()])?;
        Ok(())
    }
}
