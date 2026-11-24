//! Retained tab bodies and the title bar's destinations, layout tabs, and tools.
use crate::state::{LayoutId, Shared, Tab, WorkspaceSelection, WorkspaceTabKind};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use sui::{
    ArrangeCtx, BrowserTabBar, Constraints, ContextMenu, Event, EventCtx, IconButton, IconGlyph,
    MeasureCtx, MenuItem, PaintCtx, Point, PointerButton, PointerEventKind, Rect, ScrollState,
    ScrollView, SemanticsCtx, Signal, Size, TrailingSlotRow, Widget, WidgetPod,
    WidgetPodMutVisitor, WidgetPodVisitor, containers::Padding,
};

/// How far a press on a drawer row travels before it becomes a drag.
const DRAWER_DRAG_SLOP: f32 = 6.0;

/// A drawer row asks the drawer to drag its panel. The drawer closes when a drag starts, and
/// a drag ends with the widget that started it, so the row cannot start it itself.
struct DrawerDragRequest {
    panel: super::dock::DrawerPanel,
    pointer_id: u64,
    start: Point,
}

const DRAWER_BEGIN_DRAG: sui::CommandKey<DrawerDragRequest> =
    sui::CommandKey::new("sinomo.panel-drawer.begin-drag");

pub(super) struct TabStrip {
    shared: Shared,
    child: WidgetPod,
    scroll: ScrollState,
    selected_bounds: Rc<Cell<Option<Rect>>>,
    tab_width_limit: Rc<Cell<f32>>,
    last_selection: Option<((LayoutId, u64), Vec<(u64, String)>, Size, Option<Rect>)>,
}

fn relayout(ctx: &mut EventCtx) {
    ctx.request_measure();
    ctx.request_arrange();
    ctx.request_semantics();
    ctx.request_paint();
}

/// The custom layout a title-bar tab stands for.
fn layout_of_tab(shared: &Shared, index: usize) -> Option<u64> {
    shared
        .signals()
        .layout_tabs
        .get()
        .get(index)
        .map(|(id, _)| *id)
}

impl TabStrip {
    pub fn new(
        shared: Shared,
        compact: Rc<Cell<bool>>,
        commands: Rc<super::commands::CommandCenter>,
    ) -> Self {
        use super::dock;

        let labels = shared.clone();
        let selected = shared.clone();
        let select = shared.clone();
        let close = shared.clone();
        let theme = shared.clone();
        let tab_width_limit = Rc::new(Cell::new(220.0));
        let theme_width_limit = tab_width_limit.clone();
        // The layout whose tab took the secondary press that opens the tab menu. A press
        // beside the tabs leaves it empty, and the menu is then for the layout on screen.
        let menu_target: Rc<Cell<Option<u64>>> = Rc::new(Cell::new(None));
        let pressed = shared.clone();
        let pressed_target = menu_target.clone();
        let drag_payload = shared.clone();
        let drag_start = shared.clone();
        let drag_end = shared.clone();
        let drop = shared.clone();
        let dwell = shared.clone();
        let tabs = BrowserTabBar::new("shell-tabs")
            .max_tab_width(220.0)
            .text_overflow(sui::TextOverflow::Ellipsis)
            // One tab per custom layout. A layout that holds a single panel reads as that
            // panel's tab.
            .tabs_when(move || {
                labels
                    .signals()
                    .layout_tabs
                    .get()
                    .into_iter()
                    .map(|(_, title)| title)
                    .collect::<Vec<_>>()
            })
            .selected_when(move || match selected.signals().active_layout.get().0 {
                LayoutId::Builtin(_) => None,
                LayoutId::Custom(id) => selected
                    .signals()
                    .layout_tabs
                    .get()
                    .iter()
                    .position(|(layout, _)| *layout == id),
            })
            .theme_when(move || {
                // Narrow viewports may not fit the stock minimum tab width.
                let mut theme = theme.theme();
                theme.metrics.tab_min_width =
                    theme.metrics.tab_min_width.min(theme_width_limit.get());
                theme
            })
            .on_change_with_ctx(move |ctx, index, _| {
                if let Some(id) = layout_of_tab(&select, index) {
                    select.open_layout(LayoutId::Custom(id));
                }
                relayout(ctx);
            })
            // Closing a layout closes every tab opened in it.
            .on_close_with_ctx(move |ctx, index, _| {
                if let Some(id) = layout_of_tab(&close, index) {
                    close.close_layout(id);
                }
                relayout(ctx);
            })
            .on_tab_secondary_press(move |_, index| {
                pressed_target.set(layout_of_tab(&pressed, index));
            })
            // Panels travel between the workspace, the drawer, and the layouts' tabs.
            .drag_scope(shared.borrow().panel_drag_scope.clone())
            // A layout that holds one panel shows no panel tabs, so its own tab drags the
            // panel. A layout with several shows their tabs to drag instead.
            .tab_drag(move |index| {
                let id = layout_of_tab(&drag_payload, index)?;
                drag_payload
                    .lone_layout_panel(id)
                    .map(|panel| panel.drag_payload())
            })
            .on_tab_drag_start(move |ctx, index| {
                if let Some(id) = layout_of_tab(&drag_start, index)
                    && let Some(panel) = drag_start.lone_layout_panel(id)
                {
                    dock::begin_panel_drag(&drag_start, panel, Some(LayoutId::Custom(id)));
                }
                relayout(ctx);
            })
            .on_tab_drag_end(move |ctx, _, _| {
                dock::end_panel_drag(&drag_end);
                relayout(ctx);
            })
            // A panel dropped on a layout's tab joins that layout, and one held over the
            // tab opens the layout so it can be dropped inside.
            .tab_drop(
                |_, drag| dock::panel_drop_effect(drag),
                move |ctx, index, drag| {
                    if let Some(id) = layout_of_tab(&drop, index) {
                        dock::drop_panel_on_layout(&drop, LayoutId::Custom(id), drag);
                    }
                    relayout(ctx);
                },
            )
            .on_tab_drop_dwell(dock::DRAG_OPEN_SECONDS, move |ctx, index, _| {
                if let Some(id) = layout_of_tab(&dwell, index) {
                    dwell.open_layout(LayoutId::Custom(id));
                }
                relayout(ctx);
            });
        let button_theme = shared.clone();
        // New layouts and every panel, in one menu.
        let add = panel_drawer(
            &shared,
            IconButton::new(IconGlyph::Add, "New tab")
                .appearance(sui::ButtonAppearance::Ghost)
                .theme_when(move || button_theme.theme()),
        );
        let scroll_state = ScrollState::new();
        let selected_bounds = Rc::new(Cell::new(None));
        let tabs = MeasuredTabs {
            tabs: Some(tabs),
            selected_bounds: selected_bounds.clone(),
            width_limit: tab_width_limit.clone(),
            menu_target: menu_target.clone(),
        };
        let scroll = ScrollView::horizontal(Padding::all(4.0, tabs))
            .state(scroll_state.clone())
            .name("Primary navigation tabs")
            .scroll_bars(false);
        // A secondary click on a layout's tab opens a menu for that layout; one beside the
        // tabs opens it for the layout on screen.
        let menu_items = shared.clone();
        let menu_action = shared.clone();
        let strip_menu_theme = shared.clone();
        let items_target = menu_target.clone();
        let action_target = menu_target;
        let menu_layout = |shared: &Shared, target: &Cell<Option<u64>>| match target.get() {
            Some(id) => LayoutId::Custom(id),
            None => shared.active_layout(),
        };
        let scroll = ContextMenu::new("Layout menu", scroll)
            .items_when(move || {
                let custom = matches!(menu_layout(&menu_items, &items_target), LayoutId::Custom(_));
                let docked = menu_items.borrow().dock.is_some();
                vec![
                    MenuItem::new("Rename layout…").enabled(custom && docked),
                    MenuItem::new("Reset layout").enabled(docked),
                    MenuItem::new("Close layout")
                        .enabled(custom)
                        .separator_before(true),
                ]
            })
            .theme_when(move || strip_menu_theme.theme())
            .on_activate_path_with_ctx(move |ctx, path, _| {
                let layout = menu_layout(&menu_action, &action_target);
                match (path.as_slice(), layout) {
                    ([0], LayoutId::Custom(id)) => menu_action.begin_layout_rename(id),
                    ([1], layout) => menu_action.reset_layout(layout),
                    ([2], LayoutId::Custom(id)) => {
                        menu_action.close_layout(id);
                    }
                    _ => {}
                }
                relayout(ctx);
            });
        // Both destination presentations stay mounted; the compact breakpoint only switches them.
        let navigate = shared.clone();
        let nav_theme = shared.clone();
        let navigation = ContextMenu::new(
            "Application navigation",
            sui::Button::new("Navigate")
                .icon(IconGlyph::MoreHorizontal)
                .appearance(sui::ButtonAppearance::Ghost)
                .enabled_when({
                    let shared = shared.clone();
                    move || !shared.borrow().updates.view.busy
                })
                .theme_when(move || nav_theme.theme()),
        )
        .items_when(|| {
            Tab::ALL
                .into_iter()
                .map(|tab| MenuItem::new(tab.title()))
                .collect()
        })
        .activation_button(PointerButton::Primary)
        .anchor_to_pointer(false)
        .theme_when({
            let shared = shared.clone();
            move || shared.theme()
        })
        .on_activate_path_with_ctx(move |ctx, path, _| {
            if let [index] = path.as_slice()
                && let Some(tab) = Tab::ALL.get(*index)
            {
                navigate.set_active_tab(*tab);
            }
            relayout(ctx);
        });
        let mut pinned = sui::Flex::horizontal().gap(2.0);
        for tab in Tab::ALL {
            let control = super::pinned_tab::PinnedTab::new(shared.clone(), tab);
            #[cfg(target_os = "android")]
            {
                pinned = pinned.with_child(control);
            }
            #[cfg(not(target_os = "android"))]
            {
                let tooltip_theme = shared.clone();
                pinned = pinned.with_child(
                    sui::Tooltip::new(tab.title(), control)
                        .placement(sui::TooltipPlacement::Below)
                        .theme_when(move || tooltip_theme.theme()),
                );
            }
        }
        let tools = title_bar_tools(&shared, &commands);
        let tools_compact = compact.clone();
        // The compact title bar has no room for them; the shortcut and the palette remain.
        let tools = sui::SwitchView::new()
            .selected_when(move || usize::from(tools_compact.get()))
            .with_child(tools)
            .with_child(sui::SizedBox::new());
        let destinations = sui::SwitchView::new()
            .selected_when(move || usize::from(compact.get()))
            .with_child(pinned)
            .with_child(navigation);
        let content = sui::Flex::horizontal()
            .align_items(sui::Alignment::Center)
            .with_child(Padding::symmetric(4.0, 4.0, destinations))
            .with_item(scroll, sui::FlexItem::flex(1.0).min_width(0.0))
            .with_child(tools);
        let child = WidgetPod::new(
            TrailingSlotRow::new(content, Padding::symmetric(2.0, 4.0, add))
                .trailing_width(36.0)
                .trailing_height(40.0),
        );
        Self {
            shared,
            child,
            scroll: scroll_state,
            selected_bounds,
            tab_width_limit,
            last_selection: None,
        }
    }
}

/// Command search, beside the New tab button.
fn title_bar_tools(
    shared: &Shared,
    commands: &Rc<super::commands::CommandCenter>,
) -> impl Widget + use<> {
    let search_theme = shared.clone();
    let tooltip_theme = shared.clone();
    let open = Rc::clone(commands);
    let search = sui::Tooltip::new(
        "Search commands",
        IconButton::new(IconGlyph::Search, "Search commands")
            .appearance(sui::ButtonAppearance::Ghost)
            .theme_when(move || search_theme.theme())
            .on_press(move || open.request_open()),
    )
    .placement(sui::TooltipPlacement::Below)
    .theme_when(move || tooltip_theme.theme());
    Padding::symmetric(2.0, 4.0, search)
}

/// What a row of the add menu does.
#[derive(Clone, Copy, PartialEq)]
enum DrawerEntry {
    /// Open a tab in a layout of its own.
    NewTab(WorkspaceTabKind),
    /// Open a layout with no panels.
    EmptyLayout,
    /// Add a panel to the layout on screen.
    Panel(super::dock::DrawerPanel),
}

impl DrawerEntry {
    fn title(self, shared: &Shared) -> String {
        match self {
            Self::NewTab(WorkspaceTabKind::Files) => "Files tab".into(),
            Self::NewTab(_) => "Chat tab".into(),
            Self::EmptyLayout => "Empty layout".into(),
            Self::Panel(panel) => panel.title(shared),
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::NewTab(_) => "Open a new tab in a layout of its own",
            Self::EmptyLayout => "Open a layout with no panels",
            Self::Panel(_) => "Show this panel, or drag it into the workspace",
        }
    }

    /// Whether the row can be used now. Panels and empty layouts need the docked
    /// workspace, and a new tab waits for an update to finish.
    fn available(self, shared: &Shared) -> bool {
        let app = shared.borrow();
        match self {
            Self::NewTab(_) => !app.updates.view.busy,
            Self::EmptyLayout | Self::Panel(_) => app.dock.is_some(),
        }
    }
}

/// The add menu, opened from the + button: new layouts first, then every panel the app has.
/// Clicking a panel adds it to the layout on screen and brings it forward; dragging one out
/// places it where it is dropped. From the keyboard, the arrow keys move between rows and
/// Enter or Space chooses the focused one.
pub(super) fn panel_drawer(shared: &Shared, trigger: impl Widget + 'static) -> PanelDrawer {
    use super::dock::DrawerPanel;

    let open = shared.signals().panel_drawer_open.clone();
    let host = Rc::new(Cell::new(None));
    let order: Rc<RefCell<Vec<Option<sui::WidgetId>>>> = Rc::new(RefCell::new(Vec::new()));
    // The rows are rebuilt when the modules' panels change.
    let rows = {
        let shared = shared.clone();
        let open = open.clone();
        let order = order.clone();
        let host = host.clone();
        sui::RebuildOnChange::key_from(shared.signals().modules.clone(), move |_| {
            let reader = super::kit::shared_reader(&shared);
            let mut rows = super::kit::Column::new(&reader, |_| 2.0);
            order.borrow_mut().clear();
            let heading = |text: &'static str| {
                Padding::symmetric(
                    10.0,
                    4.0,
                    super::kit::muted_text(
                        &shared,
                        sui::Label::new(text),
                        super::kit::TextSize::Sm,
                    ),
                )
            };
            let entries = [
                DrawerEntry::NewTab(WorkspaceTabKind::Chat),
                DrawerEntry::NewTab(WorkspaceTabKind::Files),
                DrawerEntry::EmptyLayout,
            ]
            .into_iter()
            .chain(
                DrawerPanel::all(&shared)
                    .into_iter()
                    .map(DrawerEntry::Panel),
            );
            rows.push(heading("New layout"));
            let mut section = 0;
            for (index, entry) in entries.enumerate() {
                let this = match entry {
                    DrawerEntry::NewTab(_) | DrawerEntry::EmptyLayout => 0,
                    DrawerEntry::Panel(DrawerPanel::Surface(_)) => 1,
                    DrawerEntry::Panel(DrawerPanel::Tool(_)) => 2,
                    DrawerEntry::Panel(DrawerPanel::Module(_)) => 3,
                };
                if this != section {
                    let theme = shared.clone();
                    rows.push(Padding::symmetric(
                        0.0,
                        4.0,
                        sui::Separator::horizontal().theme_when(move || theme.theme()),
                    ));
                    if section == 0 {
                        rows.push(heading("Add panel"));
                    }
                    section = this;
                }
                rows.push(DrawerRow::new(
                    &shared,
                    entry,
                    open.clone(),
                    index,
                    order.clone(),
                    host.clone(),
                ));
            }
            WidgetPod::new(rows)
        })
    };
    let theme = shared.clone();
    let changed = open.clone();
    let by_pointer = Rc::new(Cell::new(false));
    let opened_by_pointer = by_pointer.clone();
    let popover = sui::Popover::new(
        "Add menu",
        trigger,
        sui::SizedBox::new().width(220.0).child(rows),
    )
    .alignment(sui::PopoverAlignment::End)
    .theme_when(move || theme.theme())
    .open_from(open.clone())
    // The popover reports the changes it makes itself: a click on the icon, or a dismissal.
    .on_open_change(move |open| {
        opened_by_pointer.set(open);
        changed.set(open);
    });
    PanelDrawer {
        shared: shared.clone(),
        popover: WidgetPod::new(popover),
        open,
        order,
        host,
        by_pointer,
        was_open: false,
        focus_pending: false,
        drag: None,
    }
}

/// The drawer around its popover. It stays mounted while the popover is closed, so it is the
/// part that starts a row's drag and that moves keyboard focus to the first row on opening.
pub(super) struct PanelDrawer {
    shared: Shared,
    popover: WidgetPod,
    open: Signal<bool>,
    /// Every row's widget, in order.
    order: Rc<RefCell<Vec<Option<sui::WidgetId>>>>,
    /// This widget, for the rows to send their drag requests to.
    host: Rc<Cell<Option<sui::WidgetId>>>,
    /// Whether the drawer was opened by a click on its icon rather than by its command.
    by_pointer: Rc<Cell<bool>>,
    was_open: bool,
    focus_pending: bool,
    /// The drag in progress, and the pointer carrying it.
    drag: Option<(sui::DragSessionId, u64)>,
}

impl Widget for PanelDrawer {
    fn command(&mut self, ctx: &mut EventCtx, command: &sui::Command<'_>) {
        let Some(request) = command.get(DRAWER_BEGIN_DRAG) else {
            return;
        };
        if self.drag.is_some() {
            return;
        }
        let scope = self.shared.borrow().panel_drag_scope.clone();
        let panel = request.panel.panel();
        let payload = panel.drag_payload();
        let label = request.panel.title(&self.shared);
        let session = ctx.begin_drag(
            scope.id(),
            request.pointer_id,
            request.start,
            payload.clone(),
            sui::DropEffect::Move,
            Some(label.clone()),
        );
        scope.set_active_drag(sui::DragPreview {
            session_id: session,
            scope_id: scope.id(),
            pointer_id: request.pointer_id,
            source: ctx.widget_id(),
            position: request.start,
            start_position: request.start,
            payload,
            allowed_effect: sui::DropEffect::Move,
            allowed_effects: sui::DropEffect::Move.into(),
            preview_label: Some(label.into()),
        });
        self.drag = Some((session, request.pointer_id));
        ctx.request_pointer_capture(request.pointer_id);
        super::dock::begin_panel_drag(&self.shared, panel, None);
        // The drawer closes so the workspace under it can take the drop.
        self.open.set(false);
        relayout(ctx);
        ctx.set_handled();
    }

    fn event(&mut self, ctx: &mut EventCtx, event: &Event) {
        match event {
            Event::Wake(sui::WakeEvent::AnimationFrame { .. }) if self.focus_pending => {
                self.focus_pending = false;
                if let Some(Some(first)) = self.order.borrow().first() {
                    ctx.request_focus_for(*first);
                }
            }
            Event::Drag(drag)
                if drag.kind == sui::DragEventKind::End
                    && self
                        .drag
                        .is_some_and(|(session, _)| session == drag.session_id) =>
            {
                self.drag = None;
                self.shared
                    .borrow()
                    .panel_drag_scope
                    .finish_drag(drag.session_id);
                super::dock::end_panel_drag(&self.shared);
                relayout(ctx);
            }
            // Opened with the pointer, the drawer shows no focused row until an arrow key
            // asks for one.
            Event::Keyboard(key)
                if key.state == sui::KeyState::Pressed
                    && self.open.get()
                    && ctx.phase() != sui::EventPhase::Capture
                    && !ctx.is_handled()
                    && matches!(key.key.as_str(), "ArrowDown" | "ArrowUp") =>
            {
                let order = self.order.borrow();
                let row = if key.key == "ArrowDown" {
                    order.first()
                } else {
                    order.last()
                };
                if let Some(Some(row)) = row {
                    ctx.request_focus_for(*row);
                    ctx.set_handled();
                }
            }
            Event::Pointer(pointer) => {
                let Some((session, pointer_id)) = self.drag else {
                    return;
                };
                if pointer.pointer_id != pointer_id {
                    return;
                }
                match pointer.kind {
                    PointerEventKind::Move => {
                        self.shared
                            .borrow()
                            .panel_drag_scope
                            .update_drag_position(session, pointer.position);
                        ctx.set_handled();
                    }
                    // The drag's own End follows the release.
                    PointerEventKind::Up | PointerEventKind::Cancel => {
                        ctx.release_pointer_capture(pointer_id);
                        ctx.set_handled();
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn measure(&mut self, ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        self.host.set(Some(ctx.widget_id()));
        let open = ctx.observe(&self.open);
        if open && !self.was_open && !self.by_pointer.get() {
            // Opened from the keyboard: the first row takes focus. Focus moves in an
            // event pass, so ask for one once the rows are laid out.
            self.focus_pending = true;
            ctx.request_animation_frame();
        }
        if !open {
            self.by_pointer.set(false);
        }
        self.was_open = open;
        self.popover.measure(ctx, constraints)
    }

    fn arrange(&mut self, ctx: &mut ArrangeCtx, bounds: Rect) {
        self.popover.arrange(ctx, bounds);
    }

    fn paint(&self, ctx: &mut PaintCtx) {
        self.popover.paint(ctx);
    }

    fn semantics(&self, ctx: &mut SemanticsCtx) {
        self.popover.semantics(ctx);
    }

    fn visit_children(&self, visitor: &mut dyn WidgetPodVisitor) {
        visitor.visit(&self.popover);
    }

    fn visit_children_mut(&mut self, visitor: &mut dyn WidgetPodMutVisitor) {
        visitor.visit(&mut self.popover);
    }
}

/// One row of the add menu. A click chooses it; a press on a panel that travels drags the
/// panel into the workspace or onto a layout's tab.
struct DrawerRow {
    shared: Shared,
    entry: DrawerEntry,
    drawer_open: Signal<bool>,
    /// This row's place among the rows, and every row's widget in order.
    index: usize,
    order: Rc<RefCell<Vec<Option<sui::WidgetId>>>>,
    label: WidgetPod,
    hovered: bool,
    /// The pointer that is down on the row, and where it went down.
    press: Option<(u64, Point)>,
    /// The drawer, which starts this row's drags.
    host: Rc<Cell<Option<sui::WidgetId>>>,
}

impl DrawerRow {
    fn new(
        shared: &Shared,
        entry: DrawerEntry,
        drawer_open: Signal<bool>,
        index: usize,
        order: Rc<RefCell<Vec<Option<sui::WidgetId>>>>,
        host: Rc<Cell<Option<sui::WidgetId>>>,
    ) -> Self {
        let style = shared.clone();
        let color = shared.clone();
        let title = entry.title(shared);
        let label = sui::Label::new(title.clone())
            .text_style_when(move || {
                super::kit::body_text_style(&style, super::kit::TextSize::Base)
            })
            .color_when(move || super::kit::palette(&color).text);
        Self {
            shared: shared.clone(),
            entry,
            drawer_open,
            index,
            order,
            label: WidgetPod::new(
                sui::SemanticRegion::new(title, Padding::symmetric(10.0, 6.0, label))
                    .description(entry.description())
                    .role(sui::SemanticsRole::Button),
            ),
            hovered: false,
            press: None,
            host,
        }
    }

    fn set_hovered(&mut self, ctx: &mut EventCtx, hovered: bool) {
        if self.hovered != hovered {
            self.hovered = hovered;
            ctx.request_paint();
        }
    }

    fn show(&mut self, ctx: &mut EventCtx) {
        match self.entry {
            DrawerEntry::NewTab(kind) => {
                self.shared.new_workspace_tab(kind);
            }
            DrawerEntry::EmptyLayout => self.shared.new_empty_layout(),
            DrawerEntry::Panel(panel) => super::dock::show_panel(&self.shared, panel),
        }
        self.drawer_open.set(false);
        relayout(ctx);
    }

    /// Move keyboard focus to the row `step` places away, stopping at either end.
    fn focus_neighbor(&self, ctx: &mut EventCtx, step: isize) {
        let order = self.order.borrow();
        let last = order.len().saturating_sub(1) as isize;
        let next = (self.index as isize + step).clamp(0, last) as usize;
        if let Some(Some(row)) = order.get(next) {
            ctx.request_focus_for(*row);
        }
    }

    fn key(&mut self, ctx: &mut EventCtx, key: &str) {
        let rows = self.order.borrow().len() as isize;
        match key {
            "Enter" | " " => self.show(ctx),
            "ArrowDown" => self.focus_neighbor(ctx, 1),
            "ArrowUp" => self.focus_neighbor(ctx, -1),
            "Home" => self.focus_neighbor(ctx, -rows),
            "End" => self.focus_neighbor(ctx, rows),
            _ => return,
        }
        ctx.set_handled();
    }

    /// Hand the press to the drawer as a drag of the row's panel.
    fn begin_drag(&mut self, ctx: &mut EventCtx, pointer_id: u64, start: Point) {
        let DrawerEntry::Panel(panel) = self.entry else {
            return;
        };
        let Some(host) = self.host.get() else {
            return;
        };
        self.hovered = false;
        ctx.release_pointer_capture(pointer_id);
        ctx.post_command(
            host,
            DRAWER_BEGIN_DRAG,
            DrawerDragRequest {
                panel,
                pointer_id,
                start,
            },
        );
        ctx.request_paint();
    }
}

impl Widget for DrawerRow {
    fn event(&mut self, ctx: &mut EventCtx, event: &Event) {
        if !self.entry.available(&self.shared) {
            return;
        }
        let pointer = match event {
            Event::Pointer(pointer) => pointer,
            Event::Keyboard(key) if ctx.is_focused() && key.state == sui::KeyState::Pressed => {
                self.key(ctx, key.key.as_str());
                return;
            }
            _ => return,
        };
        let inside = ctx.bounds().contains(pointer.position);
        match pointer.kind {
            PointerEventKind::Down
                if pointer.button == Some(PointerButton::Primary)
                    && inside
                    && ctx.phase() != sui::EventPhase::Capture =>
            {
                self.press = Some((pointer.pointer_id, pointer.position));
                ctx.request_pointer_capture(pointer.pointer_id);
                ctx.request_paint();
                ctx.set_handled();
            }
            PointerEventKind::Move => {
                let Some((pointer_id, start)) = self.press else {
                    self.set_hovered(ctx, inside);
                    return;
                };
                if pointer_id != pointer.pointer_id {
                    return;
                }
                let travel = pointer.position - start;
                if travel.x.abs() > DRAWER_DRAG_SLOP || travel.y.abs() > DRAWER_DRAG_SLOP {
                    self.press = None;
                    self.begin_drag(ctx, pointer_id, start);
                }
                ctx.set_handled();
            }
            PointerEventKind::Up => {
                if let Some((pointer_id, _)) = self.press
                    && pointer_id == pointer.pointer_id
                {
                    self.press = None;
                    ctx.release_pointer_capture(pointer_id);
                    if inside {
                        self.show(ctx);
                    } else {
                        relayout(ctx);
                    }
                    ctx.set_handled();
                }
            }
            PointerEventKind::Enter => self.set_hovered(ctx, inside),
            PointerEventKind::Leave => self.set_hovered(ctx, false),
            PointerEventKind::Cancel => {
                if let Some((pointer_id, _)) = self.press.take() {
                    ctx.release_pointer_capture(pointer_id);
                }
                self.set_hovered(ctx, false);
            }
            _ => {}
        }
    }

    fn accepts_focus(&self) -> bool {
        self.shared.borrow().dock.is_some()
    }

    fn focus_changed(&mut self, ctx: &mut EventCtx, _focused: bool) {
        ctx.request_paint();
    }

    fn measure(&mut self, ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        {
            let mut order = self.order.borrow_mut();
            if order.len() <= self.index {
                order.resize(self.index + 1, None);
            }
            order[self.index] = Some(ctx.widget_id());
        }
        let size = self.label.measure(ctx, constraints);
        // Rows fill the drawer so the whole width takes a press.
        Size::new(
            if constraints.max.width.is_finite() {
                constraints.max.width
            } else {
                size.width
            },
            size.height,
        )
    }

    fn arrange(&mut self, ctx: &mut ArrangeCtx, bounds: Rect) {
        self.label.arrange(ctx, bounds);
    }

    fn paint(&self, ctx: &mut PaintCtx) {
        let theme = self.shared.theme();
        if self.hovered || self.press.is_some() {
            super::widgets::fill_round_rect(
                ctx,
                ctx.bounds(),
                theme.palette.control_hover,
                theme.radius.md,
            );
        }
        if ctx.is_focused() {
            ctx.stroke(
                sui::Path::rounded_rect(ctx.bounds().inflate(-1.0, -1.0), theme.radius.md),
                theme.palette.focus_ring,
                sui::StrokeStyle::new(theme.metrics.focus_ring_width),
            );
        }
        self.label.paint(ctx);
    }

    fn semantics(&self, ctx: &mut SemanticsCtx) {
        self.label.semantics(ctx);
    }

    fn visit_children(&self, visitor: &mut dyn WidgetPodVisitor) {
        visitor.visit(&self.label);
    }

    fn visit_children_mut(&mut self, visitor: &mut dyn WidgetPodMutVisitor) {
        visitor.visit(&mut self.label);
    }
}

impl Widget for TabStrip {
    fn measure(&mut self, ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        let ids = ctx.observe(&self.shared.signals().layout_tabs);
        let selected = ctx.observe(&self.shared.signals().active_layout);
        let size = self.child.measure(ctx, constraints);
        // The horizontal scroller measures its content without a width bound.
        // Cap each tab to the actual viewport so revealing Close cannot scroll
        // the beginning of the selected document's name off the screen.
        let limit = (self.scroll.viewport_size().width - 8.0).clamp(0.0, 220.0);
        if self.tab_width_limit.replace(limit) != limit {
            self.child.measure(ctx, constraints);
        }
        let key = (selected, ids, size, self.selected_bounds.get());
        if self.last_selection.as_ref() != Some(&key) {
            self.last_selection = Some(key);
            if let Some(bounds) = self.selected_bounds.get() {
                let offset = self.scroll.current_offset().x;
                let viewport = self.scroll.viewport_size().width;
                let left = bounds.x();
                let right = bounds.max_x() + 8.0;
                let next = if left < offset {
                    left
                } else if right > offset + viewport {
                    right - viewport
                } else {
                    offset
                };
                if self.scroll.set_offset(sui::Vector::new(next, 0.0)) {
                    self.child.measure(ctx, constraints);
                }
            }
        }
        size
    }
    fn arrange(&mut self, ctx: &mut ArrangeCtx, bounds: Rect) {
        self.child.arrange(ctx, bounds);
    }
    fn paint(&self, ctx: &mut PaintCtx) {
        self.child.paint(ctx);
    }
    fn semantics(&self, ctx: &mut SemanticsCtx) {
        self.child.semantics(ctx);
    }
    fn visit_children(&self, visitor: &mut dyn WidgetPodVisitor) {
        visitor.visit(&self.child);
    }
    fn visit_children_mut(&mut self, visitor: &mut dyn WidgetPodMutVisitor) {
        visitor.visit(&mut self.child);
    }
}

struct MeasuredTabs {
    tabs: Option<BrowserTabBar>,
    selected_bounds: Rc<Cell<Option<Rect>>>,
    width_limit: Rc<Cell<f32>>,
    /// The layout the tab menu is for; see [`TabStrip::new`].
    menu_target: Rc<Cell<Option<u64>>>,
}

impl Widget for MeasuredTabs {
    fn event(&mut self, ctx: &mut EventCtx, event: &sui::Event) {
        if let Event::Pointer(pointer) = event
            && pointer.kind == PointerEventKind::Down
            && pointer.button == Some(PointerButton::Secondary)
        {
            // The tab bar names the tab under the press, if there is one.
            self.menu_target.set(None);
        }
        self.tabs.as_mut().unwrap().event(ctx, event);
    }
    fn measure(&mut self, ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        // SUI 0.6 exposes this setting through its consuming builder; taking
        // and returning the same widget preserves its interaction state.
        self.tabs = self
            .tabs
            .take()
            .map(|tabs| tabs.max_tab_width(self.width_limit.get()));
        let tabs = self.tabs.as_mut().unwrap();
        let size = tabs.measure(ctx, constraints);
        self.selected_bounds.set(tabs.selected_tab_bounds());
        size
    }
    fn arrange(&mut self, ctx: &mut ArrangeCtx, bounds: Rect) {
        self.tabs.as_mut().unwrap().arrange(ctx, bounds);
    }
    fn paint(&self, ctx: &mut PaintCtx) {
        self.tabs.as_ref().unwrap().paint(ctx);
    }
    fn semantics(&self, ctx: &mut SemanticsCtx) {
        self.tabs.as_ref().unwrap().semantics(ctx);
    }
    fn accepts_focus(&self) -> bool {
        self.tabs.as_ref().unwrap().accepts_focus()
    }
    fn focus_changed(&mut self, ctx: &mut EventCtx, focused: bool) {
        self.tabs.as_mut().unwrap().focus_changed(ctx, focused);
    }
}

pub(super) struct TabContents {
    shared: Shared,
    selected: WorkspaceSelection,
    children: Vec<(WorkspaceSelection, WidgetPod)>,
}

impl TabContents {
    pub fn new(shared: Shared) -> Self {
        let selected = shared.signals().workspace_selection.get();
        Self {
            shared,
            selected,
            children: Vec::new(),
        }
    }

    fn active(&self) -> Option<&WidgetPod> {
        self.children
            .iter()
            .find(|(key, _)| *key == self.selected)
            .map(|(_, pod)| pod)
    }
    fn active_mut(&mut self) -> Option<&mut WidgetPod> {
        self.children
            .iter_mut()
            .find(|(key, _)| *key == self.selected)
            .map(|(_, pod)| pod)
    }
}

impl Widget for TabContents {
    fn measure(&mut self, ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        let ids = ctx.observe(&self.shared.signals().workspace_tabs);
        self.selected = ctx.observe(&self.shared.signals().workspace_selection);
        self.children.retain(|(key, _)| match key {
            WorkspaceSelection::Pinned(_) => true,
            WorkspaceSelection::Open(id) => ids.contains(id),
        });
        if self.active().is_none() {
            let Some(child) = super::dock::build_surface(&self.shared, self.selected) else {
                return constraints.clamp(Size::ZERO);
            };
            self.children.push((self.selected, child));
        }
        self.active_mut().unwrap().measure(ctx, constraints)
    }
    fn arrange(&mut self, ctx: &mut ArrangeCtx, bounds: Rect) {
        if let Some(child) = self.active_mut() {
            child.arrange(ctx, bounds);
        }
    }
    fn paint(&self, ctx: &mut PaintCtx) {
        if let Some(child) = self.active() {
            child.paint(ctx);
        }
    }
    fn semantics(&self, ctx: &mut SemanticsCtx) {
        if let Some(child) = self.active() {
            child.semantics(ctx);
        }
    }
    fn visit_children(&self, visitor: &mut dyn WidgetPodVisitor) {
        if let Some(child) = self.active() {
            visitor.visit(child);
        }
    }
    fn visit_children_mut(&mut self, visitor: &mut dyn WidgetPodMutVisitor) {
        if let Some(child) = self.active_mut() {
            visitor.visit(child);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{backend::Backend, state::AppState};
    use sui::{Event, SemanticsRole, WindowEvent};

    #[test]
    fn mobile_p2_document_tab_fits_viewport_with_extra_large_text() -> sui::Result<()> {
        let root = sinomo_testdir::TestDir::new("app-mobile-p2-tabs");
        let backend = Backend::local_fallback_for_data_dir(
            sinomo_runtime::local::SinomoDataDir::new(root.to_path_buf()),
        );
        let shared = Shared::new(AppState::ready(backend));
        shared.set_text_scale(crate::theme::AppTextScale::ExtraLarge);
        let name = "mobile-smoke-with-a-long-document-name.txt";
        shared
            .open_document_tab(
                crate::ui::files::FilesSourceKind::Sifs,
                format!("/{name}"),
                name.into(),
            )
            .unwrap();
        let app = sui_testing::TestApp::from_runtime(crate::build_runtime(shared.clone())?)?;
        let window = app.main_window()?;
        for width in [380.0, 320.0, 520.0, 380.0] {
            window
                .root()
                .dispatch_event(Event::Window(WindowEvent::Resized(Size::new(width, 780.0))))?;
            window.run_until_idle()?;
            let snapshot = window.snapshot()?;
            let viewport = snapshot
                .accessibility
                .nodes
                .iter()
                .find(|node| node.name.as_deref() == Some("Primary navigation tabs"))
                .unwrap()
                .bounds;
            let tab = snapshot
                .accessibility
                .nodes
                .iter()
                .find(|node| {
                    node.role == SemanticsRole::Button && node.name.as_deref() == Some(name)
                })
                .unwrap()
                .bounds;
            let close = snapshot
                .accessibility
                .nodes
                .iter()
                .find(|node| node.name.as_deref() == Some(&format!("Close {name} tab")))
                .unwrap()
                .bounds;
            assert!(
                tab.x() >= viewport.x() - 0.5 && tab.max_x() <= viewport.max_x() + 0.5,
                "both edges of the selected tab must fit at {width}: tab={tab:?}, viewport={viewport:?}"
            );
            assert!(close.x() >= viewport.x() && close.max_x() <= viewport.max_x());
        }
        Ok(())
    }

    #[test]
    fn workspace_tabs_menu_opens_independent_tabs_and_closes_them() -> sui::Result<()> {
        let shared = Shared::new(AppState::ready(Backend::local_fallback()));
        // This test is about the tabbed workspace's title-bar strip.
        shared.set_workspace_mode(crate::backend::app_config::WorkspaceMode::Tabs);
        let app = sui_testing::TestApp::from_runtime(crate::build_runtime(shared.clone())?)?;
        let window = app.main_window()?;
        window
            .root()
            .dispatch_event(Event::Window(WindowEvent::Resized(Size::new(
                1100.0, 760.0,
            ))))?;
        let before = window.snapshot()?;
        assert!(
            !before
                .accessibility
                .nodes
                .iter()
                .any(|node| node.name.as_deref() == Some("Close Chat tab"))
        );
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("New tab")
            .click()?;
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("Chat tab")
            .click()?;
        assert_eq!(shared.layout_tabs().len(), 1);
        shared.active_scope().chat_mut().input = "tab draft".into();
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("New tab")
            .click()?;
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("Files tab")
            .click()?;
        assert_eq!(shared.layout_tabs().len(), 2);
        assert_eq!(
            shared.active_scope().workspace_kind(),
            Some(WorkspaceTabKind::Files)
        );
        if std::env::var_os("SINOMO_TABS_SHOTS").is_some() {
            let dir =
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/visual-inspection");
            std::fs::create_dir_all(&dir).unwrap();
            window
                .capture_screenshot()?
                .write_png(dir.join("workspace-tabs-desktop.png"))?;
        }
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("Close Files tab")
            .click()?;
        assert_eq!(shared.layout_tabs().len(), 1);
        assert_eq!(shared.active_scope().chat().input, "tab draft");
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("Close New chat tab")
            .click()?;
        assert!(shared.layout_tabs().is_empty());
        Ok(())
    }

    #[test]
    fn workspace_tabs_overflow_keeps_pinned_icons_and_add_button_fixed() -> sui::Result<()> {
        for width in [1100.0, 620.0, 360.0, 320.0] {
            let shared = Shared::new(AppState::ready(Backend::local_fallback()));
            // This test is about the tabbed workspace's title-bar strip.
            shared.set_workspace_mode(crate::backend::app_config::WorkspaceMode::Tabs);
            for index in 0..8 {
                let id = shared.new_workspace_tab(WorkspaceTabKind::Files).unwrap();
                shared.workspace_scope(id).unwrap().files_mut().path = format!("/Folder {index}");
            }
            let app = sui_testing::TestApp::from_runtime(crate::build_runtime(shared.clone())?)?;
            let window = app.main_window()?;
            window
                .root()
                .dispatch_event(Event::Window(WindowEvent::Resized(Size::new(width, 720.0))))?;
            let snapshot = window.snapshot()?;
            // Compact chrome replaces the pinned destinations with one navigation menu.
            let compact = width <= 620.0;
            let controls: Vec<_> = snapshot
                .accessibility
                .nodes
                .iter()
                .filter(|node| {
                    node.description
                        .as_deref()
                        .is_some_and(|description| description.starts_with("Pinned "))
                        || matches!(node.name.as_deref(), Some("New tab" | "Navigate"))
                })
                .map(|node| (node.name.clone(), node.bounds))
                .collect();
            assert_eq!(
                controls.len(),
                if compact { 2 } else { 6 },
                "fixed destinations and New tab at {width}"
            );
            for (_, bounds) in &controls {
                assert!(bounds.x() >= 0.0 && bounds.max_x() <= width);
            }
            let close = snapshot
                .accessibility
                .nodes
                .iter()
                .find(|node| node.name.as_deref() == Some("Close Folder 7 tab"))
                .unwrap();
            let scroll = snapshot
                .accessibility
                .nodes
                .iter()
                .find(|node| node.name.as_deref() == Some("Primary navigation tabs"))
                .unwrap();
            assert!(
                close.bounds.x() >= scroll.bounds.x()
                    && close.bounds.max_x() <= scroll.bounds.max_x(),
                "close must be revealed at {width}: {:?} / {:?}",
                close.bounds,
                scroll.bounds
            );
            if std::env::var_os("SINOMO_TABS_SHOTS").is_some() {
                let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("target/visual-inspection");
                std::fs::create_dir_all(&dir).unwrap();
                window
                    .capture_screenshot()?
                    .write_png(dir.join(format!("workspace-tabs-overflow-{width:.0}.png")))?;
            }
            window
                .get_by_role(SemanticsRole::ScrollView)
                .with_name("Primary navigation tabs")
                .scroll_pixels(sui::Vector::new(600.0, 0.0))?;
            let scrolled = window.snapshot()?;
            for (name, bounds) in controls {
                assert!(
                    scrolled
                        .accessibility
                        .nodes
                        .iter()
                        .any(|node| node.name == name && node.bounds == bounds)
                );
            }
            if compact {
                window
                    .get_by_role(SemanticsRole::Button)
                    .with_name("Navigate")
                    .click()?;
                window
                    .get_by_role(SemanticsRole::MenuItem)
                    .with_name("Settings")
                    .click()?;
            } else {
                window
                    .get_by_role(SemanticsRole::Button)
                    .with_name("Settings")
                    .click()?;
            }
            assert_eq!(shared.borrow().active_workspace_tab, None);
            assert_eq!(shared.active_tab(), Tab::Settings);
            if !compact {
                let selected = window.snapshot()?;
                assert!(selected.accessibility.nodes.iter().any(
                    |node| node.description.as_deref() == Some("Pinned Settings tab")
                        && node.state.selected
                ));
            }
        }
        Ok(())
    }
}
