//! Encryption for a replica's private store and recipient-bound transfers.
use age::secrecy::ExposeSecret;
use age::x25519;
use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
#[cfg(feature = "service")]
use std::io::Write;
use zeroize::Zeroizing;

use crate::{Error, Result};

// V1 fixes the KDF parameters. Never accept work factors from an untrusted file.
const KEY_CONTEXT: &[u8] = b"sinomo.vault.node-keys.v1";
const SALT_BYTES: usize = 16;
const NONCE_BYTES: usize = 24;
#[cfg(feature = "service")]
pub(crate) const MAX_RECIPIENTS: usize = 64;

pub(crate) struct Keys {
    pub(crate) identity: x25519::Identity,
    pub(crate) storage: Zeroizing<[u8; 32]>,
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|_| Error::Entropy)?;
    Ok(bytes)
}

fn wrapping_key(passphrase: &[u8], salt: &[u8]) -> Result<Zeroizing<[u8; 32]>> {
    if passphrase.is_empty() || passphrase.len() > 4096 {
        return Err(Error::Passphrase);
    }
    let params = Params::new(64 * 1024, 3, 1, Some(32)).map_err(|_| Error::Crypto)?;
    let mut key = Zeroizing::new([0u8; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(passphrase, salt, key.as_mut())
        .map_err(|_| Error::Crypto)?;
    Ok(key)
}

pub(crate) fn seal(key: &[u8; 32], aad: &[u8], value: &[u8]) -> Result<Vec<u8>> {
    let nonce = random::<NONCE_BYTES>()?;
    let cipher = XChaCha20Poly1305::new(key.into());
    let ciphertext = cipher
        .encrypt(XNonce::from_slice(&nonce), Payload { msg: value, aad })
        .map_err(|_| Error::Crypto)?;
    let mut out = Vec::with_capacity(nonce.len() + ciphertext.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

pub(crate) fn open(key: &[u8; 32], aad: &[u8], sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    let (nonce, ciphertext) = sealed.split_at_checked(NONCE_BYTES).ok_or(Error::Crypto)?;
    XChaCha20Poly1305::new(key.into())
        .decrypt(
            XNonce::from_slice(nonce),
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| Error::Crypto)
}

impl Keys {
    pub(crate) fn generate() -> Result<Self> {
        Ok(Self {
            identity: x25519::Identity::generate(),
            storage: Zeroizing::new(random()?),
        })
    }

    pub(crate) fn signer(&self) -> Result<ring::signature::Ed25519KeyPair> {
        let seed = Zeroizing::new(blake3::derive_key(
            "sinomo.vault.owner.ed25519.v1",
            self.storage.as_ref(),
        ));
        ring::signature::Ed25519KeyPair::from_seed_unchecked(seed.as_ref())
            .map_err(|_| Error::Crypto)
    }

    pub(crate) fn protect(&self, passphrase: &[u8]) -> Result<Vec<u8>> {
        let salt = random::<SALT_BYTES>()?;
        let wrapping = wrapping_key(passphrase, &salt)?;
        let identity = self.identity.to_string();
        let mut plaintext = Zeroizing::new(Vec::with_capacity(32 + identity.expose_secret().len()));
        plaintext.extend_from_slice(self.storage.as_ref());
        plaintext.extend_from_slice(identity.expose_secret().as_bytes());
        let mut protected = Vec::from(salt);
        protected.extend(seal(&wrapping, KEY_CONTEXT, &plaintext)?);
        Ok(protected)
    }

    pub(crate) fn unlock(passphrase: &[u8], protected: &[u8]) -> Result<Self> {
        let (salt, ciphertext) = protected
            .split_at_checked(SALT_BYTES)
            .ok_or(Error::Crypto)?;
        let wrapping = wrapping_key(passphrase, salt)?;
        let plaintext = open(&wrapping, KEY_CONTEXT, ciphertext)?;
        let (storage, identity) = plaintext.split_at_checked(32).ok_or(Error::Crypto)?;
        let identity = std::str::from_utf8(identity)
            .map_err(|_| Error::Crypto)?
            .parse()
            .map_err(|_| Error::Crypto)?;
        Ok(Self {
            storage: Zeroizing::new(storage.try_into().map_err(|_| Error::Crypto)?),
            identity,
        })
    }
}

#[cfg(feature = "service")]
pub(crate) fn encrypt_for_recipients<'a>(
    recipients: impl Iterator<Item = &'a String>,
    plaintext: &[u8],
) -> Result<Vec<u8>> {
    let recipients: Vec<x25519::Recipient> = recipients
        .map(|encoded| encoded.parse().map_err(|_| Error::InvalidRecipient))
        .collect::<Result<_>>()?;
    if recipients.is_empty() || recipients.len() > MAX_RECIPIENTS {
        return Err(Error::InvalidRecipient);
    }
    let encryptor = age::Encryptor::with_recipients(
        recipients
            .iter()
            .map(|recipient| recipient as &dyn age::Recipient),
    )
    .map_err(|_| Error::InvalidRecipient)?;
    let mut output = Vec::new();
    let mut stream = encryptor
        .wrap_output(&mut output)
        .map_err(|_| Error::Crypto)?;
    stream.write_all(plaintext).map_err(|_| Error::Crypto)?;
    stream.finish().map_err(|_| Error::Crypto)?;
    Ok(output)
}
