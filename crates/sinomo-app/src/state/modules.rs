//! What the active modules contribute to the app shell: panels for the workspace, commands
//! for the palette and status items for the top bar, as the daemon's catalog lists them.

use sinomo_runtime::module::{UiExtensionCatalogEntry, UiExtensionCatalogResponse};
use sinomo_runtime::module_api::app::{
    APP_COMMAND_SCHEMA, APP_COMMANDS, AppCommandDefinition, AppCommandResponse, AppEffect,
    STATUS_ITEM_SCHEMA, STATUS_ITEMS, StatusItemDefinition, StatusItemResponse,
    WORKSPACE_DOCUMENT_SCHEMA, WORKSPACE_PANEL_SCHEMA, WORKSPACE_PANELS, WorkspacePanelDefinition,
};
use sinomo_runtime::module_api::panels::{
    CONVERSATION_PANELS, PANEL_SCHEMA, SessionPanelDefinition,
};
use sinomo_runtime::module_api::{UiContributionPayload, decode_sobj};

use super::*;

/// Module panels take dock identities between the tool panels and the open tabs.
pub(crate) const MODULE_PANEL_BASE: u64 = 200;
pub(crate) const MODULE_PANEL_END: u64 = 1_000;

/// Every module command's identifier starts with this, so the keymap can tell a shortcut
/// kept for a module that is not active from a misspelt command.
pub(crate) const MODULE_COMMAND_PREFIX: &str = "module/";

/// A panel a module contributes.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ModulePanel {
    /// The panel's dock identity, kept across launches so saved layouts still place it.
    pub panel: u64,
    /// The module and contribution, which name the panel wherever it is saved.
    pub key: String,
    pub title: String,
    /// Whether the panel describes the chat on screen rather than the whole workspace.
    pub follows_chat: bool,
    /// The catalog entry behind the panel. `None` while its module is not active: the panel
    /// keeps its place in the layouts that hold it and says so.
    #[serde(skip)]
    pub entry: Option<UiExtensionCatalogEntry>,
}

/// A command a module contributes.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ModuleCommand {
    pub id: String,
    pub title: String,
    pub keywords: String,
    pub suggested_shortcut: Option<String>,
    pub entry: UiExtensionCatalogEntry,
}

/// A status item a module contributes.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ModuleStatusItem {
    /// The module and contribution.
    pub key: String,
    /// What the item reports.
    pub label: String,
    pub entry: UiExtensionCatalogEntry,
    /// What the module last reported. `None` before the first read and after one that failed.
    pub status: Option<StatusItemResponse>,
}

/// What reading one status item returned, with the item's key.
pub(crate) type ModuleStatusResult = (String, Result<StatusItemResponse, String>);

/// A module command's result, with the module it came from.
pub(crate) type ModuleCommandResult = (String, u64, String, Result<AppCommandResponse, String>);

#[derive(Default)]
pub(crate) struct ModuleCatalog {
    #[cfg(all(feature = "desktop", not(target_os = "android")))]
    browser_document: Option<crate::ui::browser_document::BrowserDocument>,
    /// Where a module command reports its result, once the shell is watching.
    pub command_results: Option<std::sync::mpsc::Sender<ModuleCommandResult>>,
    pub generation: u64,
    pub panels: Vec<ModulePanel>,
    pub commands: Vec<ModuleCommand>,
    pub status_items: Vec<ModuleStatusItem>,
    /// A message from a module command, until it is dismissed.
    pub notice: Option<String>,
}

fn key(entry: &UiExtensionCatalogEntry) -> String {
    format!("{}/{}", entry.module_id, entry.contribution.contribution_id)
}

fn declarative<T: serde::de::DeserializeOwned>(
    entry: &UiExtensionCatalogEntry,
    point: &str,
    schema: &str,
) -> Option<T> {
    let UiContributionPayload::Declarative {
        schema_id,
        payload_sobj,
    } = &entry.contribution.payload
    else {
        return None;
    };
    (entry.contribution.extension_point_id == point && schema_id == schema)
        .then(|| decode_sobj(payload_sobj).ok())
        .flatten()
}

impl ModuleCatalog {
    /// Take the daemon's catalog. Returns whether anything the shell shows changed.
    pub(crate) fn adopt(&mut self, catalog: UiExtensionCatalogResponse) -> bool {
        let mut panels: Vec<ModulePanel> = self
            .panels
            .iter()
            .cloned()
            .map(|mut panel| {
                panel.entry = None;
                panel
            })
            .collect();
        let mut commands = Vec::new();
        let mut status_items = Vec::new();
        for entry in catalog.entries {
            let panel =
                declarative::<SessionPanelDefinition>(&entry, CONVERSATION_PANELS, PANEL_SCHEMA)
                    .map(|definition| (definition.label, true))
                    .or_else(|| {
                        declarative::<WorkspacePanelDefinition>(
                            &entry,
                            WORKSPACE_PANELS,
                            WORKSPACE_PANEL_SCHEMA,
                        )
                        .filter(|definition| definition.validate().is_ok())
                        .map(|definition| (definition.label, false))
                    })
                    .or_else(|| {
                        declarative::<WorkspacePanelDefinition>(
                            &entry,
                            WORKSPACE_PANELS,
                            WORKSPACE_DOCUMENT_SCHEMA,
                        )
                        .filter(|definition| definition.validate().is_ok())
                        .map(|definition| (definition.label, false))
                    });
            if let Some((title, follows_chat)) = panel {
                let key = key(&entry);
                match panels.iter_mut().find(|panel| panel.key == key) {
                    Some(panel) => {
                        panel.title = title;
                        panel.follows_chat = follows_chat;
                        panel.entry = Some(entry);
                    }
                    None => {
                        let Some(id) = (MODULE_PANEL_BASE..MODULE_PANEL_END)
                            .find(|id| panels.iter().all(|panel| panel.panel != *id))
                        else {
                            continue;
                        };
                        panels.push(ModulePanel {
                            panel: id,
                            key,
                            title,
                            follows_chat,
                            entry: Some(entry),
                        });
                    }
                }
                continue;
            }
            if let Some(definition) =
                declarative::<AppCommandDefinition>(&entry, APP_COMMANDS, APP_COMMAND_SCHEMA)
                    .filter(|definition| definition.validate().is_ok())
            {
                commands.push(ModuleCommand {
                    id: format!("{MODULE_COMMAND_PREFIX}{}", key(&entry)),
                    title: definition.title,
                    keywords: definition.keywords,
                    suggested_shortcut: definition.suggested_shortcut,
                    entry,
                });
                continue;
            }
            if let Some(definition) =
                declarative::<StatusItemDefinition>(&entry, STATUS_ITEMS, STATUS_ITEM_SCHEMA)
                    .filter(|definition| definition.validate().is_ok())
            {
                let key = key(&entry);
                // An item keeps what it last reported until it is read again.
                let status = self
                    .status_items
                    .iter()
                    .find(|item| item.key == key && item.entry == entry)
                    .and_then(|item| item.status.clone());
                status_items.push(ModuleStatusItem {
                    key,
                    label: definition.label,
                    entry,
                    status,
                });
            }
        }
        #[cfg(all(feature = "desktop", not(target_os = "android")))]
        if self.browser_document.as_ref().is_some_and(|doc| {
            !self
                .commands
                .iter()
                .filter(|old| old.entry.module_id == doc.module)
                .any(|old| commands.iter().any(|new| new.entry == old.entry))
        }) {
            self.browser_document.take();
        }
        let changed = self.generation != catalog.registry_generation
            || self.panels != panels
            || self.commands != commands
            || self.status_items != status_items;
        self.generation = catalog.registry_generation;
        self.panels = panels;
        self.commands = commands;
        self.status_items = status_items;
        changed
    }

    /// Take what the status items were just read as.
    pub(crate) fn adopt_statuses(&mut self, results: Vec<ModuleStatusResult>) {
        for (key, result) in results {
            let Some(item) = self.status_items.iter_mut().find(|item| item.key == key) else {
                continue;
            };
            item.status = match result {
                Ok(status) => Some(status),
                Err(error) => {
                    tracing::debug!(key, %error, "module status unavailable");
                    None
                }
            };
        }
    }

    pub(crate) fn panel(&self, panel: u64) -> Option<&ModulePanel> {
        self.panels
            .iter()
            .find(|candidate| candidate.panel == panel)
    }
}

impl Shared {
    /// Take the daemon's catalog of module contributions.
    pub(crate) fn adopt_module_catalog(&self, catalog: UiExtensionCatalogResponse) {
        let changed = self.state.borrow_mut().modules.adopt(catalog);
        if changed {
            self.bump_modules();
        }
    }

    /// Take what the modules' status items were just read as.
    pub(crate) fn adopt_module_statuses(&self, results: Vec<ModuleStatusResult>) {
        self.state.borrow_mut().modules.adopt_statuses(results);
    }

    pub(crate) fn bump_modules(&self) {
        let signal = &self.signals().modules;
        signal.set(signal.get().wrapping_add(1));
    }

    /// The module panels a saved workspace remembers: those some layout places, so a panel
    /// keeps its identity while its module is away.
    pub(crate) fn module_panels_to_save(&self) -> Vec<ModulePanel> {
        let app = self.state.borrow();
        let placed = |panel: u64| {
            app.layouts
                .arrangements()
                .any(|arrangement| crate::ui::dock::places(arrangement, panel))
        };
        app.modules
            .panels
            .iter()
            .filter(|panel| panel.entry.is_some() || placed(panel.panel))
            .cloned()
            .collect()
    }

    /// Adopt the module panels of a saved workspace, before the catalog is known.
    pub(crate) fn restore_module_panels(&self, panels: Vec<ModulePanel>) {
        let mut app = self.state.borrow_mut();
        let mut kept: Vec<ModulePanel> = Vec::new();
        for panel in panels {
            let valid = (MODULE_PANEL_BASE..MODULE_PANEL_END).contains(&panel.panel)
                && kept
                    .iter()
                    .all(|other| other.panel != panel.panel && other.key != panel.key);
            if valid {
                kept.push(panel);
            }
        }
        app.modules.panels = kept;
        drop(app);
        self.bump_modules();
    }

    /// Dismiss the message a module command left.
    pub(crate) fn dismiss_module_notice(&self) {
        if self.state.borrow_mut().modules.notice.take().is_some() {
            self.bump_modules();
        }
    }

    /// Carry out what a module command asked for, in order, as if the user had done each
    /// thing. An effect the app cannot carry out is skipped.
    pub(crate) fn apply_module_effects(
        &self,
        module_id: &str,
        result: Result<AppCommandResponse, String>,
        run_command: &dyn Fn(&str) -> bool,
    ) {
        let response = match result {
            Ok(response) => response,
            Err(error) => {
                tracing::warn!(module_id, %error, "module command failed");
                self.state.borrow_mut().modules.notice =
                    Some(format!("The command could not run: {error}"));
                self.bump_modules();
                return;
            }
        };
        for effect in response.effects {
            match effect {
                AppEffect::RunCommand { command_id } => {
                    // A module command cannot start another: its effects end with it.
                    if command_id.starts_with(MODULE_COMMAND_PREFIX) || !run_command(&command_id) {
                        tracing::debug!(module_id, command_id, "skipped a module effect");
                    }
                }
                AppEffect::ShowPanel { contribution_id } => {
                    let key = format!("{module_id}/{contribution_id}");
                    let panel = self
                        .state
                        .borrow()
                        .modules
                        .panels
                        .iter()
                        .find(|panel| panel.key == key && panel.entry.is_some())
                        .map(|panel| panel.panel);
                    if let Some(panel) = panel {
                        if self.borrow().dock.is_none() {
                            self.state.borrow_mut().modules.notice = Some(
                                "Choose the Docked panels workspace to open this panel.".into(),
                            );
                            self.bump_modules();
                            continue;
                        }
                        crate::ui::dock::show_panel(
                            self,
                            crate::ui::dock::DrawerPanel::Module(panel),
                        );
                    }
                }
                AppEffect::OpenFile { path } => {
                    self.open_files_tab(crate::ui::files::FilesSourceKind::Sifs, path);
                }
                AppEffect::OpenConversation { conversation_id } => {
                    self.open_conversation_in_new_tab(&conversation_id);
                }
                AppEffect::OpenBrowserDocument {
                    html,
                    connect_origins,
                    request_site_draft,
                    control_contribution_id,
                } => {
                    #[cfg(all(feature = "desktop", not(target_os = "android")))]
                    {
                        let result = (|| {
                            if !self.is_ready()
                                || !self
                                    .state
                                    .borrow()
                                    .modules
                                    .commands
                                    .iter()
                                    .any(|c| c.entry.module_id == module_id)
                            {
                                return Err("This module is no longer active.".to_string());
                            }
                            let scope = self.active_scope();
                            let files = scope.files();
                            let selected = request_site_draft
                                .then(|| files.selected_site_draft())
                                .transpose()?;
                            let root = files.data_dir.module_runtime_dir();
                            drop(files);
                            let app = self.borrow();
                            let ready = app.ready.as_ref().ok_or("Desktop disconnected")?;
                            let control = if let Some(id) = control_contribution_id {
                                let active = app
                                    .modules
                                    .panels
                                    .iter()
                                    .filter_map(|p| p.entry.as_ref())
                                    .any(|entry| {
                                        entry.module_id == module_id
                                            && entry.contribution.contribution_id == id
                                    });
                                if !active {
                                    return Err("Document control panel unavailable".into());
                                }
                                Some(crate::ui::browser_document::DocumentControl {
                                    data_dir: (*ready.backend.data_dir).clone(),
                                    address: ready
                                        .backend
                                        .connection
                                        .daemon_address()
                                        .ok_or("Desktop disconnected")?
                                        .into(),
                                    request:
                                        sinomo_runtime::module_api::app::WorkspaceDocumentRequest {
                                            module_id: module_id.into(),
                                            contribution_id: id,
                                            expected_generation: app.modules.generation,
                                        },
                                })
                            } else {
                                None
                            };
                            crate::ui::browser_document::BrowserDocument::open(
                                module_id,
                                html,
                                &connect_origins,
                                &root,
                                selected,
                                ready.backend.module_resource_owner(),
                                control,
                            )
                        })();
                        let mut state = self.state.borrow_mut();
                        match result {
                            Ok(document) => state.modules.browser_document = Some(document),
                            Err(detail) => state.modules.notice = Some(detail),
                        }
                    }
                    #[cfg(not(all(feature = "desktop", not(target_os = "android"))))]
                    {
                        let _ = (
                            html,
                            connect_origins,
                            request_site_draft,
                            control_contribution_id,
                        );
                        self.state.borrow_mut().modules.notice =
                            Some("Open this module command in the desktop app.".into());
                    }
                    self.bump_modules();
                }
                AppEffect::Notice { text } => {
                    self.state.borrow_mut().modules.notice = Some(text);
                    self.bump_modules();
                }
            }
        }
    }
}

/// Catalog entries for tests of the shell's module slots.
#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;
    use sinomo_runtime::module_api::{UiExtensionContribution, encode_sobj};

    pub(crate) fn entry<T: serde::Serialize>(
        module: &str,
        contribution: &str,
        point: &str,
        schema: &str,
        definition: &T,
    ) -> UiExtensionCatalogEntry {
        UiExtensionCatalogEntry {
            module_id: module.into(),
            module_version: "1.0.0".into(),
            module_backend: "native-dylib".into(),
            component_path: None,
            contribution: UiExtensionContribution {
                contribution_id: contribution.into(),
                extension_point_id: point.into(),
                extension_point_version: "1.0.0".into(),
                group: String::new(),
                order: 0,
                before: Vec::new(),
                after: Vec::new(),
                when: Vec::new(),
                payload: UiContributionPayload::Declarative {
                    schema_id: schema.into(),
                    payload_sobj: encode_sobj(definition).unwrap(),
                },
            },
        }
    }

    pub(crate) fn workspace_panel(module: &str, label: &str) -> UiExtensionCatalogEntry {
        entry(
            module,
            "panel",
            WORKSPACE_PANELS,
            WORKSPACE_PANEL_SCHEMA,
            &WorkspacePanelDefinition {
                label: label.into(),
                service_id: "service.example".into(),
            },
        )
    }

    pub(crate) fn status_item(
        module: &str,
        contribution: &str,
        label: &str,
    ) -> UiExtensionCatalogEntry {
        entry(
            module,
            contribution,
            STATUS_ITEMS,
            STATUS_ITEM_SCHEMA,
            &StatusItemDefinition {
                label: label.into(),
                service_id: "service.example".into(),
            },
        )
    }

    pub(crate) fn command(
        module: &str,
        contribution: &str,
        title: &str,
        shortcut: Option<&str>,
    ) -> UiExtensionCatalogEntry {
        entry(
            module,
            contribution,
            APP_COMMANDS,
            APP_COMMAND_SCHEMA,
            &AppCommandDefinition {
                title: title.into(),
                keywords: String::new(),
                suggested_shortcut: shortcut.map(str::to_string),
                service_id: "service.example".into(),
            },
        )
    }

    pub(crate) fn catalog(
        generation: u64,
        entries: Vec<UiExtensionCatalogEntry>,
    ) -> UiExtensionCatalogResponse {
        UiExtensionCatalogResponse {
            registry_generation: generation,
            entries,
            warnings: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    #[test]
    fn a_panel_keeps_its_identity_while_its_module_is_away() {
        let mut modules = ModuleCatalog::default();
        assert!(modules.adopt(catalog(
            1,
            vec![
                workspace_panel("module.a", "A"),
                workspace_panel("module.b", "B")
            ]
        )));
        let b = modules.panels[1].panel;
        assert_eq!(modules.panels[0].panel, MODULE_PANEL_BASE);
        assert_ne!(b, MODULE_PANEL_BASE);

        assert!(modules.adopt(catalog(2, vec![workspace_panel("module.a", "A")])));
        assert_eq!(modules.panels.len(), 2);
        assert!(modules.panels[1].entry.is_none());

        assert!(modules.adopt(catalog(
            3,
            vec![
                workspace_panel("module.a", "A"),
                workspace_panel("module.b", "B again")
            ]
        )));
        assert_eq!(modules.panels[1].panel, b);
        assert_eq!(modules.panels[1].title, "B again");
        assert!(!modules.adopt(catalog(
            3,
            vec![
                workspace_panel("module.a", "A"),
                workspace_panel("module.b", "B again")
            ]
        )));
    }

    #[test]
    fn commands_and_conversation_panels_are_told_apart() {
        let mut modules = ModuleCatalog::default();
        modules.adopt(catalog(
            1,
            vec![
                entry(
                    "module.a",
                    "timeline",
                    CONVERSATION_PANELS,
                    PANEL_SCHEMA,
                    &SessionPanelDefinition {
                        label: "Timeline".into(),
                        service_id: "service.example".into(),
                    },
                ),
                entry(
                    "module.a",
                    "refresh",
                    APP_COMMANDS,
                    APP_COMMAND_SCHEMA,
                    &AppCommandDefinition {
                        title: "Refresh timeline".into(),
                        keywords: String::new(),
                        suggested_shortcut: Some("Mod+Shift+L".into()),
                        service_id: "service.example".into(),
                    },
                ),
            ],
        ));
        assert_eq!(modules.panels.len(), 1);
        assert!(modules.panels[0].follows_chat);
        assert_eq!(modules.commands.len(), 1);
        assert_eq!(modules.commands[0].id, "module/module.a/refresh");
    }
}
