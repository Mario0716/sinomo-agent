//! Credential vault wire contracts. Secret-bearing values deliberately omit Debug.
use serde::{Deserialize, Serialize};
use sinomo_core::Id;
use std::collections::{BTreeMap, BTreeSet};

pub const CHALLENGE: &str = "/vault/v1/operator/challenge";
pub const MANAGE: &str = "/vault/v1/operator/manage";
pub const REPLICA: &str = "/vault/v1/replica";
pub const USE: &str = "/vault/v1/use";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ItemRef {
    pub item: Id,
    pub owner_key: [u8; 32],
}

/// Public placement metadata. Only opaque IDs and public wrapping keys may appear here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placement {
    pub owner_key: [u8; 32],
    pub cluster: Id,
    pub item: Id,
    pub revision: u64,
    pub recipients: BTreeMap<Id, Recipient>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recipient {
    #[serde(with = "serde_bytes")]
    pub enrollment_signature: Vec<u8>,
    pub member_key: String,
    pub wrapping_key: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revision {
    pub placement: Placement,
    /// Digest of randomized ciphertext, never of a credential or a user label.
    pub ciphertext_digest: [u8; 32],
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct UseGrant {
    pub source_node: Id,
    pub source_member_key: String,
    pub workload: String,
    pub operation: String,
    pub destination: String,
}

#[derive(Serialize, Deserialize, zeroize::Zeroize, zeroize::ZeroizeOnDrop)]
pub struct SecretValue(String);

impl SecretValue {
    pub fn new(value: String) -> Self {
        Self(value)
    }
    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

/// Private item fields. Deliberately has no Debug, Display or Clone implementation.
#[derive(Serialize, Deserialize)]
pub struct Item {
    pub label: String,
    pub value: SecretValue,
    pub grants: BTreeSet<UseGrant>,
}

/// Ephemeral encryption keys are bound to a fresh client nonce by the local daemon.
#[derive(Serialize, Deserialize)]
pub struct Challenge {
    pub nonce: Id,
    pub recipient: String,
    #[serde(with = "serde_bytes")]
    pub signature: Vec<u8>,
}
impl Challenge {
    pub fn signed_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(&("sinomo.vault.operator.v1", &self.nonce, &self.recipient))
    }
}

#[derive(Serialize, Deserialize)]
pub struct SealedCommand {
    pub nonce: Id,
    #[serde(with = "serde_bytes")]
    pub ciphertext: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
pub struct OperatorRequest {
    pub reply_nonce: Id,
    pub nonce: Id,
    pub reply_key: String,
    pub passphrase: SecretValue,
    pub command: OperatorCommand,
}

#[derive(Serialize, Deserialize)]
pub enum OperatorCommand {
    Probe {
        reference: ItemRef,
        endpoint: String,
        model: String,
    },
    List,
    PlacementStatus {
        reference: ItemRef,
    },
    Edit {
        reference: ItemRef,
        change: ItemEdit,
    },
    Enroll,
    Unlock,
    Lock,
    Identity,
    Create {
        item: Item,
        recipients: BTreeMap<Id, Recipient>,
    },
    Grant {
        reference: ItemRef,
        grant: UseGrant,
    },
    Delete {
        reference: ItemRef,
    },
    Sync {
        reference: ItemRef,
        target: Id,
    },
}

#[derive(Serialize, Deserialize)]
pub struct OperatorReply {
    pub replicas: BTreeMap<Id, ReplicaState>,
    pub items: Vec<ItemSummary>,
    pub node: Option<Id>,
    pub recipient: Option<Recipient>,
    pub reference: Option<ItemRef>,
}

#[derive(Serialize, Deserialize)]
pub struct Transfer {
    pub reference: ItemRef,
    #[serde(with = "serde_bytes")]
    pub envelope: Vec<u8>,
}

pub const FETCH: &str = "/vault/v1/fetch";
pub const READY: &str = "/vault/v1/ready";
pub const FORWARD: &str = "/vault/v1/use/forward";
pub const CONFIRM: &str = "/vault/v1/use/confirm";
pub const MODEL_HOST: &str = "sinomo-model-credentials";

#[derive(Serialize, Deserialize)]
pub struct UseRequest {
    pub reference: ItemRef,
    /// Set by the trusted model host when an agent turn is executing.
    pub agent: Option<Id>,
    pub action: VaultAction,
}

#[derive(Serialize, Deserialize)]
pub enum VaultAction {
    DeepSeekChat {
        endpoint: String,
        payload: serde_json::Value,
    },
}
impl VaultAction {
    pub fn operation(&self) -> &'static str {
        match self {
            Self::DeepSeekChat { .. } => "provider.deepseek.chat",
        }
    }
    pub fn destination(&self) -> &str {
        match self {
            Self::DeepSeekChat { endpoint, .. } => endpoint,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct ForwardUse {
    pub operation_id: Id,
    pub executor: Id,
    pub workload: String,
    pub request: UseRequest,
}

#[derive(Serialize, Deserialize)]
pub struct ConfirmUse {
    pub operation_id: Id,
    pub digest: [u8; 32],
}

impl ItemRef {
    pub fn encode(&self) -> String {
        format!(
            "{}.{}",
            self.item,
            blake3::Hash::from_bytes(self.owner_key).to_hex()
        )
    }
    pub fn parse(value: &str) -> Option<Self> {
        let (id, owner) = value.split_once('.')?;
        Some(Self {
            item: id.parse().ok()?,
            owner_key: *blake3::Hash::from_hex(owner).ok()?.as_bytes(),
        })
    }
}

impl Recipient {
    pub fn enrollment_message(
        &self,
        cluster: &Id,
        node: &Id,
    ) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(&(
            "sinomo.vault.enrollment.v1",
            cluster,
            node,
            &self.member_key,
            &self.wrapping_key,
        ))
    }
}
impl Placement {
    pub fn item_ref(&self) -> ItemRef {
        ItemRef {
            item: self.item.clone(),
            owner_key: self.owner_key,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub enum ItemEdit {
    Rename(String),
    Rotate(SecretValue),
    Revoke(UseGrant),
    Approve { node: Id, recipient: Recipient },
    Remove { node: Id },
}

#[derive(Serialize, Deserialize)]
pub struct ItemSummary {
    pub reference: ItemRef,
    pub label: String,
    pub revision: u64,
    pub holders: Vec<Id>,
    pub grants: Vec<UseGrant>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReplicaState {
    Current([u8; 32]),
    Pending,
    Locked,
    Unavailable,
}
