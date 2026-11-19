//! The docked workspace: every surface is a panel the user arranges.
//!
//! The five destinations and each open tab are panels of one [`DockWorkspace`]. Dragging a tab
//! splits an area, joins another group, or floats the panel; a destination's close button hides
//! it, and its title-bar icon or command brings it back.
//!
//! Application state still names one surface as *selected*: the one commands and the title bar
//! act on. [`DockHost`] keeps the two in step. Selecting a surface shows and activates its panel,
//! and activating a panel by its tab selects that surface. Several panels can be on screen at
//! once, so the host also publishes which surfaces are visible; background work that only
//! matters while a surface is on screen follows that instead of the selection.
//!
//! Besides surfaces there are *tool panels*: parts of a surface that stand on their own. Chat has
//! Conversations (its agents and conversation list); the file browser has Locations and
//! Selection info; Cluster has its logs, which then stay in view beside any other surface. A tool panel follows the chat or file browser that was selected last, so one
//! set serves every tab, and the navigation panels come forward with their kind of surface.
//! Tool panels are never the selected surface.
//!
//! The arrangement is restored with the workspace. Open tabs get new identities on each launch,
//! so a saved layout names them by position.

use sui::{
    ArrangeCtx, Constraints, DockCloseAction, DockNode, DockPanelId, DockPanelOptions,
    DockPlacement, DockWorkspace, DockWorkspaceSnapshot, DockWorkspaceState, DockZone, IconGlyph,
    MeasureCtx, PaintCtx, Rect, SemanticsCtx, Signal, Size, Widget, WidgetPod, WidgetPodMutVisitor,
    WidgetPodVisitor,
};

use super::{chat, cluster, evolution, files, settings};
use crate::state::{Shared, Tab, WorkspaceSelection, WorkspaceTabId, WorkspaceTabKind};

/// Open tabs take panel identities above every destination and tool panel.
const OPEN_PANEL_BASE: u64 = 1_000;
/// Tool panels take identities between the destinations and the open tabs.
const TOOL_PANEL_BASE: u64 = 100;
/// The share of the workspace width a side tool panel takes when it is first docked.
const TOOL_PANEL_SHARE: f32 = 0.24;

/// A part of a surface that is a panel of its own in the docked workspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolPanel {
    /// The file browser's Locations.
    Places,
    /// The file browser's Selection info.
    Inspector,
    /// A chat's agents and conversation list.
    Conversations,
    /// The cluster's logs.
    Logs,
}

impl ToolPanel {
    pub(crate) const ALL: [Self; 4] = [
        Self::Conversations,
        Self::Places,
        Self::Inspector,
        Self::Logs,
    ];

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Places => "Locations",
            Self::Inspector => "Selection info",
            Self::Conversations => "Conversations",
            Self::Logs => "Cluster logs",
        }
    }

    fn panel(self) -> DockPanelId {
        DockPanelId::new(
            TOOL_PANEL_BASE
                + match self {
                    Self::Places => 0,
                    Self::Inspector => 1,
                    Self::Conversations => 2,
                    Self::Logs => 3,
                },
        )
    }

    /// Whether the panel describes a chat rather than a file browser.
    fn follows_chat(self) -> bool {
        self == Self::Conversations
    }

    /// Whether the panel is how its kind of surface is navigated, so it comes forward when
    /// such a surface is selected.
    fn navigates(self) -> bool {
        matches!(self, Self::Conversations | Self::Places)
    }

    fn of(panel: DockPanelId) -> Option<Self> {
        Self::ALL.into_iter().find(|tool| tool.panel() == panel)
    }

    /// The side of the workspace the panel docks to when it is shown.
    fn zone(self) -> DockZone {
        match self {
            Self::Places | Self::Conversations => DockZone::Left,
            Self::Inspector => DockZone::Right,
            Self::Logs => DockZone::Bottom,
        }
    }

    /// The share of the workspace the panel takes when it is first docked to its side.
    fn share(self) -> f32 {
        match self {
            Self::Logs => 0.34,
            _ => TOOL_PANEL_SHARE,
        }
    }

    fn options(self) -> DockPanelOptions {
        DockPanelOptions::new(self.title())
            .icon(match self {
                Self::Places => IconGlyph::Storage,
                Self::Inspector => IconGlyph::FileText,
                Self::Conversations => IconGlyph::History,
                Self::Logs => IconGlyph::Newspaper,
            })
            .closable(true)
            .min_size(Size::new(180.0, 160.0))
    }
}

/// Whether a panel identity below the open tabs names a destination or a tool panel.
fn fixed_panel(panel: DockPanelId) -> bool {
    ToolPanel::of(panel).is_some()
        || matches!(selection_of(panel), Some(WorkspaceSelection::Pinned(_)))
}
/// The smallest area a surface is given before its neighbors shrink instead.
const PANEL_MIN_SIZE: Size = Size::new(280.0, 200.0);

fn panel_id(selection: WorkspaceSelection) -> DockPanelId {
    match selection {
        WorkspaceSelection::Pinned(tab) => DockPanelId::new(tab.index() as u64 + 1),
        WorkspaceSelection::Open(id) => DockPanelId::new(OPEN_PANEL_BASE + id.0),
    }
}

fn selection_of(panel: DockPanelId) -> Option<WorkspaceSelection> {
    let id = panel.get();
    if id >= OPEN_PANEL_BASE {
        return Some(WorkspaceSelection::Open(WorkspaceTabId(
            id - OPEN_PANEL_BASE,
        )));
    }
    if id >= TOOL_PANEL_BASE {
        return None;
    }
    let index = usize::try_from(id.checked_sub(1)?).ok()?;
    Tab::ALL.get(index).copied().map(WorkspaceSelection::Pinned)
}

fn tab_glyph(tab: Tab) -> IconGlyph {
    match tab {
        Tab::Sinomo => IconGlyph::Chat,
        Tab::Cluster => IconGlyph::Storage,
        Tab::Evolution => IconGlyph::Workflow,
        Tab::Files => IconGlyph::Folder,
        Tab::Settings => IconGlyph::Palette,
    }
}

fn pinned_options(tab: Tab) -> DockPanelOptions {
    DockPanelOptions::new(tab.title())
        .icon(tab_glyph(tab))
        .closable(true)
        .min_size(PANEL_MIN_SIZE)
}

fn open_options(shared: &Shared, id: WorkspaceTabId, title: String) -> DockPanelOptions {
    let glyph = match shared
        .workspace_scope(id)
        .and_then(|scope| scope.workspace_kind())
    {
        Some(WorkspaceTabKind::Chat) => IconGlyph::Chat,
        Some(WorkspaceTabKind::Document) => IconGlyph::FileText,
        _ => IconGlyph::Folder,
    };
    DockPanelOptions::new(title)
        .icon(glyph)
        .closable(true)
        .min_size(PANEL_MIN_SIZE)
}

/// Build the view of one surface. `None` when an open tab no longer exists.
pub(super) fn build_surface(shared: &Shared, selection: WorkspaceSelection) -> Option<WidgetPod> {
    let shared = shared.root_scope();
    Some(match selection {
        WorkspaceSelection::Pinned(Tab::Sinomo) => WidgetPod::new(chat::view(shared)),
        WorkspaceSelection::Pinned(Tab::Files) => WidgetPod::new(files::view(shared)),
        WorkspaceSelection::Pinned(Tab::Cluster) => WidgetPod::new(cluster::view(shared)),
        WorkspaceSelection::Pinned(Tab::Evolution) => WidgetPod::new(evolution::view(shared)),
        WorkspaceSelection::Pinned(Tab::Settings) => WidgetPod::new(settings::view(shared)),
        WorkspaceSelection::Open(id) => {
            let shared = shared.workspace_scope(id)?;
            match shared.workspace_kind() {
                Some(WorkspaceTabKind::Chat) => WidgetPod::new(chat::view(shared)),
                Some(WorkspaceTabKind::Document) => WidgetPod::new(files::document_view(shared)),
                _ => WidgetPod::new(files::view(shared)),
            }
        }
    })
}

/// The chat or file browser a tool panel describes: the selected one, or the one selected last.
fn focus_scope(shared: &Shared, focus: WorkspaceSelection) -> Shared {
    match focus {
        WorkspaceSelection::Open(id) => shared
            .workspace_scope(id)
            .unwrap_or_else(|| shared.root_scope()),
        WorkspaceSelection::Pinned(_) => shared.root_scope(),
    }
}

fn is_file_browser(shared: &Shared, surface: WorkspaceSelection) -> bool {
    match surface {
        WorkspaceSelection::Pinned(tab) => tab == Tab::Files,
        WorkspaceSelection::Open(id) => shared
            .workspace_scope(id)
            .is_some_and(|scope| scope.workspace_kind() == Some(WorkspaceTabKind::Files)),
    }
}

fn is_chat(shared: &Shared, surface: WorkspaceSelection) -> bool {
    match surface {
        WorkspaceSelection::Pinned(tab) => tab == Tab::Sinomo,
        WorkspaceSelection::Open(id) => shared
            .workspace_scope(id)
            .is_some_and(|scope| scope.workspace_kind() == Some(WorkspaceTabKind::Chat)),
    }
}

/// Build a tool panel that is rebuilt for each surface it follows.
fn build_tool(
    shared: &Shared,
    tool: ToolPanel,
    focus: &Signal<WorkspaceSelection>,
) -> Option<WidgetPod> {
    let shared = shared.clone();
    if tool == ToolPanel::Logs {
        // The cluster has one log view; it follows no tab.
        return Some(WidgetPod::new(cluster::logs_panel(shared.root_scope())));
    }
    Some(WidgetPod::new(sui::RebuildOnChange::key_from(
        focus.clone(),
        move |focus| {
            let scope = focus_scope(&shared, *focus);
            match tool {
                ToolPanel::Places => WidgetPod::new(files::places_panel(scope)),
                ToolPanel::Inspector => WidgetPod::new(files::inspector_panel(scope)),
                ToolPanel::Conversations => WidgetPod::new(chat::sidebar_panel(scope)),
                ToolPanel::Logs => WidgetPod::new(cluster::logs_panel(scope)),
            }
        },
    )))
}

/// A panel body that builds its content the first time it is laid out, so a panel that is
/// registered but never shown costs nothing.
struct LazySurface {
    build: Option<Box<dyn FnOnce() -> Option<WidgetPod>>>,
    child: Option<WidgetPod>,
}

impl LazySurface {
    fn new(shared: &Shared, selection: WorkspaceSelection) -> Self {
        let shared = shared.clone();
        Self::with(move || build_surface(&shared, selection))
    }

    fn tool(shared: &Shared, tool: ToolPanel, focus: &Signal<WorkspaceSelection>) -> Self {
        let shared = shared.clone();
        let focus = focus.clone();
        Self::with(move || build_tool(&shared, tool, &focus))
    }

    fn with(build: impl FnOnce() -> Option<WidgetPod> + 'static) -> Self {
        Self {
            build: Some(Box::new(build)),
            child: None,
        }
    }
}

impl Widget for LazySurface {
    fn measure(&mut self, ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        if let Some(build) = self.build.take() {
            self.child = build();
        }
        match &mut self.child {
            Some(child) => child.measure(ctx, constraints),
            None => constraints.clamp(Size::ZERO),
        }
    }

    fn arrange(&mut self, ctx: &mut ArrangeCtx, bounds: Rect) {
        if let Some(child) = &mut self.child {
            child.arrange(ctx, bounds);
        }
    }

    fn paint(&self, ctx: &mut PaintCtx) {
        if let Some(child) = &self.child {
            child.paint(ctx);
        }
    }

    fn semantics(&self, ctx: &mut SemanticsCtx) {
        if let Some(child) = &self.child {
            child.semantics(ctx);
        }
    }

    fn visit_children(&self, visitor: &mut dyn WidgetPodVisitor) {
        if let Some(child) = &self.child {
            visitor.visit(child);
        }
    }

    fn visit_children_mut(&mut self, visitor: &mut dyn WidgetPodMutVisitor) {
        if let Some(child) = &mut self.child {
            visitor.visit(child);
        }
    }
}

fn collect_docked(node: &DockNode, panels: &mut Vec<DockPanelId>, active: &mut Vec<DockPanelId>) {
    match node {
        DockNode::Empty => {}
        DockNode::Tabs {
            panels: group,
            active: shown,
        } => {
            panels.extend(group.iter().copied());
            active.push(*shown);
        }
        DockNode::Split { first, second, .. } => {
            collect_docked(first, panels, active);
            collect_docked(second, panels, active);
        }
    }
}

/// The panels docked in the split tree, and the panel on screen in each docked or floating
/// group.
fn layout_panels(layout: &DockWorkspaceSnapshot) -> (Vec<DockPanelId>, Vec<DockPanelId>) {
    let mut docked = Vec::new();
    let mut active = Vec::new();
    collect_docked(&layout.root, &mut docked, &mut active);
    active.extend(layout.floating.iter().map(|group| group.active));
    (docked, active)
}

fn placed(layout: &DockWorkspaceSnapshot, panel: DockPanelId) -> bool {
    let (docked, _) = layout_panels(layout);
    docked.contains(&panel)
        || layout.hidden.contains(&panel)
        || layout
            .floating
            .iter()
            .any(|group| group.panels.contains(&panel))
}

fn rewrite_node(node: &mut DockNode, map: &dyn Fn(DockPanelId) -> DockPanelId) {
    match node {
        DockNode::Empty => {}
        DockNode::Tabs { panels, active } => {
            for panel in panels.iter_mut() {
                *panel = map(*panel);
            }
            *active = map(*active);
        }
        DockNode::Split { first, second, .. } => {
            rewrite_node(first, map);
            rewrite_node(second, map);
        }
    }
}

/// Keep the panels `map` knows and give each the identity it returns.
fn rewrite_layout(
    mut layout: DockWorkspaceSnapshot,
    map: impl Fn(DockPanelId) -> Option<DockPanelId>,
) -> DockWorkspaceSnapshot {
    layout.retain_panels(|panel| map(panel).is_some());
    let map = |panel| map(panel).unwrap_or(panel);
    rewrite_node(&mut layout.root, &map);
    for group in &mut layout.floating {
        for panel in group.panels.iter_mut() {
            *panel = map(*panel);
        }
        group.active = map(group.active);
    }
    for panel in layout.hidden.iter_mut() {
        *panel = map(*panel);
    }
    layout
}

/// The layout as it is saved: open tabs are named by their position among the open tabs.
pub(crate) fn layout_to_saved(
    layout: &DockWorkspaceSnapshot,
    tabs: &[WorkspaceTabId],
) -> DockWorkspaceSnapshot {
    rewrite_layout(layout.clone(), |panel| match selection_of(panel) {
        Some(WorkspaceSelection::Open(id)) => tabs
            .iter()
            .position(|tab| *tab == id)
            .map(|index| DockPanelId::new(OPEN_PANEL_BASE + index as u64)),
        _ => fixed_panel(panel).then_some(panel),
    })
}

/// A saved layout for the open tabs of this launch, in their restored order.
pub(crate) fn layout_from_saved(
    saved: DockWorkspaceSnapshot,
    tabs: &[WorkspaceTabId],
) -> DockWorkspaceSnapshot {
    rewrite_layout(saved, |panel| {
        let id = panel.get();
        if id < OPEN_PANEL_BASE {
            return fixed_panel(panel).then_some(panel);
        }
        let index = usize::try_from(id - OPEN_PANEL_BASE).ok()?;
        tabs.get(index)
            .map(|tab| panel_id(WorkspaceSelection::Open(*tab)))
    })
}

/// The surfaces on screen, in layout order. Tool panels are not surfaces.
fn surfaces_on_screen(layout: &DockWorkspaceSnapshot) -> Vec<DockPanelId> {
    layout_panels(layout)
        .1
        .into_iter()
        .filter(|panel| selection_of(*panel).is_some())
        .collect()
}

/// Put a surface on screen and bring it forward. A surface that is not placed joins a group
/// that already holds surfaces, so it never lands among the tool panels.
fn show_surface(state: &DockWorkspaceState, panel: DockPanelId) {
    let layout = state.snapshot();
    let (docked, _) = layout_panels(&layout);
    let floating = layout
        .floating
        .iter()
        .any(|group| group.panels.contains(&panel));
    let result = if docked.contains(&panel) || floating {
        state.activate(panel)
    } else if let Some(neighbor) = docked
        .iter()
        .copied()
        .find(|other| selection_of(*other).is_some())
    {
        state.dock(panel, neighbor, DockZone::Center)
    } else if docked.is_empty() {
        state.dock_to_root(panel, DockZone::Center)
    } else {
        state.dock_to_root(panel, DockZone::Right)
    };
    if let Err(error) = result {
        tracing::warn!(%error, "failed to show a workspace panel");
    }
}

/// Dock a tool panel to its side of the workspace at its starting width, or beside a tool
/// panel that is already docked on that side.
fn dock_tool(state: &DockWorkspaceState, tool: ToolPanel) {
    let panel = tool.panel();
    let (docked, _) = layout_panels(&state.snapshot());
    let neighbor = ToolPanel::ALL
        .into_iter()
        .filter(|other| *other != tool && other.zone() == tool.zone())
        .map(ToolPanel::panel)
        .find(|other| docked.contains(other));
    if let Some(neighbor) = neighbor {
        if let Err(error) = state.dock(panel, neighbor, DockZone::Center) {
            tracing::warn!(%error, "failed to show a tool panel");
        }
        return;
    }
    if let Err(error) = state.dock_to_root(panel, tool.zone()) {
        tracing::warn!(%error, "failed to show a tool panel");
        return;
    }
    let mut layout = state.snapshot();
    if let DockNode::Split {
        fraction, first, ..
    } = &mut layout.root
    {
        let tool_first = matches!(&**first, DockNode::Tabs { panels, .. } if *panels == [panel]);
        *fraction = if tool_first {
            tool.share()
        } else {
            1.0 - tool.share()
        };
        let _ = state.apply_snapshot(layout);
    }
}

/// Bring forward the navigation panel of the selected surface's kind, if it is placed.
fn activate_navigation(shared: &Shared, state: &DockWorkspaceState, selection: WorkspaceSelection) {
    let chat = is_chat(shared, selection);
    if !chat && !is_file_browser(shared, selection) {
        return;
    }
    let layout = state.snapshot();
    for tool in ToolPanel::ALL {
        let panel = tool.panel();
        let shown = layout_panels(&layout).0.contains(&panel)
            || layout
                .floating
                .iter()
                .any(|group| group.panels.contains(&panel));
        if tool.navigates() && tool.follows_chat() == chat && shown {
            let _ = state.activate(panel);
        }
    }
}

/// Whether a tool panel is docked or floating, on screen or behind another tab of its group.
pub(crate) fn tool_shown(shared: &Shared, tool: ToolPanel) -> bool {
    let Some(state) = shared.borrow().dock.clone() else {
        return false;
    };
    let layout = state.snapshot();
    let panel = tool.panel();
    layout_panels(&layout).0.contains(&panel)
        || layout
            .floating
            .iter()
            .any(|group| group.panels.contains(&panel))
}

/// The arrangement a first use gets: the surfaces in one group, with the navigation panels in
/// a group at the left and every other panel closed.
fn first_arrangement(shared: &Shared, state: &DockWorkspaceState, selection: WorkspaceSelection) {
    let tabs = shared.signals().workspace_tabs.get();
    let mut surfaces: Vec<DockPanelId> = tabs
        .iter()
        .map(|id| panel_id(WorkspaceSelection::Open(*id)))
        .collect();
    let selected = panel_id(selection);
    if !surfaces.contains(&selected) {
        surfaces.insert(0, selected);
    }
    let mut layout = DockWorkspaceSnapshot::new(DockNode::tabs(surfaces.clone(), selected));
    for tab in Tab::ALL {
        let panel = panel_id(WorkspaceSelection::Pinned(tab));
        if !surfaces.contains(&panel) {
            layout = layout.with_hidden(panel);
        }
    }
    for tool in ToolPanel::ALL {
        layout = layout.with_hidden(tool.panel());
    }
    if let Err(error) = state.apply_snapshot(layout) {
        tracing::warn!(%error, "failed to arrange the workspace panels");
        return;
    }
    for tool in ToolPanel::ALL {
        if tool.navigates() {
            dock_tool(state, tool);
        }
    }
    activate_navigation(shared, state, selection);
}

/// Return the docked workspace to its first arrangement. Nothing is closed for good: open
/// tabs stay open, and hidden panels come back from the title bar or the Panels menu.
pub(crate) fn reset_arrangement(shared: &Shared) {
    let Some(state) = shared.borrow().dock.clone() else {
        return;
    };
    first_arrangement(shared, &state, shared.current_selection());
}

/// Show a tool panel, or hide it when it is already on screen.
pub(crate) fn toggle_tool(shared: &Shared, tool: ToolPanel) {
    let Some(state) = shared.borrow().dock.clone() else {
        return;
    };
    let panel = tool.panel();
    let layout = state.snapshot();
    let shown = layout_panels(&layout).0.contains(&panel)
        || layout
            .floating
            .iter()
            .any(|group| group.panels.contains(&panel));
    if shown {
        let _ = state.hide(panel);
    } else {
        dock_tool(&state, tool);
    }
}

/// Hosts the dock workspace and keeps it in step with application state.
pub(super) struct DockHost {
    shared: Shared,
    state: DockWorkspaceState,
    dock: WidgetPod,
    /// The open tabs that have panels, with the titles their tabs show.
    open: Vec<(WorkspaceTabId, String)>,
    /// The selection the dock was last brought in step with.
    selection: WorkspaceSelection,
    /// The layout application state was last brought in step with.
    layout: Option<DockWorkspaceSnapshot>,
    /// The file browser the file tool panels describe.
    files_focus: Signal<WorkspaceSelection>,
    /// The chat the Conversations panel describes.
    chat_focus: Signal<WorkspaceSelection>,
}

impl DockHost {
    pub(super) fn new(shared: Shared) -> Self {
        let selection = shared.signals().workspace_selection.get();
        let tabs = shared.signals().workspace_tabs.get();
        let titles = shared.signals().workspace_titles.get();
        let open: Vec<(WorkspaceTabId, String)> = tabs
            .iter()
            .copied()
            .zip(titles.into_iter().chain(std::iter::repeat(String::new())))
            .collect();

        let known = |panel: DockPanelId| match selection_of(panel) {
            Some(WorkspaceSelection::Open(id)) => tabs.contains(&id),
            _ => fixed_panel(panel),
        };
        let restored = shared.borrow().dock_layout.clone();
        let first_use = restored.is_none();
        let mut layout = restored.unwrap_or_default();
        layout.retain_panels(known);
        let state = DockWorkspaceState::new(layout).unwrap_or_else(|error| {
            tracing::warn!(%error, "ignoring an invalid saved workspace layout");
            DockWorkspaceState::empty()
        });
        // Every panel has a place: an open tab is on screen, a destination waits hidden.
        for (id, _) in &open {
            let panel = panel_id(WorkspaceSelection::Open(*id));
            if !placed(&state.snapshot(), panel) {
                show_surface(&state, panel);
            }
        }
        for tab in Tab::ALL {
            let panel = panel_id(WorkspaceSelection::Pinned(tab));
            if !placed(&state.snapshot(), panel) {
                let _ = state.hide(panel);
            }
        }
        show_surface(&state, panel_id(selection));
        // A first arrangement puts the navigation panels in one group at the left; a saved one
        // keeps whatever the user chose, including having closed them. Selection info starts
        // hidden, so a conversation is not narrowed by a pane about files.
        for tool in ToolPanel::ALL {
            if first_use && tool.navigates() {
                dock_tool(&state, tool);
            } else if !placed(&state.snapshot(), tool.panel()) {
                let _ = state.hide(tool.panel());
            }
        }
        activate_navigation(&shared, &state, selection);
        let chat_focus = Signal::named(
            "tool panel chat",
            if is_chat(&shared, selection) {
                selection
            } else {
                WorkspaceSelection::Pinned(Tab::Sinomo)
            },
        );
        let files_focus = Signal::named(
            "tool panel file browser",
            if is_file_browser(&shared, selection) {
                selection
            } else {
                WorkspaceSelection::Pinned(Tab::Files)
            },
        );

        let theme = shared.clone();
        let mut dock = DockWorkspace::new(state.clone())
            .name("Workspace panels")
            .theme_when(move || theme.theme());
        for tab in Tab::ALL {
            let selection = WorkspaceSelection::Pinned(tab);
            dock = dock.with_panel(
                panel_id(selection),
                pinned_options(tab),
                LazySurface::new(&shared, selection),
            );
        }
        for (id, title) in &open {
            let selection = WorkspaceSelection::Open(*id);
            dock = dock.with_panel(
                panel_id(selection),
                open_options(&shared, *id, title.clone()),
                LazySurface::new(&shared, selection),
            );
        }
        for tool in ToolPanel::ALL {
            dock = dock.with_panel(
                tool.panel(),
                tool.options(),
                LazySurface::tool(
                    &shared,
                    tool,
                    if tool.follows_chat() {
                        &chat_focus
                    } else {
                        &files_focus
                    },
                ),
            );
        }
        let build = shared.clone();
        let close = shared.clone();
        let close_state = state.clone();
        let dock = dock
            .panel_builder(move |panel| -> Box<dyn Widget> {
                match selection_of(panel) {
                    Some(selection) => Box::new(LazySurface::new(&build, selection)),
                    None => Box::new(sui::SizedBox::new()),
                }
            })
            .on_close_request(move |panel| match selection_of(panel) {
                Some(WorkspaceSelection::Open(id)) => {
                    if close.close_workspace_tab(id) {
                        DockCloseAction::Remove
                    } else {
                        // A document with unsaved changes asks first and stays open.
                        DockCloseAction::Keep
                    }
                }
                Some(WorkspaceSelection::Pinned(_)) => {
                    if surfaces_on_screen(&close_state.snapshot()) == [panel] {
                        // The last surface on screen stays, so the workspace is never empty.
                        DockCloseAction::Keep
                    } else {
                        DockCloseAction::Hide
                    }
                }
                None => DockCloseAction::Hide,
            });
        shared.borrow_mut().dock = Some(state.clone());

        Self {
            shared,
            state,
            dock: WidgetPod::new(dock),
            open,
            selection,
            layout: None,
            files_focus,
            chat_focus,
        }
    }

    /// Bring the dock in step with the open tabs and the selected surface.
    fn sync_from_app(&mut self, ctx: &mut MeasureCtx) {
        let tabs = ctx.observe(&self.shared.signals().workspace_tabs);
        let titles = ctx.observe(&self.shared.signals().workspace_titles);
        let selection = ctx.observe(&self.shared.signals().workspace_selection);

        self.open.retain(|(id, _)| {
            let keep = tabs.contains(id);
            if !keep {
                let _ = self
                    .state
                    .remove_panel(panel_id(WorkspaceSelection::Open(*id)));
            }
            keep
        });
        for (index, id) in tabs.iter().enumerate() {
            let title = titles.get(index).cloned().unwrap_or_default();
            let panel = panel_id(WorkspaceSelection::Open(*id));
            match self.open.iter_mut().find(|(open, _)| open == id) {
                Some((_, shown)) if *shown == title => {}
                Some((_, shown)) => {
                    *shown = title.clone();
                    let _ = self
                        .state
                        .update_panel(panel, move |options| options.title = title);
                }
                None => {
                    // A new tab joins the group of the surface it was opened from.
                    let anchor = panel_id(self.selection);
                    let (docked, _) = layout_panels(&self.state.snapshot());
                    let placement = if docked.contains(&anchor) {
                        DockPlacement::Beside {
                            target: anchor,
                            zone: DockZone::Center,
                        }
                    } else {
                        DockPlacement::Root(DockZone::Center)
                    };
                    let options = open_options(&self.shared, *id, title.clone());
                    match self.state.add_panel(panel, options, placement) {
                        Ok(()) => self.open.push((*id, title)),
                        Err(error) => tracing::warn!(%error, "failed to add a workspace panel"),
                    }
                }
            }
        }
        if selection != self.selection {
            self.selection = selection;
            show_surface(&self.state, panel_id(selection));
            activate_navigation(&self.shared, &self.state, selection);
        }
        // The tool panels follow the selected chat or file browser, and fall back to the
        // destination when the tab they followed is closed.
        if is_file_browser(&self.shared, selection) {
            self.files_focus.set(selection);
        } else if !is_file_browser(&self.shared, self.files_focus.get()) {
            self.files_focus.set(WorkspaceSelection::Pinned(Tab::Files));
        }
        if is_chat(&self.shared, selection) {
            self.chat_focus.set(selection);
        } else if !is_chat(&self.shared, self.chat_focus.get()) {
            self.chat_focus.set(WorkspaceSelection::Pinned(Tab::Sinomo));
        }
    }

    /// Bring application state in step with the arrangement on screen.
    fn sync_to_app(&mut self) {
        let layout = self.state.snapshot();
        if self.layout.as_ref() == Some(&layout) {
            return;
        }
        let on_screen = surfaces_on_screen(&layout);
        let before = self
            .layout
            .as_ref()
            .map(surfaces_on_screen)
            .unwrap_or_default();
        let selected = panel_id(self.selection);
        // A tab the user just brought forward becomes the selected surface. If the selected
        // surface left the screen, the selection moves to one that is still there.
        let brought_forward = on_screen
            .iter()
            .copied()
            .find(|panel| self.layout.is_some() && !before.contains(panel));
        let next = match brought_forward {
            Some(panel) => Some(panel),
            None if !on_screen.contains(&selected) => on_screen.first().copied(),
            None => None,
        };
        let visible: Vec<WorkspaceSelection> =
            on_screen.iter().copied().filter_map(selection_of).collect();
        let tools: Vec<ToolPanel> = layout_panels(&layout)
            .1
            .into_iter()
            .filter_map(ToolPanel::of)
            .collect();
        self.shared
            .set_docked_surfaces(Some(visible), tools, Some(layout.clone()));
        self.layout = Some(layout);
        if let Some(selection) = next.and_then(selection_of)
            && selection != self.selection
        {
            self.selection = selection;
            match selection {
                WorkspaceSelection::Pinned(tab) => {
                    self.shared.set_active_tab(tab);
                }
                WorkspaceSelection::Open(id) => {
                    self.shared.select_workspace_tab(id);
                }
            }
        }
    }
}

impl Drop for DockHost {
    fn drop(&mut self) {
        // The tabbed workspace shows exactly the selected surface again.
        self.shared.borrow_mut().dock = None;
        self.shared.set_docked_surfaces(None, Vec::new(), None);
    }
}

impl Widget for DockHost {
    fn measure(&mut self, ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        self.sync_from_app(ctx);
        let size = self.dock.measure(ctx, constraints);
        self.sync_to_app();
        size
    }

    fn arrange(&mut self, ctx: &mut ArrangeCtx, bounds: Rect) {
        self.dock.arrange(ctx, bounds);
    }

    fn paint(&self, ctx: &mut PaintCtx) {
        self.dock.paint(ctx);
    }

    fn semantics(&self, ctx: &mut SemanticsCtx) {
        self.dock.semantics(ctx);
    }

    fn visit_children(&self, visitor: &mut dyn WidgetPodVisitor) {
        visitor.visit(&self.dock);
    }

    fn visit_children_mut(&mut self, visitor: &mut dyn WidgetPodMutVisitor) {
        visitor.visit(&mut self.dock);
    }
}

/// The workspace body for the current workspace mode, rebuilt when the mode changes.
pub(super) fn workspace_body(shared: &Shared) -> impl Widget + use<> {
    let shared = shared.clone();
    let mode = shared.signals().workspace_mode.clone();
    sui::RebuildOnChange::key_from(mode, move |mode| match mode {
        crate::backend::app_config::WorkspaceMode::Tabs => {
            WidgetPod::new(super::workspace::TabContents::new(shared.clone()))
        }
        crate::backend::app_config::WorkspaceMode::Docked => {
            WidgetPod::new(DockHost::new(shared.clone()))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sui::Axis;

    fn open(id: u64) -> DockPanelId {
        panel_id(WorkspaceSelection::Open(WorkspaceTabId(id)))
    }

    fn pinned(tab: Tab) -> DockPanelId {
        panel_id(WorkspaceSelection::Pinned(tab))
    }

    #[test]
    fn panel_identities_round_trip() {
        for tab in Tab::ALL {
            let selection = WorkspaceSelection::Pinned(tab);
            assert_eq!(selection_of(panel_id(selection)), Some(selection));
        }
        let selection = WorkspaceSelection::Open(WorkspaceTabId(42));
        assert_eq!(selection_of(panel_id(selection)), Some(selection));
        assert_eq!(selection_of(DockPanelId::new(900)), None);
    }

    #[test]
    fn saved_layouts_name_open_tabs_by_position() {
        let chat = pinned(Tab::Sinomo);
        let layout = DockWorkspaceSnapshot::new(DockNode::split(
            Axis::Horizontal,
            0.4,
            DockNode::tabs([chat, open(7)], open(7)),
            DockNode::tabs([open(9)], open(9)),
        ))
        .with_hidden(pinned(Tab::Settings));
        let tabs = [WorkspaceTabId(7), WorkspaceTabId(9)];

        let saved = layout_to_saved(&layout, &tabs);
        let first = DockPanelId::new(OPEN_PANEL_BASE);
        let second = DockPanelId::new(OPEN_PANEL_BASE + 1);
        assert_eq!(
            saved.root,
            DockNode::split(
                Axis::Horizontal,
                0.4,
                DockNode::tabs([chat, first], first),
                DockNode::tabs([second], second),
            )
        );

        // The next launch gives the same two tabs new identities.
        let relaunched = [WorkspaceTabId(1), WorkspaceTabId(2)];
        let restored = layout_from_saved(saved.clone(), &relaunched);
        assert_eq!(
            restored.root,
            DockNode::split(
                Axis::Horizontal,
                0.4,
                DockNode::tabs([chat, open(1)], open(1)),
                DockNode::tabs([open(2)], open(2)),
            )
        );
        assert_eq!(restored.hidden, vec![pinned(Tab::Settings)]);

        // A tab that was not restored leaves the layout, and its group collapses.
        let fewer = layout_from_saved(saved, &relaunched[..1]);
        assert_eq!(fewer.root, DockNode::tabs([chat, open(1)], open(1)));
    }

    use crate::backend::Backend;
    use crate::backend::app_config::WorkspaceMode;
    use crate::state::AppState;
    use sui::{Event, SemanticsRole, WindowEvent};

    fn docked_shared() -> Shared {
        let shared = Shared::new(AppState::ready(Backend::local_fallback()));
        shared.set_workspace_mode(WorkspaceMode::Docked);
        shared
    }

    fn shell_app(shared: &Shared) -> sui::Result<sui_testing::TestApp> {
        let app = sui_testing::TestApp::from_runtime(crate::build_runtime(shared.clone())?)?;
        app.main_window()?
            .root()
            .dispatch_event(Event::Window(WindowEvent::Resized(Size::new(
                1280.0, 760.0,
            ))))?;
        app.run_until_idle()?;
        Ok(app)
    }

    fn visible(shared: &Shared) -> Vec<WorkspaceSelection> {
        shared.borrow().visible_surfaces.clone().unwrap_or_default()
    }

    #[test]
    fn selecting_a_surface_shows_its_panel_and_a_panel_tab_selects_its_surface() -> sui::Result<()>
    {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        assert_eq!(visible(&shared), [WorkspaceSelection::Pinned(Tab::Sinomo)]);

        shared.set_active_tab(Tab::Files);
        app.run_until_idle()?;
        assert_eq!(visible(&shared), [WorkspaceSelection::Pinned(Tab::Files)]);
        assert!(shared.tab_visible(Tab::Files));
        assert!(!shared.tab_visible(Tab::Sinomo));

        // Both destinations now share one group; the Chat tab brings Chat forward again.
        window
            .get_by_role(SemanticsRole::TabBar)
            .with_name("Docked panel tabs")
            .get_by_role(SemanticsRole::Button)
            .with_name("Chat")
            .click()?;
        app.run_until_idle()?;
        assert_eq!(shared.active_tab(), Tab::Sinomo);
        assert_eq!(visible(&shared), [WorkspaceSelection::Pinned(Tab::Sinomo)]);
        Ok(())
    }

    #[test]
    fn open_tabs_become_panels_and_leave_with_their_tab() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let id = shared
            .new_workspace_tab(WorkspaceTabKind::Files)
            .expect("open a file browser tab");
        app.run_until_idle()?;
        let surface = WorkspaceSelection::Open(id);
        assert_eq!(visible(&shared), [surface]);
        let layout = shared.borrow().dock_layout.clone().expect("layout");
        assert!(layout_panels(&layout).0.contains(&panel_id(surface)));

        assert!(shared.close_workspace_tab(id));
        app.run_until_idle()?;
        let layout = shared.borrow().dock_layout.clone().expect("layout");
        assert!(!placed(&layout, panel_id(surface)));
        assert_eq!(visible(&shared).len(), 1, "another surface took its place");
        Ok(())
    }

    #[test]
    fn a_restored_split_shows_both_surfaces_and_leaving_docked_mode_shows_one() -> sui::Result<()> {
        let shared = docked_shared();
        shared.borrow_mut().dock_layout = Some(DockWorkspaceSnapshot::new(DockNode::split(
            Axis::Horizontal,
            0.5,
            DockNode::tabs([pinned(Tab::Sinomo)], pinned(Tab::Sinomo)),
            DockNode::tabs([pinned(Tab::Settings)], pinned(Tab::Settings)),
        )));
        let app = shell_app(&shared)?;
        assert!(shared.tab_visible(Tab::Sinomo));
        assert!(shared.tab_visible(Tab::Settings));
        assert!(!shared.tab_visible(Tab::Cluster));

        shared.set_workspace_mode(WorkspaceMode::Tabs);
        app.run_until_idle()?;
        assert_eq!(shared.borrow().visible_surfaces, None);
        assert!(shared.tab_visible(Tab::Sinomo));
        assert!(!shared.tab_visible(Tab::Settings));
        Ok(())
    }

    #[test]
    fn a_first_arrangement_docks_the_file_browser_panes_at_the_sides() -> sui::Result<()> {
        let shared = docked_shared();
        shared.set_active_tab(Tab::Files);
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        let places = ToolPanel::Places.panel();
        let inspector = ToolPanel::Inspector.panel();

        let conversations = ToolPanel::Conversations.panel();
        let layout = shared.borrow().dock_layout.clone().expect("layout");
        let (docked, on_screen) = layout_panels(&layout);
        assert_eq!(
            docked,
            [conversations, places, pinned(Tab::Files)],
            "the navigation panels share the left group"
        );
        // Locations is forward because a file browser is selected.
        assert_eq!(on_screen, [places, pinned(Tab::Files)]);
        assert!(layout.hidden.contains(&inspector));
        // Tool panels are on screen without being surfaces.
        assert_eq!(visible(&shared), [WorkspaceSelection::Pinned(Tab::Files)]);

        // The browser itself no longer carries its side panes.
        let splitters = window
            .get_by_role(SemanticsRole::Splitter)
            .with_name("File locations sidebar");
        splitters.expect().to_have_count(0)?;

        toggle_tool(&shared, ToolPanel::Places);
        app.run_until_idle()?;
        let layout = shared.borrow().dock_layout.clone().expect("layout");
        assert!(layout.hidden.contains(&places));
        assert!(!layout_panels(&layout).0.contains(&places));

        // Shown again, it rejoins the navigation group instead of taking a side of its own.
        toggle_tool(&shared, ToolPanel::Places);
        app.run_until_idle()?;
        let layout = shared.borrow().dock_layout.clone().expect("layout");
        assert_eq!(
            layout_panels(&layout).0,
            [conversations, places, pinned(Tab::Files)]
        );
        let DockNode::Split { fraction, .. } = &layout.root else {
            panic!("the workspace is split");
        };
        assert!((fraction - TOOL_PANEL_SHARE).abs() < 0.001);

        // Selection info takes the right side, and Chat brings Conversations forward.
        toggle_tool(&shared, ToolPanel::Inspector);
        shared.set_active_tab(Tab::Sinomo);
        app.run_until_idle()?;
        let layout = shared.borrow().dock_layout.clone().expect("layout");
        let (docked, on_screen) = layout_panels(&layout);
        assert_eq!(docked.last(), Some(&inspector));
        assert!(on_screen.contains(&conversations));
        assert!(!on_screen.contains(&places));
        Ok(())
    }

    #[test]
    fn tool_panels_follow_the_selected_file_browser() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let host_focus = |shared: &Shared| {
            // The tool panels describe the browser that was selected last.
            let selection = shared.current_selection();
            is_file_browser(shared, selection).then_some(selection)
        };
        assert_eq!(host_focus(&shared), None, "Chat is selected");

        let tab = shared
            .new_workspace_tab(WorkspaceTabKind::Files)
            .expect("open a file browser tab");
        app.run_until_idle()?;
        assert_eq!(host_focus(&shared), Some(WorkspaceSelection::Open(tab)));
        assert!(is_file_browser(
            &shared,
            WorkspaceSelection::Pinned(Tab::Files)
        ));
        assert!(!is_file_browser(
            &shared,
            WorkspaceSelection::Pinned(Tab::Sinomo)
        ));

        // Closing the followed browser falls back to the Files destination without a panic.
        assert!(shared.close_workspace_tab(tab));
        app.run_until_idle()?;
        assert!(!is_file_browser(&shared, WorkspaceSelection::Open(tab)));
        Ok(())
    }

    #[test]
    fn the_logs_panel_keeps_cluster_logs_on_screen_beside_another_surface() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let logs = ToolPanel::Logs.panel();
        assert!(!shared.tool_visible(ToolPanel::Logs));
        assert!(!crate::ui::cluster::observation_visible(&shared));

        toggle_tool(&shared, ToolPanel::Logs);
        app.run_until_idle()?;
        assert!(shared.tool_visible(ToolPanel::Logs));
        assert_eq!(shared.active_tab(), Tab::Sinomo, "Chat stays selected");
        assert!(
            crate::ui::cluster::observation_visible(&shared),
            "live logs keep refreshing while their panel is on screen"
        );
        // The panel takes the bottom of the workspace, under everything else.
        let layout = shared.borrow().dock_layout.clone().expect("layout");
        let DockNode::Split {
            axis,
            fraction,
            second,
            ..
        } = &layout.root
        else {
            panic!("the workspace is split");
        };
        assert_eq!(*axis, Axis::Vertical);
        assert_eq!(**second, DockNode::tabs([logs], logs));
        assert!((fraction - (1.0 - ToolPanel::Logs.share())).abs() < 0.001);

        toggle_tool(&shared, ToolPanel::Logs);
        app.run_until_idle()?;
        assert!(!shared.tool_visible(ToolPanel::Logs));
        assert!(!crate::ui::cluster::observation_visible(&shared));
        Ok(())
    }

    #[test]
    fn the_title_bar_opens_command_search_and_the_panels_menu() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let window = app.main_window()?;

        window
            .get_by_role(SemanticsRole::Button)
            .with_name("Search commands")
            .click()?;
        app.advance_time(0.05)?;
        app.run_until_idle()?;
        window
            .get_by_role(SemanticsRole::TextInput)
            .with_name("Search commands")
            .expect()
            .to_be_focused()?;
        window.focused().press("Escape")?;
        app.run_until_idle()?;

        assert!(!tool_shown(&shared, ToolPanel::Logs));
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("Panels")
            .click()?;
        window
            .get_by_role(SemanticsRole::MenuItem)
            .with_name("Show Cluster logs")
            .click()?;
        app.run_until_idle()?;
        assert!(tool_shown(&shared, ToolPanel::Logs));
        Ok(())
    }

    #[test]
    fn resetting_the_arrangement_restores_the_first_one_and_keeps_open_tabs() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let tab = shared
            .new_workspace_tab(WorkspaceTabKind::Files)
            .expect("open a file browser tab");
        toggle_tool(&shared, ToolPanel::Logs);
        toggle_tool(&shared, ToolPanel::Conversations);
        app.run_until_idle()?;
        assert!(!tool_shown(&shared, ToolPanel::Conversations));

        reset_arrangement(&shared);
        app.run_until_idle()?;
        let layout = shared.borrow().dock_layout.clone().expect("layout");
        assert_eq!(
            layout_panels(&layout).0,
            [
                ToolPanel::Conversations.panel(),
                ToolPanel::Places.panel(),
                open(tab.0),
            ]
        );
        assert!(!tool_shown(&shared, ToolPanel::Logs));
        assert_eq!(visible(&shared), [WorkspaceSelection::Open(tab)]);
        Ok(())
    }

    #[test]
    fn a_compact_window_shows_one_surface_at_a_time_and_widening_restores_the_panels()
    -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        assert!(shared.borrow().dock.is_some());

        window
            .root()
            .dispatch_event(Event::Window(WindowEvent::Resized(Size::new(480.0, 760.0))))?;
        app.run_until_idle()?;
        assert_eq!(
            shared.signals().workspace_mode.get(),
            WorkspaceMode::Tabs,
            "the chosen workspace is unchanged; only its presentation is"
        );
        assert_eq!(shared.borrow().workspace_mode, WorkspaceMode::Docked);
        assert!(shared.borrow().dock.is_none());
        assert_eq!(shared.borrow().visible_surfaces, None);

        window
            .root()
            .dispatch_event(Event::Window(WindowEvent::Resized(Size::new(
                1280.0, 760.0,
            ))))?;
        app.run_until_idle()?;
        assert!(shared.borrow().dock.is_some());
        assert_eq!(visible(&shared), [WorkspaceSelection::Pinned(Tab::Sinomo)]);
        Ok(())
    }

    /// Writes the docked workspace to `$SINOMO_APP_SHOTS` (default: the temp directory).
    #[test]
    #[ignore = "writes screenshots for visual inspection"]
    fn capture_docked_workspace() -> sui::Result<()> {
        let dir = std::env::var("SINOMO_APP_SHOTS")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir());
        let shared = docked_shared();
        shared.set_theme_mode(crate::theme::AppThemeMode::Dark);
        shared.borrow_mut().dock_layout = Some(DockWorkspaceSnapshot::new(DockNode::split(
            Axis::Horizontal,
            0.58,
            DockNode::tabs(
                [pinned(Tab::Sinomo), pinned(Tab::Cluster)],
                pinned(Tab::Sinomo),
            ),
            DockNode::split(
                Axis::Vertical,
                0.55,
                DockNode::tabs([pinned(Tab::Files)], pinned(Tab::Files)),
                DockNode::tabs([pinned(Tab::Settings)], pinned(Tab::Settings)),
            ),
        )));
        let app = shell_app(&shared)?;
        let path = dir.join("sinomo-app-docked-workspace.png");
        app.main_window()?.capture_screenshot()?.write_png(&path)?;
        println!("wrote {}", path.display());

        let shared = docked_shared();
        shared.set_theme_mode(crate::theme::AppThemeMode::Light);
        shared.set_active_tab(Tab::Files);
        let app = shell_app(&shared)?;
        let path = dir.join("sinomo-app-docked-files.png");
        app.main_window()?.capture_screenshot()?.write_png(&path)?;
        println!("wrote {}", path.display());

        let shared = docked_shared();
        shared.set_theme_mode(crate::theme::AppThemeMode::Dark);
        let app = shell_app(&shared)?;
        toggle_tool(&shared, ToolPanel::Logs);
        app.run_until_idle()?;
        let path = dir.join("sinomo-app-docked-chat.png");
        app.main_window()?.capture_screenshot()?.write_png(&path)?;
        println!("wrote {}", path.display());
        Ok(())
    }
}
