//! Typed delegated record operations. The agent receives references and authorized
//! destinations. Private fields are entered only through the operator channel.
use super::{ItemRef, SecretValue};
use serde::{Deserialize, Serialize};
use sinomo_core::Id;
use std::collections::BTreeMap;

#[derive(Clone, Serialize, Deserialize, Eq, PartialEq)]
pub enum RecordKind {
    Note,
    Login { endpoint: String },
    Fields,
}
#[derive(Serialize, Deserialize)]
pub struct LoginValue {
    pub username: SecretValue,
    pub password: SecretValue,
}
pub type PrivateFields = BTreeMap<String, SecretValue>;

#[derive(Clone, Default, Serialize, Deserialize, Eq, PartialEq, Ord, PartialOrd)]
pub enum GrantLifetime {
    #[default]
    Ongoing,
    Session,
    Once(Id),
}
impl GrantLifetime {
    pub fn from_choice(choice: &str) -> Option<Self> {
        match choice {
            "" | "ongoing" => Some(Self::Ongoing),
            "session" => Some(Self::Session),
            "once" => Some(Self::Once(Id::generate())),
            _ => None,
        }
    }
    pub fn ongoing(&self) -> bool {
        matches!(self, Self::Ongoing)
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct ClaimSlot {
    pub id: Id,
    pub creation: Option<u64>,
}

#[derive(Clone, Copy, Serialize, Deserialize, Eq, PartialEq)]
pub enum RecordOperation {
    Invoice,
    Submit,
}
impl RecordOperation {
    pub fn name(self) -> &'static str {
        match self {
            Self::Invoice => "record.invoice.lookup",
            Self::Submit => "record.field.submit",
        }
    }
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "record.invoice.lookup" => Some(Self::Invoice),
            "record.field.submit" => Some(Self::Submit),
            _ => None,
        }
    }
}
/// A public proposal. The credential and grant lifetime are chosen on the operator surface.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RequestedAccess {
    pub operation: String,
    pub destination: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
}

pub const REQUEST_ACCESS_TOOL: &str = "request_credential_access";

impl RequestedAccess {
    pub fn valid(&self) -> bool {
        approved_endpoint(&self.destination)
            && !self
                .destination
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
            && match RecordOperation::parse(&self.operation) {
                Some(RecordOperation::Invoice) => self.field.is_none(),
                Some(RecordOperation::Submit) => self.field.as_deref().is_none_or(valid_field),
                None => false,
            }
    }
}

pub fn approved_endpoint(raw: &str) -> bool {
    raw.len() <= 2048
        && url::Url::parse(raw).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none()
                && url.query().is_none()
        })
}

/// Host-produced identity of a proposal. It conveys no authority to use a credential.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatGrantRequest {
    pub call: Id,
    pub conversation: Id,
    pub participant: Id,
    pub session: Id,
    pub node: Id,
    pub member_key: String,
    pub scope: RequestedAccess,
}

#[derive(Clone, Serialize, Deserialize, Eq, PartialEq)]
pub struct RecordBinding {
    pub reference: ItemRef,
    pub destination: String,
    pub operation: RecordOperation,
}
impl RecordBinding {
    pub fn encode(&self) -> Result<String, &'static str> {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        Ok(URL_SAFE_NO_PAD.encode(serde_json::to_vec(self).map_err(|_| "Invalid action binding")?))
    }
    pub fn parse(encoded: &str) -> Option<Self> {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        if encoded.len() > 8192 {
            return None;
        }
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded).ok()?).ok()
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub struct AgentActions {
    pub session: Id,
    pub participant: Option<Id>,
}
#[derive(Serialize, Deserialize)]
pub struct AuditEvent {
    pub time: i64,
    pub reference: ItemRef,
    pub origin: Id,
    pub executor: Id,
    pub workload: String,
    pub operation: String,
    pub outcome: String,
    pub invocation: Id,
}

pub fn valid_field(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 80
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}
pub fn field_destination(endpoint: &str, field: &str) -> Option<String> {
    if endpoint.contains('#') || !valid_field(field) {
        return None;
    }
    Some(format!("{endpoint}#field={field}"))
}
pub fn split_field(destination: &str) -> Option<(&str, &str)> {
    let (url, field) = destination.split_once("#field=")?;
    (valid_field(field) && !url.contains('#')).then_some((url, field))
}

#[derive(Serialize, Deserialize)]
pub struct AuditQuery {
    pub reference: ItemRef,
    pub cluster: Id,
    pub origin: Id,
    pub executor: Id,
    pub at: i64,
    pub nonce: Id,
    #[serde(with = "serde_bytes")]
    pub signature: Vec<u8>,
}
impl AuditQuery {
    pub fn message(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(&(
            "sinomo.vault.read-audit.v1",
            &self.reference,
            &self.cluster,
            &self.origin,
            &self.executor,
            self.at,
            &self.nonce,
        ))
    }
}

pub fn valid_invoice(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
