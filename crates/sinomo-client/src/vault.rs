//! Operator-only client. Authenticate the ephemeral recipient before transferring
//! a passphrase, and require the private reply nonce inside the encrypted answer.
pub mod platform;
pub mod recovery;
use age::x25519;
use ring::signature;
use sinomo_runtime::{
    api::{
        self,
        vault::{
            self, Challenge, OperatorCommand, OperatorReply, OperatorRequest, SealedCommand,
            SecretValue,
        },
    },
    core::Id,
    local::SinomoDataDir,
    network::{ObjectRpcRequest, cached_daemon_signing_public_key},
};
use std::time::Duration;
use zeroize::Zeroizing;

pub fn private_entry(data: &SinomoDataDir) -> Result<std::fs::File, String> {
    sinomo_runtime::node::LocalNodePermissionStore::new(data.root())
        .acquire_private_entry()
        .map_err(|e| e.to_string())
}
pub fn private_entry_available(data: &SinomoDataDir) -> bool {
    sinomo_runtime::node::LocalNodePermissionStore::new(data.root())
        .load()
        .is_ok_and(|permissions| !permissions.remote_management_enabled())
}

/// The signed cluster directory contains no private item fields.
pub fn catalog(data: &SinomoDataDir) -> Result<OperatorReply, String> {
    let daemon = api::DaemonApiClient::connect_for_paths(&api::DaemonPaths::new(data))
        .map_err(|e| e.to_string())?;
    let request =
        ObjectRpcRequest::encode_body(vault::CATALOG, "vault", &()).map_err(|e| e.to_string())?;
    api::send_daemon_rpc(daemon.address(), &request, Duration::from_secs(25))
        .map_err(|e| e.to_string())?
        .decode_body()
        .map_err(|e| e.to_string())
}

pub fn manage(
    data: &SinomoDataDir,
    passphrase: SecretValue,
    command: OperatorCommand,
) -> Result<OperatorReply, String> {
    let _lease = private_entry(data)?;
    let client = api::DaemonApiClient::connect_for_paths(&api::DaemonPaths::new(data))
        .map_err(|e| e.to_string())?;
    let timeout = if matches!(
        &command,
        OperatorCommand::Backup { .. }
            | OperatorCommand::Restore { .. }
            | OperatorCommand::PreviewRestore { .. }
            | OperatorCommand::ConfirmRestore { .. }
            | OperatorCommand::ImportLegacyArchive { .. }
    ) {
        Duration::from_secs(180)
    } else {
        Duration::from_secs(25)
    };
    let send = |request: ObjectRpcRequest| {
        api::send_daemon_rpc(client.address(), &request, timeout)
            .map_err(|_| "local vault request failed".to_string())
    };
    let nonce = Id::generate();
    let challenge: Challenge = send(
        ObjectRpcRequest::encode_body(vault::CHALLENGE, "vault", &nonce)
            .map_err(|e| e.to_string())?,
    )?
    .decode_body()
    .map_err(|_| "vault challenge unavailable")?;
    let expected =
        cached_daemon_signing_public_key(data).map_err(|_| "local daemon identity unavailable")?;
    if challenge.nonce != nonce {
        return Err("unexpected vault challenge".into());
    }
    signature::UnparsedPublicKey::new(&signature::ED25519, expected)
        .verify(
            &challenge
                .signed_bytes()
                .map_err(|_| "invalid vault challenge")?,
            &challenge.signature,
        )
        .map_err(|_| "vault challenge identity check failed")?;
    let recipient: x25519::Recipient = challenge
        .recipient
        .parse()
        .map_err(|_| "invalid vault recipient")?;
    let reply_key = x25519::Identity::generate();
    let reply_nonce = Id::generate();
    let locking = matches!(&command, OperatorCommand::Lock);
    let passphrase = if passphrase.expose_secret().is_empty() {
        sinomo_runtime::vault::ReplicaStore::node_credential(data).map_err(|e| e.to_string())?
    } else {
        passphrase
    };
    let request = OperatorRequest {
        nonce: nonce.clone(),
        reply_key: reply_key.to_public().to_string(),
        reply_nonce: reply_nonce.clone(),
        passphrase,
        command,
    };
    let bytes = Zeroizing::new(serde_json::to_vec(&request).map_err(|_| "invalid vault request")?);
    let ciphertext = age::encrypt(&recipient, &bytes).map_err(|_| "vault encryption failed")?;
    let reply: serde_bytes::ByteBuf = send(
        ObjectRpcRequest::encode_body(vault::MANAGE, "vault", &SealedCommand { nonce, ciphertext })
            .map_err(|_| "invalid vault request")?,
    )?
    .decode_body()
    .map_err(|_| "vault denied the request or is unavailable")?;
    let bytes = Zeroizing::new(
        age::decrypt(&reply_key, &reply).map_err(|_| "vault reply authentication failed")?,
    );
    let (bound, reply): (Id, Result<OperatorReply, String>) =
        serde_json::from_slice(&bytes).map_err(|_| "invalid vault reply")?;
    if bound != reply_nonce {
        return Err("unbound vault reply".into());
    }
    let mut reply = reply?;
    if let Some(ticket) = reply.foreground.take() {
        let key = vault::channel::SessionKey::decode(&ticket.key)?;
        cache()
            .lock()
            .map_err(|_| "Local client lock failed")?
            .insert(
                data.root(),
                std::sync::Arc::new(ForegroundClient {
                    id: ticket.id,
                    key,
                    sequence: std::sync::atomic::AtomicU64::new(1),
                }),
            );
    } else if locking {
        cache()
            .lock()
            .map_err(|_| "Local client lock failed")?
            .remove(&data.root());
    }
    Ok(reply)
}

/// Connect a returned OAuth bundle without publishing credentials to ordinary settings.
pub fn store_oauth_account(
    data: &SinomoDataDir,
    passphrase: SecretValue,
    existing: Option<&str>,
    label: String,
    provider: sinomo_runtime::api::vault::RenewalProtocol,
    scopes: Vec<(String, String)>,
    value: SecretValue,
) -> Result<sinomo_runtime::api::vault::ItemRef, String> {
    use sinomo_runtime::api::vault::{Item, ItemRef, ItemEdit};
    let command = if let Some(encoded) = existing {
        OperatorCommand::Edit {
            reference: ItemRef::parse(encoded).ok_or("Invalid existing vault binding")?,
            change: ItemEdit::Rotate(value),
        }
    } else {
        let identity = manage(
            data,
            SecretValue::new(passphrase.expose_secret().to_owned()),
            OperatorCommand::Identity,
        )?;
        let node = identity.node.ok_or("Enroll this node in the vault.")?;
        let recipient = identity
            .recipient
            .ok_or("The enrolled node is unavailable.")?;
        let grants = vault::provider_use_grants(&node, &recipient.member_key, scopes);
        OperatorCommand::Create {
            item: Item {
                record: None,
                module_owner: None,
                renewal: Some(provider),
                label,
                value,
                grants,
            },
            recipients: [(node, recipient)].into(),
        }
    };
    manage(data, passphrase, command)?
        .reference
        .ok_or("The vault returned no binding.".into())
}

struct ForegroundClient {
    id: Id,
    key: vault::channel::SessionKey,
    sequence: std::sync::atomic::AtomicU64,
}
type ClientCache = std::sync::Mutex<
    std::collections::BTreeMap<std::path::PathBuf, std::sync::Arc<ForegroundClient>>,
>;
fn cache() -> &'static ClientCache {
    static CLIENTS: std::sync::OnceLock<ClientCache> = std::sync::OnceLock::new();
    CLIENTS.get_or_init(Default::default)
}
pub fn foreground_available(data: &SinomoDataDir) -> bool {
    cache().lock().is_ok_and(|c| c.contains_key(&data.root()))
}
pub fn ensure_foreground(data: &SinomoDataDir) -> Result<(), String> {
    if !foreground_available(data) {
        if requires_passphrase(data)? {
            return Err("Unlock Credentials on this device to use the protected provider.".into());
        }
        manage(
            data,
            SecretValue::new(String::new()),
            OperatorCommand::AuthenticateForeground,
        )?;
    }
    Ok(())
}

pub fn use_foreground(
    data: &SinomoDataDir,
    reference: vault::ItemRef,
    action: vault::VaultAction,
) -> Result<serde_json::Value, String> {
    if !private_entry_available(data) {
        return Err("Foreground authorization is unavailable on this node.".into());
    }
    ensure_foreground(data)?;
    let channel = cache()
        .lock()
        .map_err(|_| "Local client lock failed")?
        .get(&data.root())
        .cloned()
        .ok_or("Unlock Credentials on this device to use the protected provider.")?;
    let sequence = channel
        .sequence
        .fetch_update(
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
            |v| v.checked_add(1),
        )
        .map_err(|_| "Renew foreground authorization.")?;
    let receipt = match &action {
        vault::VaultAction::Record { invocation, .. } => Some(invocation.clone()),
        _ => None,
    };
    let lost = |fallback: &str| {
        // Discard only the failed ticket. An independent next operation can
        // authenticate again without replaying a possibly delivered effect.
        if let Ok(mut clients) = cache().lock() {
            let path = data.root();
            if clients.get(&path).is_some_and(|current| current.id == channel.id) {
                clients.remove(&path);
            }
        }
        match &receipt {
            Some(id) => format!("Credential operation outcome unknown. Check receipt {id} before submitting again."),
            None => fallback.to_owned(),
        }
    };
    let bytes = zeroize::Zeroizing::new(
        serde_json::to_vec(&vault::UseRequest {
            participant: None,
            reference,
            agent: None,
            action,
        })
        .map_err(|_| "Invalid provider operation.")?,
    );
    let call = vault::ForegroundCall {
        ticket: channel.id.clone(),
        sequence,
        sealed: channel.key.seal(&channel.id, sequence, false, &bytes)?,
    };
    let daemon = api::DaemonApiClient::connect_for_paths(&api::DaemonPaths::new(data))
        .map_err(|_| "Local daemon unavailable.")?;
    let request = ObjectRpcRequest::encode_body(vault::FOREGROUND, "vault", &call)
        .map_err(|_| "Invalid foreground request.")?;
    let response = api::send_daemon_rpc(daemon.address(), &request, Duration::from_secs(100))
        .map_err(|_| {
            lost("Foreground authorization expired or the operation outcome is unknown.")
        })?;
    let ciphertext: serde_bytes::ByteBuf = response
        .decode_body()
        .map_err(|_| lost("Invalid foreground reply."))?;
    let plain = channel
        .key
        .open(&channel.id, sequence, true, &ciphertext)
        .map_err(|e| lost(&e))?;
    serde_json::from_slice::<Result<serde_json::Value, String>>(&plain)
        .map_err(|_| lost("Invalid foreground result."))?
}

pub fn provider_chat_access(
    data: &SinomoDataDir,
    scope: &vault::provider::ChatScope,
) -> Result<vault::provider::ChatAccess, String> {
    let daemon = api::DaemonApiClient::connect_for_paths(&api::DaemonPaths::new(data))
        .map_err(|e| e.to_string())?;
    let request = ObjectRpcRequest::encode_body(vault::provider::CHAT_ACCESS, "vault", scope)
        .map_err(|e| e.to_string())?;
    api::send_daemon_rpc(daemon.address(), &request, Duration::from_secs(10))
        .map_err(|e| e.to_string())?
        .decode_body()
        .map_err(|e| e.to_string())
}

/// Reference-only liveness from signed quorum state; no holder unlock is needed.
pub fn binding_states(
    data: &SinomoDataDir,
    refs: &[vault::ItemRef],
) -> Result<Vec<vault::provider::BindingStatus>, String> {
    if refs.is_empty() {
        return Ok(vec![]);
    }
    let daemon = api::DaemonApiClient::connect_for_paths(&api::DaemonPaths::new(data))
        .map_err(|_| "Local vault unavailable.")?;
    let mut result = Vec::with_capacity(refs.len());
    for batch in refs.chunks(128) {
        let request =
            ObjectRpcRequest::encode_body(vault::provider::BINDING_STATUS, "vault", &batch)
                .map_err(|_| "Invalid credential references.")?;
        let response = api::send_daemon_rpc(daemon.address(), &request, Duration::from_secs(5))
            .map_err(|_| "Vault status unavailable.")?;
        let statuses: Vec<vault::provider::BindingStatus> = response
            .decode_body()
            .map_err(|_| "Cannot verify credential status.")?;
        if statuses.len() != batch.len() {
            return Err("Incomplete vault status response.".into());
        }
        result.extend(statuses);
    }
    Ok(result)
}

fn unlock_local_store(
    data: &SinomoDataDir,
    pass: &SecretValue,
) -> Result<sinomo_runtime::vault::ReplicaStore, String> {
    let mut store = sinomo_runtime::vault::ReplicaStore::new(data);
    store
        .unlock(pass.expose_secret().as_bytes())
        .map_err(|e| e.to_string())?;
    Ok(store)
}

pub fn requires_passphrase(data: &SinomoDataDir) -> Result<bool, String> {
    sinomo_runtime::vault::ReplicaStore::new(data)
        .requires_passphrase()
        .map_err(|e| e.to_string())
}
