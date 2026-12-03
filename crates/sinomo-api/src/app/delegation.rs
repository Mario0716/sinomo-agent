//! Versioned operator and task protocol. Only the local daemon forwards a request.
use crate::lm::TaskDelegate;
use serde::{Deserialize, Serialize};
use sinomo_core::Id;

pub const LOCAL: &str = "/provider-delegation/v1/local";
pub const PEER: &str = "/provider-delegation/v1/peer";
pub const CATEGORY: &str = "provider.delegation";
pub const MAX_BODY: usize = 1024 * 1024;
#[derive(Serialize, Deserialize)]
pub struct Request {
    pub target: Option<Id>,
    pub action: Action,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Selection {
    pub provider: TaskDelegate,
    pub account: String,
    pub account_id: Id,
    pub binding: Id,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub schema: serde_json::Value,
}

#[derive(Serialize, Deserialize)]
pub enum Action {
    Login {
        id: Id,
        provider: TaskDelegate,
        profile: String,
        account_id: Option<Id>,
    },
    UseLogin {
        id: Id,
        provider: TaskDelegate,
        profile: String,
        account_id: Option<Id>,
    },
    LoginStatus {
        id: Id,
    },
    LoginInput {
        id: Id,
        sequence: u64,
        input: String,
    },
    Link {
        id: Id,
        account_id: Option<Id>,
        allow_from: Vec<Id>,
    },
    CancelLogin {
        id: Id,
    },
    Unlink {
        provider: TaskDelegate,
        account: String,
        account_id: Id,
    },
    Probe(Selection),
    Start {
        id: Id,
        selection: Selection,
        task: String,
        tools: Vec<Tool>,
    },
    Poll {
        id: Id,
    },
    ToolResult {
        id: Id,
        sequence: u64,
        result: serde_json::Value,
        error: bool,
    },
    Cancel {
        id: Id,
    },
    ManageAccess {
        id: Id,
        provider: TaskDelegate,
        account: String,
        account_id: Id,
    },
    /// Requires a holder which stages replacements in a fresh vendor home.
    ReplaceLogin {
        id: Id,
        provider: TaskDelegate,
        account: String,
        account_id: Id,
    },
}
impl Action {
    pub fn operator(&self) -> bool {
        matches!(
            self,
            Self::Login { .. }
                | Self::UseLogin { .. }
                | Self::ManageAccess { .. }
                | Self::ReplaceLogin { .. }
                | Self::LoginStatus { .. }
                | Self::LoginInput { .. }
                | Self::Link { .. }
                | Self::CancelLogin { .. }
                | Self::Unlink { .. }
        )
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub enum Reply {
    Ready,
    SavedLocal,
    Login {
        output: String,
        next_input: u64,
    },
    Confirm {
        identity_observed: bool,
        allowed: Vec<Id>,
        account: String,
        account_id: Option<Id>,
    },
    Linked {
        account_id: Id,
    },
    Running,
    Call {
        sequence: u64,
        name: String,
        arguments: serde_json::Value,
    },
    Finished {
        text: String,
        usage: Option<crate::app::usage::LanguageModelUsage>,
    },
    Failed(String),
}
