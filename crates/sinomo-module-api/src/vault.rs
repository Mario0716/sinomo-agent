//! Requests made through the active module invocation. The loader supplies the
//! module identity. Private data crosses this ABI only in recipient-encrypted envelopes.
use serde::{Deserialize, Serialize};

pub const INTERFACE: &str = "sinomo.module-vault";
pub const VERSION: &str = "1.0.0";
pub const ACCESS: &str = "secrets.access";

#[derive(Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "kebab-case", deny_unknown_fields)]
pub enum ModuleSecretRequest {
    Recipient,
    PutPrivate {
        name: String,
        envelope: Vec<u8>,
    },
    ReadPrivate {
        name: String,
    },
    Retire {
        name: String,
    },
    ConnectFirebase {
        name: String,
        envelope: Vec<u8>,
        site: FirebaseSite,
        actions: Vec<FirebaseAction>,
    },
    UseFirebase {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        reference: String,
        action: FirebaseAction,
        site: FirebaseSite,
        expected_release: Option<String>,
        version: Option<String>,
        confirm_site: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirebaseSite {
    pub project: String,
    pub site: String,
    pub identity: String,
    pub owner: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FirebaseAction {
    Inspect,
    Offline,
    Restore,
    Delete,
}
impl FirebaseAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inspect => "inspect",
            Self::Offline => "offline",
            Self::Restore => "restore",
            Self::Delete => "delete",
        }
    }
}

#[derive(Serialize, Deserialize)]
pub enum ModuleSecretReply {
    Recipient { key: String, namespace: String },
    Stored { reference: String, revision: u64 },
    Encrypted(Vec<u8>),
    Firebase(serde_json::Value),
    Retired,
    Reconnect,
    ReviewSite,
    Unavailable,
}

/// The sender encrypts this message to the holder key returned for its invocation.
/// Context inside the envelope prevents relabeling a Google token as a private value.
#[derive(Serialize, Deserialize)]
pub struct PrivateInput {
    pub module: String,
    pub namespace: String,
    pub name: String,
    pub expected_revision: Option<u64>,
    pub value: InputValue,
}
#[derive(Serialize, Deserialize)]
pub enum InputValue {
    Private(Vec<u8>),
    FirebaseProof(FirebaseProof),
    FirebaseCode {
        proof: Vec<u8>,
        code: String,
        client_secret: Option<String>,
    },
    Firebase {
        site: FirebaseSite,
        actions: Vec<FirebaseAction>,
        tokens: serde_json::Value,
    },
}
impl FirebaseAction {
    pub fn operation(self) -> &'static str {
        match self {
            Self::Inspect => "module.firebase.inspect",
            Self::Offline => "module.firebase.offline",
            Self::Restore => "module.firebase.restore",
            Self::Delete => "module.firebase.delete",
        }
    }
}
impl FirebaseSite {
    pub fn destination(&self) -> Option<String> {
        let valid_site = !self.site.is_empty()
            && self.site.len() <= 30
            && self
                .site
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !valid_site
            || self.project.is_empty()
            || self.project.len() > 30
            || !self.project.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        Some(format!(
            "https://firebasehosting.googleapis.com/v1beta1/projects/{}/sites/{}",
            self.project, self.site
        ))
    }
}

#[derive(Serialize, Deserialize)]
pub struct FirebaseProof {
    pub site: FirebaseSite,
    pub actions: Vec<FirebaseAction>,
    pub client_id: String,
    pub redirect: String,
    pub verifier: String,
    pub expires_ms: i64,
}
