//! Owner-authorized, recipient-encrypted private permission directories.
use super::*;
use super::super::service::VaultService;
use rusqlite::{params, OptionalExtension};
use std::time::Duration;
#[derive(Serialize, Deserialize)]
pub(crate) struct Packet {
    reference: ItemRef,
    epoch: u64,
    node: Id,
    #[serde(with = "serde_bytes")]
    sealed: Vec<u8>,
    #[serde(with = "serde_bytes")]
    signature: Vec<u8>,
}
impl Packet {
    fn message(&self, cluster: &Id) -> Result<Vec<u8>> {
        encode(&(
            "sinomo.vault.directory.v2",
            cluster,
            &self.reference,
            self.epoch,
            &self.node,
            blake3::hash(&self.sealed).as_bytes(),
        ))
    }
}
#[derive(Serialize, Deserialize)]
struct PrivateDirectory {
    directory: Directory,
    seed: SecretSeed,
}
#[derive(Serialize, Deserialize, zeroize::ZeroizeOnDrop)]
pub(super) struct SecretSeed([u8; 32]);
impl SecretSeed {
    pub(super) fn signer(&self) -> Result<Ed25519KeyPair> {
        Ed25519KeyPair::from_seed_unchecked(&self.0).map_err(|_| Error::Crypto)
    }
}
pub(super) fn seed(
    store: &ReplicaStore,
    r: &Revision,
    node: &Id,
    recipient: &vault::Recipient,
) -> Result<SecretSeed> {
    Ok(SecretSeed(
        *blake3::keyed_hash(
            store.storage_key()?,
            &encode(&(
                "sinomo.vault.withdrawal-device.v2",
                &r.placement.cluster,
                r.placement.item_ref(),
                node,
                recipient,
            ))?,
        )
        .as_bytes(),
    ))
}
pub(crate) fn directory(r: &Revision, item: &Item) -> Result<Directory> {
    let p = r.withdrawal.as_ref().ok_or(Error::Invalid)?;
    let ids = p.grants.iter().filter(|g| !p.withdrawn.contains_key(&g.id));
    if ids.clone().count() != item.grants.len() {
        return Err(Error::Stale);
    }
    Ok(Directory {
        undescribed_grants: 0,
        reference: r.placement.item_ref(),
        label: item.label.clone(),
        revision: r.placement.revision,
        manager: p.manager.as_ref().map(|m| m.node.clone()),
        grants: ids
            .zip(&item.grants)
            .map(|(id, g)| ManagedGrant {
                id: id.id.clone(),
                grant: g.clone(),
            })
            .collect(),
        replicas: p
            .replicas
            .iter()
            .filter(|(_, id)| !p.withdrawn.contains_key(*id))
            .map(|(n, id)| (n.clone(), id.clone()))
            .collect(),
    })
}
impl ReplicaStore {
    pub(crate) fn remember_owner_directory(
        &self,
        db: &rusqlite::Connection,
        r: &Revision,
        item: &Item,
    ) -> Result<()> {
        let d = directory(r, item)?;
        let aad = encode(&(
            "sinomo.vault.owner-directory.v2",
            &d.reference,
            r.ciphertext_digest,
        ))?;
        let sealed = crate::crypto::seal(self.storage_key()?, &aad, &Zeroizing::new(encode(&d)?))?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS owner_directories(digest BLOB PRIMARY KEY,sealed BLOB NOT NULL) WITHOUT ROWID")?;
        db.execute(
            "INSERT OR REPLACE INTO owner_directories VALUES(?1,?2)",
            params![r.ciphertext_digest.as_slice(), sealed],
        )?;
        Ok(())
    }
    pub(crate) fn owner_directory(&self, r: &Revision) -> Result<Option<Directory>> {
        let db = self.connect(false)?;
        if !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='owner_directories')",
            [],
            |q| q.get::<_, bool>(0),
        )? {
            return Ok(None);
        }
        let sealed: Option<Vec<u8>> = db
            .query_row(
                "SELECT sealed FROM owner_directories WHERE digest=?1",
                [r.ciphertext_digest.as_slice()],
                |row| row.get(0),
            )
            .optional()?;
        let aad = encode(&(
            "sinomo.vault.owner-directory.v2",
            r.placement.item_ref(),
            r.ciphertext_digest,
        ))?;
        sealed
            .map(|v| {
                serde_json::from_slice(&crate::crypto::open(self.storage_key()?, &aad, &v)?)
                    .map_err(|_| Error::Crypto)
            })
            .transpose()
    }
    fn store_packet(&self, packet: &Packet) -> Result<()> {
        let db = self.connect(false)?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS withdrawal_directory(item TEXT PRIMARY KEY,epoch INTEGER NOT NULL,packet BLOB NOT NULL) WITHOUT ROWID")?;
        db.execute("INSERT INTO withdrawal_directory VALUES(?1,?2,?3) ON CONFLICT(item) DO UPDATE SET epoch=excluded.epoch,packet=excluded.packet WHERE excluded.epoch>=withdrawal_directory.epoch",params![packet.reference.encode(),i64::try_from(packet.epoch).map_err(|_|Error::Invalid)?,encode(packet)?])?;
        Ok(())
    }
    fn packets(&self) -> Result<Vec<Packet>> {
        let db = self.connect(false)?;
        if !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='withdrawal_directory')",
            [],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(vec![]);
        }
        let mut statement = db.prepare("SELECT packet FROM withdrawal_directory")?;
        statement
            .query_map([], |r| r.get::<_, Vec<u8>>(0))?
            .map(|r| serde_json::from_slice(&r?).map_err(|_| Error::Crypto))
            .collect()
    }
    fn open_packet(
        &self,
        packet: &Packet,
        cluster: &Id,
        local: &Id,
        p: &Policy,
    ) -> Result<PrivateDirectory> {
        let manager = p
            .manager
            .as_ref()
            .filter(|m| {
                &m.node == local
                    && &packet.node == local
                    && self.public_key().ok().as_ref() == Some(&m.recipient.wrapping_key)
            })
            .ok_or(Error::Denied)?;
        self.check_enrollment(cluster, local, &manager.recipient.member_key)?;
        signature::UnparsedPublicKey::new(&signature::ED25519, packet.reference.owner_key)
            .verify(&packet.message(cluster)?, &packet.signature)
            .map_err(|_| Error::Denied)?;
        let bytes = self.decrypt_directory(&packet.sealed)?;
        let private: PrivateDirectory =
            serde_json::from_slice(&bytes).map_err(|_| Error::Crypto)?;
        if public(&private.seed.signer()?)? != manager.signing_key
            || private.directory.reference != packet.reference
            || private.directory.revision != packet.epoch
        {
            return Err(Error::Denied);
        }
        Ok(private)
    }
}
fn make_packet(
    store: &ReplicaStore,
    r: &Revision,
    manager: &Manager,
    d: Directory,
) -> Result<Packet> {
    let private = PrivateDirectory {
        directory: d,
        seed: seed(store, r, &manager.node, &manager.recipient)?,
    };
    let raw = Zeroizing::new(encode(&private)?);
    let mut packet = Packet {
        reference: r.placement.item_ref(),
        epoch: r.placement.revision,
        node: manager.node.clone(),
        sealed: crate::crypto::encrypt_for_recipients(
            std::iter::once(&manager.recipient.wrapping_key),
            &raw,
        )?,
        signature: vec![],
    };
    packet.signature = store
        .signer()?
        .sign(&packet.message(&r.placement.cluster)?)
        .as_ref()
        .to_vec();
    Ok(packet)
}
impl VaultService {
    pub(crate) async fn accept_directory(
        &self,
        db: &dyn ClusterAccess,
        packet: Packet,
    ) -> Result<u64> {
        let (cluster, node) = self.local_ids()?;
        let (_, revision, _) = authority::policy_state(db, &cluster, &packet.reference).await?;
        let r = revision.ok_or(Error::Denied)?;
        if r.placement.revision != packet.epoch {
            return Err(Error::Stale);
        }
        let replica = self.live.lock().map_err(|_| Error::Storage)?;
        replica.store.open_packet(
            &packet,
            &cluster,
            &node,
            r.withdrawal.as_ref().ok_or(Error::Denied)?,
        )?;
        replica.store.store_packet(&packet)?;
        Ok(packet.epoch)
    }
    pub(crate) async fn deliver_directory(
        &self,
        store: &ReplicaStore,
        r: &Revision,
        item: &Item,
    ) -> Result<()> {
        let manager = r
            .withdrawal
            .as_ref()
            .and_then(|p| p.manager.as_ref())
            .ok_or(Error::Denied)?;
        let packet = make_packet(store, r, manager, directory(r, item)?)?;
        let ack: u64 = self
            .protected_rpc(
                &manager.node,
                vault::withdrawal::INSTALL,
                packet,
                Duration::from_secs(8),
            )
            .await?;
        if ack != r.placement.revision {
            return Err(Error::Stale);
        }
        Ok(())
    }
    pub(crate) async fn refresh_directory(&self, r: &Revision) -> Result<()> {
        let Some(manager) = r.withdrawal.as_ref().and_then(|p| p.manager.as_ref()) else {
            return Ok(());
        };
        let reference = r.placement.item_ref();
        let packet = {
            let live = self.live.lock().map_err(|_| Error::Storage)?;
            let store = &live.store;
            if public(&store.signer()?)? != reference.owner_key {
                return Ok(());
            }
            let db = store.connect(false)?;
            db.execute_batch("CREATE TABLE IF NOT EXISTS directory_delivery(item TEXT PRIMARY KEY,epoch INTEGER NOT NULL) WITHOUT ROWID")?;
            let epoch: Option<i64> = db
                .query_row(
                    "SELECT epoch FROM directory_delivery WHERE item=?1",
                    [reference.encode()],
                    |r| r.get(0),
                )
                .optional()?;
            if epoch == Some(i64::try_from(r.placement.revision).map_err(|_| Error::Invalid)?) {
                return Ok(());
            }
            let d = store.owner_directory(r)?.ok_or(Error::MissingRevision)?;
            make_packet(store, r, manager, d)?
        };
        let ack: u64 = self
            .protected_rpc(
                &manager.node,
                vault::withdrawal::INSTALL,
                packet,
                Duration::from_secs(8),
            )
            .await?;
        if ack != r.placement.revision {
            return Err(Error::Stale);
        }
        self.live.lock().map_err(|_|Error::Storage)?.store.connect(false)?.execute("INSERT INTO directory_delivery VALUES(?1,?2) ON CONFLICT(item) DO UPDATE SET epoch=excluded.epoch WHERE epoch<excluded.epoch",params![reference.encode(),i64::try_from(ack).map_err(|_|Error::Invalid)?])?;
        Ok(())
    }
    pub(crate) async fn prepare_device(
        &self,
        db: &dyn ClusterAccess,
        store: &ReplicaStore,
        reference: &ItemRef,
        dest: Option<(Id, vault::Recipient)>,
    ) -> Result<()> {
        let (cluster, node) = self.local_ids()?;
        let (head, current) = authority::resolve(db, &cluster, reference, &node, None).await?;
        if public(&store.signer()?)? != reference.owner_key {
            return Err(Error::Denied);
        }
        let desired = if let Some((target, recipient)) = dest {
            if target == node {
                return Err(Error::InvalidRecipient);
            }
            authority::validate_recipients(
                db,
                &cluster,
                &[(target.clone(), recipient.clone())].into(),
            )
            .await?;
            Some(Manager {
                signing_key: public(&seed(store, &current, &target, &recipient)?.signer()?)?,
                node: target,
                recipient,
            })
        } else {
            None
        };
        let mut item = store.item(&node, &current)?;
        if current
            .withdrawal
            .as_ref()
            .is_some_and(|p| p.manager == desired)
        {
            return if desired.is_some() {
                self.deliver_directory(store, &current, &item)
                    .await
                    .map_err(|_| Error::DirectoryPending)
            } else {
                Ok(())
            };
        }
        let previous = if current.renewal.is_some() {
            let (slot, value) = self
                .effective_token(db, reference, &node, &head, &current, Some(store))
                .await?;
            item.value = value;
            Some(slot)
        } else {
            None
        };
        let mut placement = current.placement.clone();
        placement.revision = head.version.0.checked_add(1).ok_or(Error::Invalid)?;
        let (mut next, envelope) = store.encrypt_owned(&placement, &item, Some(&current))?;
        next.withdrawal.as_mut().ok_or(Error::Invalid)?.manager = desired.clone();
        store.accept(&node, &next, &envelope)?;
        authority::publish_with_renewal(
            db,
            &cluster,
            reference,
            &head,
            &store.signer()?,
            Some(next),
            previous.as_ref(),
        )
        .await?;
        if desired.is_some() {
            let (_, fresh) = authority::resolve(db, &cluster, reference, &node, None).await?;
            self.deliver_directory(store, &fresh, &item)
                .await
                .map_err(|_| Error::DirectoryPending)?;
        }
        Ok(())
    }
    pub(crate) async fn directories(
        &self,
        db: &dyn ClusterAccess,
        store: &ReplicaStore,
    ) -> Result<Vec<Directory>> {
        let (cluster, node) = self.local_ids()?;
        let identity = sinomo_core::node::load_or_create_main_node_identity(&self.data.root())
            .map_err(|_| Error::Crypto)?;
        current_member(db, &cluster, &node, &identity.public_key).await?;
        let owner = public(&store.signer()?)?;
        let mut rows = vec![];
        for packet in store.packets()? {
            let (head, revision, _) =
                authority::policy_state(db, &cluster, &packet.reference).await?;
            let policy = match revision {
                Some(rev) => rev.withdrawal,
                None => authority::retired_manager(&head, &cluster, &packet.reference)?.map(|m| {
                    Policy {
                        manager: Some(m),
                        ..Default::default()
                    }
                }),
            };
            let Some(policy) = policy else {
                continue;
            };
            if policy.manager.as_ref().is_none_or(|m| m.node != node) {
                continue;
            }
            let private = match store.open_packet(&packet, &cluster, &node, &policy) {
                Ok(d) => d,
                Err(Error::Denied) => continue,
                Err(e) => return Err(e),
            };
            let mut d = private.directory;
            d.grants.retain(|g| {
                policy.grants.iter().any(|h| h.id == g.id) && !policy.withdrawn.contains_key(&g.id)
            });
            d.replicas = policy
                .replicas
                .iter()
                .filter(|(_, id)| !policy.withdrawn.contains_key(*id))
                .map(|(n, id)| (n.clone(), id.clone()))
                .collect();
            d.undescribed_grants = policy
                .grants
                .iter()
                .filter(|g| !policy.withdrawn.contains_key(&g.id))
                .count()
                .saturating_sub(d.grants.len());
            rows.push(d);
        }
        for (reference, _) in authority::heads(db, &cluster)
            .await?
            .into_iter()
            .filter(|(r, _)| r.owner_key == owner)
        {
            let (_, r, removals) = authority::policy_state(db, &cluster, &reference).await?;
            if let Some(r) = r
                && let Some(p) = &r.withdrawal
                && let Some(mut d) = store.owner_directory(&r)?
            {
                d.grants.retain(|g| !p.withdrawn.contains_key(&g.id));
                d.replicas.retain(|_, id| !p.withdrawn.contains_key(id));
                rows.push(d);
            } else if !removals.is_empty() {
                rows.push(Directory {
                    undescribed_grants: 0,
                    reference,
                    label: String::new(),
                    revision: 0,
                    manager: None,
                    grants: vec![],
                    replicas: Default::default(),
                });
            }
        }
        Ok(rows)
    }
    pub(crate) async fn withdraw_permit(
        &self,
        db: &dyn ClusterAccess,
        store: &ReplicaStore,
        local: &vault::Recipient,
        reference: &ItemRef,
        id: &Id,
    ) -> Result<()> {
        let (cluster, node) = self.local_ids()?;
        let (head, r, removed) = authority::policy_state(db, &cluster, reference).await?;
        let r = r.ok_or(Error::Denied)?;
        let p = r.withdrawal.as_ref().ok_or(Error::ReviewChanged)?;
        let mut signer = store.signer()?;
        if public(&signer)? != reference.owner_key {
            let packet = store
                .packets()?
                .into_iter()
                .find(|v| v.reference == *reference)
                .ok_or(Error::Denied)?;
            signer = store
                .open_packet(&packet, &cluster, &node, p)?
                .seed
                .signer()?;
        }
        if removed.iter().any(|c| &c.id == id) {
            return Ok(());
        }
        withdraw(db, &r, &head, id, &node, &local.member_key, &signer).await?;
        self.wake.notify_one();
        Ok(())
    }
}
