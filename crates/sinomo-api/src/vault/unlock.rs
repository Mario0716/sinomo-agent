//! An unlock locator contains only an OS alias or ciphertext. The external
//! unlock secret never lives in the replica database.
use serde::{Serialize, Deserialize};
use sinomo_core::Id;
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Mechanism {
    SecretService,
    Keychain,
    Dpapi,
    AndroidKeystore,
    ExternalFile,
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnlockPolicy {
    pub id: Id,
    pub mechanism: Mechanism,
    pub locator: String,
    pub unattended: bool,
}
pub const INFO: &str = "/vault/v1/unlock/info";
