//! The signed, age-encrypted container shared by both recovery scopes.
//! Each scope signs a different domain and defines its own payload and restore authority.
use crate::{Error, Result, SecretValue};
use age::x25519;
use ring::signature::{self, Ed25519KeyPair};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use zeroize::Zeroizing;

pub(super) const LIMIT: usize = 6 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(super) struct Signed<T> {
    pub backup: T,
    pub signature: Vec<u8>,
}

pub(super) fn message<T: Serialize>(domain: &str, body: &T) -> Result<Zeroizing<Vec<u8>>> {
    serde_json::to_vec(&(domain, body))
        .map(Zeroizing::new)
        .map_err(|_| Error::Invalid)
}

pub(super) fn seal<T: Serialize>(
    domain: &str,
    body: T,
    signer: &Ed25519KeyPair,
    recipient: &x25519::Recipient,
) -> Result<Vec<u8>> {
    let payload = message(domain, &body)?;
    if payload.len() > LIMIT {
        return Err(Error::BackupLimit);
    }
    let signature = signer.sign(&payload).as_ref().into();
    let raw = Zeroizing::new(
        serde_json::to_vec(&Signed {
            backup: body,
            signature,
        })
        .map_err(|_| Error::Invalid)?,
    );
    if raw.len() > LIMIT {
        return Err(Error::BackupLimit);
    }
    age::encrypt(recipient, &raw).map_err(|_| Error::Crypto)
}

pub(super) fn open<T: Serialize + DeserializeOwned>(
    domain: &str,
    ciphertext: &[u8],
    recovery: &SecretValue,
    owner: impl FnOnce(&T) -> [u8; 32],
) -> Result<T> {
    if ciphertext.len() > 8 * 1024 * 1024 {
        return Err(Error::BackupLimit);
    }
    let key: x25519::Identity = recovery
        .expose_secret()
        .trim()
        .parse()
        .map_err(|_| Error::Crypto)?;
    let raw = Zeroizing::new(age::decrypt(&key, ciphertext).map_err(|_| Error::Crypto)?);
    if raw.len() > LIMIT {
        return Err(Error::BackupLimit);
    }
    let signed: Signed<T> = serde_json::from_slice(&raw).map_err(|_| Error::Crypto)?;
    signature::UnparsedPublicKey::new(&signature::ED25519, owner(&signed.backup))
        .verify(&message(domain, &signed.backup)?, &signed.signature)
        .map_err(|_| Error::Crypto)?;
    Ok(signed.backup)
}
