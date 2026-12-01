//! Layouts: named arrangements of panels.
//!
//! Each of the five destinations has a built-in layout, opened from its title-bar button, and
//! every other layout is a custom one with a tab in the title bar. A layout owns an arrangement
//! of panels. Opening a chat, a file browser, or a document creates a custom layout around it,
//! so a layout that holds one panel behaves like a tab for that panel. A custom layout can
//! also start empty and be filled from the panel drawer or by dragging panels into it. It
//! closes when its last surface leaves it, or its last panel if it never held a surface; see
//! [`dock::emptied_by`].
//!
//! Exactly one layout is active, and the docked workspace shows its arrangement. While a layout
//! is active the workspace is the source of truth for its arrangement and reports each change
//! back here, so a layout is found as it was left.

use super::*;
use crate::ui::dock;
use sui::DockWorkspaceSnapshot;

/// Which layout: a destination's built-in one, or a custom one by identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LayoutId {
    Builtin(Tab),
    Custom(u64),
}

/// A layout the user created, with a tab in the title bar.
pub(crate) struct CustomLayout {
    pub id: u64,
    /// The name its tab shows. Without one the tab is named after the layout's surface.
    pub name: Option<String>,
    pub arrangement: DockWorkspaceSnapshot,
    /// The surface that was selected when the layout was last left.
    pub selection: Option<WorkspaceSelection>,
}

/// Every layout and which one is active.
pub(crate) struct LayoutSet {
    pub active: LayoutId,
    /// A built-in layout's arrangement once it differs from its default.
    pub builtin: [Option<DockWorkspaceSnapshot>; 5],
    pub custom: Vec<CustomLayout>,
    next_id: u64,
    /// Bumped when the active layout's arrangement is replaced from outside the workspace.
    pub revision: u64,
}

impl LayoutSet {
    /// Every layout's arrangement that differs from its default.
    pub(crate) fn arrangements(&self) -> impl Iterator<Item = &DockWorkspaceSnapshot> {
        self.builtin
            .iter()
            .flatten()
            .chain(self.custom.iter().map(|layout| &layout.arrangement))
    }
}

impl Default for LayoutSet {
    fn default() -> Self {
        Self {
            active: LayoutId::Builtin(Tab::Sinomo),
            builtin: Default::default(),
            custom: Vec::new(),
            next_id: 1,
            revision: 0,
        }
    }
}

impl LayoutSet {
    pub(crate) fn custom(&self, id: u64) -> Option<&CustomLayout> {
        self.custom.iter().find(|layout| layout.id == id)
    }

    fn custom_mut(&mut self, id: u64) -> Option<&mut CustomLayout> {
        self.custom.iter_mut().find(|layout| layout.id == id)
    }

    fn exists(&self, id: LayoutId) -> bool {
        match id {
            LayoutId::Builtin(_) => true,
            LayoutId::Custom(id) => self.custom(id).is_some(),
        }
    }

    /// Add a custom layout and return its identity.
    pub(crate) fn push(&mut self, arrangement: DockWorkspaceSnapshot) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.custom.push(CustomLayout {
            id,
            name: None,
            arrangement,
            selection: None,
        });
        id
    }

    /// The layout that holds an open tab's panel: a custom layout, or a built-in one the
    /// panel was moved into.
    pub(crate) fn layout_of(&self, tab: WorkspaceTabId) -> Option<LayoutId> {
        let surface = WorkspaceSelection::Open(tab);
        let holds =
            |arrangement: &DockWorkspaceSnapshot| dock::surfaces_in(arrangement).contains(&surface);
        self.custom
            .iter()
            .find(|layout| holds(&layout.arrangement))
            .map(|layout| LayoutId::Custom(layout.id))
            .or_else(|| {
                Tab::ALL
                    .into_iter()
                    .find(|tab| self.builtin[tab.index()].as_ref().is_some_and(holds))
                    .map(LayoutId::Builtin)
            })
    }
}

impl Shared {
    pub(crate) fn active_layout(&self) -> LayoutId {
        self.state.borrow().layouts.active
    }

    /// The arrangement a layout was left in. `None` means its default.
    pub(crate) fn layout_arrangement(&self, id: LayoutId) -> Option<DockWorkspaceSnapshot> {
        let state = self.state.borrow();
        match id {
            LayoutId::Builtin(tab) => state.layouts.builtin[tab.index()].clone(),
            LayoutId::Custom(id) => state
                .layouts
                .custom(id)
                .map(|layout| layout.arrangement.clone()),
        }
    }

    /// The custom layouts in title-bar order, each with the title its tab shows: the title of
    /// the surface it was left on, or of its first surface.
    pub(crate) fn layout_tabs(&self) -> Vec<(u64, String)> {
        let state = self.state.borrow();
        state
            .layouts
            .custom
            .iter()
            .map(|layout| {
                if let Some(name) = &layout.name {
                    return (layout.id, name.clone());
                }
                let surfaces = dock::surfaces_in(&layout.arrangement);
                let surface = layout
                    .selection
                    .filter(|selection| surfaces.contains(selection))
                    .or_else(|| {
                        surfaces
                            .iter()
                            .copied()
                            .find(|surface| matches!(surface, WorkspaceSelection::Open(_)))
                    })
                    .or_else(|| surfaces.first().copied());
                let title = match surface {
                    Some(WorkspaceSelection::Open(id)) => state
                        .workspace_tabs
                        .iter()
                        .find(|tab| tab.id == id)
                        .map(|tab| tab.title(&state)),
                    Some(WorkspaceSelection::Pinned(tab)) => Some(tab.title().to_string()),
                    None => dock::tools_in(&layout.arrangement)
                        .first()
                        .map(|tool| tool.title().to_string()),
                };
                (layout.id, title.unwrap_or_else(|| "New layout".to_string()))
            })
            .collect()
    }

    /// The chat tab the Chat destination's layout shows: the one it was left on, or its
    /// first.
    pub(crate) fn chat_layout_chat(&self) -> Option<WorkspaceTabId> {
        let state = self.state.borrow();
        let arrangement = state.layouts.builtin[Tab::Sinomo.index()].as_ref()?;
        let chats: Vec<WorkspaceTabId> = dock::surfaces_in(arrangement)
            .into_iter()
            .filter_map(|surface| match surface {
                WorkspaceSelection::Open(id) if state.chats.iter().any(|slot| slot.id == id) => {
                    Some(id)
                }
                _ => None,
            })
            .collect();
        state
            .last_chat_tab
            .filter(|id| chats.contains(id))
            .or_else(|| chats.first().copied())
    }

    /// Whether `tab` is the only chat in the Chat destination's layout.
    pub(crate) fn is_chat_layouts_only_chat(&self, tab: WorkspaceTabId) -> bool {
        let state = self.state.borrow();
        let Some(arrangement) = state.layouts.builtin[Tab::Sinomo.index()].as_ref() else {
            return false;
        };
        let mut chats = dock::surfaces_in(arrangement)
            .into_iter()
            .filter_map(|surface| match surface {
                WorkspaceSelection::Open(id) if state.chats.iter().any(|slot| slot.id == id) => {
                    Some(id)
                }
                _ => None,
            });
        chats.next() == Some(tab) && chats.next().is_none()
    }

    /// Make sure the Chat destination's layout holds a chat. It takes a chat that is in no
    /// layout, such as the one opened at launch, or opens a new one, and puts it beside the
    /// Conversations panel when the layout has nothing else.
    pub(crate) fn ensure_chat_layout(&self) {
        if !self.is_ready() || self.chat_layout_chat().is_some() {
            return;
        }
        let unplaced = {
            let state = self.state.borrow();
            let placed = |id: WorkspaceTabId| {
                let surface = WorkspaceSelection::Open(id);
                state
                    .layouts
                    .builtin
                    .iter()
                    .flatten()
                    .chain(
                        state
                            .layouts
                            .custom
                            .iter()
                            .map(|layout| &layout.arrangement),
                    )
                    .any(|arrangement| dock::surfaces_in(arrangement).contains(&surface))
            };
            state
                .chats
                .iter()
                .map(|slot| slot.id)
                .find(|id| !placed(*id))
        };
        let selection = {
            let state = self.state.borrow();
            (
                state.active_tab,
                state.active_workspace_tab,
                state.current_chat_id(),
            )
        };
        let Some(chat) = unplaced.or_else(|| self.new_unplaced_chat_tab()) else {
            return;
        };
        {
            let mut state = self.state.borrow_mut();
            let panel = dock::panel_id(WorkspaceSelection::Open(chat));
            let slot = &mut state.layouts.builtin[Tab::Sinomo.index()];
            match slot {
                Some(arrangement) if !dock::is_empty(arrangement) => {
                    dock::add_surface(arrangement, panel);
                }
                _ => {
                    *slot = Some(dock::default_tab_arrangement(chat, WorkspaceTabKind::Chat));
                }
            }
            if state.layouts.active == LayoutId::Builtin(Tab::Sinomo) {
                // The workspace is showing this layout: have it take the new arrangement.
                state.layouts.revision = state.layouts.revision.wrapping_add(1);
                if selection.0 == Tab::Sinomo && selection.1.is_none() {
                    // Chat was selected with no chat to show: this one is it.
                    state.active_workspace_tab = Some(chat);
                    state.last_chat_tab = Some(chat);
                } else {
                    state.active_tab = selection.0;
                    state.active_workspace_tab = selection.1;
                }
            } else {
                // Opening a chat for a layout that is not on screen selects nothing.
                state.active_tab = selection.0;
                state.active_workspace_tab = selection.1;
                if selection.2.is_some() {
                    state.last_chat_tab = selection.2;
                }
            }
        }
        self.signals.active_tab.set(self.state.borrow().active_tab);
        self.publish_workspace_signals();
    }

    /// Make `id` the active layout without choosing a surface. Returns whether it changed.
    fn activate_layout(&self, id: LayoutId) -> bool {
        if id == LayoutId::Builtin(Tab::Sinomo) {
            self.ensure_chat_layout();
        }
        let mut state = self.state.borrow_mut();
        if state.layouts.active == id || !state.layouts.exists(id) {
            return false;
        }
        // Remember where the layout being left was.
        let selection = state
            .active_workspace_tab
            .map(WorkspaceSelection::Open)
            .unwrap_or(WorkspaceSelection::Pinned(state.active_tab));
        if let LayoutId::Custom(leaving) = state.layouts.active
            && let Some(layout) = state.layouts.custom_mut(leaving)
        {
            layout.selection = Some(selection);
        }
        state.layouts.active = id;
        true
    }

    /// Select the surface a layout was left on: a built-in layout's destination, or a custom
    /// layout's remembered or first surface.
    fn focus_layout_surface(&self, id: LayoutId) -> bool {
        let surface = match id {
            LayoutId::Builtin(Tab::Sinomo) => self.chat_layout_chat().map(WorkspaceSelection::Open),
            LayoutId::Builtin(tab) => Some(WorkspaceSelection::Pinned(tab)),
            LayoutId::Custom(custom) => {
                let state = self.state.borrow();
                state.layouts.custom(custom).and_then(|layout| {
                    let surfaces = dock::surfaces_in(&layout.arrangement);
                    layout
                        .selection
                        .filter(|selection| surfaces.contains(selection))
                        .or_else(|| surfaces.first().copied())
                })
            }
        };
        match surface {
            Some(WorkspaceSelection::Open(tab)) => self.focus_workspace_tab(tab),
            Some(WorkspaceSelection::Pinned(tab)) => self.focus_tab(tab),
            None => false,
        }
    }

    /// Open a layout: make it active and select the surface it was left on.
    pub(crate) fn open_layout(&self, id: LayoutId) -> bool {
        let changed = self.activate_layout(id);
        let focused = self.active_layout() == id && self.focus_layout_surface(id);
        if changed && !focused {
            self.publish_shell_signals();
        }
        changed || focused
    }

    /// Navigate to a destination: open its built-in layout and select its surface.
    pub(crate) fn open_builtin_layout(&self, tab: Tab) -> bool {
        self.activate_layout(LayoutId::Builtin(tab))
    }

    /// Open the layout that holds an open tab, if any does.
    pub(crate) fn open_layout_of(&self, tab: WorkspaceTabId) -> bool {
        let layout = self.state.borrow().layouts.layout_of(tab);
        layout.is_some_and(|layout| self.activate_layout(layout))
    }

    /// Give a newly opened tab a layout of its own, and make it the active one.
    pub(crate) fn create_layout_for(&self, tab: WorkspaceTabId, kind: WorkspaceTabKind) {
        let arrangement = dock::default_tab_arrangement(tab, kind);
        let id = self.state.borrow_mut().layouts.push(arrangement);
        self.activate_layout(LayoutId::Custom(id));
    }

    /// The name a custom layout was given, if any.
    pub(crate) fn layout_name(&self, id: u64) -> Option<String> {
        self.state
            .borrow()
            .layouts
            .custom(id)
            .and_then(|layout| layout.name.clone())
    }

    /// The title a custom layout's tab shows when the layout has no name of its own.
    pub(crate) fn rename_layout_title_without_name(&self, id: u64) -> String {
        let name = self
            .state
            .borrow_mut()
            .layouts
            .custom_mut(id)
            .and_then(|layout| layout.name.take());
        let title = self
            .layout_tabs()
            .into_iter()
            .find(|(layout, _)| *layout == id)
            .map(|(_, title)| title)
            .unwrap_or_default();
        if let Some(layout) = self.state.borrow_mut().layouts.custom_mut(id) {
            layout.name = name;
        }
        title
    }

    /// Name a custom layout. A blank name returns its tab to the layout's surface title.
    pub(crate) fn rename_layout(&self, id: u64, name: &str) {
        let name = name.trim();
        if let Some(layout) = self.state.borrow_mut().layouts.custom_mut(id) {
            layout.name = (!name.is_empty()).then(|| name.to_string());
        }
        self.publish_workspace_signals();
    }

    /// Ask for a new name for a custom layout. The docked workspace shows the prompt.
    pub(crate) fn begin_layout_rename(&self, id: u64) {
        if self.state.borrow().layouts.custom(id).is_some() {
            self.signals.layout_rename.set(Some(id));
        }
    }

    /// Close the rename prompt, applying `name` if one is given.
    pub(crate) fn finish_layout_rename(&self, name: Option<&str>) {
        let renaming = self.signals.layout_rename.get();
        if let (Some(id), Some(name)) = (renaming, name) {
            self.rename_layout(id, name);
        }
        self.signals.layout_rename.set(None);
    }

    /// Open a new custom layout with no panels in it.
    pub(crate) fn new_empty_layout(&self) {
        let id = self
            .state
            .borrow_mut()
            .layouts
            .push(DockWorkspaceSnapshot::default());
        self.activate_layout(LayoutId::Custom(id));
        self.publish_shell_signals();
    }

    /// Record the active layout's arrangement as the workspace reports it.
    pub(crate) fn store_active_arrangement(&self, arrangement: DockWorkspaceSnapshot) {
        let mut state = self.state.borrow_mut();
        match state.layouts.active {
            LayoutId::Builtin(tab) => state.layouts.builtin[tab.index()] = Some(arrangement),
            LayoutId::Custom(id) => {
                if let Some(layout) = state.layouts.custom_mut(id) {
                    layout.arrangement = arrangement;
                }
            }
        }
    }

    /// Return a layout to its default arrangement. A custom layout is rebuilt around its
    /// first open tab; one without any is left as it is.
    pub(crate) fn reset_layout(&self, id: LayoutId) {
        {
            let mut state = self.state.borrow_mut();
            match id {
                LayoutId::Builtin(Tab::Sinomo) => {
                    // The Chat layout goes back to Conversations beside the chat it holds.
                    let chat = state.layouts.builtin[Tab::Sinomo.index()]
                        .as_ref()
                        .map(dock::surfaces_in)
                        .unwrap_or_default()
                        .into_iter()
                        .find_map(|surface| match surface {
                            WorkspaceSelection::Open(id)
                                if state.chats.iter().any(|slot| slot.id == id) =>
                            {
                                Some(id)
                            }
                            _ => None,
                        });
                    state.layouts.builtin[Tab::Sinomo.index()] = chat
                        .map(|chat| dock::default_tab_arrangement(chat, WorkspaceTabKind::Chat));
                }
                LayoutId::Builtin(tab) => state.layouts.builtin[tab.index()] = None,
                LayoutId::Custom(custom) => {
                    let Some(layout) = state.layouts.custom(custom) else {
                        return;
                    };
                    let tab =
                        dock::surfaces_in(&layout.arrangement)
                            .into_iter()
                            .find_map(|surface| match surface {
                                WorkspaceSelection::Open(tab) => Some(tab),
                                WorkspaceSelection::Pinned(_) => None,
                            });
                    let kind = tab.and_then(|tab| {
                        state
                            .workspace_tabs
                            .iter()
                            .find(|open| open.id == tab)
                            .map(|open| open.kind)
                    });
                    let (Some(tab), Some(kind)) = (tab, kind) else {
                        return;
                    };
                    let arrangement = dock::default_tab_arrangement(tab, kind);
                    if let Some(layout) = state.layouts.custom_mut(custom) {
                        layout.arrangement = arrangement;
                    }
                }
            }
            state.layouts.revision = state.layouts.revision.wrapping_add(1);
        }
        if id == LayoutId::Builtin(Tab::Sinomo) {
            self.ensure_chat_layout();
        }
        self.publish_workspace_signals();
    }

    /// Close a custom layout and every open tab in it. A document with unsaved changes asks
    /// first; the layout then stays open, showing that document.
    pub(crate) fn close_layout(&self, id: u64) -> bool {
        let tabs: Vec<WorkspaceTabId> = {
            let state = self.state.borrow();
            let Some(layout) = state.layouts.custom(id) else {
                return false;
            };
            dock::surfaces_in(&layout.arrangement)
                .into_iter()
                .filter_map(|surface| match surface {
                    WorkspaceSelection::Open(tab) => Some(tab),
                    WorkspaceSelection::Pinned(_) => None,
                })
                .collect()
        };
        for tab in tabs {
            if self.workspace_scope(tab).is_some() && !self.close_workspace_tab(tab) {
                return false;
            }
        }
        // Closing its last tab may already have removed the layout.
        self.remove_layout(id);
        self.publish_shell_signals();
        true
    }

    /// Drop a custom layout. If it was active, a neighboring layout becomes active.
    fn remove_layout(&self, id: u64) {
        let next = {
            let mut state = self.state.borrow_mut();
            let Some(index) = state
                .layouts
                .custom
                .iter()
                .position(|layout| layout.id == id)
            else {
                return;
            };
            state.layouts.custom.remove(index);
            if state.layouts.active != LayoutId::Custom(id) {
                return;
            }
            let next = state
                .layouts
                .custom
                .get(index)
                .or_else(|| state.layouts.custom.last())
                .map(|layout| LayoutId::Custom(layout.id))
                .unwrap_or(LayoutId::Builtin(state.active_tab));
            // The removed layout must not be recorded as the one being left.
            state.layouts.active = next;
            next
        };
        if next == LayoutId::Builtin(Tab::Sinomo) {
            self.ensure_chat_layout();
        }
        if !self.focus_layout_surface(next) {
            self.sync_chat_tab_visibility();
        }
    }

    /// Forget an open tab that was closed: it leaves every arrangement, and a custom layout
    /// it was the last surface of closes. Returns whether the active layout is still open.
    pub(crate) fn forget_layout_tab(&self, tab: WorkspaceTabId) -> bool {
        let panel = dock::panel_id(WorkspaceSelection::Open(tab));
        let (emptied, active) = {
            let mut state = self.state.borrow_mut();
            for arrangement in state.layouts.builtin.iter_mut().flatten() {
                arrangement.retain_panels(|candidate| candidate != panel);
            }
            let mut emptied = Vec::new();
            for layout in &mut state.layouts.custom {
                let before = layout.arrangement.clone();
                layout
                    .arrangement
                    .retain_panels(|candidate| candidate != panel);
                if layout.selection == Some(WorkspaceSelection::Open(tab)) {
                    layout.selection = None;
                }
                if dock::emptied_by(&before, &layout.arrangement) {
                    emptied.push(layout.id);
                }
            }
            (emptied, state.layouts.active)
        };
        let closes_active = matches!(active, LayoutId::Custom(id) if emptied.contains(&id));
        for id in emptied {
            self.remove_layout(id);
        }
        if !closes_active {
            // The workspace must drop the panel from the arrangement it is showing.
            let mut state = self.state.borrow_mut();
            state.layouts.revision = state.layouts.revision.wrapping_add(1);
        }
        !closes_active
    }

    /// The panel of a custom layout that holds exactly one. Such a layout shows no panel
    /// tabs, so its title-bar tab stands in for the panel.
    pub(crate) fn lone_layout_panel(&self, id: u64) -> Option<sui::DockPanelId> {
        let state = self.state.borrow();
        let arrangement = &state.layouts.custom(id)?.arrangement;
        match (&arrangement.root, arrangement.floating.is_empty()) {
            (sui::DockNode::Tabs { panels, .. }, true) if panels.len() == 1 => Some(panels[0]),
            _ => None,
        }
    }

    /// Take a panel out of a layout that is not on screen, after the user dragged it into
    /// the layout that is. A custom layout left with no surface closes.
    pub(crate) fn take_panel_from_layout(&self, id: LayoutId, panel: sui::DockPanelId) {
        if id == self.active_layout() {
            return;
        }
        let emptied = {
            let mut state = self.state.borrow_mut();
            match id {
                LayoutId::Builtin(tab) => {
                    // A built-in layout restores its own surface when it is next opened.
                    state.layouts.builtin[tab.index()]
                        .get_or_insert_with(|| dock::default_builtin_arrangement(tab))
                        .retain_panels(|candidate| candidate != panel);
                    None
                }
                LayoutId::Custom(custom) => {
                    let Some(layout) = state.layouts.custom_mut(custom) else {
                        return;
                    };
                    let before = layout.arrangement.clone();
                    layout
                        .arrangement
                        .retain_panels(|candidate| candidate != panel);
                    let surfaces = dock::surfaces_in(&layout.arrangement);
                    if layout
                        .selection
                        .is_some_and(|selection| !surfaces.contains(&selection))
                    {
                        layout.selection = None;
                    }
                    dock::emptied_by(&before, &layout.arrangement).then_some(custom)
                }
            }
        };
        if let Some(custom) = emptied {
            self.remove_layout(custom);
        }
        self.publish_shell_signals();
    }

    /// Close the active custom layout, after the user closed the panel that kept it open.
    pub(crate) fn close_active_custom_layout(&self) {
        let LayoutId::Custom(id) = self.active_layout() else {
            return;
        };
        self.remove_layout(id);
        self.publish_shell_signals();
    }

    /// Adopt saved layouts for the tabs restored at launch. A tab that no saved layout holds
    /// keeps the layout it was given when it was restored.
    pub(crate) fn restore_layouts(
        &self,
        saved: crate::restoration::SavedLayouts,
        tabs: &[WorkspaceTabId],
    ) {
        let mut state = self.state.borrow_mut();
        // A layout that was saved around tabs that did not come back is dropped rather than
        // kept as its leftover side panels.
        let restored: Vec<DockWorkspaceSnapshot> = saved
            .custom
            .into_iter()
            .map(|layout| {
                let layout = dock::upgrade_saved(layout);
                let restored = dock::layout_from_saved(layout.clone(), tabs);
                if dock::emptied_by(&layout, &restored) {
                    DockWorkspaceSnapshot::default()
                } else {
                    restored
                }
            })
            .collect();
        let builtin: Vec<(Tab, DockWorkspaceSnapshot)> = saved
            .builtin
            .into_iter()
            .map(|(tab, arrangement)| {
                let arrangement = dock::upgrade_saved(arrangement);
                (tab, dock::layout_from_saved(arrangement, tabs))
            })
            .collect();
        // A tab a saved layout holds, a destination's layout included, needs no layout of
        // its own.
        let held = |tab: &WorkspaceTabId| {
            restored
                .iter()
                .chain(builtin.iter().map(|(_, arrangement)| arrangement))
                .any(|arrangement| {
                    dock::surfaces_in(arrangement).contains(&WorkspaceSelection::Open(*tab))
                })
        };
        // Drop the per-tab layouts the saved ones replace, and keep the rest after them.
        let leftovers: Vec<CustomLayout> = std::mem::take(&mut state.layouts.custom)
            .into_iter()
            .filter(|layout| {
                !dock::surfaces_in(&layout.arrangement)
                    .iter()
                    .any(|surface| matches!(surface, WorkspaceSelection::Open(tab) if held(tab)))
            })
            .collect();
        let mut active = None;
        for (index, arrangement) in restored.into_iter().enumerate() {
            if dock::is_empty(&arrangement) {
                continue;
            }
            let id = state.layouts.push(arrangement);
            if let Some(layout) = state.layouts.custom_mut(id) {
                layout.name = saved.custom_names.get(index).cloned().flatten();
            }
            if saved.active_custom == Some(index) {
                active = Some(id);
            }
        }
        state.layouts.custom.extend(leftovers);
        for (tab, arrangement) in builtin {
            state.layouts.builtin[tab.index()] = Some(arrangement);
        }
        if let Some(id) = active {
            state.layouts.active = LayoutId::Custom(id);
        }
    }

    /// Remember the selected surface in the active custom layout.
    pub(crate) fn remember_layout_selection(&self) {
        let mut state = self.state.borrow_mut();
        let selection = state
            .active_workspace_tab
            .map(WorkspaceSelection::Open)
            .unwrap_or(WorkspaceSelection::Pinned(state.active_tab));
        if let LayoutId::Custom(id) = state.layouts.active
            && let Some(layout) = state.layouts.custom_mut(id)
        {
            layout.selection = Some(selection);
        }
    }
}
