use crate::{Error, ItemRef, Result, authority, service::VaultService};
use sinomo_api::vault;
use sinomo_core::{Id, service::ClusterAccess};
use std::time::Duration;

impl VaultService {
    /// This route can return only ciphertext from the exact approved revision.
    pub(crate) async fn fetch(
        &self,
        cluster: &dyn ClusterAccess,
        reference: &ItemRef,
        peer: &Id,
        key: &str,
    ) -> Result<serde_bytes::ByteBuf> {
        let (cluster_id, node) = self.local_ids()?;
        let (_, revision) =
            authority::resolve(cluster, &cluster_id, reference, &node, Some((peer, key))).await?;
        if !revision
            .placement
            .recipients
            .get(peer)
            .is_some_and(|r| r.member_key == key)
        {
            return Err(Error::Denied);
        }
        let live = self.live.lock().map_err(|_| Error::Storage)?;
        live.store.check_enrollment(
            &cluster_id,
            &node,
            &revision.placement.recipients[&node].member_key,
        )?;
        live.store.reconcile_floor(&node, &revision)?;
        live.store.envelope(&revision).map(Into::into)
    }

    pub(crate) async fn reconcile(&self, cluster: &dyn ClusterAccess) -> Result<()> {
        if self
            .live
            .lock()
            .map_err(|_| Error::Storage)?
            .store
            .public_key()
            .is_err()
        {
            return Ok(());
        }
        let (cluster_id, local) = self.local_ids()?;
        let mut pending = false;
        for (reference, _) in authority::heads(cluster, &cluster_id).await? {
            let (entry, mut head, removals) =
                match authority::policy_state(cluster, &cluster_id, &reference).await {
                    Ok(s) => s,
                    Err(_) => {
                        pending = true;
                        continue;
                    }
                };
            if let Some(r) = &head
                && self.refresh_directory(r).await.is_err()
            {
                pending = true;
            }
            for c in removals.iter().filter(|c| c.node == local) {
                if head.as_ref().is_none_or(|r| {
                    !r.placement.recipients.contains_key(&local)
                        || crate::withdrawal::removed(r)
                            .iter()
                            .any(|m| m.node == local)
                }) {
                    self.executor.invalidate(Some(&reference), None);
                }
                if self
                    .purge_removal(cluster, &cluster_id, &reference, c)
                    .await
                    .is_err()
                {
                    pending = true;
                }
            }
            if let Some(r) = head.as_ref()
                && crate::withdrawal::pending(r)
            {
                if removals
                    .iter()
                    .any(|c| c.node == local && c.through == r.placement.revision)
                {
                    continue;
                }
                if !r.placement.recipients.contains_key(&local) {
                    continue;
                }
                match self.rekey(cluster, &entry, r, &local).await {
                    Ok(fresh) => head = Some(fresh),
                    Err(_) => {
                        pending = true;
                        continue;
                    }
                }
            }

            self.executor.invalidate(
                Some(&reference),
                head.as_ref()
                    .filter(|r| r.placement.recipients.contains_key(&local))
                    .map(|r| crate::withdrawal::effect_epoch(&entry, r)),
            );
            let Some(revision) = head.filter(|r| r.placement.recipients.contains_key(&local))
            else {
                // A later, newly admitted revision must survive cleanup for an earlier head.
                if let Some(floor) =
                    authority::revision_floor(cluster, &cluster_id, &reference, &local).await?
                {
                    self.live
                        .lock()
                        .map_err(|_| Error::Storage)?
                        .store
                        .purge_retained_copy(&reference, floor)?;
                }
                continue;
            };
            let has_base = {
                let replica = self.live.lock().map_err(|_| Error::Storage)?;
                if replica
                    .store
                    .check_enrollment(
                        &cluster_id,
                        &local,
                        &revision.placement.recipients[&local].member_key,
                    )
                    .is_err()
                {
                    continue;
                }
                replica.store.envelope(&revision).is_ok()
            };
            if has_base {
                if revision.renewal.is_some() {
                    let (entry, current) =
                        authority::resolve(cluster, &cluster_id, &reference, &local, None).await?;
                    match self
                        .effective_token(cluster, &reference, &local, &entry, &current, None)
                        .await
                    {
                        Ok(_) | Err(Error::RefreshPending | Error::Reauthenticate) => (),
                        Err(_) => pending = true,
                    }
                }
                continue;
            }
            let mut accepted = false;
            for holder in revision
                .placement
                .recipients
                .keys()
                .filter(|id| *id != &local)
            {
                let Ok(bytes): Result<serde_bytes::ByteBuf> = self
                    .protected_rpc(
                        holder,
                        vault::FETCH,
                        reference.clone(),
                        Duration::from_secs(5),
                    )
                    .await
                else {
                    continue;
                };
                let (_, current) = authority::resolve(
                    cluster,
                    &cluster_id,
                    &reference,
                    &local,
                    Some((holder, &revision.placement.recipients[holder].member_key)),
                )
                .await?;
                if current != revision {
                    break;
                }
                let replica = self.live.lock().map_err(|_| Error::Storage)?;
                replica.store.check_enrollment(
                    &cluster_id,
                    &local,
                    &current.placement.recipients[&local].member_key,
                )?;
                replica.store.accept(&local, &current, &bytes)?;
                accepted = true;
                break;
            }
            pending |= !accepted;
        }
        if pending {
            Err(Error::Unavailable)
        } else {
            Ok(())
        }
    }
}
