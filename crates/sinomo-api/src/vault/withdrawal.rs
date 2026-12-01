//! Opaque withdrawal permits and protected operator projections.
use super::{ItemRef, Recipient, UseGrant};
use serde::{Deserialize, Serialize};
use sinomo_core::Id;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Permit {
    pub tag: [u8; 32],
    pub id: Id,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Manager {
    pub node: Id,
    pub recipient: Recipient,
    pub signing_key: [u8; 32],
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Removal {
    pub id: Id,
    pub node: Id,
    pub recipient: Recipient,
    pub through: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Policy {
    pub grants: Vec<Permit>,
    /// Original Raft creation revisions for permits retained across content edits.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub anchors: BTreeMap<Id, u64>,
    pub replicas: BTreeMap<Id, Id>,
    pub manager: Option<Manager>,
    pub commitment: [u8; 32],
    #[serde(skip)]
    pub rekeyed: bool,
    #[serde(skip)]
    pub purge_floors: BTreeMap<Id, u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retired_module_grants: Vec<[u8; 32]>,
    /// Quorum observations, populated after checking the owner's signature.
    #[serde(skip)]
    pub withdrawn: BTreeMap<Id, u64>,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct ManagedGrant {
    pub id: Id,
    pub grant: UseGrant,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Directory {
    #[serde(default)]
    pub undescribed_grants: usize,
    pub reference: ItemRef,
    pub label: String,
    pub grants: Vec<ManagedGrant>,
    pub replicas: BTreeMap<Id, Id>,
    pub revision: u64,
    pub manager: Option<Id>,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct CleanupStatus {
    pub removal: Removal,
    pub confirmed: bool,
}
pub const INSTALL: &str = "/vault/v2/withdrawal/directory";
