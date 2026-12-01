use crate::{
    state::{Shared, Tab},
    ui::chat::ChatWorkspaceSnapshot,
};
use sinomo_runtime::{
    core::storage::durable_file::{
        DurableAtomicFileOptions, ensure_private_directory, write_file_atomic,
    },
    local::SinomoDataDir,
};

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct WorkspaceSnapshot {
    pub schema_version: u32,
    pub active_tab: Tab,
    /// The chat a workspace saved before chats were tabs kept apart from its tabs. It is
    /// restored as the first chat tab.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat: Option<ChatWorkspaceSnapshot>,
    #[serde(default)]
    pub files: Option<crate::ui::files::FilesWorkspaceSnapshot>,
    #[serde(default)]
    pub tabs: Vec<OpenTabSnapshot>,
    #[serde(default)]
    pub active_open_tab: Option<usize>,
    #[serde(default)]
    pub current_open_chat: Option<usize>,
    #[serde(default)]
    pub window: WindowPlacement,
    /// The Settings page that was open.
    #[serde(default)]
    pub settings_section: Option<crate::ui::settings::SettingsSection>,
    /// The Cluster section that was open.
    #[serde(default)]
    pub cluster_subview: Option<crate::ui::cluster::ClusterSubview>,
    /// Every layout's arrangement, with open tabs named by their position in `tabs`.
    #[serde(default)]
    pub layouts: Option<SavedLayouts>,
}

/// The layouts as they are saved.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct SavedLayouts {
    /// The active custom layout, by position in `custom`. `None` means a built-in layout,
    /// which `active_tab` names.
    #[serde(default)]
    pub active_custom: Option<usize>,
    /// Built-in layouts that differ from their defaults.
    #[serde(default)]
    pub builtin: Vec<(Tab, sui::DockWorkspaceSnapshot)>,
    /// Custom layouts in title-bar order.
    #[serde(default)]
    pub custom: Vec<sui::DockWorkspaceSnapshot>,
    /// The names given to custom layouts, in the order of `custom`.
    #[serde(default)]
    pub custom_names: Vec<Option<String>>,
    /// The module panels the layouts place, with the identities they are saved under.
    #[serde(default)]
    pub module_panels: Vec<crate::state::ModulePanel>,
}

#[derive(Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct WindowPlacement {
    pub size: Option<[f32; 2]>,
    pub position: Option<[f32; 2]>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) enum OpenTabSnapshot {
    Chat(Box<ChatWorkspaceSnapshot>),
    Files {
        viewer: bool,
        state: crate::ui::files::FilesWorkspaceSnapshot,
    },
}

pub(crate) fn load(data_dir: &SinomoDataDir) -> Result<Option<WorkspaceSnapshot>, String> {
    let path = data_dir.shared_configs_dir().join("app/workspace.json");
    match std::fs::metadata(&path) {
        Ok(metadata) if metadata.len() > 128 * 1024 * 1024 => {
            return Err("workspace restoration file is too large".into());
        }
        _ => {}
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let snapshot: WorkspaceSnapshot = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if snapshot.schema_version != 1 {
        return Err("unsupported workspace restoration version".into());
    }
    Ok(Some(snapshot))
}

/// Capture and durably write the workspace in one step. Only for paths where
/// the UI is already gone; interactive callers use [`capture`] on the UI thread
/// and run [`write`] on a worker.
pub(crate) fn save(shared: &Shared) -> Result<(), String> {
    let (data_dir, snapshot) = capture(shared)?;
    write(&data_dir, &snapshot)
}

/// Clone the restorable workspace state. Cheap relative to [`write`], which
/// serializes every transcript and fsyncs the result.
pub(crate) fn capture(shared: &Shared) -> Result<(SinomoDataDir, WorkspaceSnapshot), String> {
    let app = shared.borrow();
    let ready = app.ready.as_ref().ok_or("app is not connected")?;
    let snapshot = WorkspaceSnapshot {
        schema_version: 1,
        active_tab: app.active_tab,
        chat: None,
        files: Some(ready.files.workspace_snapshot()),
        tabs: shared.workspace_snapshots(),
        active_open_tab: app
            .workspace_tabs
            .iter()
            .position(|tab| Some(tab.id) == app.active_workspace_tab),
        current_open_chat: app
            .workspace_tabs
            .iter()
            .position(|tab| Some(tab.id) == app.last_chat_tab),
        window: app.window_placement,
        settings_section: ready.settings.selected,
        cluster_subview: Some(ready.cluster.subview),
        layouts: Some({
            let tabs: Vec<_> = app.workspace_tabs.iter().map(|tab| tab.id).collect();
            let saved = |layout| crate::ui::dock::layout_to_saved(layout, &tabs);
            SavedLayouts {
                active_custom: match app.layouts.active {
                    crate::state::LayoutId::Custom(id) => {
                        app.layouts.custom.iter().position(|layout| layout.id == id)
                    }
                    crate::state::LayoutId::Builtin(_) => None,
                },
                builtin: Tab::ALL
                    .into_iter()
                    .filter_map(|tab| {
                        app.layouts.builtin[tab.index()]
                            .as_ref()
                            .map(|layout| (tab, saved(layout)))
                    })
                    .collect(),
                custom: app
                    .layouts
                    .custom
                    .iter()
                    .map(|layout| saved(&layout.arrangement))
                    .collect(),
                custom_names: app
                    .layouts
                    .custom
                    .iter()
                    .map(|layout| layout.name.clone())
                    .collect(),
                module_panels: shared.module_panels_to_save(),
            }
        }),
    };
    Ok(((*app.data_dir).clone(), snapshot))
}

pub(crate) fn write(data_dir: &SinomoDataDir, snapshot: &WorkspaceSnapshot) -> Result<(), String> {
    let bytes = serde_json::to_vec(snapshot).map_err(|e| e.to_string())?;
    if bytes.len() > 128 * 1024 * 1024 {
        return Err("workspace snapshot exceeds the restoration limit".into());
    }
    std::fs::create_dir_all(data_dir.shared_configs_dir()).map_err(|e| e.to_string())?;
    ensure_private_directory(&data_dir.shared_configs_dir().join("app"))
        .map_err(|e| e.to_string())?;
    let path = data_dir
        .root()
        .join(sinomo_client::api::app::update::APP_WORKSPACE_SNAPSHOT_PATH);
    write_file_atomic(
        &path,
        &bytes,
        DurableAtomicFileOptions::new("workspace", "restore").sync_all(),
    )
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Backend;
    use crate::state::{AppState, ReadyState};
    use crate::ui::cluster::ClusterSubview;
    use crate::ui::settings::SettingsSection;

    #[test]
    fn the_open_settings_page_and_cluster_section_are_restored() {
        let shared = Shared::new(AppState::ready(Backend::local_fallback()));
        shared.settings_mut().open(SettingsSection::Providers);
        shared.cluster_mut().subview = ClusterSubview::Topology;
        save(&shared).expect("save the workspace");

        let backend = shared.borrow().ready.as_ref().unwrap().backend.clone();
        let restored = ReadyState::build(backend);

        assert_eq!(restored.settings.selected, Some(SettingsSection::Providers));
        assert_eq!(restored.cluster.subview, ClusterSubview::Topology);
    }

    #[test]
    fn a_snapshot_without_section_fields_still_loads() {
        let shared = Shared::new(AppState::ready(Backend::local_fallback()));
        let (_, snapshot) = capture(&shared).expect("capture the workspace");
        let mut value = serde_json::to_value(&snapshot).expect("serialize");
        let fields = value.as_object_mut().expect("snapshot object");
        assert!(fields.remove("settings_section").is_some());
        assert!(fields.remove("cluster_subview").is_some());
        assert!(fields.remove("layouts").is_some());

        let older: WorkspaceSnapshot = serde_json::from_value(value).expect("deserialize");

        assert_eq!(older.settings_section, None);
        assert_eq!(older.cluster_subview, None);
    }
}
