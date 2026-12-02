use super::*;
use sinomo_api::vault::{SecretValue, unlock::UnlockPolicy};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use zeroize::Zeroizing;

fn unlock_password(policy: &UnlockPolicy, key: &SecretValue) -> Result<Zeroizing<[u8; 32]>> {
    let mut secret = Zeroizing::new([0u8; 32]);
    if URL_SAFE_NO_PAD
        .decode_slice(key.expose_secret(), secret.as_mut())
        .map_err(|_| Error::Crypto)?
        != 32
    {
        return Err(Error::Crypto);
    }
    let binding = serde_json::to_vec(&("sinomo.vault.local-unlock.v1", policy))
        .map_err(|_| Error::Invalid)?;
    Ok(Zeroizing::new(
        *blake3::keyed_hash(&secret, &binding).as_bytes(),
    ))
}
impl ReplicaStore {
    fn unlock_config(&self) -> Result<Connection> {
        let db = self.connect(false)?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS unlock_policy(id INTEGER PRIMARY KEY CHECK(id=1),locator BLOB NOT NULL,protected BLOB NOT NULL);")?;
        Ok(db)
    }
    pub(crate) fn unlock_policy(&self) -> Result<Option<UnlockPolicy>> {
        let raw = self
            .unlock_config()?
            .query_row(
                "SELECT locator FROM unlock_policy WHERE id=1 AND length(locator)<16384",
                [],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()?;
        raw.map(|raw| serde_json::from_slice(&raw).map_err(|_| Error::Crypto))
            .transpose()
    }
    pub(crate) fn enable_unlock(
        &self,
        policy: &UnlockPolicy,
        expected: Option<&Id>,
        key: &SecretValue,
    ) -> Result<()> {
        self.check_host()?;
        let keys = self.keys.as_ref().ok_or(Error::Locked)?;
        let data = serde_json::to_vec(policy).map_err(|_| Error::Invalid)?;
        if data.len() >= 16384 {
            return Err(Error::Invalid);
        }
        let password = unlock_password(policy, key)?;
        let wrapped = keys.protect(password.as_slice())?;
        let mut db = self.unlock_config()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous: Option<Vec<u8>> = tx
            .query_row("SELECT locator FROM unlock_policy WHERE id=1", [], |row| {
                row.get(0)
            })
            .optional()?;
        let previous = previous
            .map(|raw| serde_json::from_slice::<UnlockPolicy>(&raw).map_err(|_| Error::Crypto))
            .transpose()?;
        if previous.as_ref().map(|p| &p.id) != expected {
            return Err(Error::SourceChanged);
        }
        tx.execute("INSERT INTO unlock_policy VALUES(1,?1,?2) ON CONFLICT(id) DO UPDATE SET locator=excluded.locator,protected=excluded.protected",params![data,wrapped])?;
        tx.commit()?;
        Ok(())
    }
    pub(crate) fn disable_unlock(&self, id: &Id) -> Result<()> {
        let policy = self.unlock_policy()?.ok_or(Error::NotInitialized)?;
        if &policy.id != id {
            return Err(Error::SourceChanged);
        }
        let raw = serde_json::to_vec(&policy).map_err(|_| Error::Invalid)?;
        if self
            .unlock_config()?
            .execute("DELETE FROM unlock_policy WHERE id=1 AND locator=?1", [raw])?
            != 1
        {
            return Err(Error::SourceChanged);
        }
        Ok(())
    }
    pub(crate) fn unlock_external(&mut self, id: &Id, key: &SecretValue) -> Result<()> {
        self.check_host()?;
        let (raw,wrapped):(Vec<u8>,Vec<u8>)=self.unlock_config()?.query_row("SELECT locator,protected FROM unlock_policy WHERE id=1 AND length(locator)<16384 AND length(protected)<=1024",[],|r|Ok((r.get(0)?,r.get(1)?))).optional()?.ok_or(Error::NotInitialized)?;
        let policy: UnlockPolicy = serde_json::from_slice(&raw).map_err(|_| Error::Crypto)?;
        if &policy.id != id {
            return Err(Error::Denied);
        }
        let password = unlock_password(&policy, key)?;
        self.managed = !self.requires_passphrase()?;
        self.keys = Some(crypto::Keys::unlock(password.as_slice(), &wrapped)?);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sinomo_api::vault::unlock::Mechanism;
    #[test]
    fn tampering_with_unattended_consent_cannot_convert_a_manual_unlock() {
        let dir = tempfile::tempdir().unwrap();
        let data = SinomoDataDir::new(dir.path());
        let mut store = ReplicaStore::new(&data);
        let public = store.initialize(b"separate local passphrase").unwrap();
        let key = SecretValue::new(URL_SAFE_NO_PAD.encode([7u8; 32]));
        let mut policy = UnlockPolicy {
            id: Id::generate(),
            mechanism: Mechanism::ExternalFile,
            locator: "/outside/fixture".into(),
            unattended: false,
        };
        store.enable_unlock(&policy, None, &key).unwrap();
        store.lock();
        assert!(
            store
                .unlock_external(
                    &policy.id,
                    &SecretValue::new(URL_SAFE_NO_PAD.encode([9u8; 32]))
                )
                .is_err()
        );
        store.unlock_external(&policy.id, &key).unwrap();
        assert_eq!(store.public_key().unwrap(), public);
        store.lock();
        policy.unattended = true;
        store
            .unlock_config()
            .unwrap()
            .execute(
                "UPDATE unlock_policy SET locator=?1",
                [serde_json::to_vec(&policy).unwrap()],
            )
            .unwrap();
        assert!(store.unlock_external(&policy.id, &key).is_err());
        assert!(!store.is_unlocked());
        // A damaged convenience-unlock slot preserves the passphrase-wrapped node key.
        assert_eq!(store.unlock(b"separate local passphrase").unwrap(), public);
    }
}
