//! Cluster administration uses the same lifecycle row that fences join admission.
use crate::invite_publish::ClusterInvitePublishHost;
use crate::kv_local_store::kv_err;
use crate::{
    ClusterControlInviteResponse, ClusterInvitationsAction, ClusterInvitationsRequest,
    ClusterInvitationsResponse, encode_cluster_join_invite,
};
use sinomo_base::{ClusterBootstrapState, ClusterJoinInvite, ClusterMemberRecord};
use sinomo_kv::{KvAuthorityBasis, KvCompare, KvEntry, KvOp, KvSnapshot, KvTxn, KvTxnRequest};
use sinomo_network::{ClusterPaths, NetworkError};
use sinomo_node::{
    ClusterId, ClusterInvitationStateRecord, cluster_invitation_key, cluster_invitation_state_key,
    cluster_member_key,
};
use time::OffsetDateTime;

fn invalid(detail: &str) -> NetworkError {
    NetworkError::InvalidClusterCommand {
        detail: detail.into(),
    }
}

fn active_invite(
    snapshot: &KvSnapshot,
    record: &ClusterInvitationStateRecord,
    now: OffsetDateTime,
) -> Result<Option<ClusterJoinInvite>, NetworkError> {
    if record.state != "active" || record.expires_at <= now {
        return Ok(None);
    }
    let Some(entry) = snapshot.get(&cluster_invitation_key(&record.invite_id)) else {
        return Ok(None);
    };
    let invite: ClusterJoinInvite = entry.decode().map_err(kv_err)?;
    if invite.cluster_id != record.cluster_id
        || invite.invite_id != record.invite_id
        || invite.expires_at != record.expires_at
        || invite.issuer_node_id != record.issuer_node_id
    {
        return Err(invalid("invitation and lifecycle records disagree"));
    }
    let Some(issuer) = snapshot.get(&cluster_member_key(&record.issuer_node_id)) else {
        return Ok(None);
    };
    let member: ClusterMemberRecord = issuer.decode().map_err(kv_err)?;
    Ok((member.cluster_id == record.cluster_id
        && member.state.is_authorized()
        && member.node_public_key == invite.issuer_public_key)
        .then_some(invite))
}

fn outstanding(
    snapshot: &KvSnapshot,
    cluster_id: &ClusterId,
    now: OffsetDateTime,
) -> Result<Vec<ClusterInvitationStateRecord>, NetworkError> {
    let mut rows = Vec::new();
    for entry in snapshot
        .prefix_entries("/cluster/invitations/")
        .filter(|e| e.key.ends_with("/state"))
    {
        let record: ClusterInvitationStateRecord = entry.decode().map_err(kv_err)?;
        if &record.cluster_id == cluster_id
            && entry.key == cluster_invitation_state_key(&record.invite_id)
            && active_invite(snapshot, &record, now)?.is_some()
        {
            rows.push(record);
        }
    }
    rows.sort_by(|a, b| {
        a.expires_at
            .cmp(&b.expires_at)
            .then(a.invite_id.cmp(&b.invite_id))
    });
    Ok(rows)
}

fn revoke_txn(
    member: &KvEntry,
    entry: &KvEntry,
    mut record: ClusterInvitationStateRecord,
    now: OffsetDateTime,
) -> Result<KvTxn, NetworkError> {
    record.state = "revoked".into();
    record.updated_at = now;
    Ok(KvTxn {
        compares: vec![
            KvCompare::ValueEquals {
                key: member.key.clone(),
                value: member.value.clone(),
            },
            KvCompare::ValueEquals {
                key: entry.key.clone(),
                value: entry.value.clone(),
            },
        ],
        success: vec![
            KvOp::put_serde(entry.key.clone(), &record, None).map_err(kv_err)?,
            KvOp::Delete {
                key: cluster_invitation_key(&record.invite_id),
            },
        ],
        failure: vec![],
    })
}

pub fn manage_cluster_invitations_with_host<H: ClusterInvitePublishHost>(
    paths: &ClusterPaths,
    state: &mut ClusterBootstrapState,
    request: ClusterInvitationsRequest,
    host: &mut H,
) -> Result<ClusterInvitationsResponse, H::Error> {
    let read = host.authoritative_cluster_kv_snapshot(paths, state)?;
    let quorum = matches!(
        read.authority.basis,
        KvAuthorityBasis::CurrentTermQuorum { voter_acks, required_quorum }
            if required_quorum > 0 && voter_acks >= required_quorum
    );
    if !quorum || read.authority.revision != read.value.revision {
        return Err(NetworkError::ClusterReadOnly {
            detail: "invitation management requires current quorum authority".into(),
        }
        .into());
    }
    let mut snapshot = read.value;
    if state.cluster_id != request.cluster_id {
        return Err(invalid("cluster changed; refresh the invitations").into());
    }
    let data_dir = paths
        .root
        .parent()
        .ok_or_else(|| invalid("cluster directory has no parent"))?;
    let identity =
        sinomo_node::load_main_node_identity(data_dir).map_err(|error| NetworkError::Io {
            operation: "read local member identity".into(),
            detail: error.to_string(),
        })?;
    let member_entry = snapshot
        .get(&cluster_member_key(&state.local_node_id))
        .ok_or(NetworkError::AuthDenied)?;
    let member: ClusterMemberRecord = member_entry.decode().map_err(kv_err)?;
    if member.cluster_id != request.cluster_id
        || member.node_id != state.local_node_id
        || member.node_public_key != identity.public_key
        || !member.state.is_authorized()
        || sinomo_node::cluster_member_is_legacy_shadow_daemon(&member)
    {
        return Err(NetworkError::AuthDenied.into());
    }
    let now = OffsetDateTime::now_utc();
    let mut selected = None;
    if let ClusterInvitationsAction::Show { invite_id }
    | ClusterInvitationsAction::Revoke { invite_id } = &request.action
    {
        let key = cluster_invitation_state_key(invite_id);
        let entry = snapshot
            .get(&key)
            .ok_or_else(|| invalid("invitation does not exist"))?;
        let record: ClusterInvitationStateRecord = entry.decode().map_err(kv_err)?;
        if record.cluster_id != request.cluster_id || &record.invite_id != invite_id {
            return Err(invalid("invitation does not belong to this cluster").into());
        }
        if matches!(request.action, ClusterInvitationsAction::Show { .. }) {
            let invite = active_invite(&snapshot, &record, now)?
                .ok_or_else(|| invalid("invitation is no longer outstanding"))?;
            selected = Some(ClusterControlInviteResponse {
                invite: encode_cluster_join_invite(&invite)?,
                cluster_id: Some(invite.cluster_id),
                expires_at: Some(invite.expires_at),
            });
        } else if record.state != "revoked" {
            if record.state != "active" {
                return Err(invalid("invitation is no longer active").into());
            }
            let txn = revoke_txn(member_entry, entry, record, now)?;
            let result =
                host.commit_cluster_kv_txn_with_quorum(paths, state, KvTxnRequest::generated(txn))?;
            if !result.txn_response.is_some_and(|reply| reply.succeeded) {
                return Err(invalid("invitation changed; refresh the invitations").into());
            }
            snapshot = result.snapshot;
        }
    }
    Ok(ClusterInvitationsResponse {
        outstanding: outstanding(&snapshot, &request.cluster_id, OffsetDateTime::now_utc())?,
        cluster_id: request.cluster_id,
        selected,
    })
}
