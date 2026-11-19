//! A destination's title-bar button: it opens the destination's built-in layout, and its
//! context menu resets that layout.
use crate::state::{LayoutId, Shared, Tab};
use std::{cell::Cell, rc::Rc};
use sui::{
    ArrangeCtx, Constraints, ContextMenu, ContextMenuHandle, Event, EventCtx, IconButton,
    MeasureCtx, MenuItem, PaintCtx, Point, PointerEventKind, PointerKind, Rect, SemanticsCtx, Size,
    TimerToken, Widget, WidgetPod, WidgetPodMutVisitor, WidgetPodVisitor,
};

/// How long a touch rests on the button before its menu opens.
const LONG_PRESS_SECONDS: f64 = 0.5;
/// How far a touch may drift and still count as resting.
const LONG_PRESS_SLOP: f32 = 10.0;

pub(super) struct PinnedTab {
    shared: Shared,
    child: WidgetPod,
    menu: ContextMenuHandle,
    /// A touch that is down on the button, and the timer that turns it into a long press.
    touch: Cell<Option<(Point, TimerToken)>>,
    /// Where the button is, for a panel drag held over it.
    bounds: Rc<Cell<Rect>>,
}

impl PinnedTab {
    pub fn new(shared: Shared, destination: Tab, bounds: Rc<Cell<Rect>>) -> Self {
        let selected = shared.clone();
        let activate = shared.clone();
        let theme = shared.clone();
        let control = IconButton::from_image(
            super::shell::tab_icons()[destination.index()].handle(),
            destination.title(),
        )
        .description(format!("Pinned {} tab", destination.title()))
        .appearance(sui::ButtonAppearance::Ghost)
        .tone(sui::SemanticTone::Neutral)
        .selected_when(move || {
            selected.signals().active_layout.get().0 == LayoutId::Builtin(destination)
        })
        .theme_when(move || {
            let theme = theme.theme();
            // Touch platforms size destinations to the touch target.
            if cfg!(target_os = "android") {
                let mut touch = theme;
                touch.metrics.icon_button_size = theme.metrics.touch_target_size;
                touch
            } else {
                theme
            }
        })
        .on_press_with_ctx(move |ctx| {
            activate.set_active_tab(destination);
            ctx.request_measure();
            ctx.request_arrange();
            ctx.request_semantics();
            ctx.request_paint();
        });
        let menu = ContextMenuHandle::new();
        let menu_theme = shared.clone();
        let reset = shared.clone();
        let layout_menu = ContextMenu::new(format!("{} layout menu", destination.title()), control)
            .handle(menu.clone())
            .item(MenuItem::new("Reset layout"))
            .theme_when(move || menu_theme.theme())
            .on_activate_with_ctx(move |ctx, _index, _item| {
                reset.reset_layout(LayoutId::Builtin(destination));
                ctx.request_measure();
                ctx.request_arrange();
                ctx.request_semantics();
                ctx.request_paint();
            });
        Self {
            shared,
            child: WidgetPod::new(layout_menu),
            menu,
            touch: Cell::new(None),
            bounds,
        }
    }

    fn cancel_long_press(&self, ctx: &mut EventCtx) {
        if let Some((_, timer)) = self.touch.take() {
            ctx.cancel_timer(timer);
        }
    }
}

impl Widget for PinnedTab {
    fn event(&mut self, ctx: &mut EventCtx, event: &Event) {
        // A secondary click opens the menu through the context menu itself. Touch has no
        // secondary button, so a touch that rests on the button opens it instead.
        match event {
            Event::Pointer(pointer) if pointer.pointer_kind == PointerKind::Touch => {
                match pointer.kind {
                    PointerEventKind::Down => {
                        self.cancel_long_press(ctx);
                        let timer = ctx.schedule_timer_after(LONG_PRESS_SECONDS);
                        self.touch.set(Some((pointer.position, timer)));
                    }
                    PointerEventKind::Move => {
                        if let Some((start, _)) = self.touch.get() {
                            let drift = pointer.position - start;
                            if drift.x.abs() > LONG_PRESS_SLOP || drift.y.abs() > LONG_PRESS_SLOP {
                                self.cancel_long_press(ctx);
                            }
                        }
                    }
                    _ => self.cancel_long_press(ctx),
                }
            }
            Event::Wake(sui::WakeEvent::Timer { token, .. }) => {
                if let Some((position, timer)) = self.touch.get()
                    && timer == *token
                {
                    self.touch.set(None);
                    self.menu.open_at(ctx, position);
                }
            }
            _ => {}
        }
    }

    fn measure(&mut self, ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        ctx.observe(&self.shared.signals().active_layout);
        self.child.measure(ctx, constraints)
    }

    fn arrange(&mut self, ctx: &mut ArrangeCtx, bounds: Rect) {
        self.bounds.set(bounds);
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
