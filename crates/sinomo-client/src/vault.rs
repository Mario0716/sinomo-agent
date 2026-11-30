//! Operator-only client. Authenticate the ephemeral recipient before transferring
//! a passphrase, and require the private reply nonce inside the encrypted answer.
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

pub fn private_entry_available(data: &SinomoDataDir) -> bool {
    sinomo_runtime::node::LocalNodePermissionStore::new(data.root())
        .load()
        .is_ok_and(|permissions| !permissions.remote_management_enabled())
}

pub fn manage(
    data: &SinomoDataDir,
    passphrase: SecretValue,
    command: OperatorCommand,
) -> Result<OperatorReply, String> {
    if !private_entry_available(data) {
        return Err(
            "Use a node without administrator-equivalent agent access for vault management.".into(),
        );
    }
    let client = api::DaemonApiClient::connect_for_paths(&api::DaemonPaths::new(data))
        .map_err(|e| e.to_string())?;
    let send = |request: ObjectRpcRequest| {
        api::send_daemon_rpc(client.address(), &request, Duration::from_secs(25))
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
    reply
}
