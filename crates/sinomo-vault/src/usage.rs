use crate::service::VaultService;
use crate::{Error, Result, UseGrant, authority};
use futures_util::StreamExt;
use serde::{Serialize, de::DeserializeOwned};
use sinomo_api::vault::{self, ConfirmUse, ForwardUse, UseRequest, VaultAction};
use sinomo_core::{
    Id,
    network::{
        ClusterObjectRpcOptions, DestinationProcessAffinity, ObjectRpcCall, RoutedSessionProtection,
    },
    service::ClusterAccess,
};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

const MAX_RESPONSE: usize = 8 * 1024 * 1024;
const USE_TIMEOUT: Duration = Duration::from_secs(90);

pub(crate) struct PendingUse {
    digest: [u8; 32],
    peer: Id,
    member_key: String,
    expires: Instant,
}

fn digest(command: &ForwardUse) -> Result<[u8; 32]> {
    serde_json::to_vec(command)
        .map(|bytes| *blake3::hash(&bytes).as_bytes())
        .map_err(|_| Error::Invalid)
}

impl VaultService {
    pub(crate) async fn protected_rpc<
        Q: Serialize + Send + 'static,
        T: DeserializeOwned + Send + 'static,
    >(
        &self,
        node: &Id,
        route: &'static str,
        request: Q,
        timeout: Duration,
    ) -> Result<T> {
        let transport = self.transport.as_ref().ok_or(Error::Stale)?;
        let call =
            ObjectRpcCall::encode_value(route, "vault", request).map_err(|_| Error::Invalid)?;
        let options = ClusterObjectRpcOptions::default()
            .with_destination_process_affinity(DestinationProcessAffinity::MainDaemon)
            .with_routed_session_protection(RoutedSessionProtection::Aead)
            .with_overall_timeout(timeout);
        let result = transport
            .call_async(node, call, options, true)
            .await
            .map_err(|_| Error::Unavailable)?;
        let response = result
            .into_materialized_value_response(MAX_RESPONSE + 65536)
            .await
            .map_err(|_| Error::Unavailable)?;
        if response.route != route || response.error_detail().is_err() {
            return Err(Error::Unavailable);
        }
        response.decode_body().map_err(|_| Error::Unavailable)
    }

    pub(crate) fn confirm(&self, input: ConfirmUse, peer: &Id, key: &str) -> Result<bool> {
        let mut pending = self.pending.lock().map_err(|_| Error::Storage)?;
        let record = pending.get(&input.operation_id).ok_or(Error::Denied)?;
        if record.expires <= Instant::now()
            || record.peer != *peer
            || record.member_key != key
            || record.digest != input.digest
        {
            return Err(Error::Denied);
        }
        pending.remove(&input.operation_id);
        Ok(true)
    }

    pub(crate) async fn use_local(
        &self,
        cluster: &dyn ClusterAccess,
        component: &str,
        request: UseRequest,
    ) -> Result<serde_json::Value> {
        let workload = match (&request.agent, component) {
            (Some(session), vault::MODEL_HOST) => format!("agent-session/{session}"),
            (Some(_), _) => return Err(Error::Denied),
            (None, _) => format!("component/{component}"),
        };
        let (cluster_id, local) = self.local_ids()?;
        let revision = authority::current(cluster, &cluster_id, &request.reference).await?;
        if let Some(holder) = revision.placement.recipients.get(&local) {
            // A locked or unsynchronized local copy can defer to a ready replica.
            if self.ready(cluster, &request.reference, None).await.is_ok() {
                return self
                    .execute(cluster, &local, &holder.member_key, &workload, &request)
                    .await;
            }
        }
        for (target, holder) in &revision.placement.recipients {
            if target == &local {
                continue;
            }
            let ready: Result<vault::ReplicaState> = self
                .protected_rpc(
                    target,
                    vault::READY,
                    request.reference.clone(),
                    Duration::from_secs(3),
                )
                .await;
            if ready.ok() != Some(vault::ReplicaState::Current(revision.ciphertext_digest)) {
                continue;
            }
            let command = ForwardUse {
                operation_id: Id::generate(),
                executor: target.clone(),
                workload,
                request,
            };
            let operation = command.operation_id.clone();
            {
                let mut pending = self.pending.lock().map_err(|_| Error::Storage)?;
                let now = Instant::now();
                pending.retain(|_, r| r.expires > now);
                if pending.len() >= 128 {
                    return Err(Error::Unavailable);
                }
                pending.insert(
                    operation.clone(),
                    PendingUse {
                        digest: digest(&command)?,
                        peer: target.clone(),
                        member_key: holder.member_key.clone(),
                        expires: now + USE_TIMEOUT,
                    },
                );
            }
            let result: Result<Result<serde_json::Value>> = self
                .protected_rpc(target, vault::FORWARD, command, USE_TIMEOUT)
                .await;
            self.pending
                .lock()
                .map_err(|_| Error::Storage)?
                .remove(&operation);
            // An accepted invocation can have an external effect even if its reply was lost.
            return result.map_err(|_| Error::UnknownOutcome)?;
        }
        Err(Error::Unavailable)
    }

    pub(crate) async fn replica_state(
        &self,
        cluster: &dyn ClusterAccess,
        reference: &crate::ItemRef,
        peer: Option<(&Id, &str)>,
    ) -> vault::ReplicaState {
        match self.ready(cluster, reference, peer).await {
            Ok(digest) => vault::ReplicaState::Current(digest),
            Err(Error::Locked) => vault::ReplicaState::Locked,
            Err(Error::MissingRevision) => vault::ReplicaState::Pending,
            Err(_) => vault::ReplicaState::Unavailable,
        }
    }

    pub(crate) async fn ready(
        &self,
        cluster: &dyn ClusterAccess,
        reference: &crate::ItemRef,
        peer: Option<(&Id, &str)>,
    ) -> Result<[u8; 32]> {
        let (cluster_id, local) = self.local_ids()?;
        let (_, revision) =
            authority::resolve(cluster, &cluster_id, reference, &local, peer).await?;
        let live = self.live.lock().map_err(|_| Error::Storage)?;
        live.store.check_enrollment(
            &cluster_id,
            &local,
            &revision.placement.recipients[&local].member_key,
        )?;
        live.store.envelope(&revision)?;
        Ok(revision.ciphertext_digest)
    }

    pub(crate) async fn forwarded(
        &self,
        cluster: &dyn ClusterAccess,
        peer: &Id,
        key: &str,
        command: ForwardUse,
    ) -> Result<serde_json::Value> {
        let (_, local) = self.local_ids()?;
        if command.executor != local {
            return Err(Error::Denied);
        }
        self.ready(cluster, &command.request.reference, Some((peer, key)))
            .await?;
        let confirmation = ConfirmUse {
            operation_id: command.operation_id.clone(),
            digest: digest(&command)?,
        };
        let confirmed: bool = self
            .protected_rpc(peer, vault::CONFIRM, confirmation, Duration::from_secs(5))
            .await?;
        if !confirmed {
            return Err(Error::Denied);
        }
        self.execute(cluster, peer, key, &command.workload, &command.request)
            .await
    }

    async fn execute(
        &self,
        cluster: &dyn ClusterAccess,
        origin: &Id,
        origin_key: &str,
        workload: &str,
        input: &UseRequest,
    ) -> Result<serde_json::Value> {
        let (cluster_id, local) = self.local_ids()?;
        let (_, revision) = authority::resolve(
            cluster,
            &cluster_id,
            &input.reference,
            &local,
            Some((origin, origin_key)),
        )
        .await?;
        let grant = UseGrant {
            source_node: origin.clone(),
            source_member_key: origin_key.into(),
            workload: workload.into(),
            operation: input.action.operation().into(),
            destination: input.action.destination().into(),
        };
        let item = {
            let mut replica = self.live.lock().map_err(|_| Error::Storage)?;
            let holder = &revision.placement.recipients[&local];
            replica
                .store
                .check_enrollment(&cluster_id, &local, &holder.member_key)?;
            let item = replica.store.item(&local, &revision)?;
            if !item.grants.contains(&grant) {
                return Err(Error::Denied);
            }
            replica.last_use = Instant::now();
            item
        };
        match &input.action {
            VaultAction::DeepSeekChat { endpoint, payload } => {
                let url = reqwest::Url::parse(endpoint).map_err(|_| Error::Invalid)?;
                let messages = url.path().ends_with("/v1/messages");
                if url.scheme() != "https"
                    || !url.username().is_empty()
                    || url.password().is_some()
                    || url.query().is_some()
                    || url.fragment().is_some()
                    || !(messages || url.path().ends_with("/chat/completions"))
                    || !payload["messages"].is_array()
                    || payload["stream"] == true
                {
                    return Err(Error::Invalid);
                }
                let client = reqwest::Client::builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(USE_TIMEOUT - Duration::from_secs(5))
                    .build()
                    .map_err(|_| Error::Unavailable)?;
                let request = client.post(url);
                let authenticated = if messages {
                    request
                        .header("x-api-key", item.value.expose_secret())
                        .header("anthropic-version", "2023-06-01")
                } else {
                    request.bearer_auth(item.value.expose_secret())
                };
                let response = authenticated
                    .json(payload)
                    .send()
                    .await
                    .map_err(|_| Error::UnknownOutcome)?;
                if !response.status().is_success() {
                    return Err(Error::Upstream(response.status().as_u16()));
                }
                let mut chunks = response.bytes_stream();
                let mut bytes = Zeroizing::new(Vec::new());
                while let Some(chunk) = chunks.next().await {
                    let chunk = chunk.map_err(|_| Error::UnknownOutcome)?;
                    if chunk.len() > MAX_RESPONSE.saturating_sub(bytes.len()) {
                        return Err(Error::Invalid);
                    }
                    bytes.extend_from_slice(&chunk);
                }
                let parsed: serde_json::Value =
                    serde_json::from_slice(&bytes).map_err(|_| Error::Invalid)?;
                let secret = item.value.expose_secret();
                if secret.is_empty() || contains_secret(&parsed, secret) {
                    return Err(Error::Invalid);
                }
                if messages {
                    if !parsed["content"].is_array() {
                        return Err(Error::Invalid);
                    }
                    Ok(
                        serde_json::json!({"content":parsed["content"],"usage":parsed["usage"],"model":parsed["model"],"stop_reason":parsed["stop_reason"]}),
                    )
                } else {
                    if !parsed["choices"].is_array() {
                        return Err(Error::Invalid);
                    }
                    Ok(
                        serde_json::json!({"choices":parsed["choices"], "usage":parsed["usage"], "model":parsed["model"]}),
                    )
                }
            }
        }
    }
}

fn contains_secret(value: &serde_json::Value, secret: &str) -> bool {
    match value {
        serde_json::Value::String(text) => text.contains(secret),
        serde_json::Value::Object(map) => map
            .iter()
            .any(|(k, v)| k.contains(secret) || contains_secret(v, secret)),
        serde_json::Value::Array(values) => values.iter().any(|v| contains_secret(v, secret)),
        _ => false,
    }
}
