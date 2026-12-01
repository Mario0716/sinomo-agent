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
//! Agents and Conversations; the file browser has Locations, Selection info and File tasks. A
//! tool panel of a chat or file browser follows the one that was selected last, so one set
//! serves every layout. Tool panels are never the selected surface.
//!
//! Cluster is tool panels only. Each of its sections is a panel, and the Cluster destination's
//! layout is those panels in one group, so two sections can be put side by side or a section
//! can be shown beside a chat. The tabbed workspace still shows Cluster as one surface.
//!
//! A layout that shows a single panel gives it the whole workspace without a tab header: the
//! layout's own tab or destination button already names it.
//!
//! Panels travel by ordinary drag and drop in one drag scope shared by the workspace, the panel
//! drawer, and the title bar. A panel's tab, a drawer row, or the tab of a layout that holds a
//! single panel starts a drag; the workspace, a layout's tab, and a destination's button take
//! the drop. A tab or button a drag rests on opens its layout, so the panel can be dropped
//! inside. [`PanelDrag`] follows one drag so that a panel which ends up in another layout
//! leaves the one it came from.
//!
//! Arrangements are restored with the workspace. Open tabs get new identities on each launch,
//! so a saved arrangement names them by position.

use sui::{
    ArrangeCtx, Constraints, DockCloseAction, DockNode, DockPanelId, DockPanelOptions,
    DockPlacement, DockWorkspace, DockWorkspaceSnapshot, DockWorkspaceState, DockZone, IconGlyph,
    MeasureCtx, PaintCtx, Rect, SemanticsCtx, Signal, Size, Widget, WidgetPod, WidgetPodMutVisitor,
    WidgetPodVisitor,
};

use super::cluster::ClusterSubview;
use super::{chat, cluster, evolution, files, settings};
use crate::state::{
    LayoutId, MODULE_PANEL_BASE, MODULE_PANEL_END, Shared, Tab, WorkspaceSelection, WorkspaceTabId,
    WorkspaceTabKind,
};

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
    /// A chat's conversation list.
    Conversations,
    /// A chat's agents.
    Agents,
    /// The file browser's task queue.
    Tasks,
    /// One section of the cluster.
    Cluster(ClusterSubview),
}

impl ToolPanel {
    #[cfg(test)]
    pub(crate) const LOGS: Self = Self::Cluster(ClusterSubview::Logs);

    pub(crate) const ALL: [Self; 11] = [
        Self::Agents,
        Self::Conversations,
        Self::Places,
        Self::Inspector,
        Self::Tasks,
        Self::Cluster(ClusterSubview::Overview),
        Self::Cluster(ClusterSubview::Explore),
        Self::Cluster(ClusterSubview::Topology),
        Self::Cluster(ClusterSubview::Activity),
        Self::Cluster(ClusterSubview::Logs),
        Self::Cluster(ClusterSubview::Usage),
    ];

    /// The name the panel drawer and the command palette list the panel under.
    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Places => "Locations",
            Self::Inspector => "Selection info",
            Self::Conversations => "Conversations",
            Self::Agents => "Agents",
            Self::Tasks => "File tasks",
            Self::Cluster(ClusterSubview::Overview) => "Cluster overview",
            Self::Cluster(ClusterSubview::Explore) => "Metric explorer",
            Self::Cluster(ClusterSubview::Topology) => "Cluster topology",
            Self::Cluster(ClusterSubview::Activity) => "Cluster activity",
            Self::Cluster(ClusterSubview::Logs) => "Cluster logs",
            Self::Cluster(ClusterSubview::Usage) => "Cluster usage",
        }
    }

    /// The name on the panel's own tab. A Cluster section keeps the short name it has in
    /// Cluster's section bar, since the sections usually sit side by side.
    fn tab_title(self) -> &'static str {
        match self {
            Self::Cluster(section) => section.title(),
            _ => self.title(),
        }
    }

    fn panel(self) -> DockPanelId {
        DockPanelId::new(
            TOOL_PANEL_BASE
                + match self {
                    Self::Places => 0,
                    Self::Inspector => 1,
                    Self::Conversations => 2,
                    Self::Cluster(ClusterSubview::Logs) => 3,
                    Self::Agents => 4,
                    Self::Tasks => 5,
                    Self::Cluster(ClusterSubview::Overview) => 6,
                    Self::Cluster(ClusterSubview::Explore) => 7,
                    Self::Cluster(ClusterSubview::Topology) => 8,
                    Self::Cluster(ClusterSubview::Activity) => 9,
                    Self::Cluster(ClusterSubview::Usage) => 10,
                },
        )
    }

    /// What the panel describes: the chat or the file browser that was selected last, or
    /// nothing that changes with the selection.
    fn follows(self) -> Option<WorkspaceTabKind> {
        match self {
            Self::Conversations | Self::Agents => Some(WorkspaceTabKind::Chat),
            Self::Places | Self::Inspector | Self::Tasks => Some(WorkspaceTabKind::Files),
            Self::Cluster(_) => None,
        }
    }

    fn of(panel: DockPanelId) -> Option<Self> {
        Self::ALL.into_iter().find(|tool| tool.panel() == panel)
    }

    /// The side of the workspace the panel docks to when it is shown.
    fn zone(self) -> DockZone {
        match self {
            Self::Places | Self::Conversations | Self::Agents => DockZone::Left,
            Self::Inspector | Self::Tasks => DockZone::Right,
            Self::Cluster(ClusterSubview::Logs) => DockZone::Bottom,
            Self::Cluster(_) => DockZone::Right,
        }
    }

    /// The share of the workspace the panel takes when it is first docked to its side.
    fn share(self) -> f32 {
        match self {
            Self::Cluster(ClusterSubview::Logs) => 0.34,
            Self::Cluster(_) => 0.45,
            _ => TOOL_PANEL_SHARE,
        }
    }

    /// The panels this one joins as a tab when one of them is already docked: the others on
    /// its side. Cluster's sections keep to themselves.
    fn neighbors(self) -> Vec<DockPanelId> {
        let cluster = |tool: Self| matches!(tool, Self::Cluster(_));
        Self::ALL
            .into_iter()
            .filter(|other| {
                *other != self && other.zone() == self.zone() && cluster(*other) == cluster(self)
            })
            .map(Self::panel)
            .collect()
    }

    fn options(self) -> DockPanelOptions {
        DockPanelOptions::new(self.tab_title())
            .icon(match self {
                Self::Places => IconGlyph::Storage,
                Self::Inspector => IconGlyph::FileText,
                Self::Conversations => IconGlyph::History,
                Self::Agents => IconGlyph::Sparkles,
                Self::Tasks => IconGlyph::Hourglass,
                Self::Cluster(ClusterSubview::Overview) => IconGlyph::LayoutDashboard,
                Self::Cluster(ClusterSubview::Explore) => IconGlyph::Search,
                Self::Cluster(ClusterSubview::Topology) => IconGlyph::Workflow,
                Self::Cluster(ClusterSubview::Activity) => IconGlyph::Monitor,
                Self::Cluster(ClusterSubview::Logs) => IconGlyph::Newspaper,
                Self::Cluster(ClusterSubview::Usage) => IconGlyph::Storage,
            })
            .closable(true)
            .min_size(Size::new(180.0, 160.0))
    }
}

/// Whether a destination is a panel of the docked workspace. Chat is its layout's chat tabs
/// and Cluster is its section panels, so neither has a surface of its own there.
pub(crate) fn has_surface(tab: Tab) -> bool {
    !matches!(tab, Tab::Sinomo | Tab::Cluster)
}

fn module_options(title: String) -> DockPanelOptions {
    DockPanelOptions::new(title)
        .icon(IconGlyph::Blocks)
        .closable(true)
        .min_size(Size::new(180.0, 160.0))
}

/// The module panel a dock identity names, if it is one.
fn module_panel(panel: DockPanelId) -> Option<u64> {
    (MODULE_PANEL_BASE..MODULE_PANEL_END)
        .contains(&panel.get())
        .then(|| panel.get())
}

/// Whether an arrangement shows a module panel, docked or floating.
pub(crate) fn places(arrangement: &DockWorkspaceSnapshot, panel: u64) -> bool {
    placed_on_screen(arrangement, DockPanelId::new(panel))
}

/// Whether a panel identity below the open tabs names a destination or a tool panel. Chat and
/// Cluster are not destinations with a surface: a layout saved when they had one drops that
/// panel. The Chat layout takes a chat tab in its place, and [`upgrade_saved`] puts Cluster's
/// sections where its surface was.
fn fixed_panel(panel: DockPanelId) -> bool {
    ToolPanel::of(panel).is_some()
        || module_panel(panel).is_some()
        || matches!(
            selection_of(panel),
            Some(WorkspaceSelection::Pinned(tab)) if has_surface(tab)
        )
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

/// The current chat's surface, which the Conversations panel describes when no chat is
/// selected.
fn current_chat(shared: &Shared) -> WorkspaceSelection {
    shared
        .borrow()
        .current_chat_id()
        .map(WorkspaceSelection::Open)
        .unwrap_or(WorkspaceSelection::Pinned(Tab::Sinomo))
}

fn is_chat(shared: &Shared, surface: WorkspaceSelection) -> bool {
    match surface {
        WorkspaceSelection::Pinned(_) => false,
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
    if let ToolPanel::Cluster(section) = tool {
        // The cluster has one of each section; they follow no tab.
        return Some(WidgetPod::new(cluster::section_panel(
            shared.root_scope(),
            section,
        )));
    }
    Some(WidgetPod::new(sui::RebuildOnChange::key_from(
        focus.clone(),
        move |focus| {
            let scope = focus_scope(&shared, *focus);
            match tool {
                ToolPanel::Places => WidgetPod::new(files::places_panel(scope)),
                ToolPanel::Inspector => WidgetPod::new(files::inspector_panel(scope)),
                ToolPanel::Tasks => WidgetPod::new(files::tasks_panel(scope)),
                ToolPanel::Conversations => WidgetPod::new(chat::sidebar_panel(scope)),
                ToolPanel::Agents => WidgetPod::new(chat::agents_panel(scope)),
                ToolPanel::Cluster(section) => {
                    WidgetPod::new(cluster::section_panel(scope, section))
                }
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

/// Put `with` in the place of `panel` among a group's tabs.
fn replace_tab(
    panels: &mut Vec<DockPanelId>,
    active: &mut DockPanelId,
    panel: DockPanelId,
    with: &[DockPanelId],
) {
    let Some(at) = panels.iter().position(|other| *other == panel) else {
        return;
    };
    if with.is_empty() {
        // The group keeps the panel until `rewrite_layout` drops it with the rest it does
        // not know.
        return;
    }
    panels.splice(at..=at, with.iter().copied());
    if *active == panel {
        *active = with[0];
    }
}

fn replace_in_node(node: &mut DockNode, panel: DockPanelId, with: &[DockPanelId]) {
    match node {
        DockNode::Empty => {}
        DockNode::Tabs { panels, active } => replace_tab(panels, active, panel, with),
        DockNode::Split { first, second, .. } => {
            replace_in_node(first, panel, with);
            replace_in_node(second, panel, with);
        }
    }
}

/// Split the group that holds `neighbor` so that `panel` sits above it.
fn stack_above(node: DockNode, neighbor: DockPanelId, panel: DockPanelId) -> DockNode {
    match node {
        DockNode::Tabs { panels, active } if panels.contains(&neighbor) => DockNode::split(
            sui::Axis::Vertical,
            AGENTS_SHARE,
            single(panel),
            DockNode::Tabs { panels, active },
        ),
        DockNode::Split {
            axis,
            fraction,
            first,
            second,
        } => DockNode::Split {
            axis,
            fraction,
            first: Box::new(stack_above(*first, neighbor, panel)),
            second: Box::new(stack_above(*second, neighbor, panel)),
        },
        other => other,
    }
}

/// Bring a saved arrangement up to the panels there are now. Where it placed Cluster as one
/// surface it gets Cluster's sections. Where it docked Conversations and knows nothing of an
/// Agents panel, it was saved when Conversations held the agents, so Agents goes above it.
pub(crate) fn upgrade_saved(mut saved: DockWorkspaceSnapshot) -> DockWorkspaceSnapshot {
    let cluster = panel_id(WorkspaceSelection::Pinned(Tab::Cluster));
    if placed_on_screen(&saved, cluster) {
        let sections: Vec<DockPanelId> = ClusterSubview::ALL
            .into_iter()
            .map(|section| ToolPanel::Cluster(section).panel())
            .filter(|section| !placed_on_screen(&saved, *section))
            .collect();
        saved.hidden.retain(|hidden| !sections.contains(hidden));
        replace_in_node(&mut saved.root, cluster, &sections);
        for group in &mut saved.floating {
            replace_tab(&mut group.panels, &mut group.active, cluster, &sections);
        }
    }
    let agents = ToolPanel::Agents.panel();
    let conversations = ToolPanel::Conversations.panel();
    if !placed(&saved, agents) && layout_panels(&saved).0.contains(&conversations) {
        saved.root = stack_above(std::mem::take(&mut saved.root), conversations, agents);
    }
    saved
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
    dock_side(
        state,
        tool.panel(),
        tool.zone(),
        tool.share(),
        &tool.neighbors(),
    );
}

/// Where a module panel docks when it is first shown: a chat's panel under the chat, a
/// workspace panel at the right.
fn module_zone(follows_chat: bool) -> DockZone {
    if follows_chat {
        DockZone::Bottom
    } else {
        DockZone::Right
    }
}

/// Dock a module panel to its side, beside the module panels already there.
fn dock_module(shared: &Shared, state: &DockWorkspaceState, panel: u64) {
    let (zone, neighbors) = {
        let app = shared.borrow();
        let Some(this) = app.modules.panel(panel) else {
            return;
        };
        let zone = module_zone(this.follows_chat);
        let neighbors = app
            .modules
            .panels
            .iter()
            .filter(|other| other.panel != panel && module_zone(other.follows_chat) == zone)
            .map(|other| DockPanelId::new(other.panel))
            .collect::<Vec<_>>();
        (zone, neighbors)
    };
    let share = if zone == DockZone::Bottom { 0.34 } else { 0.3 };
    dock_side(state, DockPanelId::new(panel), zone, share, &neighbors);
}

/// Dock a panel to a side of the workspace at a share of its size, or beside one of
/// `neighbors` that is already docked.
fn dock_side(
    state: &DockWorkspaceState,
    panel: DockPanelId,
    zone: DockZone,
    share: f32,
    neighbors: &[DockPanelId],
) {
    let (docked, _) = layout_panels(&state.snapshot());
    let neighbor = neighbors
        .iter()
        .copied()
        .find(|other| docked.contains(other));
    if let Some(neighbor) = neighbor {
        if let Err(error) = state.dock(panel, neighbor, DockZone::Center) {
            tracing::warn!(%error, "failed to show a tool panel");
        }
        return;
    }
    if let Err(error) = state.dock_to_root(panel, zone) {
        tracing::warn!(%error, "failed to show a tool panel");
        return;
    }
    let mut layout = state.snapshot();
    if let DockNode::Split {
        fraction, first, ..
    } = &mut layout.root
    {
        let tool_first = matches!(&**first, DockNode::Tabs { panels, .. } if *panels == [panel]);
        *fraction = if tool_first { share } else { 1.0 - share };
        let _ = state.apply_snapshot(layout);
    }
}

/// Put a panel where the layout on screen would put it by default: a surface among the
/// surfaces, a tool panel at its side.
fn place_default(shared: &Shared, state: &DockWorkspaceState, panel: DockPanelId) {
    match (ToolPanel::of(panel), module_panel(panel)) {
        (Some(tool), _) => dock_tool(state, tool),
        (None, Some(module)) => dock_module(shared, state, module),
        (None, None) => show_surface(state, panel),
    }
}

/// The panels an arrangement shows or keeps behind another tab, docked then floating.
fn panels_in(arrangement: &DockWorkspaceSnapshot) -> Vec<DockPanelId> {
    let mut panels = layout_panels(arrangement).0;
    panels.extend(
        arrangement
            .floating
            .iter()
            .flat_map(|group| group.panels.iter().copied()),
    );
    panels
}

/// The surfaces a layout's arrangement shows or keeps behind another tab, in layout order.
pub(crate) fn surfaces_in(arrangement: &DockWorkspaceSnapshot) -> Vec<WorkspaceSelection> {
    panels_in(arrangement)
        .into_iter()
        .filter_map(selection_of)
        .collect()
}

/// The tool panels in a layout's arrangement.
pub(crate) fn tools_in(arrangement: &DockWorkspaceSnapshot) -> Vec<ToolPanel> {
    panels_in(arrangement)
        .into_iter()
        .filter_map(ToolPanel::of)
        .collect()
}

/// Add a surface to an arrangement that is not on screen: beside its first surface, or at
/// the right of whatever else it holds.
pub(crate) fn add_surface(arrangement: &mut DockWorkspaceSnapshot, panel: DockPanelId) {
    arrangement.hidden.retain(|hidden| *hidden != panel);
    let neighbor = layout_panels(arrangement)
        .0
        .into_iter()
        .find(|other| selection_of(*other).is_some());
    let root = std::mem::take(&mut arrangement.root);
    arrangement.root = match neighbor {
        Some(neighbor) => join_group(root, neighbor, panel),
        None if root.is_empty() => single(panel),
        None => DockNode::split(sui::Axis::Horizontal, TOOL_PANEL_SHARE, root, single(panel)),
    };
}

/// Add `panel` as the active tab of the group that holds `neighbor`.
fn join_group(node: DockNode, neighbor: DockPanelId, panel: DockPanelId) -> DockNode {
    match node {
        DockNode::Tabs { mut panels, active } => {
            if panels.contains(&neighbor) {
                panels.push(panel);
                DockNode::tabs(panels, panel)
            } else {
                DockNode::Tabs { panels, active }
            }
        }
        DockNode::Split {
            axis,
            fraction,
            first,
            second,
        } => DockNode::Split {
            axis,
            fraction,
            first: Box::new(join_group(*first, neighbor, panel)),
            second: Box::new(join_group(*second, neighbor, panel)),
        },
        DockNode::Empty => DockNode::Empty,
    }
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

/// The share of a chat's side column its Agents take, above Conversations.
const AGENTS_SHARE: f32 = 0.3;

/// Agents above Conversations, as they stand beside a chat.
fn chat_side(conversations: DockNode) -> DockNode {
    DockNode::split(
        sui::Axis::Vertical,
        AGENTS_SHARE,
        single(ToolPanel::Agents.panel()),
        conversations,
    )
}

/// Cluster's sections in one group, Overview in front.
fn cluster_arrangement() -> DockWorkspaceSnapshot {
    let sections = ClusterSubview::ALL.map(|section| ToolPanel::Cluster(section).panel());
    DockWorkspaceSnapshot::new(DockNode::tabs(sections, sections[0]))
}

/// A chat with its Agents and Conversations at the left, or a file browser between its
/// Locations and Selection info. Anything else stands alone.
fn arrangement_around(surface: DockPanelId, chat: bool, files: bool) -> DockWorkspaceSnapshot {
    let root = if chat {
        DockNode::split(
            sui::Axis::Horizontal,
            TOOL_PANEL_SHARE,
            chat_side(single(ToolPanel::Conversations.panel())),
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
    // Chat has no surface of its own: its layout holds chat tabs, which
    // `Shared::ensure_chat_layout` arranges.
    if tab == Tab::Sinomo {
        return DockWorkspaceSnapshot::default();
    }
    if tab == Tab::Cluster {
        return cluster_arrangement();
    }
    arrangement_around(
        panel_id(WorkspaceSelection::Pinned(tab)),
        false,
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
    /// A panel a module contributes, by its dock identity.
    Module(u64),
}

impl DrawerPanel {
    /// Every panel the drawer lists: destinations, tool panels, then the panels of active
    /// modules.
    pub(crate) fn all(shared: &Shared) -> Vec<Self> {
        let modules: Vec<Self> = shared
            .borrow()
            .modules
            .panels
            .iter()
            .filter(|panel| panel.entry.is_some())
            .map(|panel| Self::Module(panel.panel))
            .collect();
        Self::builtin().into_iter().chain(modules).collect()
    }

    fn builtin() -> Vec<Self> {
        Tab::ALL
            .into_iter()
            // Chats are opened from the Conversations panel and the New tab menu, and
            // Cluster is listed by its sections.
            .filter(|tab| has_surface(*tab))
            .map(Self::Surface)
            .chain(ToolPanel::ALL.into_iter().map(Self::Tool))
            .collect()
    }

    pub(crate) fn title(self, shared: &Shared) -> String {
        match self {
            Self::Surface(tab) => tab.title().to_string(),
            Self::Tool(tool) => tool.title().to_string(),
            Self::Module(panel) => shared
                .borrow()
                .modules
                .panel(panel)
                .map(|panel| panel.title.clone())
                .unwrap_or_default(),
        }
    }

    pub(crate) fn panel(self) -> DockPanelId {
        match self {
            Self::Surface(tab) => panel_id(WorkspaceSelection::Pinned(tab)),
            Self::Tool(tool) => tool.panel(),
            Self::Module(panel) => DockPanelId::new(panel),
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
        DrawerPanel::Module(module) if panel_shown(shared, panel) => {
            let _ = state.activate(DockPanelId::new(module));
        }
        DrawerPanel::Module(module) => dock_module(shared, &state, module),
    }
}

/// How long a dragged panel rests on a layout's tab or button before that layout opens.
pub(crate) const DRAG_OPEN_SECONDS: f64 = 0.4;

/// A panel being dragged: from its tab in the workspace, from the drawer, or by the tab of a
/// layout that holds only it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PanelDrag {
    panel: DockPanelId,
    /// The layout the panel is dragged out of: the one on screen when the drag began, or the
    /// one whose title-bar tab was dragged.
    origin: LayoutId,
    /// Whether `origin` held the panel when the drag began. A panel dragged out of the
    /// drawer was in no layout.
    origin_holds: bool,
    /// Whether the layout on screen held the panel before the drag reached it. Only
    /// meaningful when that layout is not `origin`.
    held_by_target: bool,
    /// The drag is over; the workspace has yet to settle where the panel went.
    ended: bool,
}

/// Note that a panel's drag has begun. `origin` names the layout it is dragged out of when
/// that is not the layout on screen.
pub(crate) fn begin_panel_drag(shared: &Shared, panel: DockPanelId, origin: Option<LayoutId>) {
    let active = shared.active_layout();
    let on_screen = shared
        .borrow()
        .dock
        .as_ref()
        .is_some_and(|state| placed_on_screen(&state.snapshot(), panel));
    let from = origin.unwrap_or(active);
    shared.borrow_mut().panel_drag = Some(PanelDrag {
        panel,
        origin: from,
        origin_holds: origin.is_some() || on_screen,
        held_by_target: from != active && on_screen,
        ended: false,
    });
}

/// Note that the panel drag is over. The workspace settles it at its next layout pass.
pub(crate) fn end_panel_drag(shared: &Shared) {
    if let Some(drag) = &mut shared.borrow_mut().panel_drag {
        drag.ended = true;
    }
    let signal = &shared.signals().panel_drag_ended;
    signal.set(signal.get().wrapping_add(1));
}

/// How a layout's tab or a destination's button takes a drag: a panel moves there.
pub(crate) fn panel_drop_effect(drag: &sui::DragEvent) -> sui::DropEffect {
    if DockPanelId::from_drag_payload(&drag.payload).is_some() {
        sui::DropEffect::Move
    } else {
        sui::DropEffect::None
    }
}

/// A panel was dropped on a layout's tab or a destination's button: open that layout and add
/// the panel to it where it would go by default.
pub(crate) fn drop_panel_on_layout(shared: &Shared, layout: LayoutId, drag: &sui::DragEvent) {
    let Some(panel) = DockPanelId::from_drag_payload(&drag.payload) else {
        return;
    };
    shared.open_layout(layout);
    shared.borrow_mut().pending_panel_drop = Some(panel);
}

/// Show a tool panel in a layout and bring it forward, opening that layout if another is on
/// screen.
pub(crate) fn show_tool_in(shared: &Shared, layout: LayoutId, tool: ToolPanel) {
    if shared.active_layout() == layout {
        show_panel(shared, DrawerPanel::Tool(tool));
        return;
    }
    shared.open_layout(layout);
    // The workspace places it once it shows the layout.
    shared.borrow_mut().pending_panel_drop = Some(tool.panel());
}

/// Show a tool panel in the active layout after a navigation that began in `before`. A
/// layout the navigation just opened places the panel once the workspace shows it.
pub(crate) fn show_tool_after(shared: &Shared, before: LayoutId, tool: ToolPanel) {
    if shared.borrow().dock.is_none() {
        return;
    }
    if shared.active_layout() == before {
        show_panel(shared, DrawerPanel::Tool(tool));
    } else {
        shared.borrow_mut().pending_panel_drop = Some(tool.panel());
    }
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

/// The prompt that names a custom layout.
fn rename_prompt(shared: &Shared, id: u64) -> sui::Dialog {
    use std::{cell::RefCell, rc::Rc};

    // The field holds the name the layout was given. One that has none shows, as a hint,
    // the panel title its tab uses instead.
    let current = shared.layout_name(id).unwrap_or_default();
    let fallback = { shared.rename_layout_title_without_name(id) };
    let draft = Rc::new(RefCell::new(current.clone()));
    let typed = draft.clone();
    let submit = shared.clone();
    let field_theme = shared.clone();
    let field = sui::TextInput::new("Layout name")
        .value(current)
        .placeholder(fallback)
        .theme_when(move || field_theme.theme())
        .on_change(move |text| *typed.borrow_mut() = text)
        .on_submit(move |text| submit.finish_layout_rename(Some(text)));
    let theme = shared.clone();
    let rename = shared.clone();
    let cancel = shared.clone();
    let dismiss = shared.clone();
    sui::Dialog::new("Rename layout", field)
        .description("Leave it blank to name the tab after the layout's panel.")
        .max_width(420.0)
        .theme_when(move || theme.theme())
        .dismiss_on_scrim(true)
        .secondary_action("Cancel", move || cancel.finish_layout_rename(None))
        .primary_action("Rename", move || {
            let name = draft.borrow().clone();
            rename.finish_layout_rename(Some(&name));
        })
        .on_dismiss(move || dismiss.finish_layout_rename(None))
}

/// What the prompt over the workspace is for.
#[derive(Clone, PartialEq)]
enum Prompt {
    /// Naming a custom layout.
    Rename(u64),
    /// A message from a module command.
    Notice(String),
}

/// The message a module command left, until it is dismissed.
fn notice_prompt(shared: &Shared, text: &str) -> sui::Dialog {
    let theme = shared.clone();
    let style = shared.clone();
    let color = shared.clone();
    let ok = shared.clone();
    let dismiss = shared.clone();
    let message = sui::Label::new(text.to_string())
        .text_style_when(move || super::kit::body_text_style(&style, super::kit::TextSize::Base))
        .color_when(move || super::kit::palette(&color).text);
    sui::Dialog::new("Module message", message)
        .max_width(420.0)
        .theme_when(move || theme.theme())
        .dismiss_on_scrim(true)
        .primary_action("OK", move || ok.dismiss_module_notice())
        .on_dismiss(move || dismiss.dismiss_module_notice())
}

/// Hosts the dock workspace and keeps it in step with application state.
pub(super) struct DockHost {
    shared: Shared,
    state: DockWorkspaceState,
    dock: WidgetPod,
    /// The open tabs that have panels, with the titles their tabs show.
    open: Vec<(WorkspaceTabId, String)>,
    /// The module panels that are registered, with the titles their tabs show.
    modules: Vec<(u64, String)>,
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
    /// The chat tab drawn without a close button: the Chat layout's only chat, which stays.
    kept_chat: Option<WorkspaceTabId>,
    /// The prompt over the workspace, while there is one.
    rename: Option<(Prompt, WidgetPod)>,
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

        let modules: Vec<(u64, String)> = shared
            .borrow()
            .modules
            .panels
            .iter()
            .map(|panel| (panel.panel, panel.title.clone()))
            .collect();
        let shown = shared.signals().active_layout.get();
        let panels = Self::panels(&open, &modules);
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
                current_chat(&shared)
            },
        );

        let theme = shared.clone();
        let drag_start = shared.clone();
        let drag_end = shared.clone();
        let mut dock = DockWorkspace::new(state.clone())
            .name("Workspace panels")
            // A layout of one panel is named by its tab or button in the title bar.
            .lone_tab_header(false)
            .drag_scope(shared.borrow().panel_drag_scope.clone())
            .on_tab_drag_start(move |_, panel| begin_panel_drag(&drag_start, panel, None))
            .on_tab_drag_end(move |ctx, _, _| {
                end_panel_drag(&drag_end);
                ctx.request_measure();
            })
            .theme_when(move || theme.theme());
        for tab in Tab::ALL.into_iter().filter(|tab| has_surface(*tab)) {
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
                    if tool.follows() == Some(WorkspaceTabKind::Chat) {
                        &chat_focus
                    } else {
                        &files_focus
                    },
                ),
            );
        }
        for (panel, title) in &modules {
            dock = dock.with_panel(
                DockPanelId::new(*panel),
                module_options(title.clone()),
                super::module_panels::ModulePanelBody::new(&shared, *panel),
            );
        }
        let build = shared.clone();
        let close = shared.clone();
        let close_state = state.clone();
        let dock = dock
            .panel_builder(move |panel| -> Box<dyn Widget> {
                match (selection_of(panel), module_panel(panel)) {
                    (_, Some(module)) => {
                        Box::new(super::module_panels::ModulePanelBody::new(&build, module))
                    }
                    (Some(selection), None) => Box::new(LazySurface::new(&build, selection)),
                    (None, None) => Box::new(sui::SizedBox::new()),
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
                None => {
                    let cluster = close.active_layout() == LayoutId::Builtin(Tab::Cluster);
                    if cluster && panels_in(&close_state.snapshot()) == [panel] {
                        // Cluster's layout always shows something.
                        DockCloseAction::Keep
                    } else {
                        DockCloseAction::Hide
                    }
                }
            });
        let dock = WidgetPod::new(dock);
        let hint_shared = shared.clone();
        {
            let mut app = shared.borrow_mut();
            app.dock = Some(state.clone());
        }

        Self {
            shared,
            state,
            dock,
            open,
            modules,
            selection,
            shown,
            layout: None,
            files_focus,
            chat_focus,
            empty_hint: WidgetPod::new(super::kit::muted_text(
                &hint_shared,
                sui::Label::new(
                    "This layout is empty. Add panels from the + button, or drag them here.",
                ),
                super::kit::TextSize::Base,
            )),
            kept_chat: None,
            rename: None,
            hint_size: Size::ZERO,
            empty: false,
        }
    }

    /// Every registered panel: the destinations, the tool panels, and the open tabs.
    fn panels(open: &[(WorkspaceTabId, String)], modules: &[(u64, String)]) -> Vec<DockPanelId> {
        Tab::ALL
            .into_iter()
            .filter(|tab| has_surface(*tab))
            .map(|tab| panel_id(WorkspaceSelection::Pinned(tab)))
            .chain(ToolPanel::ALL.into_iter().map(ToolPanel::panel))
            .chain(modules.iter().map(|(panel, _)| DockPanelId::new(*panel)))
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
        ctx.observe(&self.shared.signals().panel_drag_ended);
        ctx.observe(&self.shared.signals().modules);
        self.sync_module_panels();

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
        let kept = self
            .shared
            .chat_layout_chat()
            .filter(|id| self.shared.is_chat_layouts_only_chat(*id));
        if kept != self.kept_chat {
            for (id, closable) in [(self.kept_chat, true), (kept, false)] {
                if let Some(id) = id {
                    let _ = self.state.update_panel(
                        panel_id(WorkspaceSelection::Open(id)),
                        move |options| {
                            options.closable = closable;
                        },
                    );
                }
            }
            self.kept_chat = kept;
        }
        if layout != self.shown {
            self.shown = layout;
            let panels = Self::panels(&self.open, &self.modules);
            let arrangement = arrangement_for(
                &self.shared,
                layout.0,
                &|panel| panels.contains(&panel),
                &panels,
            );
            let dragged = {
                let mut app = self.shared.borrow_mut();
                app.panel_drag.as_mut().map(|drag| {
                    drag.held_by_target =
                        layout.0 != drag.origin && placed_on_screen(&arrangement, drag.panel);
                    drag.panel
                })
            };
            // A destination's layout always holds its own surface, unless it is the panel
            // being carried through.
            let home = match layout.0 {
                LayoutId::Builtin(tab) if has_surface(tab) => {
                    Some(panel_id(WorkspaceSelection::Pinned(tab)))
                }
                // The Chat layout's chat is kept by `Shared::ensure_chat_layout`, and
                // Cluster's layout holds its sections.
                LayoutId::Builtin(_) | LayoutId::Custom(_) => None,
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
        self.settle_panel_drag();
        if selection != self.selection {
            self.selection = selection;
            let panel = panel_id(selection);
            if placed_on_screen(&self.state.snapshot(), panel) {
                let _ = self.state.activate(panel);
            } else if layout.0 == Self::home_layout(selection)
                && !matches!(selection, WorkspaceSelection::Pinned(tab) if !has_surface(tab))
            {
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
            self.chat_focus.set(current_chat(&self.shared));
        }
    }

    /// Register the panels of modules that became known, and keep their titles current. A
    /// panel stays registered while its module is away, so the layouts that place it keep it.
    fn sync_module_panels(&mut self) {
        let panels: Vec<(u64, String)> = self
            .shared
            .borrow()
            .modules
            .panels
            .iter()
            .map(|panel| (panel.panel, panel.title.clone()))
            .collect();
        for (panel, title) in panels {
            let id = DockPanelId::new(panel);
            match self.modules.iter_mut().find(|(known, _)| *known == panel) {
                Some((_, shown)) if *shown == title => {}
                Some((_, shown)) => {
                    *shown = title.clone();
                    let _ = self
                        .state
                        .update_panel(id, move |options| options.title = title);
                }
                None => {
                    match self.state.add_panel(
                        id,
                        module_options(title.clone()),
                        DockPlacement::Hidden,
                    ) {
                        Ok(()) => self.modules.push((panel, title)),
                        Err(error) => tracing::warn!(%error, "failed to add a module panel"),
                    }
                }
            }
        }
    }

    /// Show or drop the prompt over the workspace: the rename prompt while a layout is being
    /// renamed, otherwise the message a module command left.
    fn sync_rename_prompt(&mut self, ctx: &mut MeasureCtx) {
        let renaming = ctx.observe(&self.shared.signals().layout_rename);
        let wanted = match renaming {
            Some(id) => Some(Prompt::Rename(id)),
            None => self
                .shared
                .borrow()
                .modules
                .notice
                .clone()
                .map(Prompt::Notice),
        };
        if wanted.as_ref() == self.rename.as_ref().map(|(prompt, _)| prompt) {
            return;
        }
        self.rename = wanted.map(|prompt| {
            let dialog = match &prompt {
                Prompt::Rename(id) => rename_prompt(&self.shared, *id),
                Prompt::Notice(text) => notice_prompt(&self.shared, text),
            };
            (prompt, WidgetPod::new(dialog))
        });
    }

    /// Settle a panel drag that has ended. A drop in the workspace is already applied; a
    /// drop on a layout's tab or button is placed here, in that layout.
    fn settle_panel_drag(&mut self) {
        let (dropped, drag) = {
            let mut app = self.shared.borrow_mut();
            let ended = app.panel_drag.is_some_and(|drag| drag.ended);
            (
                app.pending_panel_drop.take(),
                if ended { app.panel_drag.take() } else { None },
            )
        };
        if let Some(panel) = dropped {
            if placed_on_screen(&self.state.snapshot(), panel) {
                let _ = self.state.activate(panel);
            } else {
                place_default(&self.shared, &self.state, panel);
            }
        }
        if let Some(drag) = drag
            && self.shown.0 != drag.origin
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
            app.panel_drag = None;
            app.pending_panel_drop = None;
        }
        self.shared.set_docked_surfaces(None, Vec::new(), None);
    }
}

impl Widget for DockHost {
    fn measure(&mut self, ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        self.sync_from_app(ctx);
        self.sync_rename_prompt(ctx);
        let size = self.dock.measure(ctx, constraints);
        if let Some((_, prompt)) = &mut self.rename {
            prompt.measure(ctx, Constraints::tight(size));
        }
        self.sync_to_app();
        self.empty = is_empty(&self.state.snapshot());
        self.hint_size = self.empty_hint.measure(
            ctx,
            Constraints::new(Size::ZERO, if self.empty { size } else { Size::ZERO }),
        );
        size
    }

    fn arrange(&mut self, ctx: &mut ArrangeCtx, bounds: Rect) {
        self.dock.arrange(ctx, bounds);
        if let Some((_, prompt)) = &mut self.rename {
            prompt.arrange(ctx, bounds);
        }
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
        if let Some((_, prompt)) = &self.rename {
            prompt.paint(ctx);
        }
    }

    fn semantics(&self, ctx: &mut SemanticsCtx) {
        self.dock.semantics(ctx);
        if self.empty {
            self.empty_hint.semantics(ctx);
        }
        if let Some((_, prompt)) = &self.rename {
            prompt.semantics(ctx);
        }
    }

    fn visit_children(&self, visitor: &mut dyn WidgetPodVisitor) {
        visitor.visit(&self.dock);
        visitor.visit(&self.empty_hint);
        if let Some((_, prompt)) = &self.rename {
            visitor.visit(prompt);
        }
    }

    fn visit_children_mut(&mut self, visitor: &mut dyn WidgetPodMutVisitor) {
        visitor.visit(&mut self.dock);
        visitor.visit(&mut self.empty_hint);
        if let Some((_, prompt)) = &mut self.rename {
            visitor.visit(prompt);
        }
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
        let chat = pinned(Tab::Files);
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

    /// The Chat layout as it starts: Agents above Conversations, beside the chat.
    fn chat_default(shared: &Shared) -> [DockPanelId; 3] {
        [
            tool(ToolPanel::Agents),
            tool(ToolPanel::Conversations),
            home_chat(shared),
        ]
    }

    /// Cluster's sections, in the order its layout groups them.
    fn cluster_sections() -> Vec<DockPanelId> {
        ClusterSubview::ALL
            .into_iter()
            .map(|section| tool(ToolPanel::Cluster(section)))
            .collect()
    }

    /// The panel of the Chat destination's chat tab.
    fn home_chat(shared: &Shared) -> DockPanelId {
        panel_id(WorkspaceSelection::Open(
            shared
                .chat_layout_chat()
                .expect("the Chat layout holds a chat"),
        ))
    }

    #[test]
    fn each_destination_opens_its_own_layout() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        assert_eq!(shared.active_layout(), LayoutId::Builtin(Tab::Sinomo));
        assert_eq!(docked(&shared), chat_default(&shared));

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
        show_panel(&shared, DrawerPanel::Tool(ToolPanel::LOGS));
        toggle_tool(&shared, ToolPanel::Conversations);
        app.run_until_idle()?;
        let changed = [
            tool(ToolPanel::Agents),
            home_chat(&shared),
            tool(ToolPanel::LOGS),
        ];
        assert_eq!(docked(&shared), changed);

        shared.set_active_tab(Tab::Cluster);
        app.run_until_idle()?;
        assert_eq!(docked(&shared), cluster_sections());
        shared.set_active_tab(Tab::Sinomo);
        app.run_until_idle()?;
        assert_eq!(docked(&shared), changed, "Chat is as it was left");

        shared.reset_layout(LayoutId::Builtin(Tab::Sinomo));
        app.run_until_idle()?;
        assert_eq!(docked(&shared), chat_default(&shared));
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
            .with_name("New chat")
            .click()?;
        app.run_until_idle()?;
        assert_eq!(shared.active_tab(), Tab::Sinomo);
        assert_eq!(shared.active_layout(), LayoutId::Builtin(Tab::Sinomo));
        assert_eq!(
            selection_of(home_chat(&shared)),
            visible(&shared).first().copied()
        );
        assert_eq!(visible(&shared).len(), 1);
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
        show_panel(&shared, DrawerPanel::Tool(ToolPanel::LOGS));
        app.run_until_idle()?;
        let arranged = docked(&shared);
        assert!(arranged.contains(&tool(ToolPanel::LOGS)));

        let (_, snapshot) = crate::restoration::capture(&shared).expect("capture");
        let bytes = serde_json::to_vec(&snapshot).expect("serialize");
        let restored = docked_shared();
        restored.restore_workspace_tabs(serde_json::from_slice(&bytes).expect("deserialize"));
        let restored_app = shell_app(&restored)?;
        restored_app.run_until_idle()?;

        // The restored state opened a chat of its own before the saved tabs came back; the
        // saved ones follow it, in their saved order.
        let tabs = restored.signals().workspace_tabs.get();
        assert_eq!(tabs.len(), 3);
        let saved = shared.signals().workspace_tabs.get();
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[1], tab);
        let expected: Vec<DockPanelId> = arranged
            .iter()
            .map(|panel| {
                if *panel == open(tab.0) {
                    open(tabs[2].0)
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
    fn a_modules_panel_docks_from_the_drawer_and_keeps_its_place_while_the_module_is_away()
    -> sui::Result<()> {
        use crate::state::modules_fixtures::{catalog, workspace_panel};

        let shared = docked_shared();
        let app = shell_app(&shared)?;
        assert!(
            !DrawerPanel::all(&shared)
                .iter()
                .any(|panel| matches!(panel, DrawerPanel::Module(_)))
        );

        shared.adopt_module_catalog(catalog(1, vec![workspace_panel("module.a", "Dashboard")]));
        app.run_until_idle()?;
        let panel = shared.borrow().modules.panels[0].panel;
        let drawer = DrawerPanel::Module(panel);
        assert!(DrawerPanel::all(&shared).contains(&drawer));
        assert_eq!(drawer.title(&shared), "Dashboard");
        assert!(!panel_shown(&shared, drawer));

        show_panel(&shared, drawer);
        app.run_until_idle()?;
        assert!(panel_shown(&shared, drawer));
        dock_tab(&app.main_window()?, "Dashboard")?;

        // The module goes away: the drawer stops offering the panel, and the layout keeps
        // it, saying why it is empty.
        shared.adopt_module_catalog(catalog(2, Vec::new()));
        app.run_until_idle()?;
        assert!(!DrawerPanel::all(&shared).contains(&drawer));
        assert!(panel_shown(&shared, drawer));
        app.main_window()?
            .get_by_text("Dashboard is unavailable because its module is not active.")
            .expect()
            .to_be_visible()?;

        // A restart finds the panel where it was, before the catalog is known again.
        let (_, snapshot) = crate::restoration::capture(&shared).expect("capture");
        let bytes = serde_json::to_vec(&snapshot).expect("serialize");
        let restored = docked_shared();
        restored.restore_workspace_tabs(serde_json::from_slice(&bytes).expect("deserialize"));
        let restored_app = shell_app(&restored)?;
        restored_app.run_until_idle()?;
        assert!(panel_shown(&restored, drawer));
        restored.adopt_module_catalog(catalog(3, vec![workspace_panel("module.a", "Dashboard")]));
        restored_app.run_until_idle()?;
        assert_eq!(restored.borrow().modules.panels[0].panel, panel);
        assert!(DrawerPanel::all(&restored).contains(&drawer));
        Ok(())
    }

    #[test]
    fn cloud_resources_command_opens_the_document_panel_in_the_dock() -> sui::Result<()> {
        use crate::state::modules_fixtures::{catalog, entry};
        use sinomo_runtime::module_api::app::*;
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let panel = entry(
            "module.google-cloud",
            "module.google-cloud.resources",
            WORKSPACE_PANELS,
            WORKSPACE_DOCUMENT_SCHEMA,
            &WorkspacePanelDefinition {
                label: "Cloud Resources".into(),
                service_id: "google-cloud-resources".into(),
            },
        );
        shared.adopt_module_catalog(catalog(1, vec![panel]));
        app.run_until_idle()?;
        let number = shared.borrow().modules.panels[0].panel;
        shared.apply_module_effects(
            "module.google-cloud",
            Ok(AppCommandResponse {
                effects: vec![AppEffect::ShowPanel {
                    contribution_id: "module.google-cloud.resources".into(),
                }],
            }),
            &|_| false,
        );
        app.run_until_idle()?;
        assert!(panel_shown(&shared, DrawerPanel::Module(number)));
        dock_tab(&app.main_window()?, "Cloud Resources")?;
        shared.adopt_module_catalog(catalog(2, vec![]));
        app.run_until_idle()?;
        app.main_window()?
            .get_by_text("Cloud Resources is unavailable because its module is not active.")
            .expect()
            .to_be_visible()?;
        Ok(())
    }

    #[test]
    fn a_module_commands_notice_is_shown_until_it_is_dismissed() -> sui::Result<()> {
        use sinomo_runtime::module_api::app::{AppCommandResponse, AppEffect};

        let shared = docked_shared();
        let app = shell_app(&shared)?;
        shared.apply_module_effects(
            "module.a",
            Ok(AppCommandResponse {
                effects: vec![AppEffect::Notice {
                    text: "Export finished".into(),
                }],
            }),
            &|_| false,
        );
        app.run_until_idle()?;
        let window = app.main_window()?;
        window
            .get_by_text("Export finished")
            .expect()
            .to_be_visible()?;
        window
            .get_by_role(sui::SemanticsRole::Button)
            .with_name("OK")
            .click()?;
        app.run_until_idle()?;
        assert_eq!(shared.borrow().modules.notice, None);
        window
            .get_by_text("Export finished")
            .expect()
            .to_be_hidden()?;
        Ok(())
    }

    #[test]
    fn the_logs_panel_keeps_cluster_logs_on_screen_beside_another_surface() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        assert!(!shared.tool_visible(ToolPanel::LOGS));
        assert!(!crate::ui::cluster::observation_visible(&shared));

        toggle_tool(&shared, ToolPanel::LOGS);
        app.run_until_idle()?;
        assert!(shared.tool_visible(ToolPanel::LOGS));
        assert_eq!(shared.active_tab(), Tab::Sinomo, "Chat stays selected");
        assert!(
            crate::ui::cluster::observation_visible(&shared),
            "live logs keep refreshing while their panel is on screen"
        );

        toggle_tool(&shared, ToolPanel::LOGS);
        app.run_until_idle()?;
        assert!(!shared.tool_visible(ToolPanel::LOGS));
        assert!(!crate::ui::cluster::observation_visible(&shared));
        Ok(())
    }

    #[test]
    fn the_cluster_destination_is_a_group_of_its_sections() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let overview = ToolPanel::Cluster(ClusterSubview::Overview);
        let topology = ToolPanel::Cluster(ClusterSubview::Topology);

        shared.set_active_tab(Tab::Cluster);
        app.run_until_idle()?;
        assert_eq!(shared.active_layout(), LayoutId::Builtin(Tab::Cluster));
        assert_eq!(docked(&shared), cluster_sections());
        assert!(visible(&shared).is_empty(), "Cluster has no surface here");
        assert!(shared.tool_visible(overview));
        assert!(!shared.tool_visible(topology));
        assert!(
            crate::ui::cluster::observation_visible(&shared),
            "the overview charts live metrics"
        );

        // A section's command brings its panel forward, from another layout too.
        shared.set_active_tab(Tab::Settings);
        app.run_until_idle()?;
        crate::ui::cluster::show_section(&shared, ClusterSubview::Topology);
        app.run_until_idle()?;
        assert_eq!(shared.active_layout(), LayoutId::Builtin(Tab::Cluster));
        assert!(shared.tool_visible(topology));
        assert!(!shared.tool_visible(overview));
        assert!(!crate::ui::cluster::observation_visible(&shared));

        // A section closed in Cluster's layout comes back beside the others.
        toggle_tool(&shared, ToolPanel::LOGS);
        app.run_until_idle()?;
        assert!(!docked(&shared).contains(&tool(ToolPanel::LOGS)));
        crate::ui::cluster::show_section(&shared, ClusterSubview::Usage);
        app.run_until_idle()?;
        assert!(shared.tool_visible(ToolPanel::Cluster(ClusterSubview::Usage)));
        Ok(())
    }

    #[test]
    fn two_cluster_sections_side_by_side_are_both_on_screen() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        // Beside a chat, the overview docks at the right and the logs along the bottom.
        show_panel(
            &shared,
            DrawerPanel::Tool(ToolPanel::Cluster(ClusterSubview::Overview)),
        );
        show_panel(&shared, DrawerPanel::Tool(ToolPanel::LOGS));
        app.run_until_idle()?;
        assert_eq!(shared.active_tab(), Tab::Sinomo, "Chat stays selected");
        for section in [ClusterSubview::Overview, ClusterSubview::Logs] {
            assert!(crate::ui::cluster::section_visible(&shared, section));
        }
        assert!(!crate::ui::cluster::section_visible(
            &shared,
            ClusterSubview::Usage
        ));
        Ok(())
    }

    #[test]
    fn the_file_tasks_status_item_goes_to_the_browser_and_shows_its_queue() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        crate::ui::files::seed_tasks_for_test(&shared.root_scope(), 1, 0);
        // The shell publishes the items when it is next woken.
        crate::ui::status_strip::publish(&shared);
        app.run_until_idle()?;

        window
            .get_by_role(SemanticsRole::Button)
            .with_name("1 file task")
            .click()?;
        app.run_until_idle()?;
        assert_eq!(shared.active_layout(), LayoutId::Builtin(Tab::Files));
        assert!(docked(&shared).contains(&tool(ToolPanel::Tasks)));
        assert!(shared.tool_visible(ToolPanel::Tasks));
        Ok(())
    }

    #[test]
    fn a_saved_arrangement_gets_the_panels_added_since() {
        let cluster = pinned(Tab::Cluster);
        let conversations = tool(ToolPanel::Conversations);
        let agents = tool(ToolPanel::Agents);
        let logs = tool(ToolPanel::LOGS);

        // Cluster as one surface, with its logs already a panel below it.
        let saved = DockWorkspaceSnapshot::new(DockNode::split(
            Axis::Vertical,
            0.66,
            DockNode::tabs([cluster], cluster),
            DockNode::tabs([logs], logs),
        ));
        let upgraded = upgrade_saved(saved);
        let sections: Vec<DockPanelId> = cluster_sections()
            .into_iter()
            .filter(|section| *section != logs)
            .collect();
        assert_eq!(
            upgraded.root,
            DockNode::split(
                Axis::Vertical,
                0.66,
                DockNode::tabs(sections.clone(), sections[0]),
                DockNode::tabs([logs], logs),
            )
        );

        // Conversations saved when it held the agents gets Agents above it.
        let chat = open(0);
        let saved = DockWorkspaceSnapshot::new(DockNode::split(
            Axis::Horizontal,
            0.24,
            DockNode::tabs([conversations], conversations),
            DockNode::tabs([chat], chat),
        ));
        let upgraded = upgrade_saved(saved);
        assert_eq!(
            upgraded.root,
            DockNode::split(
                Axis::Horizontal,
                0.24,
                DockNode::split(
                    Axis::Vertical,
                    AGENTS_SHARE,
                    DockNode::tabs([agents], agents),
                    DockNode::tabs([conversations], conversations),
                ),
                DockNode::tabs([chat], chat),
            )
        );

        // An arrangement that already knows Agents, here as closed, is left as it is.
        let closed = DockWorkspaceSnapshot::new(DockNode::tabs([conversations], conversations))
            .with_hidden(agents);
        assert_eq!(upgrade_saved(closed.clone()), closed);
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
        assert_eq!(
            visible(&shared).first().copied(),
            selection_of(home_chat(&shared))
        );
        Ok(())
    }

    #[test]
    fn the_title_bar_closes_layouts_resets_presets_and_opens_the_panel_drawer() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let window = app.main_window()?;

        // The + button lists every panel; choosing one adds it to the layout on screen.
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("New tab")
            .click()?;
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("Cluster logs")
            .click()?;
        app.run_until_idle()?;
        assert!(docked(&shared).contains(&tool(ToolPanel::LOGS)));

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
        assert_eq!(docked(&shared), chat_default(&shared));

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
        // Only the Chat destination's own chat is left.
        assert_eq!(shared.workspace_scopes().len(), 1);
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
        // A move is sent twice: the first may be the one that turns a press into a drag.
        if kind == sui::PointerEventKind::Move {
            window
                .root()
                .dispatch_event(Event::Pointer(pointer.clone()))?;
        }
        window.root().dispatch_event(Event::Pointer(pointer))
    }

    /// The tab of a docked panel, by its title.
    fn dock_tab(window: &sui_testing::TestWindow, title: &str) -> sui::Result<Rect> {
        let bars: Vec<Rect> = window
            .snapshot()?
            .accessibility
            .nodes
            .iter()
            .filter(|node| node.name.as_deref() == Some("Docked panel tabs"))
            .map(|node| node.bounds)
            .collect();
        node_bounds(window, title, |node| {
            // Inside a tab bar, so a button of the same name inside a panel is not taken
            // for the tab.
            node.role == SemanticsRole::Button
                && node.name.as_deref() == Some(title)
                && bars.iter().any(|bar| {
                    node.bounds.y() >= bar.y() - 0.5 && node.bounds.max_y() <= bar.max_y() + 0.5
                })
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
        show_panel(&shared, DrawerPanel::Tool(ToolPanel::LOGS));
        app.run_until_idle()?;
        assert!(dock_tab_bars(&window)? > 0);
        Ok(())
    }

    #[test]
    fn a_panel_held_over_another_layout_opens_it_and_moves_there() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        let chat = home_chat(&shared);
        let chat_tab = dock_tab(&window, "New chat")?;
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
        assert!(!docked(&shared).contains(&chat));

        // Dropped at the right edge of the workspace, it docks there.
        let edge = sui::Point::new(1270.0, 400.0);
        pointer(&window, sui::PointerEventKind::Move, edge)?;
        pointer(&window, sui::PointerEventKind::Up, edge)?;
        app.run_until_idle()?;
        assert_eq!(docked(&shared).last(), Some(&chat));
        assert!(shared.borrow().panel_drag.is_none());

        // It left the layout it came from. The Chat destination opens a chat of its own
        // when it is next visited, and the one that moved stays where it was put.
        let left = shared
            .layout_arrangement(LayoutId::Builtin(Tab::Sinomo))
            .expect("the Chat layout was rearranged");
        assert!(surfaces_in(&left).is_empty());
        shared.set_active_tab(Tab::Sinomo);
        app.run_until_idle()?;
        let fresh = home_chat(&shared);
        assert_ne!(fresh, chat);
        assert!(docked(&shared).contains(&fresh));
        assert_eq!(shared.chat_scopes().len(), 2);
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
        assert_eq!(tools_in(&left), [ToolPanel::Agents]);
        Ok(())
    }

    #[test]
    fn a_panel_drags_out_of_the_drawer_into_the_workspace() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("New tab")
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
        assert!(shared.borrow().panel_drag.is_some());
        let bottom = sui::Point::new(640.0, 700.0);
        pointer(&window, sui::PointerEventKind::Move, bottom)?;
        pointer(&window, sui::PointerEventKind::Up, bottom)?;
        app.run_until_idle()?;
        assert!(docked(&shared).contains(&tool(ToolPanel::LOGS)));

        // A drag that never reaches the workspace leaves the panel in the drawer.
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("New tab")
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
        assert!(shared.borrow().panel_drag.is_some());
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
        // The folder and the Chat destination's chat.
        assert_eq!(shared.workspace_scopes().len(), 2);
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

        // Opened by its command, the drawer puts keyboard focus on its first row.
        shared.signals().panel_drawer_open.set(true);
        app.run_until_idle()?;
        app.pump_frames(2)?;
        app.run_until_idle()?;
        key("End")?;
        key("Enter")?;
        assert!(docked(&shared).contains(&tool(ToolPanel::Cluster(ClusterSubview::Usage))));
        assert!(!shared.signals().panel_drawer_open.get());

        shared.signals().panel_drawer_open.set(true);
        app.run_until_idle()?;
        app.pump_frames(2)?;
        app.run_until_idle()?;
        // The new-layout rows come first, then the panels.
        for _ in 0..4 {
            key("ArrowDown")?;
        }
        key(" ")?;
        assert!(docked(&shared).contains(&pinned(Tab::Files)));
        Ok(())
    }

    #[test]
    fn the_app_icon_opens_the_app_menu_and_about_shows_the_system_page() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("Sinomo menu")
            .click()?;
        app.run_until_idle()?;
        // The app icon no longer opens the panels.
        assert!(!shared.signals().panel_drawer_open.get());
        window
            .get_by_role(SemanticsRole::MenuItem)
            .with_name("About Sinomo")
            .click()?;
        app.run_until_idle()?;
        assert_eq!(shared.active_tab(), Tab::Settings);
        assert_eq!(
            shared.settings().selected,
            Some(crate::ui::settings::SettingsSection::System)
        );
        Ok(())
    }

    #[test]
    fn the_add_menu_opens_new_layouts_as_well_as_panels() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        let layouts = shared.layout_tabs().len();
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("New tab")
            .click()?;
        app.run_until_idle()?;
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("Files tab")
            .click()?;
        app.run_until_idle()?;
        assert_eq!(shared.layout_tabs().len(), layouts + 1);
        assert!(!shared.signals().panel_drawer_open.get());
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
            .get_by_role(SemanticsRole::Button)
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
        let hint = "This layout is empty. Add panels from the + button, or drag them here.";
        assert!(window.get_by_text(hint).count()? > 0);

        // It is filled from the drawer, and a tool panel alone is enough to keep it.
        show_panel(&shared, DrawerPanel::Tool(ToolPanel::LOGS));
        app.run_until_idle()?;
        assert_eq!(docked(&shared), [tool(ToolPanel::LOGS)]);
        assert_eq!(shared.layout_tabs()[0].1, "Cluster logs");
        assert_eq!(window.get_by_text(hint).count()?, 0);

        // It is found as it was left.
        shared.set_active_tab(Tab::Settings);
        app.run_until_idle()?;
        shared.open_layout(layout);
        app.run_until_idle()?;
        assert_eq!(shared.active_layout(), layout);
        assert_eq!(docked(&shared), [tool(ToolPanel::LOGS)]);

        // Closing its last panel closes it.
        toggle_tool(&shared, ToolPanel::LOGS);
        app.run_until_idle()?;
        assert!(shared.layout_tabs().is_empty());
        assert!(matches!(shared.active_layout(), LayoutId::Builtin(_)));
        Ok(())
    }

    #[test]
    fn a_conversation_opened_in_a_new_tab_joins_the_chats_on_screen() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let home = home_chat(&shared);
        let agents = tool(ToolPanel::Agents);
        assert_eq!(
            docked(&shared),
            [agents, tool(ToolPanel::Conversations), home]
        );

        let opened = shared
            .open_conversation_in_new_tab("another-conversation")
            .expect("a chat tab opens");
        app.run_until_idle()?;
        // It is a panel tab beside the chat that was there, in the same layout, with no
        // layout of its own.
        let panel = panel_id(WorkspaceSelection::Open(opened));
        assert_eq!(
            docked(&shared),
            [agents, tool(ToolPanel::Conversations), home, panel]
        );
        assert_eq!(shared.active_layout(), LayoutId::Builtin(Tab::Sinomo));
        assert!(shared.layout_tabs().is_empty());
        assert_eq!(visible(&shared), [WorkspaceSelection::Open(opened)]);
        assert_eq!(shared.borrow().current_chat_id(), Some(opened));

        // With two chats in the Chat layout either can be closed, but not the last.
        assert!(shared.close_workspace_tab(opened));
        app.run_until_idle()?;
        assert_eq!(
            docked(&shared),
            [agents, tool(ToolPanel::Conversations), home]
        );
        let last = shared
            .chat_layout_chat()
            .expect("the Chat layout keeps a chat");
        assert!(!shared.close_workspace_tab(last));
        Ok(())
    }

    #[test]
    fn the_drawer_takes_keyboard_focus_only_when_the_keyboard_is_used() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        let settle = || -> sui::Result<()> {
            app.run_until_idle()?;
            app.pump_frames(2)?;
            app.run_until_idle()
        };
        let key = |name: &str| -> sui::Result<()> {
            for state in [sui::KeyState::Pressed, sui::KeyState::Released] {
                window
                    .root()
                    .dispatch_event(Event::Keyboard(sui::KeyboardEvent::new(name, state)))?;
            }
            settle()
        };
        let open_with_pointer = || -> sui::Result<()> {
            window
                .get_by_role(SemanticsRole::Button)
                .with_name("New tab")
                .click()?;
            settle()
        };
        let before = docked(&shared);

        // Opened with the pointer, no row has focus: Enter acts on the drawer itself and
        // closes it, adding nothing.
        open_with_pointer()?;
        assert!(shared.signals().panel_drawer_open.get());
        key("Enter")?;
        assert!(!shared.signals().panel_drawer_open.get());
        assert_eq!(docked(&shared), before);

        // An arrow key brings focus to the first row; the first panel is past the three
        // new-layout rows, and Enter shows it.
        open_with_pointer()?;
        for _ in 0..4 {
            key("ArrowDown")?;
        }
        key("Enter")?;
        assert!(!shared.signals().panel_drawer_open.get());
        assert!(docked(&shared).contains(&pinned(Tab::Evolution)));
        Ok(())
    }

    #[test]
    fn a_destination_clicked_while_the_drawer_is_open_is_gone_to() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        // Let the drawer finish opening or closing, as it has by the time a person acts.
        let settle = || -> sui::Result<()> {
            app.run_until_idle()?;
            app.advance_time(1.0)?;
            app.run_until_idle()
        };
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("New tab")
            .click()?;
        settle()?;
        assert!(shared.signals().panel_drawer_open.get());

        let cluster = node_bounds(&window, "the Cluster destination", |node| {
            node.description.as_deref() == Some("Pinned Cluster tab")
        })?;
        pointer(&window, sui::PointerEventKind::Move, center(cluster))?;
        pointer(&window, sui::PointerEventKind::Down, center(cluster))?;
        pointer(&window, sui::PointerEventKind::Up, center(cluster))?;
        settle()?;
        assert!(!shared.signals().panel_drawer_open.get());
        assert_eq!(shared.active_layout(), LayoutId::Builtin(Tab::Cluster));
        Ok(())
    }

    #[test]
    fn a_custom_layout_can_be_named_and_keeps_its_name_across_a_restart() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        shared.new_empty_layout();
        app.run_until_idle()?;
        show_panel(&shared, DrawerPanel::Tool(ToolPanel::LOGS));
        app.run_until_idle()?;
        let LayoutId::Custom(id) = shared.active_layout() else {
            panic!("a custom layout is on screen");
        };
        assert_eq!(shared.layout_tabs()[0].1, "Cluster logs");

        // The command opens a prompt holding the tab's current title.
        let registry = crate::ui::commands::CommandRegistry::builtin();
        assert!(registry.run(&shared, "workspace.rename-layout"));
        app.run_until_idle()?;
        assert_eq!(shared.signals().layout_rename.get(), Some(id));
        let field = window
            .get_by_role(SemanticsRole::TextInput)
            .with_name("Layout name");
        field.expect().to_be_visible()?;
        field.fill("Operations")?;
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("Rename")
            .click()?;
        app.run_until_idle()?;
        assert_eq!(shared.signals().layout_rename.get(), None);
        assert_eq!(shared.layout_tabs()[0].1, "Operations");

        // The name is saved with the layout.
        let (_, snapshot) = crate::restoration::capture(&shared).expect("capture");
        let bytes = serde_json::to_vec(&snapshot).expect("serialize");
        let restored = docked_shared();
        restored.restore_workspace_tabs(serde_json::from_slice(&bytes).expect("deserialize"));
        assert_eq!(restored.layout_tabs()[0].1, "Operations");

        // A blank name goes back to the panel's title, and destinations are not renamed.
        shared.rename_layout(id, "   ");
        assert_eq!(shared.layout_tabs()[0].1, "Cluster logs");
        shared.set_active_tab(Tab::Settings);
        app.run_until_idle()?;
        assert!(!registry.run(&shared, "workspace.rename-layout"));
        Ok(())
    }

    #[test]
    fn a_layout_tabs_menu_acts_on_the_tab_that_was_clicked() -> sui::Result<()> {
        let shared = docked_shared();
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        shared.new_empty_layout();
        app.run_until_idle()?;
        show_panel(&shared, DrawerPanel::Tool(ToolPanel::LOGS));
        app.run_until_idle()?;
        let LayoutId::Custom(first) = shared.active_layout() else {
            panic!("a custom layout is on screen");
        };
        shared.new_workspace_tab(WorkspaceTabKind::Files);
        app.run_until_idle()?;
        let second = shared.active_layout();
        assert_eq!(shared.layout_tabs().len(), 2);

        // A secondary click on the first layout's tab, which is not the one on screen.
        let secondary_click_on_first_tab = || -> sui::Result<()> {
            let close = node_bounds(&window, "the first layout tab", |node| {
                node.name.as_deref() == Some("Close Cluster logs tab")
            })?;
            let position = sui::Point::new(close.x() - 30.0, center(close).y);
            for kind in [sui::PointerEventKind::Down, sui::PointerEventKind::Up] {
                let mut press = sui::PointerEvent::new(kind, position);
                press.button = Some(sui::PointerButton::Secondary);
                window.root().dispatch_event(Event::Pointer(press))?;
            }
            app.run_until_idle()
        };
        let choose = |item: &str| -> sui::Result<()> {
            window
                .get_by_role(SemanticsRole::MenuItem)
                .with_name(item)
                .click()?;
            app.run_until_idle()
        };

        secondary_click_on_first_tab()?;
        choose("Rename layout…")?;
        assert_eq!(shared.signals().layout_rename.get(), Some(first));
        shared.finish_layout_rename(Some("Logs"));
        app.run_until_idle()?;
        assert_eq!(shared.layout_tabs()[0], (first, "Logs".to_string()));
        assert_eq!(shared.active_layout(), second, "the menu selects nothing");

        // Closing from the menu closes that layout and leaves the one on screen.
        let close = node_bounds(&window, "the renamed tab", |node| {
            node.name.as_deref() == Some("Close Logs tab")
        })?;
        let position = sui::Point::new(close.x() - 30.0, center(close).y);
        for kind in [sui::PointerEventKind::Down, sui::PointerEventKind::Up] {
            let mut press = sui::PointerEvent::new(kind, position);
            press.button = Some(sui::PointerButton::Secondary);
            window.root().dispatch_event(Event::Pointer(press))?;
        }
        app.run_until_idle()?;
        choose("Close layout")?;
        assert_eq!(shared.layout_tabs().len(), 1);
        assert_eq!(shared.active_layout(), second);
        Ok(())
    }

    /// Prints where a frame goes while a divider is dragged, per layout. Run with
    /// `SUI_PROFILE_WIDGET_TIMINGS=1` for the widgets behind each phase.
    #[test]
    #[ignore = "prints timings for inspection"]
    fn probe_divider_drag_cost() -> sui::Result<()> {
        let probe = |name: &str, prepare: &dyn Fn(&Shared)| -> sui::Result<()> {
            let shared = docked_shared();
            let app = sui_testing::TestApp::from_runtime(crate::build_runtime(shared.clone())?)?;
            let window = app.main_window()?;
            window
                .root()
                .dispatch_event(Event::Window(WindowEvent::Resized(Size::new(
                    2560.0, 1400.0,
                ))))?;
            app.run_until_idle()?;
            prepare(&shared);
            app.run_until_idle()?;
            if name.starts_with("Settings") {
                // The panel joins once the workspace shows the layout.
                show_panel(&shared, DrawerPanel::Tool(ToolPanel::LOGS));
                app.run_until_idle()?;
            }
            let divider = node_bounds(&window, "a divider", |node| {
                node.name.as_deref() == Some("Dock divider")
            })?;
            let start = center(divider);
            let mut down = sui::PointerEvent::new(sui::PointerEventKind::Down, start);
            down.button = Some(sui::PointerButton::Primary);
            down.buttons.insert(sui::PointerButton::Primary);
            window.root().dispatch_event(Event::Pointer(down))?;
            let mut phases: std::collections::BTreeMap<&str, f64> = Default::default();
            let mut widgets: std::collections::BTreeMap<(&str, &str), (f64, usize)> =
                Default::default();
            let mut total = 0.0;
            let mut frames = 0;
            let mut last_frame = window.performance_snapshot()?.frame_index;
            let steps = 40;
            let begun = std::time::Instant::now();
            for step in 1..=steps {
                let mut held = sui::PointerEvent::new(
                    sui::PointerEventKind::Move,
                    sui::Point::new(start.x + step as f32 * 6.0, start.y),
                );
                held.button = Some(sui::PointerButton::Primary);
                held.buttons.insert(sui::PointerButton::Primary);
                window.root().dispatch_event(Event::Pointer(held))?;
                let frame = window.performance_snapshot()?;
                frames += frame.frame_index - last_frame;
                last_frame = frame.frame_index;
                total += frame.total_time_ms;
                for sample in &frame.phase_timings {
                    *phases.entry(sample.phase.label()).or_default() += sample.duration_ms;
                }
                for sample in &frame.widget_timings {
                    let entry = widgets
                        .entry((sample.widget_name, sample.phase.label()))
                        .or_default();
                    entry.0 += sample.duration_ms;
                    entry.1 += sample.calls;
                }
            }
            let wall = begun.elapsed().as_secs_f64() * 1000.0 / steps as f64;
            println!(
                "== {name}: {:.2} ms last frame, {wall:.2} ms/step wall, {:.1} frames/step",
                total / steps as f64,
                frames as f64 / steps as f64
            );
            let mut phases: Vec<_> = phases.into_iter().collect();
            phases.sort_by(|a, b| b.1.total_cmp(&a.1));
            for (label, ms) in phases {
                println!("   {label:<22} {:>8.3} ms", ms / steps as f64);
            }
            let mut widgets: Vec<_> = widgets.into_iter().collect();
            widgets.sort_by(|a, b| b.1.0.total_cmp(&a.1.0));
            for ((widget, phase), (ms, calls)) in widgets.into_iter().take(14) {
                println!(
                    "     {widget:<34} {phase:<16} {:>8.3} ms x{:.1}",
                    ms / steps as f64,
                    calls as f64 / steps as f64
                );
            }
            Ok(())
        };
        probe("Chat", &|_| {})?;
        probe("Files", &|shared| {
            shared.set_active_tab(Tab::Files);
        })?;
        probe("Settings beside Cluster logs", &|shared| {
            shared.set_active_tab(Tab::Settings);
        })?;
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
        shared.set_theme_mode(crate::theme::AppThemeMode::Dark);
        shared.set_active_tab(Tab::Cluster);
        capture(&shared, "cluster")?;

        // The top bar's status items: a module's report and the file tasks.
        let shared = docked_shared();
        shared.set_theme_mode(crate::theme::AppThemeMode::Dark);
        shared.adopt_module_catalog(crate::state::modules_fixtures::catalog(
            1,
            vec![crate::state::modules_fixtures::status_item(
                "module.a",
                "queue",
                "Build queue",
            )],
        ));
        shared.adopt_module_statuses(vec![(
            "module.a/queue".into(),
            Ok(sinomo_runtime::module_api::app::StatusItemResponse {
                text: "Builds ok".into(),
                tone: sinomo_runtime::module_api::app::StatusTone::Success,
                ..Default::default()
            }),
        )]);
        crate::ui::files::seed_tasks_for_test(&shared.root_scope(), 2, 1);
        capture(&shared, "status-items")?;

        let shared = docked_shared();
        shared.set_theme_mode(crate::theme::AppThemeMode::Light);
        let app = shell_app(&shared)?;
        show_panel(
            &shared,
            DrawerPanel::Tool(ToolPanel::Cluster(ClusterSubview::Overview)),
        );
        show_panel(&shared, DrawerPanel::Tool(ToolPanel::Tasks));
        app.run_until_idle()?;
        let path = dir.join("sinomo-app-layout-chat-with-cluster.png");
        app.main_window()?.capture_screenshot()?.write_png(&path)?;
        println!("wrote {}", path.display());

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
            .with_name("New tab")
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

        let shared = docked_shared();
        shared.set_theme_mode(crate::theme::AppThemeMode::Dark);
        shared.set_accent(crate::theme::AppAccent::Violet);
        shared.set_density(crate::theme::AppDensity::Compact);
        shared.set_active_tab(Tab::Settings);
        capture(&shared, "accent-violet-compact")?;
        let shared = docked_shared();
        shared.set_theme_mode(crate::theme::AppThemeMode::Light);
        shared.set_accent(crate::theme::AppAccent::Teal);
        shared.set_active_tab(Tab::Files);
        capture(&shared, "accent-teal-light")?;

        let shared = docked_shared();
        shared.set_theme_mode(crate::theme::AppThemeMode::Dark);
        shared.set_active_tab(Tab::Settings);
        shared
            .settings_mut()
            .open(crate::ui::settings::SettingsSection::Shortcuts);
        capture(&shared, "shortcuts")?;

        // A panel held over another layout's button, before that layout opens.
        let shared = docked_shared();
        shared.set_theme_mode(crate::theme::AppThemeMode::Dark);
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        let chat_tab = dock_tab(&window, "New chat")?;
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
