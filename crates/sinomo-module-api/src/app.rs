//! Application shell slots: panels that belong to the workspace rather than
//! to a conversation, commands in the app's command palette, and status items
//! in its top bar.
//!
//! Providers are daemon-hosted module services. A workspace panel returns
//! bounded paint data; a command returns bounded app effects; a status item
//! returns a short text and a tone. No provider code executes in the
//! graphical process, and no slot grants the provider anything beyond the
//! module's own authority.
use crate::panels::{PanelRenderRequest, PanelRenderResponse};
use crate::*;
use serde::{Deserialize, Serialize};

pub const WORKSPACE_PANELS: &str = "sinomo.app.workspace.panels";
pub const WORKSPACE_PANEL_SCHEMA: &str = "sinomo.ui.workspace-panel/v1";
pub const WORKSPACE_PANEL_INTERFACE: &str = "sinomo.ui.workspace-panel";
pub const WORKSPACE_PANEL_RENDER: &str = "ui.workspace-panel.render";
pub const WORKSPACE_PANEL_ROUTE: &str = "/module/ui/workspace-panel";

/// A document panel is fetched once on mount, independently of the catalog poll.
pub const WORKSPACE_DOCUMENT_SCHEMA: &str = "sinomo.ui.workspace-document/v1";
pub const WORKSPACE_DOCUMENT_INTERFACE: &str = "sinomo.ui.workspace-document";
pub const WORKSPACE_DOCUMENT_GET: &str = "ui.workspace-document.get";
pub const WORKSPACE_DOCUMENT_CONTROL: &str = "ui.workspace-document.control";
pub const WORKSPACE_DOCUMENT_CONTROL_ROUTE: &str = "/module/ui/workspace-document/control";
pub const WORKSPACE_DOCUMENT_UPLOAD_ROUTE: &str = "/module/ui/workspace-document/upload";
/// Maximum binary attachment carried independently of a document control's metadata.
pub const MAX_DOCUMENT_UPLOAD_BYTES: usize = 34 * 1024 * 1024;
pub const MAX_DOCUMENT_CONTROL_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkspaceDocumentControlRequest {
    pub document: WorkspaceDocumentRequest,
    pub input: serde_json::Value,
}

pub const WORKSPACE_DOCUMENT_ROUTE: &str = "/module/ui/workspace-document";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkspaceDocumentRequest {
    pub module_id: String,
    pub contribution_id: String,
    pub expected_generation: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct WorkspaceDocument {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub controls: bool,
    pub html: String,
    pub connect_origins: Vec<String>,
}

impl WorkspaceDocument {
    pub fn validate(&self) -> Result<(), String> {
        validate_document(&self.html, &self.connect_origins)
    }
}

pub const APP_COMMANDS: &str = "sinomo.app.commands";
pub const APP_COMMAND_SCHEMA: &str = "sinomo.ui.command/v1";
pub const APP_COMMAND_INTERFACE: &str = "sinomo.ui.command";
pub const APP_COMMAND_RUN: &str = "ui.command.run";
pub const APP_COMMAND_ROUTE: &str = "/module/ui/command";

pub const STATUS_ITEMS: &str = "sinomo.app.status-items";
pub const STATUS_ITEM_SCHEMA: &str = "sinomo.ui.status-item/v1";
pub const STATUS_ITEM_INTERFACE: &str = "sinomo.ui.status-item";
pub const STATUS_ITEM_READ: &str = "ui.status-item.read";
pub const STATUS_ITEM_ROUTE: &str = "/module/ui/status-item";

pub const MAX_STATUS_ITEMS: u32 = 8;
pub const MAX_STATUS_TEXT_BYTES: usize = 48;
pub const MAX_STATUS_DETAIL_BYTES: usize = 512;
pub const MAX_APP_COMMAND_EFFECTS: usize = 16;
pub const MAX_APP_COMMAND_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_LABEL_BYTES: usize = 128;
const MAX_KEYWORDS_BYTES: usize = 256;
const MAX_EFFECT_TEXT_BYTES: usize = 4 * 1024;

/// A panel the user can dock anywhere in the workspace.
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct WorkspacePanelDefinition {
    pub label: String,
    pub service_id: String,
}

impl WorkspacePanelDefinition {
    pub fn validate(&self) -> Result<(), String> {
        validate_label(&self.label, "panel label")?;
        validate_service(&self.service_id)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkspacePanelRequest {
    pub module_id: String,
    pub contribution_id: String,
    #[serde(default)]
    pub expected_generation: Option<u64>,
    pub render: PanelRenderRequest,
}

/// The render contract is the conversation panel's, without a conversation.
pub type WorkspacePanelResponse = PanelRenderResponse;

pub fn workspace_panels_extension_point() -> ExtensionPointDefinition {
    ExtensionPointDefinition::new(
        WORKSPACE_PANELS,
        "1.0.0",
        UI_EXTENSION_CONTEXT_SCHEMA_ID,
        UI_EXTENSION_PAYLOAD_SCHEMA_ID,
        UI_EXTENSION_RESOLVED_SCHEMA_ID,
        ExtensionCompositionPolicy::ManyOrdered,
    )
    .with_limits(16, 64 * 1024, 2 * 1024 * 1024, 5000)
}

/// A command in the app's command palette.
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct AppCommandDefinition {
    pub title: String,
    /// Extra words the palette search matches.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub keywords: String,
    /// A shortcut such as `Mod+Shift+L`. The app binds it only while no
    /// built-in command, user choice, or other module wants the same keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_shortcut: Option<String>,
    pub service_id: String,
}

impl AppCommandDefinition {
    pub fn validate(&self) -> Result<(), String> {
        validate_label(&self.title, "command title")?;
        if self.keywords.len() > MAX_KEYWORDS_BYTES {
            return Err("command keywords exceed limit".into());
        }
        if self
            .suggested_shortcut
            .as_ref()
            .is_some_and(|shortcut| shortcut.is_empty() || shortcut.len() > 64)
        {
            return Err("command shortcut is empty or exceeds limit".into());
        }
        validate_service(&self.service_id)
    }
}

/// What the app tells a command about where it was invoked.
#[derive(Clone, Debug, Default, Serialize, Deserialize, Eq, PartialEq)]
pub struct AppCommandContext {
    /// The conversation on screen, if there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppCommandRequest {
    pub module_id: String,
    pub contribution_id: String,
    #[serde(default)]
    pub expected_generation: Option<u64>,
    #[serde(default)]
    pub context: AppCommandContext,
}

/// The body a provider receives for [`APP_COMMAND_RUN`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppCommandInvocation {
    pub contribution_id: String,
    pub context: AppCommandContext,
}

/// Something the app does for a command, exactly as if the user had done it.
/// The app applies effects in order, only in answer to the user running the
/// command, and skips one it cannot carry out.
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum AppEffect {
    /// Run an app command by its identifier, as the palette would.
    RunCommand { command_id: String },
    /// Show one of the invoked module's own panels.
    ShowPanel { contribution_id: String },
    /// Open a file in the file browser.
    OpenFile { path: String },
    /// Open a conversation.
    OpenConversation { conversation_id: String },
    /// Open a user-invoked module document at its own ephemeral loopback origin.
    /// A requested site draft is selected and approved locally by the user.
    OpenBrowserDocument {
        html: String,
        /// Exact HTTPS origins the browser document can call.
        #[serde(default)]
        connect_origins: Vec<String>,
        #[serde(default)]
        request_site_draft: bool,
        /// Optional control service of a workspace document contributed by this module.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        control_contribution_id: Option<String>,
    },
    /// Show a short message.
    Notice { text: String },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, Eq, PartialEq)]
pub struct AppCommandResponse {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<AppEffect>,
}

impl AppCommandResponse {
    pub fn validate(&self) -> Result<(), String> {
        if self.effects.len() > MAX_APP_COMMAND_EFFECTS {
            return Err("command returned too many effects".into());
        }
        if encode_sobj(self).map_err(|e| e.to_string())?.len() > MAX_APP_COMMAND_RESPONSE_BYTES {
            return Err("command response exceeds limit".into());
        }
        for effect in &self.effects {
            let text = match effect {
                AppEffect::RunCommand { command_id } => command_id,
                AppEffect::ShowPanel { contribution_id } => contribution_id,
                AppEffect::OpenFile { path } => path,
                AppEffect::OpenConversation { conversation_id } => conversation_id,
                AppEffect::OpenBrowserDocument {
                    html,
                    connect_origins,
                    ..
                } => {
                    if self.effects.len() != 1 {
                        return Err(
                            "opening a browser document must be a standalone command effect".into(),
                        );
                    }
                    validate_document(html, connect_origins)?;
                    continue;
                }
                AppEffect::Notice { text } => text,
            };
            if text.is_empty() || text.len() > MAX_EFFECT_TEXT_BYTES {
                return Err("command effect is empty or exceeds limit".into());
            }
        }
        Ok(())
    }
}

pub fn app_commands_extension_point() -> ExtensionPointDefinition {
    ExtensionPointDefinition::new(
        APP_COMMANDS,
        "1.0.0",
        UI_EXTENSION_CONTEXT_SCHEMA_ID,
        UI_EXTENSION_PAYLOAD_SCHEMA_ID,
        UI_EXTENSION_RESOLVED_SCHEMA_ID,
        ExtensionCompositionPolicy::ManyOrdered,
    )
    .with_limits(64, 16 * 1024, MAX_APP_COMMAND_RESPONSE_BYTES as u64, 5000)
}

fn validate_document(html: &str, connect_origins: &[String]) -> Result<(), String> {
    if connect_origins.len() > 8
        || connect_origins.iter().any(|origin| {
            !origin.strip_prefix("https://").is_some_and(|host| {
                host.len() <= 253
                    && host.contains('.')
                    && host.split('.').all(|part| {
                        !part.is_empty()
                            && part.len() <= 63
                            && part
                                .bytes()
                                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
                    })
            })
        })
    {
        return Err("invalid browser document connection origin".into());
    }
    if html.is_empty() || html.len() > 56 * 1024 {
        return Err("browser document exceeds its size limit".into());
    }
    Ok(())
}

/// A short status in the app's top bar.
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct StatusItemDefinition {
    /// What the item reports, for assistive technology and the item's tooltip.
    pub label: String,
    pub service_id: String,
}

impl StatusItemDefinition {
    pub fn validate(&self) -> Result<(), String> {
        validate_label(&self.label, "status item label")?;
        validate_service(&self.service_id)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StatusItemRequest {
    pub module_id: String,
    pub contribution_id: String,
    #[serde(default)]
    pub expected_generation: Option<u64>,
}

/// The body a provider receives for [`STATUS_ITEM_READ`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StatusItemInvocation {
    pub contribution_id: String,
}

/// How much attention a status asks for. The app maps it to its own colors.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum StatusTone {
    #[default]
    Neutral,
    Accent,
    Success,
    Warning,
    Danger,
}

/// What a status item shows now.
#[derive(Clone, Debug, Default, Serialize, Deserialize, Eq, PartialEq)]
pub struct StatusItemResponse {
    /// The text in the top bar. An empty text hides the item until it has
    /// something to report.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default)]
    pub tone: StatusTone,
    /// A longer explanation, shown as the item's tooltip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The contribution id of one of the same module's commands. Clicking
    /// the item runs it; without one the item only reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

impl StatusItemResponse {
    pub fn validate(&self) -> Result<(), String> {
        if self.text.len() > MAX_STATUS_TEXT_BYTES || self.text.contains(['\n', '\r']) {
            return Err("status text exceeds limit or spans lines".into());
        }
        if self
            .detail
            .as_ref()
            .is_some_and(|detail| detail.len() > MAX_STATUS_DETAIL_BYTES)
        {
            return Err("status detail exceeds limit".into());
        }
        if self
            .command
            .as_ref()
            .is_some_and(|command| command.is_empty() || command.len() > 256)
        {
            return Err("status command is empty or exceeds limit".into());
        }
        Ok(())
    }
}

pub fn status_items_extension_point() -> ExtensionPointDefinition {
    ExtensionPointDefinition::new(
        STATUS_ITEMS,
        "1.0.0",
        UI_EXTENSION_CONTEXT_SCHEMA_ID,
        UI_EXTENSION_PAYLOAD_SCHEMA_ID,
        UI_EXTENSION_RESOLVED_SCHEMA_ID,
        ExtensionCompositionPolicy::ManyOrdered,
    )
    .with_limits(MAX_STATUS_ITEMS, 16 * 1024, 4 * 1024, 5000)
}

fn validate_label(label: &str, what: &str) -> Result<(), String> {
    if label.trim().is_empty() || label.len() > MAX_LABEL_BYTES {
        return Err(format!("{what} is empty or exceeds limit"));
    }
    Ok(())
}

fn validate_service(service_id: &str) -> Result<(), String> {
    if service_id.is_empty() || service_id.len() > 256 {
        return Err("service id is empty or exceeds limit".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_responses_are_bounded() {
        let notice = |text: &str| AppEffect::Notice { text: text.into() };
        assert!(
            AppCommandResponse {
                effects: vec![notice("Done")]
            }
            .validate()
            .is_ok()
        );
        assert!(
            AppCommandResponse {
                effects: vec![notice("")]
            }
            .validate()
            .is_err()
        );
        assert!(
            AppCommandResponse {
                effects: vec![notice("x"); MAX_APP_COMMAND_EFFECTS + 1]
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn browser_document_can_connect_only_to_exact_https_origins() {
        for (origin, valid) in [
            ("https://firebase.googleapis.com", true),
            ("https://*.googleapis.com", false),
            ("http://firebase.googleapis.com", false),
            ("https://firebase.googleapis.com; script-src *", false),
        ] {
            let response = AppCommandResponse {
                effects: vec![AppEffect::OpenBrowserDocument {
                    html: "<title>Review</title>".into(),
                    connect_origins: vec![origin.into()],
                    request_site_draft: false,
                    control_contribution_id: None,
                }],
            };
            assert_eq!(response.validate().is_ok(), valid);
        }
    }

    #[test]
    fn status_responses_are_one_short_line() {
        let status = |text: &str| StatusItemResponse {
            text: text.into(),
            ..Default::default()
        };
        assert!(
            status("").validate().is_ok(),
            "an empty text hides the item"
        );
        assert!(status("3 queued").validate().is_ok());
        assert!(status("two\nlines").validate().is_err());
        assert!(
            status(&"x".repeat(MAX_STATUS_TEXT_BYTES + 1))
                .validate()
                .is_err()
        );
        assert!(
            StatusItemResponse {
                command: Some(String::new()),
                ..status("ok")
            }
            .validate()
            .is_err()
        );
        assert_eq!(
            serde_json::to_value(StatusItemResponse {
                tone: StatusTone::Warning,
                ..status("1 failed")
            })
            .unwrap(),
            serde_json::json!({ "text": "1 failed", "tone": "warning" })
        );
    }

    #[test]
    fn effects_use_a_tagged_wire_shape() {
        let effect = AppEffect::RunCommand {
            command_id: "view.files".into(),
        };
        assert_eq!(
            serde_json::to_value(&effect).unwrap(),
            serde_json::json!({ "type": "run-command", "command_id": "view.files" })
        );
    }

    #[test]
    fn definitions_reject_blank_labels() {
        assert!(
            WorkspacePanelDefinition {
                label: " ".into(),
                service_id: "service.example".into()
            }
            .validate()
            .is_err()
        );
        assert!(
            AppCommandDefinition {
                title: "Do it".into(),
                keywords: String::new(),
                suggested_shortcut: Some(String::new()),
                service_id: "service.example".into()
            }
            .validate()
            .is_err()
        );
    }
}
