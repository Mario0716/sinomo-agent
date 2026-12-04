//! UI-owned tab identities. Each retained surface captures its own state, so a late
//! worker result or widget callback can never be redirected by tab selection.
use super::*;
use crate::ui::files::FilesSourceKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkspaceTabId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceTabKind {
    Chat,
    Files,
    Document,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceSelection {
    Pinned(Tab),
    Open(WorkspaceTabId),
}

pub(crate) enum WorkspaceContent {
    /// A chat. Its state is in [`AppState::chats`].
    Chat,
    Files(Box<RefCell<FilesState>>),
}

/// The state a new tab starts with.
pub(crate) enum NewTabContent {
    Chat(Box<ChatState>),
    Files(Box<FilesState>),
}

pub(crate) struct WorkspaceTab {
    pub id: WorkspaceTabId,
    pub kind: WorkspaceTabKind,
    pub content: WorkspaceContent,
    pub signals: AppSignals,
}

impl WorkspaceTab {
    pub fn files(&self) -> Option<&RefCell<FilesState>> {
        match &self.content {
            WorkspaceContent::Files(files) => Some(files),
            _ => None,
        }
    }

    pub fn title(&self, state: &AppState) -> String {
        match &self.content {
            WorkspaceContent::Chat => state
                .chats
                .iter()
                .find(|slot| slot.id == self.id)
                .map(|slot| slot.state.tab_title())
                .unwrap_or_default(),
            WorkspaceContent::Files(files) => files.borrow().tab_title(),
        }
    }
}

impl Shared {
    /// Every chat, each as a handle scoped to its tab.
    pub(crate) fn chat_scopes(&self) -> Vec<Self> {
        self.workspace_scopes()
            .into_iter()
            .filter(|scope| scope.workspace_kind() == Some(WorkspaceTabKind::Chat))
            .collect()
    }

    /// Open the chat that was built while connecting as the first chat tab. It goes to the
    /// Chat destination's layout rather than a layout of its own.
    pub(crate) fn open_initial_chat(&self) {
        let chat = self
            .state
            .borrow_mut()
            .ready
            .as_mut()
            .and_then(|ready| ready.initial_chat.take());
        let Some(chat) = chat else {
            return;
        };
        let selection = {
            let state = self.state.borrow();
            (state.active_tab, state.active_workspace_tab)
        };
        self.insert_workspace_tab(
            WorkspaceTabKind::Chat,
            NewTabContent::Chat(Box::new(chat)),
            false,
        );
        if selection.0 != Tab::Sinomo || selection.1.is_some() {
            // The app starts on another surface: the chat opens behind it.
            let mut state = self.state.borrow_mut();
            state.active_tab = selection.0;
            state.active_workspace_tab = selection.1;
            drop(state);
            self.signals.active_tab.set(selection.0);
            self.publish_workspace_signals();
        }
    }

    /// The chat tab that is showing a conversation, if one is.
    pub(crate) fn chat_tab_showing(&self, session_id: &str) -> Option<WorkspaceTabId> {
        if session_id.is_empty() {
            return None;
        }
        self.state
            .borrow()
            .chats
            .iter()
            .find(|slot| slot.state.session_id == session_id)
            .map(|slot| slot.id)
    }

    /// Go to the current chat: select its tab, opening the layout that holds it.
    pub(crate) fn show_current_chat(&self) -> bool {
        let id = self.state.borrow().current_chat_id();
        match id {
            Some(id) => self.select_workspace_tab(id),
            None => self.set_active_tab(Tab::Sinomo),
        }
    }

    /// Open a conversation in a new chat tab beside the chats of the layout on screen.
    pub(crate) fn open_conversation_in_new_tab(&self, session_id: &str) -> Option<WorkspaceTabId> {
        if self.borrow().updates.view.busy {
            return None;
        }
        let docked = self.state.borrow().dock.is_some();
        let id = self.new_unplaced_chat_tab()?;
        self.workspace_scope(id)?
            .chat_mut()
            .open_usage_chat(session_id);
        if docked {
            // The workspace adds the tab's panel where surfaces go in the layout on screen.
            self.state.borrow_mut().pending_panel_drop =
                Some(crate::ui::dock::panel_id(WorkspaceSelection::Open(id)));
            let settle = &self.signals.panel_drag_ended;
            settle.set(settle.get().wrapping_add(1));
        } else {
            // One surface shows at a time: the tab needs a layout of its own to be reached.
            self.create_layout_for(id, WorkspaceTabKind::Chat);
            self.focus_workspace_tab(id);
        }
        Some(id)
    }

    /// Open a new chat tab that belongs to no layout yet.
    pub(crate) fn new_unplaced_chat_tab(&self) -> Option<WorkspaceTabId> {
        let (backend, waker) = {
            let state = self.state.borrow();
            (state.ready.as_ref()?.backend.clone(), state.waker.clone())
        };
        let mut chat = ChatState::new_tab(&backend, waker.clone(), None);
        chat.start_provider_list_load(backend.config.clone(), waker.clone());
        chat.start_agent_list_load(waker.clone());
        chat.start_session_list_load(waker);
        Some(self.insert_workspace_tab(
            WorkspaceTabKind::Chat,
            NewTabContent::Chat(Box::new(chat)),
            false,
        ))
    }

    pub(crate) fn workspace_snapshots(&self) -> Vec<crate::restoration::OpenTabSnapshot> {
        use crate::restoration::OpenTabSnapshot;
        self.workspace_scopes()
            .iter()
            .map(|scope| match scope.workspace_kind() {
                Some(WorkspaceTabKind::Chat) => {
                    OpenTabSnapshot::Chat(Box::new(scope.chat().workspace_snapshot()))
                }
                kind => OpenTabSnapshot::Files {
                    viewer: kind == Some(WorkspaceTabKind::Document),
                    state: scope.files().workspace_snapshot(),
                },
            })
            .collect()
    }

    pub(crate) fn restore_workspace_tabs(&self, snapshot: crate::restoration::WorkspaceSnapshot) {
        use crate::restoration::OpenTabSnapshot;
        let (backend, waker) = {
            let state = self.state.borrow();
            let Some(ready) = &state.ready else {
                return;
            };
            (ready.backend.clone(), state.waker.clone())
        };
        if let Some(files) = snapshot.files {
            self.files_mut().restore_workspace(files, waker.clone());
        }
        let mut ids = Vec::new();
        for tab in snapshot.tabs {
            let (kind, content) = match tab {
                OpenTabSnapshot::Chat(chat) => (
                    WorkspaceTabKind::Chat,
                    NewTabContent::Chat(Box::new(ChatState::new_tab(
                        &backend,
                        waker.clone(),
                        Some(*chat),
                    ))),
                ),
                OpenTabSnapshot::Files { viewer, state } => {
                    let mut files = FilesState::new_tab(&backend, &self.root_scope().files());
                    files.restore_workspace(state, waker.clone());
                    (
                        if viewer {
                            WorkspaceTabKind::Document
                        } else {
                            WorkspaceTabKind::Files
                        },
                        NewTabContent::Files(Box::new(files)),
                    )
                }
            };
            ids.push(self.insert_workspace_tab(kind, content, true));
        }
        if let Some(mut saved) = snapshot.layouts {
            self.restore_module_panels(std::mem::take(&mut saved.module_panels));
            self.restore_layouts(saved, &ids);
        }
        let current_chat = snapshot
            .current_open_chat
            .and_then(|index| ids.get(index))
            .copied()
            .filter(|id| {
                self.workspace_scope(*id)
                    .is_some_and(|scope| scope.workspace_kind() == Some(WorkspaceTabKind::Chat))
            });
        if current_chat.is_some() {
            self.state.borrow_mut().last_chat_tab = current_chat;
        }
        if let Some(id) = snapshot.active_open_tab.and_then(|index| ids.get(index)) {
            self.select_workspace_tab(*id);
        } else {
            self.set_active_tab(snapshot.active_tab);
        }
    }

    pub(crate) fn root_scope(&self) -> Self {
        Self {
            state: self.state.clone(),
            signals: self.signals.clone(),
            scope: None,
        }
    }

    pub(crate) fn workspace_scope(&self, id: WorkspaceTabId) -> Option<Self> {
        let scope = self
            .state
            .borrow()
            .workspace_tabs
            .iter()
            .find(|tab| tab.id == id)?
            .clone();
        Some(Self {
            state: self.state.clone(),
            signals: self.signals.clone(),
            scope: Some(scope),
        })
    }

    pub(crate) fn workspace_scopes(&self) -> Vec<Self> {
        self.state
            .borrow()
            .workspace_tabs
            .iter()
            .map(|scope| Self {
                state: self.state.clone(),
                signals: self.signals.clone(),
                scope: Some(scope.clone()),
            })
            .collect()
    }

    pub(crate) fn active_scope(&self) -> Self {
        let id = self.state.borrow().active_workspace_tab;
        id.and_then(|id| self.workspace_scope(id))
            .unwrap_or_else(|| self.root_scope())
    }

    pub(crate) fn current_chat_scope(&self) -> Self {
        let id = self.state.borrow().current_chat_id();
        id.and_then(|id| self.workspace_scope(id))
            .unwrap_or_else(|| self.root_scope())
    }

    pub(crate) fn workspace_kind(&self) -> Option<WorkspaceTabKind> {
        self.scope.as_ref().map(|tab| tab.kind)
    }

    pub(crate) fn workspace_id(&self) -> Option<WorkspaceTabId> {
        self.scope.as_ref().map(|tab| tab.id)
    }

    pub(crate) fn is_active_scope(&self) -> bool {
        self.state.borrow().active_workspace_tab == self.workspace_id()
    }

    pub(crate) fn publish_workspace_signals(&self) {
        let (selection, tabs) = {
            let state = self.state.borrow();
            (
                state
                    .active_workspace_tab
                    .map(WorkspaceSelection::Open)
                    .unwrap_or(WorkspaceSelection::Pinned(state.active_tab)),
                state.workspace_tabs.iter().map(|tab| tab.id).collect(),
            )
        };
        self.signals.workspace_tabs.set(tabs);
        self.signals.workspace_selection.set(selection);
        let titles = {
            let state = self.state.borrow();
            state
                .workspace_tabs
                .iter()
                .map(|tab| tab.title(&state))
                .collect()
        };
        self.signals.workspace_titles.set(titles);
        let layout = {
            let state = self.state.borrow();
            (state.layouts.active, state.layouts.revision)
        };
        self.signals.layout_tabs.set(self.layout_tabs());
        self.signals.active_layout.set(layout);
    }

    pub(crate) fn sync_media_visibility(&self) {
        if self.is_ready()
            && self.settings().invitation_qr_active()
            && !self.tab_visible(Tab::Settings)
        {
            self.settings_mut().cancel_invitation_qr();
        }
        for shared in self.chat_scopes() {
            let Some(id) = shared.workspace_id() else {
                continue;
            };
            let visible = self.surface_visible(WorkspaceSelection::Open(id));
            shared.chat_mut().sync_media_setup_visibility(visible);
        }
    }

    pub fn select_workspace_tab(&self, id: WorkspaceTabId) -> bool {
        if self.workspace_scope(id).is_none() {
            return false;
        }
        // Going to an open tab opens the layout that holds it.
        self.open_layout_of(id);
        self.focus_workspace_tab(id)
    }

    /// Select an open tab's surface in the active layout.
    pub(crate) fn focus_workspace_tab(&self, id: WorkspaceTabId) -> bool {
        let Some(scope) = self.workspace_scope(id) else {
            return false;
        };
        {
            let mut state = self.state.borrow_mut();
            state.active_workspace_tab = Some(id);
            state.active_tab = if scope.workspace_kind() == Some(WorkspaceTabKind::Chat) {
                Tab::Sinomo
            } else {
                Tab::Files
            };
            if scope.workspace_kind() == Some(WorkspaceTabKind::Chat) {
                state.last_chat_tab = Some(id);
            }
        }
        if scope.workspace_kind() == Some(WorkspaceTabKind::Chat) {
            // It is the current chat now: views that follow the current chat catch up.
            scope.publish_chat_signals();
        }
        self.remember_layout_selection();
        self.sync_media_visibility();
        self.publish_shell_signals();
        true
    }

    pub fn new_workspace_tab(&self, kind: WorkspaceTabKind) -> Option<WorkspaceTabId> {
        if kind == WorkspaceTabKind::Document || self.borrow().updates.view.busy {
            return None;
        }
        let (backend, waker) = {
            let state = self.state.borrow();
            (state.ready.as_ref()?.backend.clone(), state.waker.clone())
        };
        let content = match kind {
            WorkspaceTabKind::Chat => {
                let mut chat = ChatState::new_tab(&backend, waker.clone(), None);
                chat.start_provider_list_load(backend.config.clone(), waker.clone());
                chat.start_agent_list_load(waker.clone());
                chat.start_session_list_load(waker);
                NewTabContent::Chat(Box::new(chat))
            }
            _ => NewTabContent::Files(Box::new(FilesState::new_tab(
                &backend,
                &self.root_scope().files(),
            ))),
        };
        Some(self.insert_workspace_tab(kind, content, true))
    }

    /// Add a tab and select it. With `own_layout` it opens in a new layout of its own;
    /// otherwise the caller places it in a layout.
    pub(crate) fn insert_workspace_tab(
        &self,
        kind: WorkspaceTabKind,
        content: NewTabContent,
        own_layout: bool,
    ) -> WorkspaceTabId {
        let mut signals = (*self.signals).clone();
        let state = self.state.borrow();
        // Only the owned surface is scoped. Cross-surface actions still publish to
        // the pinned destination rather than an unused per-tab signal.
        match kind {
            WorkspaceTabKind::Chat => {
                signals.chat_structure = Signal::named(
                    "tab chat structure",
                    ChatStructureKey::new(state.theme_mode, state.text_scale, None),
                );
            }
            _ => {
                signals.files_structure = Signal::named(
                    "tab files structure",
                    FilesStructureKey::new(state.theme_mode, state.text_scale, None),
                );
                signals.files_thumbnail_revision = Signal::named("tab thumbnails", 0);
            }
        }
        drop(state);
        let id = {
            let mut state = self.state.borrow_mut();
            let id = WorkspaceTabId(state.next_workspace_tab_id);
            state.next_workspace_tab_id += 1;
            let content = match content {
                NewTabContent::Chat(chat) => {
                    state.chats.push(ChatSlot { id, state: *chat });
                    WorkspaceContent::Chat
                }
                NewTabContent::Files(files) => {
                    WorkspaceContent::Files(Box::new(RefCell::new(*files)))
                }
            };
            state.workspace_tabs.push(Rc::new(WorkspaceTab {
                id,
                kind,
                content,
                signals,
            }));
            id
        };
        let scope = self.workspace_scope(id).expect("inserted tab");
        match kind {
            WorkspaceTabKind::Chat => scope.publish_chat_signals(),
            _ => scope.publish_files_signals(),
        }
        if own_layout {
            self.create_layout_for(id, kind);
        }
        self.focus_workspace_tab(id);
        id
    }

    pub(crate) fn open_files_tab(
        &self,
        source: FilesSourceKind,
        path: String,
    ) -> Option<WorkspaceTabId> {
        let id = self.new_workspace_tab(WorkspaceTabKind::Files)?;
        let scope = self.workspace_scope(id)?;
        let waker = self.borrow().waker.clone();
        scope.files_mut().open_location(source, path, waker);
        Some(id)
    }

    pub(crate) fn open_generated_report(&self, source: FilesSourceKind, base: String, html: String) {
        let Some(backend) = self.borrow().ready.as_ref().map(|r| r.backend.clone()) else {
            return;
        };
        let mut files = FilesState::new_tab(&backend, &self.root_scope().files());
        files.generated_report(source, base, html);
        self.insert_workspace_tab(WorkspaceTabKind::Document, NewTabContent::Files(Box::new(files)), true);
    }

    pub(crate) fn open_document_tab(
        &self,
        source: FilesSourceKind,
        path: String,
        title: String,
    ) -> Option<WorkspaceTabId> {
        // Reopening an already edited document focuses its buffer instead of making
        // another editor which could overwrite it with an older snapshot.
        let existing = self.workspace_scopes().into_iter().find(|scope| {
            scope.workspace_kind() == Some(WorkspaceTabKind::Document)
                && scope.files().document_matches(source, &path)
        });
        if let Some(scope) = existing {
            let id = scope.workspace_id()?;
            self.select_workspace_tab(id);
            return Some(id);
        }
        let (backend, waker) = {
            let state = self.state.borrow();
            (state.ready.as_ref()?.backend.clone(), state.waker.clone())
        };
        let mut files = FilesState::new_tab(&backend, &self.root_scope().files());
        files.begin_document_load(source, path, title, waker);
        Some(self.insert_workspace_tab(
            WorkspaceTabKind::Document,
            NewTabContent::Files(Box::new(files)),
            true,
        ))
    }

    pub fn close_workspace_tab(&self, id: WorkspaceTabId) -> bool {
        if self.borrow().updates.view.busy {
            return false;
        }
        let Some(scope) = self.workspace_scope(id) else {
            return false;
        };
        // The Chat destination's layout keeps a chat, as other destinations keep their
        // surface.
        if self.is_chat_layouts_only_chat(id) {
            return false;
        }
        if scope.workspace_kind() == Some(WorkspaceTabKind::Document) {
            scope.files_mut().request_close_document();
            if scope.files().has_document() {
                self.select_workspace_tab(id);
                return false;
            }
            if self.workspace_scope(id).is_none() {
                return true;
            }
        }
        self.remove_workspace_tab(id)
    }

    pub(crate) fn remove_workspace_tab(&self, id: WorkspaceTabId) -> bool {
        let Some(scope) = self.workspace_scope(id) else {
            return false;
        };
        if scope.workspace_kind() == Some(WorkspaceTabKind::Chat) {
            scope.chat_mut().close_media_call();
        }
        let was_selected = {
            let mut state = self.state.borrow_mut();
            let Some(index) = state.workspace_tabs.iter().position(|tab| tab.id == id) else {
                return false;
            };
            let removed = state.workspace_tabs.remove(index);
            state.chats.retain(|slot| slot.id != id);
            if state.last_chat_tab == Some(id) {
                state.last_chat_tab = None;
            }
            let was_selected = state.active_workspace_tab == Some(id);
            if was_selected {
                // Where the selection goes if nothing else in the layout takes it.
                state.active_tab = if removed.kind == WorkspaceTabKind::Chat {
                    Tab::Sinomo
                } else {
                    Tab::Files
                };
            }
            was_selected
        };
        // A layout left with no panel closes, and a neighboring layout takes its place.
        let layout_open = self.forget_layout_tab(id);
        if was_selected && layout_open {
            // The layout still has panels: select one of its remaining surfaces.
            let next = self
                .layout_arrangement(self.active_layout())
                .map(|arrangement| crate::ui::dock::surfaces_in(&arrangement))
                .and_then(|surfaces| surfaces.first().copied());
            self.state.borrow_mut().active_workspace_tab = None;
            match next {
                Some(WorkspaceSelection::Open(next)) => {
                    self.focus_workspace_tab(next);
                }
                Some(WorkspaceSelection::Pinned(tab)) => {
                    self.state.borrow_mut().active_tab = tab;
                }
                None => {}
            }
        }
        // A chat is always open: the last one closing leaves a fresh one in the Chat layout.
        if self.state.borrow().chats.is_empty() {
            self.ensure_chat_layout();
        }
        self.sync_media_visibility();
        self.publish_shell_signals();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_tabs_keep_drafts_and_worker_identities_separate() {
        let shared = Shared::new(AppState::ready(Backend::local_fallback()));
        // The chat opened at launch is a tab like any other.
        let home = shared.current_chat_scope();
        assert_eq!(home.workspace_kind(), Some(WorkspaceTabKind::Chat));
        home.chat_mut().input = "home draft".into();
        let a = shared.new_workspace_tab(WorkspaceTabKind::Chat).unwrap();
        let first = shared.workspace_scope(a).unwrap();
        first.chat_mut().input = "first draft".into();
        let b = shared.new_workspace_tab(WorkspaceTabKind::Chat).unwrap();
        let second = shared.workspace_scope(b).unwrap();
        second.chat_mut().input = "second draft".into();
        assert_ne!(
            first.chat().handle.connection_snapshot().execution_id,
            second.chat().handle.connection_snapshot().execution_id
        );
        shared.select_workspace_tab(a);
        // A retained background callback is scoped even after selection changes.
        second.chat_mut().input.push_str(" updated");
        assert_eq!(first.chat().input, "first draft");
        assert_eq!(second.chat().input, "second draft updated");
        assert_eq!(home.chat().input, "home draft");
        // A handle with no chat of its own reaches the current chat.
        assert_eq!(shared.chat().input, "first draft");
        assert!(shared.close_workspace_tab(b));
        assert_eq!(shared.borrow().active_workspace_tab, Some(a));
        assert!(shared.close_workspace_tab(a));
        // The Chat destination's own chat is what remains, and it stays.
        assert_eq!(shared.borrow().active_workspace_tab, home.workspace_id());
        assert_eq!(shared.active_tab(), Tab::Sinomo);
        assert!(!shared.close_workspace_tab(home.workspace_id().unwrap()));
        assert_eq!(shared.chat_scopes().len(), 1);
    }

    fn snapshot_of(shared: &Shared, chat: Option<crate::ui::chat::ChatWorkspaceSnapshot>)
    -> crate::restoration::WorkspaceSnapshot {
        crate::restoration::WorkspaceSnapshot {
            schema_version: 1,
            active_tab: Tab::Sinomo,
            chat,
            files: None,
            tabs: shared.workspace_snapshots(),
            active_open_tab: Some(1),
            current_open_chat: Some(1),
            window: Default::default(),
            settings_section: None,
            cluster_subview: None,
            layouts: None,
        }
    }

    #[test]
    fn workspace_tabs_restore_all_drafts_and_selected_tab() {
        let shared = Shared::new(AppState::ready(Backend::local_fallback()));
        shared.chat_mut().input = "restored home".into();
        let a = shared.new_workspace_tab(WorkspaceTabKind::Chat).unwrap();
        shared.workspace_scope(a).unwrap().chat_mut().input = "restored first".into();
        let b = shared.new_workspace_tab(WorkspaceTabKind::Chat).unwrap();
        shared.workspace_scope(b).unwrap().chat_mut().input = "restored second".into();
        let snapshot = snapshot_of(&shared, None);
        assert_eq!(snapshot.tabs.len(), 3);
        let bytes = serde_json::to_vec(&snapshot).unwrap();
        // This state is ready before anything is restored, so it opens a chat of its own
        // first; a launch restores the saved tabs before it looks for one.
        let restored = Shared::new(AppState::ready(Backend::local_fallback()));
        restored.restore_workspace_tabs(serde_json::from_slice(&bytes).unwrap());
        let drafts: Vec<String> = restored
            .workspace_scopes()
            .iter()
            .skip(1)
            .map(|scope| scope.chat().input.clone())
            .collect();
        assert_eq!(drafts, ["restored home", "restored first", "restored second"]);
        assert_eq!(restored.active_scope().chat().input, "restored first");
        assert_eq!(restored.chat().input, "restored first");
    }

    #[test]
    fn a_workspace_saved_with_a_separate_chat_restores_it_as_the_first_chat_tab() {
        let shared = Shared::new(AppState::ready(Backend::local_fallback()));
        shared.chat_mut().input = "the separate chat".into();
        let a = shared.new_workspace_tab(WorkspaceTabKind::Chat).unwrap();
        shared.workspace_scope(a).unwrap().chat_mut().input = "a tab".into();
        // The saved shape: one chat on its own, and the rest as tabs.
        let mut snapshot = snapshot_of(&shared, None);
        let crate::restoration::OpenTabSnapshot::Chat(separate) = snapshot.tabs.remove(0) else {
            panic!("the first tab is the chat opened at launch");
        };
        snapshot.chat = Some(*separate);
        snapshot.active_open_tab = None;
        snapshot.current_open_chat = None;
        let bytes = serde_json::to_vec(&snapshot).unwrap();

        // The connect thread builds the first chat from the saved separate chat.
        let parsed: crate::restoration::WorkspaceSnapshot = serde_json::from_slice(&bytes).unwrap();
        let backend = Backend::local_fallback();
        let mut state = AppState::ready(backend.clone());
        state.ready.as_mut().unwrap().initial_chat = Some(ChatState::new_with_restoration(
            &backend,
            None,
            Ok(Some(parsed.clone())),
        ));
        let restored = Shared::new(state);
        restored.restore_workspace_tabs(parsed);
        restored.ensure_chat_layout();
        let drafts: Vec<String> = restored
            .workspace_scopes()
            .iter()
            .map(|scope| scope.chat().input.clone())
            .collect();
        assert_eq!(drafts, ["the separate chat", "a tab"]);
        // It is the Chat destination's chat.
        assert_eq!(
            restored.chat_layout_chat(),
            restored.workspace_scopes()[0].workspace_id()
        );
        assert_eq!(restored.chat().input, "the separate chat");
    }

    #[test]
    fn workspace_tabs_cross_surface_actions_reach_the_current_chat() {
        let shared = Shared::new(AppState::ready(Backend::local_fallback()));
        let home = shared.current_chat_scope();
        let chat_id = shared.new_workspace_tab(WorkspaceTabKind::Chat).unwrap();
        let chat = shared.workspace_scope(chat_id).unwrap();
        let files_before = shared.signals().files_structure.get();
        chat.files_mut().path = "/linked-workspace".into();
        assert_ne!(files_before, shared.signals().files_structure.get());
        assert_eq!(
            chat.signals().files_structure.get(),
            shared.signals().files_structure.get()
        );
        let files_id = shared.new_workspace_tab(WorkspaceTabKind::Files).unwrap();
        let files = shared.workspace_scope(files_id).unwrap();
        assert_eq!(files.current_chat_scope().workspace_id(), Some(chat_id));
        // A surface with no chat of its own writes to the chat selected last.
        files.chat_mut().input = "sent from files".into();
        assert_eq!(chat.chat().input, "sent from files");
        assert!(home.chat().input.is_empty());
    }

    #[test]
    fn workspace_tabs_stay_fixed_during_restart_checkpoint() {
        let shared = Shared::new(AppState::ready(Backend::local_fallback()));
        let id = shared.new_workspace_tab(WorkspaceTabKind::Chat).unwrap();
        shared.borrow_mut().updates.view.busy = true;
        assert!(shared.new_workspace_tab(WorkspaceTabKind::Files).is_none());
        assert!(!shared.close_workspace_tab(id));
        assert_eq!(shared.workspace_scopes().len(), 2);
        shared.borrow_mut().updates.view.busy = false;
        assert!(shared.close_workspace_tab(id));
    }

    #[test]
    fn a_conversation_opens_once_and_in_a_tab_of_its_own_on_request() {
        let shared = Shared::new(AppState::ready(Backend::local_fallback()));
        let home = shared.current_chat_scope();
        home.chat_mut().session_id = "conversation-a".into();
        assert_eq!(shared.chat_tab_showing("conversation-a"), home.workspace_id());
        assert_eq!(shared.chat_tab_showing("conversation-b"), None);
        // A chat that has no conversation yet matches nothing.
        assert_eq!(shared.chat_tab_showing(""), None);

        // Without the docked workspace the new tab takes a layout of its own.
        let opened = shared
            .open_conversation_in_new_tab("conversation-b")
            .expect("a chat tab opens");
        assert_ne!(Some(opened), home.workspace_id());
        assert_eq!(shared.borrow().active_workspace_tab, Some(opened));
        assert_eq!(shared.layout_tabs().len(), 1);
        assert_eq!(home.chat().session_id, "conversation-a");
    }
}
