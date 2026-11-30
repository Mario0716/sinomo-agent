use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    XChaCha20Poly1305, XNonce,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use sinomo_core::Id;
use zeroize::Zeroizing;
use super::SecretValue;

pub struct SessionKey(Zeroizing<[u8; 32]>);
impl SessionKey {
    pub fn generate() -> Result<Self, &'static str> {
        let mut raw = Zeroizing::new([0u8; 32]);
        getrandom::fill(raw.as_mut()).map_err(|_| "Local channel entropy unavailable")?;
        Ok(Self(raw))
    }
    pub fn encode(&self) -> SecretValue {
        SecretValue::new(URL_SAFE_NO_PAD.encode(self.0.as_ref()))
    }
    pub fn decode(key: &SecretValue) -> Result<Self, &'static str> {
        let mut raw = Zeroizing::new([0u8; 32]);
        if URL_SAFE_NO_PAD
            .decode_slice(key.expose_secret(), raw.as_mut())
            .map_err(|_| "Invalid local channel key")?
            != 32
        {
            return Err("Invalid local channel key");
        }
        Ok(Self(raw))
    }
    fn binding(id: &Id, sequence: u64, reply: bool) -> Vec<u8> {
        let mut aad = b"sinomo.vault.foreground.v1".to_vec();
        aad.extend_from_slice(id.as_str().as_bytes());
        aad.extend_from_slice(&sequence.to_be_bytes());
        aad.push(reply.into());
        aad
    }
    pub fn seal(
        &self,
        id: &Id,
        sequence: u64,
        reply: bool,
        bytes: &[u8],
    ) -> Result<Vec<u8>, &'static str> {
        let mut nonce = [0; 24];
        getrandom::fill(&mut nonce).map_err(|_| "Local channel entropy unavailable")?;
        let mut out = nonce.to_vec();
        out.extend(
            XChaCha20Poly1305::new((&*self.0).into())
                .encrypt(
                    XNonce::from_slice(&nonce),
                    Payload {
                        msg: bytes,
                        aad: &Self::binding(id, sequence, reply),
                    },
                )
                .map_err(|_| "Local channel encryption failed")?,
        );
        Ok(out)
    }
    pub fn open(
        &self,
        id: &Id,
        sequence: u64,
        reply: bool,
        bytes: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, &'static str> {
        let (nonce, cipher) = bytes
            .split_at_checked(24)
            .ok_or("Invalid local channel message")?;
        XChaCha20Poly1305::new((&*self.0).into())
            .decrypt(
                XNonce::from_slice(nonce),
                Payload {
                    msg: cipher,
                    aad: &Self::binding(id, sequence, reply),
                },
            )
            .map(Zeroizing::new)
            .map_err(|_| "Invalid local channel message")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn channel_rejects_cross_ticket_sequence_direction_and_key_substitution() {
        let ticket = Id::generate();
        let key = SessionKey::generate().unwrap();
        let local = SessionKey::decode(&key.encode()).unwrap();
        let sealed = local.seal(&ticket, 3, false, b"synthetic").unwrap();
        assert_eq!(
            key.open(&ticket, 3, false, &sealed).unwrap().as_slice(),
            b"synthetic"
        );
        assert!(key.open(&Id::generate(), 3, false, &sealed).is_err());
        assert!(key.open(&ticket, 4, false, &sealed).is_err());
        assert!(key.open(&ticket, 3, true, &sealed).is_err());
        assert!(
            SessionKey::generate()
                .unwrap()
                .open(&ticket, 3, false, &sealed)
                .is_err()
        );
    }
}
