//! The docked workspace: every surface is a panel, and a layout arranges panels.
//!
//! The five destinations and each open tab are panels of one [`DockWorkspace`]. Dragging a tab
//! splits an area, joins another group, or floats the panel. Which panels are on screen, and
//! where, is the *arrangement* of the active layout (see [`crate::state::LayoutId`]): each
//! destination has a built-in layout, and every open tab starts in a layout of its own. Opening
//! another layout swaps the arrangement; the panels themselves stay registered, so a surface
//! keeps its state while its layout is in the background.
//!
//! Application state still names one surface as *selected*: the one commands act on.
//! [`DockHost`] keeps the two in step. Selecting a surface brings its panel forward, and
//! bringing a panel forward by its tab selects that surface, without leaving the layout.
//! Several panels can be on screen at once, so the host also publishes which surfaces are
//! visible; background work that only matters while a surface is on screen follows that.
//!
//! Besides surfaces there are *tool panels*: parts of a surface that stand on their own. Chat has
//! Conversations (its agents and conversation list); the file browser has Locations and
//! Selection info; Cluster has its logs. A tool panel follows the chat or file browser that was
//! selected last, so one set serves every layout. Tool panels are never the selected surface.
//!
//! A layout that shows a single panel gives it the whole workspace without a tab header: the
//! layout's own tab or destination button already names it. A panel can be dragged into another
//! layout by holding it over that layout's tab or button until the layout opens, and out of the
//! panel drawer into the layout on screen.
//!
//! Arrangements are restored with the workspace. Open tabs get new identities on each launch,
//! so a saved arrangement names them by position.

use sui::{
    ArrangeCtx, Constraints, DockCloseAction, DockNode, DockPanelId, DockPanelOptions,
    DockPlacement, DockWorkspace, DockWorkspaceSnapshot, DockWorkspaceState, DockZone, IconGlyph,
    MeasureCtx, PaintCtx, Point, Rect, SemanticsCtx, Signal, Size, Widget, WidgetPod,
    WidgetPodMutVisitor, WidgetPodVisitor,
};

use super::{chat, cluster, evolution, files, settings};
use crate::state::{LayoutId, Shared, Tab, WorkspaceSelection, WorkspaceTabId, WorkspaceTabKind};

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

pub(crate) fn panel_id(selection: WorkspaceSelection) -> DockPanelId {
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

/// Whether a panel is docked or floating, on screen or behind another tab of its group.
fn placed_on_screen(layout: &DockWorkspaceSnapshot, panel: DockPanelId) -> bool {
    layout_panels(layout).0.contains(&panel)
        || layout
            .floating
            .iter()
            .any(|group| group.panels.contains(&panel))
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

/// Put a panel where the layout on screen would put it by default: a surface among the
/// surfaces, a tool panel at its side.
fn place_default(state: &DockWorkspaceState, panel: DockPanelId) {
    match ToolPanel::of(panel) {
        Some(tool) => dock_tool(state, tool),
        None => show_surface(state, panel),
    }
}

/// The surfaces a layout's arrangement shows or keeps behind another tab, in layout order.
pub(crate) fn surfaces_in(arrangement: &DockWorkspaceSnapshot) -> Vec<WorkspaceSelection> {
    let mut panels = layout_panels(arrangement).0;
    panels.extend(
        arrangement
            .floating
            .iter()
            .flat_map(|group| group.panels.iter().copied()),
    );
    panels.into_iter().filter_map(selection_of).collect()
}

/// The tool panels in a layout's arrangement.
pub(crate) fn tools_in(arrangement: &DockWorkspaceSnapshot) -> Vec<ToolPanel> {
    let mut panels = layout_panels(arrangement).0;
    panels.extend(
        arrangement
            .floating
            .iter()
            .flat_map(|group| group.panels.iter().copied()),
    );
    panels.into_iter().filter_map(ToolPanel::of).collect()
}

/// Whether an arrangement has no panel docked or floating.
pub(crate) fn is_empty(arrangement: &DockWorkspaceSnapshot) -> bool {
    layout_panels(arrangement).0.is_empty() && arrangement.floating.is_empty()
}

/// Whether a change left a custom layout with nothing to keep it open: its last surface is
/// gone, since the side panels of a chat or file browser describe nothing without it, or its
/// last panel is gone. A layout that starts empty is not emptied by anything.
pub(crate) fn emptied_by(before: &DockWorkspaceSnapshot, after: &DockWorkspaceSnapshot) -> bool {
    (!surfaces_in(before).is_empty() && surfaces_in(after).is_empty())
        || (!is_empty(before) && is_empty(after))
}

fn single(panel: DockPanelId) -> DockNode {
    DockNode::tabs([panel], panel)
}

/// A chat with its Conversations at the left, or a file browser between its Locations and
/// Selection info. Anything else stands alone.
fn arrangement_around(surface: DockPanelId, chat: bool, files: bool) -> DockWorkspaceSnapshot {
    let root = if chat {
        DockNode::split(
            sui::Axis::Horizontal,
            TOOL_PANEL_SHARE,
            single(ToolPanel::Conversations.panel()),
            single(surface),
        )
    } else if files {
        DockNode::split(
            sui::Axis::Horizontal,
            TOOL_PANEL_SHARE,
            single(ToolPanel::Places.panel()),
            DockNode::split(
                sui::Axis::Horizontal,
                1.0 - TOOL_PANEL_SHARE / (1.0 - TOOL_PANEL_SHARE),
                single(surface),
                single(ToolPanel::Inspector.panel()),
            ),
        )
    } else {
        single(surface)
    };
    DockWorkspaceSnapshot::new(root)
}

/// The arrangement a destination's built-in layout starts with, and returns to when reset.
pub(crate) fn default_builtin_arrangement(tab: Tab) -> DockWorkspaceSnapshot {
    arrangement_around(
        panel_id(WorkspaceSelection::Pinned(tab)),
        tab == Tab::Sinomo,
        tab == Tab::Files,
    )
}

/// The arrangement of the layout a newly opened tab gets.
pub(crate) fn default_tab_arrangement(
    tab: WorkspaceTabId,
    kind: WorkspaceTabKind,
) -> DockWorkspaceSnapshot {
    arrangement_around(
        panel_id(WorkspaceSelection::Open(tab)),
        kind == WorkspaceTabKind::Chat,
        kind == WorkspaceTabKind::Files,
    )
}

/// Return the active layout to its default arrangement. Nothing is closed for good: hidden
/// panels come back from the panel drawer.
pub(crate) fn reset_arrangement(shared: &Shared) {
    shared.reset_layout(shared.active_layout());
}

/// Something the panel drawer offers: a destination's surface or a tool panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DrawerPanel {
    Surface(Tab),
    Tool(ToolPanel),
}

impl DrawerPanel {
    /// Every panel the drawer lists, destinations first.
    pub(crate) fn all() -> Vec<Self> {
        Tab::ALL
            .into_iter()
            .map(Self::Surface)
            .chain(ToolPanel::ALL.into_iter().map(Self::Tool))
            .collect()
    }

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Surface(tab) => tab.title(),
            Self::Tool(tool) => tool.title(),
        }
    }

    fn panel(self) -> DockPanelId {
        match self {
            Self::Surface(tab) => panel_id(WorkspaceSelection::Pinned(tab)),
            Self::Tool(tool) => tool.panel(),
        }
    }
}

/// Whether a panel is docked or floating in the layout on screen.
pub(crate) fn panel_shown(shared: &Shared, panel: DrawerPanel) -> bool {
    let Some(state) = shared.borrow().dock.clone() else {
        return false;
    };
    let layout = state.snapshot();
    let id = panel.panel();
    layout_panels(&layout).0.contains(&id)
        || layout
            .floating
            .iter()
            .any(|group| group.panels.contains(&id))
}

/// Add a panel to the layout on screen and bring it forward. A destination's surface joins
/// the group that holds the layout's surfaces; a tool panel docks to its side.
pub(crate) fn show_panel(shared: &Shared, panel: DrawerPanel) {
    let Some(state) = shared.borrow().dock.clone() else {
        return;
    };
    match panel {
        DrawerPanel::Surface(_) => show_surface(&state, panel.panel()),
        DrawerPanel::Tool(tool) if panel_shown(shared, panel) => {
            let _ = state.activate(tool.panel());
        }
        DrawerPanel::Tool(tool) => dock_tool(&state, tool),
    }
}

/// Start dragging a panel out of the drawer into the layout on screen. `pointer_id` is the
/// pointer that is down; the workspace takes it over and shows where the panel would go.
pub(crate) fn drag_panel(
    shared: &Shared,
    ctx: &mut sui::EventCtx,
    panel: DrawerPanel,
    pointer_id: u64,
    position: Point,
) {
    let Some(workspace) = shared.borrow().dock_widget else {
        return;
    };
    ctx.post_command(
        workspace,
        sui::DOCK_BEGIN_TAB_DRAG,
        sui::DockTabDragRequest {
            panel: panel.panel(),
            pointer_id,
            position,
        },
    );
}

/// Start dragging the only panel of a layout by that layout's title-bar tab. The panel moves
/// to wherever it is dropped; `layout` need not be the one on screen.
pub(crate) fn drag_layout_panel(
    shared: &Shared,
    ctx: &mut sui::EventCtx,
    layout: LayoutId,
    panel: DockPanelId,
    pointer_id: u64,
    position: Point,
) -> bool {
    let Some(workspace) = shared.borrow().dock_widget else {
        return false;
    };
    shared.borrow_mut().panel_drag_origin = Some(layout);
    ctx.post_command(
        workspace,
        sui::DOCK_BEGIN_TAB_DRAG,
        sui::DockTabDragRequest {
            panel,
            pointer_id,
            position,
        },
    );
    true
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

/// The arrangement to show for a layout: the one it was left in, or its default, with every
/// registered panel it does not place kept hidden.
fn arrangement_for(
    shared: &Shared,
    layout: LayoutId,
    registered: &dyn Fn(DockPanelId) -> bool,
    all: &[DockPanelId],
) -> DockWorkspaceSnapshot {
    let default = || match layout {
        LayoutId::Builtin(tab) => default_builtin_arrangement(tab),
        LayoutId::Custom(_) => DockWorkspaceSnapshot::default(),
    };
    let mut arrangement = shared.layout_arrangement(layout).unwrap_or_else(default);
    arrangement.retain_panels(registered);
    if is_empty(&arrangement) && matches!(layout, LayoutId::Builtin(_)) {
        arrangement = default();
    }
    for panel in all {
        if !placed(&arrangement, *panel) {
            arrangement.hidden.push(*panel);
        }
    }
    arrangement
}

/// A panel drag in progress, as the host has followed it.
#[derive(Clone, Copy)]
struct PanelDrag {
    panel: DockPanelId,
    /// The layout the panel is dragged out of: the one on screen when the drag began, or the
    /// one whose title-bar tab was dragged.
    origin: LayoutId,
    /// Whether `origin` held the panel when the drag began. A panel dragged out of the
    /// drawer was in no layout.
    origin_holds: bool,
    /// Whether the panel was on screen when the drag began.
    from_screen: bool,
    /// Whether another layout opened during the drag.
    opened: bool,
    /// Whether the layout on screen held the panel before the drag reached it. Only
    /// meaningful when that layout is not `origin`.
    held_by_target: bool,
    /// Where the pointer was last.
    last: Point,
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
    /// The layout whose arrangement the dock shows, with the revision it was applied at.
    shown: (LayoutId, u64),
    /// The arrangement application state was last brought in step with.
    layout: Option<DockWorkspaceSnapshot>,
    /// The file browser the file tool panels describe.
    files_focus: Signal<WorkspaceSelection>,
    /// The chat the Conversations panel describes.
    chat_focus: Signal<WorkspaceSelection>,
    drag: Option<PanelDrag>,
    /// Where the workspace was last arranged, in window coordinates.
    bounds: Rect,
    /// What an empty layout shows in place of panels.
    empty_hint: WidgetPod,
    hint_size: Size,
    empty: bool,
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

        let shown = shared.signals().active_layout.get();
        let panels = Self::panels(&open);
        let arrangement =
            arrangement_for(&shared, shown.0, &|panel| panels.contains(&panel), &panels);
        let state = DockWorkspaceState::new(arrangement).unwrap_or_else(|error| {
            tracing::warn!(%error, "ignoring an invalid saved workspace layout");
            DockWorkspaceState::empty()
        });
        let files_focus = Signal::named(
            "tool panel file browser",
            if is_file_browser(&shared, selection) {
                selection
            } else {
                WorkspaceSelection::Pinned(Tab::Files)
            },
        );
        let chat_focus = Signal::named(
            "tool panel chat",
            if is_chat(&shared, selection) {
                selection
            } else {
                WorkspaceSelection::Pinned(Tab::Sinomo)
            },
        );

        let theme = shared.clone();
        let mut dock = DockWorkspace::new(state.clone())
            .name("Workspace panels")
            // A layout of one panel is named by its tab or button in the title bar.
            .lone_tab_header(false)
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
                    let builtin = matches!(close.active_layout(), LayoutId::Builtin(_));
                    if builtin && surfaces_on_screen(&close_state.snapshot()) == [panel] {
                        // A destination's layout always shows a surface. A custom layout
                        // closes with its last panel instead.
                        DockCloseAction::Keep
                    } else {
                        DockCloseAction::Hide
                    }
                }
                None => DockCloseAction::Hide,
            });
        let dock = WidgetPod::new(dock);
        let hint_shared = shared.clone();
        {
            let mut app = shared.borrow_mut();
            app.dock = Some(state.clone());
            app.dock_widget = Some(dock.id());
        }

        Self {
            shared,
            state,
            dock,
            open,
            selection,
            shown,
            layout: None,
            files_focus,
            chat_focus,
            drag: None,
            bounds: Rect::ZERO,
            empty_hint: WidgetPod::new(super::kit::muted_text(
                &hint_shared,
                sui::Label::new(
                    "This layout is empty. Add panels from the panel drawer, or drag them here.",
                ),
                super::kit::TextSize::Base,
            )),
            hint_size: Size::ZERO,
            empty: false,
        }
    }

    /// Every registered panel: the destinations, the tool panels, and the open tabs.
    fn panels(open: &[(WorkspaceTabId, String)]) -> Vec<DockPanelId> {
        Tab::ALL
            .into_iter()
            .map(|tab| panel_id(WorkspaceSelection::Pinned(tab)))
            .chain(ToolPanel::ALL.into_iter().map(ToolPanel::panel))
            .chain(
                open.iter()
                    .map(|(id, _)| panel_id(WorkspaceSelection::Open(*id))),
            )
            .collect()
    }

    /// Bring the dock in step with the open tabs, the active layout, and the selected surface.
    fn sync_from_app(&mut self, ctx: &mut MeasureCtx) {
        let tabs = ctx.observe(&self.shared.signals().workspace_tabs);
        let titles = ctx.observe(&self.shared.signals().workspace_titles);
        let layout = ctx.observe(&self.shared.signals().active_layout);
        let selection = ctx.observe(&self.shared.signals().workspace_selection);
        let drag = ctx.observe(&self.state.observe_tab_drag());
        if let Some(drag) = drag
            && self.drag.is_none()
        {
            let declared = self.shared.borrow_mut().panel_drag_origin.take();
            let from_screen = placed_on_screen(&self.state.snapshot(), drag.panel);
            let origin = declared.unwrap_or(self.shown.0);
            self.drag = Some(PanelDrag {
                panel: drag.panel,
                origin,
                origin_holds: declared.is_some() || from_screen,
                from_screen,
                opened: false,
                held_by_target: origin != self.shown.0 && from_screen,
                last: drag.position,
            });
        }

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
                    // The tab's layout decides where its panel goes.
                    let options = open_options(&self.shared, *id, title.clone());
                    match self.state.add_panel(panel, options, DockPlacement::Hidden) {
                        Ok(()) => self.open.push((*id, title)),
                        Err(error) => tracing::warn!(%error, "failed to add a workspace panel"),
                    }
                }
            }
        }
        if layout != self.shown {
            self.shown = layout;
            let panels = Self::panels(&self.open);
            let arrangement = arrangement_for(
                &self.shared,
                layout.0,
                &|panel| panels.contains(&panel),
                &panels,
            );
            let dragged = self.drag.map(|drag| drag.panel);
            if let Some(drag) = &mut self.drag {
                drag.opened = true;
                drag.held_by_target = placed_on_screen(&arrangement, drag.panel);
            }
            // A destination's layout always holds its own surface, unless it is the panel
            // being carried through.
            let home = match layout.0 {
                LayoutId::Builtin(tab) => Some(panel_id(WorkspaceSelection::Pinned(tab))),
                LayoutId::Custom(_) => None,
            }
            .filter(|home| !placed_on_screen(&arrangement, *home) && dragged != Some(*home));
            if let Err(error) = self.state.apply_snapshot(arrangement) {
                tracing::warn!(%error, "failed to show a layout");
            }
            if let Some(home) = home {
                show_surface(&self.state, home);
            }
            // The arrangement just shown is not a change the user made in the old layout.
            self.layout = None;
            self.selection = selection;
        }
        match (drag, self.drag) {
            (Some(drag), Some(_)) => {
                if let Some(followed) = &mut self.drag {
                    followed.last = drag.position;
                }
            }
            (None, Some(finished)) => {
                self.drag = None;
                self.finish_drag(finished);
            }
            _ => {}
        }
        let position = drag.map(|drag| drag.position);
        if self.shared.signals().panel_drag.get() != position {
            self.shared.signals().panel_drag.set(position);
        }
        if selection != self.selection {
            self.selection = selection;
            let panel = panel_id(selection);
            if placed_on_screen(&self.state.snapshot(), panel) {
                let _ = self.state.activate(panel);
            } else if layout.0 == Self::home_layout(selection) {
                // A destination's own layout always holds its surface.
                show_surface(&self.state, panel);
            }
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

    /// Settle a drag that has ended. The workspace has already docked or floated the panel
    /// in the layout on screen.
    fn finish_drag(&mut self, drag: PanelDrag) {
        let moved = self.shown.0 != drag.origin;
        // Released on the title bar rather than over the workspace.
        if !self.bounds.contains(drag.last) {
            if drag.opened && !(moved && drag.held_by_target) {
                // Dropped on the tab of the layout that opened for it: the panel joins that
                // layout where it would by default.
                if moved {
                    let _ = self.state.hide(drag.panel);
                    place_default(&self.state, drag.panel);
                } else if let Some(before) = self.layout.clone() {
                    // Carried away and back to its own layout: nothing changes.
                    let _ = self.state.apply_snapshot(before);
                }
            } else if (drag.opened || !drag.from_screen)
                && let Some(before) = self.layout.clone()
            {
                // Nothing to add: the layout already had the panel, or the panel never
                // reached the workspace.
                let _ = self.state.apply_snapshot(before);
            }
        }
        if moved
            && drag.origin_holds
            && !drag.held_by_target
            && placed_on_screen(&self.state.snapshot(), drag.panel)
        {
            // The panel moved: it leaves the layout it was dragged out of.
            self.shared.take_panel_from_layout(drag.origin, drag.panel);
        }
    }

    /// The layout a surface belongs to by default: a destination's built-in layout.
    fn home_layout(selection: WorkspaceSelection) -> LayoutId {
        match selection {
            WorkspaceSelection::Pinned(tab) => LayoutId::Builtin(tab),
            // An open tab's layout already places it; this never matches a built-in layout.
            WorkspaceSelection::Open(id) => LayoutId::Custom(u64::MAX - id.0),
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
        // The arrangement first shown for a layout is not a change the user made.
        let emptied = self
            .layout
            .as_ref()
            .is_some_and(|before| emptied_by(before, &layout));
        self.layout = Some(layout.clone());
        if emptied {
            // The user closed the panel that kept a custom layout open: the layout closes
            // with it.
            self.shared.close_active_custom_layout();
            return;
        }
        if let Some(selection) = next.and_then(selection_of)
            && selection != self.selection
        {
            self.selection = selection;
            // The surface is selected where it is; this does not open another layout.
            match selection {
                WorkspaceSelection::Pinned(tab) => {
                    self.shared.focus_tab(tab);
                }
                WorkspaceSelection::Open(id) => {
                    self.shared.focus_workspace_tab(id);
                }
            }
        }
    }
}

impl Drop for DockHost {
    fn drop(&mut self) {
        // The tabbed workspace shows exactly the selected surface again.
        {
            let mut app = self.shared.borrow_mut();
            app.dock = None;
            app.dock_widget = None;
            app.panel_drag_origin = None;
        }
        self.shared.signals().panel_drag.set(None);
        self.shared.set_docked_surfaces(None, Vec::new(), None);
    }
}

impl Widget for DockHost {
    fn measure(&mut self, ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        self.sync_from_app(ctx);
        let size = self.dock.measure(ctx, constraints);
        self.sync_to_app();
        self.empty = is_empty(&self.state.snapshot());
        self.hint_size = self.empty_hint.measure(
            ctx,
            Constraints::new(Size::ZERO, if self.empty { size } else { Size::ZERO }),
        );
        size
    }

    fn arrange(&mut self, ctx: &mut ArrangeCtx, bounds: Rect) {
        self.bounds = bounds;
        self.dock.arrange(ctx, bounds);
        let hint = self.hint_size;
        self.empty_hint.arrange(
            ctx,
            Rect::new(
                bounds.x() + ((bounds.width() - hint.width) / 2.0).max(0.0),
                bounds.y() + ((bounds.height() - hint.height) / 2.0).max(0.0),
                hint.width,
                hint.height,
            ),
        );
    }

    fn paint(&self, ctx: &mut PaintCtx) {
        self.dock.paint(ctx);
        if self.empty {
            self.empty_hint.paint(ctx);
        }
    }

    fn semantics(&self, ctx: &mut SemanticsCtx) {
        self.dock.semantics(ctx);
        if self.empty {
            self.empty_hint.semantics(ctx);
        }
    }

    fn visit_children(&self, visitor: &mut dyn WidgetPodVisitor) {
        visitor.visit(&self.dock);
        visitor.visit(&self.empty_hint);
    }

    fn visit_children_mut(&mut self, visitor: &mut dyn WidgetPodMutVisitor) {
        visitor.visit(&mut self.dock);
        visitor.visit(&mut self.empty_hint);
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

    /// The panels docked in the layout on screen, in layout order.
    fn docked(shared: &Shared) -> Vec<DockPanelId> {
        let state = shared.borrow().dock.clone().expect("docked workspace");
        layout_panels(&state.snapshot()).0
    }

    fn tool(tool: ToolPanel) -> DockPanelId {
        tool.panel()
    }

    #[test]
    fn each_destination_opens_its_own_layout() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        assert_eq!(shared.active_layout(), LayoutId::Builtin(Tab::Sinomo));
        assert_eq!(
            docked(&shared),
            [tool(ToolPanel::Conversations), pinned(Tab::Sinomo)]
        );

        shared.set_active_tab(Tab::Files);
        app.run_until_idle()?;
        assert_eq!(shared.active_layout(), LayoutId::Builtin(Tab::Files));
        assert_eq!(
            docked(&shared),
            [
                tool(ToolPanel::Places),
                pinned(Tab::Files),
                tool(ToolPanel::Inspector)
            ]
        );
        assert_eq!(visible(&shared), [WorkspaceSelection::Pinned(Tab::Files)]);

        shared.set_active_tab(Tab::Settings);
        app.run_until_idle()?;
        assert_eq!(docked(&shared), [pinned(Tab::Settings)]);
        assert!(shared.tab_visible(Tab::Settings));
        assert!(!shared.tab_visible(Tab::Files));
        Ok(())
    }

    #[test]
    fn a_layout_is_found_as_it_was_left_and_reset_restores_its_default() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        show_panel(&shared, DrawerPanel::Tool(ToolPanel::Logs));
        toggle_tool(&shared, ToolPanel::Conversations);
        app.run_until_idle()?;
        let changed = [pinned(Tab::Sinomo), tool(ToolPanel::Logs)];
        assert_eq!(docked(&shared), changed);

        shared.set_active_tab(Tab::Cluster);
        app.run_until_idle()?;
        assert_eq!(docked(&shared), [pinned(Tab::Cluster)]);
        shared.set_active_tab(Tab::Sinomo);
        app.run_until_idle()?;
        assert_eq!(docked(&shared), changed, "Chat is as it was left");

        shared.reset_layout(LayoutId::Builtin(Tab::Sinomo));
        app.run_until_idle()?;
        assert_eq!(
            docked(&shared),
            [tool(ToolPanel::Conversations), pinned(Tab::Sinomo)]
        );
        Ok(())
    }

    #[test]
    fn a_new_tab_opens_in_a_layout_of_its_own_and_closing_the_layout_closes_it() -> sui::Result<()>
    {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let tab = shared
            .new_workspace_tab(WorkspaceTabKind::Files)
            .expect("open a file browser tab");
        app.run_until_idle()?;
        let LayoutId::Custom(layout) = shared.active_layout() else {
            panic!("the new tab has a custom layout");
        };
        assert_eq!(shared.layout_tabs().len(), 1);
        assert_eq!(
            docked(&shared),
            [
                tool(ToolPanel::Places),
                open(tab.0),
                tool(ToolPanel::Inspector)
            ]
        );
        assert_eq!(visible(&shared), [WorkspaceSelection::Open(tab)]);

        // The destination's own layout is separate and untouched.
        shared.set_active_tab(Tab::Files);
        app.run_until_idle()?;
        assert!(!docked(&shared).contains(&open(tab.0)));

        assert!(shared.close_layout(layout));
        app.run_until_idle()?;
        assert!(shared.workspace_scope(tab).is_none(), "its tab closed too");
        assert!(shared.layout_tabs().is_empty());
        assert_eq!(shared.active_layout(), LayoutId::Builtin(Tab::Files));
        Ok(())
    }

    #[test]
    fn closing_a_custom_layouts_last_panel_closes_the_layout() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let tab = shared
            .new_workspace_tab(WorkspaceTabKind::Chat)
            .expect("open a chat tab");
        app.run_until_idle()?;
        // Conversations alone would describe nothing, so the layout goes with its chat.
        assert!(shared.close_workspace_tab(tab));
        app.run_until_idle()?;
        assert!(
            shared.layout_tabs().is_empty(),
            "a layout does not outlive its last surface and tab"
        );
        assert_eq!(shared.active_layout(), LayoutId::Builtin(Tab::Sinomo));
        Ok(())
    }

    #[test]
    fn a_panel_tab_selects_its_surface_without_leaving_the_layout() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        // Settings joins the Chat layout from the drawer and comes forward.
        show_panel(&shared, DrawerPanel::Surface(Tab::Settings));
        app.run_until_idle()?;
        assert_eq!(shared.active_tab(), Tab::Settings);
        assert_eq!(shared.active_layout(), LayoutId::Builtin(Tab::Sinomo));

        window
            .get_by_role(SemanticsRole::TabBar)
            .with_name("Docked panel tabs")
            .get_by_role(SemanticsRole::Button)
            .with_name("Chat")
            .click()?;
        app.run_until_idle()?;
        assert_eq!(shared.active_tab(), Tab::Sinomo);
        assert_eq!(shared.active_layout(), LayoutId::Builtin(Tab::Sinomo));
        assert_eq!(visible(&shared), [WorkspaceSelection::Pinned(Tab::Sinomo)]);
        Ok(())
    }

    #[test]
    fn layouts_survive_a_restart_with_their_tabs() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let tab = shared
            .new_workspace_tab(WorkspaceTabKind::Chat)
            .expect("open a chat tab");
        app.run_until_idle()?;
        show_panel(&shared, DrawerPanel::Tool(ToolPanel::Logs));
        app.run_until_idle()?;
        let arranged = docked(&shared);
        assert!(arranged.contains(&tool(ToolPanel::Logs)));

        let (_, snapshot) = crate::restoration::capture(&shared).expect("capture");
        let bytes = serde_json::to_vec(&snapshot).expect("serialize");
        let restored = docked_shared();
        restored.restore_workspace_tabs(serde_json::from_slice(&bytes).expect("deserialize"));
        let restored_app = shell_app(&restored)?;
        restored_app.run_until_idle()?;

        let tabs = restored.signals().workspace_tabs.get();
        assert_eq!(tabs.len(), 1);
        let expected: Vec<DockPanelId> = arranged
            .iter()
            .map(|panel| {
                if *panel == open(tab.0) {
                    open(tabs[0].0)
                } else {
                    *panel
                }
            })
            .collect();
        assert_eq!(docked(&restored), expected);
        assert_eq!(restored.layout_tabs().len(), 1);
        Ok(())
    }

    #[test]
    fn the_logs_panel_keeps_cluster_logs_on_screen_beside_another_surface() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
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

        toggle_tool(&shared, ToolPanel::Logs);
        app.run_until_idle()?;
        assert!(!shared.tool_visible(ToolPanel::Logs));
        assert!(!crate::ui::cluster::observation_visible(&shared));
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
        assert_eq!(shared.signals().workspace_mode.get(), WorkspaceMode::Tabs);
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

    #[test]
    fn the_title_bar_closes_layouts_resets_presets_and_opens_the_panel_drawer() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let window = app.main_window()?;

        // The brand icon lists every panel; choosing one adds it to the layout on screen.
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("Panels")
            .click()?;
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("Cluster logs")
            .click()?;
        app.run_until_idle()?;
        assert!(docked(&shared).contains(&tool(ToolPanel::Logs)));

        // A destination's context menu puts its layout back.
        let chat = window
            .get_by_role(SemanticsRole::Button)
            .with_description("Pinned Chat tab");
        let bounds = window
            .snapshot()?
            .accessibility
            .nodes
            .iter()
            .find(|node| node.description.as_deref() == Some("Pinned Chat tab"))
            .expect("the Chat destination")
            .bounds;
        let point = sui::Point::new(
            bounds.x() + bounds.width() / 2.0,
            bounds.y() + bounds.height() / 2.0,
        );
        for kind in [sui::PointerEventKind::Down, sui::PointerEventKind::Up] {
            let mut pointer = sui::PointerEvent::new(kind, point);
            pointer.button = Some(sui::PointerButton::Secondary);
            chat.dispatch_event(Event::Pointer(pointer))?;
        }
        window
            .get_by_role(SemanticsRole::MenuItem)
            .with_name("Reset layout")
            .click()?;
        app.run_until_idle()?;
        assert_eq!(
            docked(&shared),
            [tool(ToolPanel::Conversations), pinned(Tab::Sinomo)]
        );

        // A layout's title-bar tab closes the layout and the tab opened in it.
        shared.new_workspace_tab(WorkspaceTabKind::Chat);
        app.run_until_idle()?;
        assert_eq!(shared.layout_tabs().len(), 1);
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("Close New chat tab")
            .click()?;
        app.run_until_idle()?;
        assert!(shared.layout_tabs().is_empty());
        assert!(shared.workspace_scopes().is_empty());
        Ok(())
    }

    /// The bounds of the node a predicate picks, in window coordinates.
    fn node_bounds(
        window: &sui_testing::TestWindow,
        what: &str,
        pick: impl Fn(&sui::SemanticsNode) -> bool,
    ) -> sui::Result<Rect> {
        Ok(window
            .snapshot()?
            .accessibility
            .nodes
            .iter()
            .find(|node| pick(node))
            .unwrap_or_else(|| panic!("no node for {what}"))
            .bounds)
    }

    fn center(bounds: Rect) -> sui::Point {
        sui::Point::new(
            bounds.x() + bounds.width() / 2.0,
            bounds.y() + bounds.height() / 2.0,
        )
    }

    fn pointer(
        window: &sui_testing::TestWindow,
        kind: sui::PointerEventKind,
        position: sui::Point,
    ) -> sui::Result<()> {
        let mut pointer = sui::PointerEvent::new(kind, position);
        pointer.button = Some(sui::PointerButton::Primary);
        if kind != sui::PointerEventKind::Up {
            pointer.buttons.insert(sui::PointerButton::Primary);
        }
        window.root().dispatch_event(Event::Pointer(pointer))
    }

    /// The tab of a docked panel, by its title.
    fn dock_tab(window: &sui_testing::TestWindow, title: &str) -> sui::Result<Rect> {
        let bar = node_bounds(window, "the docked panel tabs", |node| {
            node.name.as_deref() == Some("Docked panel tabs")
        })?;
        node_bounds(window, title, |node| {
            node.role == SemanticsRole::Button
                && node.name.as_deref() == Some(title)
                && node.bounds.y() >= bar.y() - 0.5
        })
    }

    fn dock_tab_bars(window: &sui_testing::TestWindow) -> sui::Result<usize> {
        Ok(window
            .snapshot()?
            .accessibility
            .nodes
            .iter()
            .filter(|node| node.name.as_deref() == Some("Docked panel tabs"))
            .count())
    }

    #[test]
    fn a_layout_of_one_panel_shows_no_panel_tabs() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        // Chat stands beside its Conversations, so both have tabs.
        assert!(dock_tab_bars(&window)? > 0);

        shared.set_active_tab(Tab::Settings);
        app.run_until_idle()?;
        assert_eq!(docked(&shared), [pinned(Tab::Settings)]);
        assert_eq!(dock_tab_bars(&window)?, 0);

        // A second panel brings the tabs back.
        show_panel(&shared, DrawerPanel::Tool(ToolPanel::Logs));
        app.run_until_idle()?;
        assert!(dock_tab_bars(&window)? > 0);
        Ok(())
    }

    #[test]
    fn a_panel_held_over_another_layout_opens_it_and_moves_there() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        let chat_tab = dock_tab(&window, "Chat")?;
        let files_button = node_bounds(&window, "the Files destination", |node| {
            node.description.as_deref() == Some("Pinned Files tab")
        })?;

        pointer(&window, sui::PointerEventKind::Down, center(chat_tab))?;
        pointer(&window, sui::PointerEventKind::Move, center(files_button))?;
        app.run_until_idle()?;
        // Passing over the button is not enough; the panel has to rest there.
        assert_eq!(shared.active_layout(), LayoutId::Builtin(Tab::Sinomo));
        app.advance_time(0.5)?;
        app.run_until_idle()?;
        assert_eq!(shared.active_layout(), LayoutId::Builtin(Tab::Files));
        assert!(!docked(&shared).contains(&pinned(Tab::Sinomo)));

        // Dropped at the right edge of the workspace, it docks there.
        let edge = sui::Point::new(1270.0, 400.0);
        pointer(&window, sui::PointerEventKind::Move, edge)?;
        pointer(&window, sui::PointerEventKind::Up, edge)?;
        app.run_until_idle()?;
        assert_eq!(docked(&shared).last(), Some(&pinned(Tab::Sinomo)));
        assert_eq!(shared.signals().panel_drag.get(), None);

        // It left the layout it came from, which shows its own surface again when opened.
        let left = shared
            .layout_arrangement(LayoutId::Builtin(Tab::Sinomo))
            .expect("the Chat layout was rearranged");
        assert!(surfaces_in(&left).is_empty());
        shared.set_active_tab(Tab::Sinomo);
        app.run_until_idle()?;
        assert!(docked(&shared).contains(&pinned(Tab::Sinomo)));
        Ok(())
    }

    #[test]
    fn a_panel_dropped_on_a_layout_tab_joins_that_layout() -> sui::Result<()> {
        let shared = docked_shared();
        shared.new_workspace_tab(WorkspaceTabKind::Files);
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        let LayoutId::Custom(folder_layout) = shared.active_layout() else {
            panic!("a new tab opens in a layout of its own");
        };
        shared.set_active_tab(Tab::Sinomo);
        app.run_until_idle()?;

        let conversations = dock_tab(&window, "Conversations")?;
        let layout_tab = node_bounds(&window, "the layout tab", |node| {
            // The tab's close button sits inside the tab.
            node.name
                .as_deref()
                .is_some_and(|name| name.starts_with("Close ") && name.ends_with(" tab"))
        })?;
        pointer(&window, sui::PointerEventKind::Down, center(conversations))?;
        pointer(&window, sui::PointerEventKind::Move, center(layout_tab))?;
        app.run_until_idle()?;
        app.advance_time(0.5)?;
        app.run_until_idle()?;
        assert_eq!(shared.active_layout(), LayoutId::Custom(folder_layout));
        pointer(&window, sui::PointerEventKind::Up, center(layout_tab))?;
        app.run_until_idle()?;

        // Docked with the layout's panels rather than left floating under the title bar.
        assert!(docked(&shared).contains(&tool(ToolPanel::Conversations)));
        let state = shared.borrow().dock.clone().expect("docked workspace");
        assert!(state.snapshot().floating.is_empty());
        let left = shared
            .layout_arrangement(LayoutId::Builtin(Tab::Sinomo))
            .expect("the Chat layout was rearranged");
        assert!(tools_in(&left).is_empty());
        Ok(())
    }

    #[test]
    fn a_panel_drags_out_of_the_drawer_into_the_workspace() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("Panels")
            .click()?;
        app.run_until_idle()?;
        let row = node_bounds(&window, "the Cluster logs row", |node| {
            node.role == SemanticsRole::Button && node.name.as_deref() == Some("Cluster logs")
        })?;
        let start = center(row);

        pointer(&window, sui::PointerEventKind::Down, start)?;
        pointer(
            &window,
            sui::PointerEventKind::Move,
            sui::Point::new(start.x + 20.0, start.y + 20.0),
        )?;
        app.run_until_idle()?;
        assert!(shared.signals().panel_drag.get().is_some());
        let bottom = sui::Point::new(640.0, 700.0);
        pointer(&window, sui::PointerEventKind::Move, bottom)?;
        pointer(&window, sui::PointerEventKind::Up, bottom)?;
        app.run_until_idle()?;
        assert!(docked(&shared).contains(&tool(ToolPanel::Logs)));

        // A drag that never reaches the workspace leaves the panel in the drawer.
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("Panels")
            .click()?;
        app.run_until_idle()?;
        let row = node_bounds(&window, "the Evolution row", |node| {
            node.role == SemanticsRole::Button
                && node.name.as_deref() == Some("Evolution")
                && node.description.as_deref()
                    == Some("Show this panel, or drag it into the workspace")
        })?;
        let start = center(row);
        let aside = sui::Point::new(start.x + 20.0, start.y);
        pointer(&window, sui::PointerEventKind::Down, start)?;
        pointer(&window, sui::PointerEventKind::Move, aside)?;
        app.run_until_idle()?;
        let title_bar = sui::Point::new(640.0, 20.0);
        pointer(&window, sui::PointerEventKind::Move, title_bar)?;
        pointer(&window, sui::PointerEventKind::Up, title_bar)?;
        app.run_until_idle()?;
        assert!(!docked(&shared).contains(&pinned(Tab::Evolution)));
        let state = shared.borrow().dock.clone().expect("docked workspace");
        assert!(state.snapshot().floating.is_empty());
        Ok(())
    }

    #[test]
    fn a_single_panel_layout_drags_by_its_title_bar_tab() -> sui::Result<()> {
        let shared = docked_shared();
        shared.new_workspace_tab(WorkspaceTabKind::Files);
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        let LayoutId::Custom(folder_layout) = shared.active_layout() else {
            panic!("a new tab opens in a layout of its own");
        };
        // Without its side panels the folder is the layout's only panel, so it has no
        // panel tab of its own.
        toggle_tool(&shared, ToolPanel::Places);
        toggle_tool(&shared, ToolPanel::Inspector);
        app.run_until_idle()?;
        assert!(shared.lone_layout_panel(folder_layout).is_some());
        assert_eq!(dock_tab_bars(&window)?, 0);
        shared.set_active_tab(Tab::Sinomo);
        app.run_until_idle()?;

        let close = node_bounds(&window, "the layout tab", |node| {
            node.name
                .as_deref()
                .is_some_and(|name| name.starts_with("Close ") && name.ends_with(" tab"))
        })?;
        // The tab's label, left of its close button.
        let label = sui::Point::new(close.x() - 30.0, center(close).y);
        pointer(&window, sui::PointerEventKind::Down, label)?;
        pointer(
            &window,
            sui::PointerEventKind::Move,
            sui::Point::new(label.x, label.y + 30.0),
        )?;
        app.run_until_idle()?;
        assert!(shared.signals().panel_drag.get().is_some());
        let edge = sui::Point::new(1270.0, 400.0);
        pointer(&window, sui::PointerEventKind::Move, edge)?;
        pointer(&window, sui::PointerEventKind::Up, edge)?;
        app.run_until_idle()?;

        // The folder is now a panel of the Chat layout, and its own layout is gone.
        assert_eq!(shared.active_layout(), LayoutId::Builtin(Tab::Sinomo));
        assert!(docked(&shared).last().is_some_and(|panel| matches!(
            selection_of(*panel),
            Some(WorkspaceSelection::Open(_))
        )));
        assert!(shared.layout_tabs().is_empty());
        assert_eq!(shared.workspace_scopes().len(), 1);
        Ok(())
    }

    #[test]
    fn a_plain_click_on_a_layout_tab_still_opens_the_layout() -> sui::Result<()> {
        let shared = docked_shared();
        shared.new_workspace_tab(WorkspaceTabKind::Files);
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        let layout = shared.active_layout();
        shared.set_active_tab(Tab::Sinomo);
        app.run_until_idle()?;

        let close = node_bounds(&window, "the layout tab", |node| {
            node.name
                .as_deref()
                .is_some_and(|name| name.starts_with("Close ") && name.ends_with(" tab"))
        })?;
        let label = sui::Point::new(close.x() - 30.0, center(close).y);
        pointer(&window, sui::PointerEventKind::Down, label)?;
        pointer(&window, sui::PointerEventKind::Up, label)?;
        app.run_until_idle()?;
        assert_eq!(shared.active_layout(), layout);
        Ok(())
    }

    #[test]
    fn the_panel_drawer_works_from_the_keyboard() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        let key = |name: &str| -> sui::Result<()> {
            for state in [sui::KeyState::Pressed, sui::KeyState::Released] {
                window
                    .root()
                    .dispatch_event(Event::Keyboard(sui::KeyboardEvent::new(name, state)))?;
            }
            app.run_until_idle()
        };

        // Opened by its command, the drawer takes the keyboard.
        shared.signals().panel_drawer_open.set(true);
        app.run_until_idle()?;
        app.pump_frames(2)?;
        app.run_until_idle()?;
        key("End")?;
        key("Enter")?;
        assert!(docked(&shared).contains(&tool(ToolPanel::Logs)));
        assert!(!shared.signals().panel_drawer_open.get());

        shared.signals().panel_drawer_open.set(true);
        app.run_until_idle()?;
        app.pump_frames(2)?;
        app.run_until_idle()?;
        // The first press chooses the first row.
        key("ArrowDown")?;
        key("ArrowDown")?;
        key("ArrowDown")?;
        key(" ")?;
        assert!(docked(&shared).contains(&pinned(Tab::Evolution)));
        Ok(())
    }

    #[test]
    fn an_empty_layout_stays_open_until_its_last_panel_is_closed() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("New tab")
            .click()?;
        window
            .get_by_role(SemanticsRole::MenuItem)
            .with_name("Empty layout")
            .click()?;
        app.run_until_idle()?;

        let layout = shared.active_layout();
        assert!(matches!(layout, LayoutId::Custom(_)));
        assert!(docked(&shared).is_empty());
        assert_eq!(
            shared
                .layout_tabs()
                .iter()
                .map(|(_, title)| title.as_str())
                .collect::<Vec<_>>(),
            ["New layout"]
        );
        let hint = "This layout is empty. Add panels from the panel drawer, or drag them here.";
        assert!(window.get_by_text(hint).count()? > 0);

        // It is filled from the drawer, and a tool panel alone is enough to keep it.
        show_panel(&shared, DrawerPanel::Tool(ToolPanel::Logs));
        app.run_until_idle()?;
        assert_eq!(docked(&shared), [tool(ToolPanel::Logs)]);
        assert_eq!(shared.layout_tabs()[0].1, "Cluster logs");
        assert_eq!(window.get_by_text(hint).count()?, 0);

        // It is found as it was left.
        shared.set_active_tab(Tab::Settings);
        app.run_until_idle()?;
        shared.open_layout(layout);
        app.run_until_idle()?;
        assert_eq!(shared.active_layout(), layout);
        assert_eq!(docked(&shared), [tool(ToolPanel::Logs)]);

        // Closing its last panel closes it.
        toggle_tool(&shared, ToolPanel::Logs);
        app.run_until_idle()?;
        assert!(shared.layout_tabs().is_empty());
        assert!(matches!(shared.active_layout(), LayoutId::Builtin(_)));
        Ok(())
    }

    /// Writes the docked workspace to `$SINOMO_APP_SHOTS` (default: the temp directory).
    #[test]
    #[ignore = "writes screenshots for visual inspection"]
    fn capture_docked_workspace() -> sui::Result<()> {
        let dir = std::env::var("SINOMO_APP_SHOTS")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir());
        let capture = |shared: &Shared, name: &str| -> sui::Result<()> {
            let app = shell_app(shared)?;
            let path = dir.join(format!("sinomo-app-layout-{name}.png"));
            app.main_window()?.capture_screenshot()?.write_png(&path)?;
            println!("wrote {}", path.display());
            Ok(())
        };
        let shared = docked_shared();
        shared.set_theme_mode(crate::theme::AppThemeMode::Dark);
        capture(&shared, "chat")?;

        let shared = docked_shared();
        shared.set_theme_mode(crate::theme::AppThemeMode::Light);
        shared.set_active_tab(Tab::Files);
        capture(&shared, "files")?;

        let shared = docked_shared();
        shared.set_theme_mode(crate::theme::AppThemeMode::Dark);
        shared.set_active_tab(Tab::Settings);
        shared.new_workspace_tab(WorkspaceTabKind::Chat);
        shared.new_workspace_tab(WorkspaceTabKind::Files);
        shared.set_active_tab(Tab::Settings);
        capture(&shared, "settings-with-tabs")?;

        let shared = docked_shared();
        shared.set_theme_mode(crate::theme::AppThemeMode::Dark);
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("Panels")
            .click()?;
        app.run_until_idle()?;
        let row = node_bounds(&window, "the Cluster logs row", |node| {
            node.name.as_deref() == Some("Cluster logs")
        })?;
        pointer(&window, sui::PointerEventKind::Move, center(row))?;
        app.advance_time(0.5)?;
        app.run_until_idle()?;
        let path = dir.join("sinomo-app-layout-drawer.png");
        window.capture_screenshot()?.write_png(&path)?;
        println!("wrote {}", path.display());

        let shared = docked_shared();
        shared.set_theme_mode(crate::theme::AppThemeMode::Dark);
        let app = shell_app(&shared)?;
        shared.new_empty_layout();
        app.run_until_idle()?;
        let path = dir.join("sinomo-app-layout-empty.png");
        app.main_window()?.capture_screenshot()?.write_png(&path)?;
        println!("wrote {}", path.display());

        // A panel held over another layout's button, before that layout opens.
        let shared = docked_shared();
        shared.set_theme_mode(crate::theme::AppThemeMode::Dark);
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        let chat_tab = dock_tab(&window, "Chat")?;
        let files_button = node_bounds(&window, "the Files destination", |node| {
            node.description.as_deref() == Some("Pinned Files tab")
        })?;
        pointer(&window, sui::PointerEventKind::Down, center(chat_tab))?;
        pointer(&window, sui::PointerEventKind::Move, center(files_button))?;
        app.run_until_idle()?;
        let path = dir.join("sinomo-app-layout-drag-hover.png");
        window.capture_screenshot_now()?.write_png(&path)?;
        println!("wrote {}", path.display());
        Ok(())
    }
}
