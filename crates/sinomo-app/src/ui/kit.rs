//! The shared design kit: the one place surfaces take spacing, breakpoints, theme access, text
//! styles, and form building blocks from.
//!
//! Widgets never capture a theme. They hold a [`ThemeReader`] and read it on each layout and
//! paint, so an appearance change restyles retained widgets in place. Spacing between and inside
//! form sections comes from the theme's form metrics; [`space`] is the scale for everything the
//! theme does not size, and [`breakpoint`] names the widths at which layouts change shape.
//!
//! Forms use one pattern everywhere: a [`SectionCard`] holding [`SettingRow`]s, each a label with
//! optional help text on the left and the control, value, or status on the right.

use std::rc::Rc;

use sui::{
    Alignment, ArrangeCtx, Constraints, ContextMenu, DefaultTheme, Flex, FlexItem, IconGlyph,
    Label, MeasureCtx, MenuItem, Observable, PaintCtx, Rect, RichText, SelectionScope,
    SemanticRegion, SemanticTone, SemanticsCtx, Size, SizedBox, StatusBadge, Surface,
    SurfacePalette, Switch, TextCommand, TextDocument, TextInput, ThemeTextToken, Widget,
    WidgetPod, WidgetPodMutVisitor, WidgetPodVisitor,
};

use crate::state::Shared;
use crate::ui::widgets::{Boxed, Restyle};

/// The spacing scale, in logical pixels. Surfaces name a step instead of a literal so related
/// gaps and paddings stay equal across the app.
pub(crate) mod space {
    /// Between sibling controls in a toolbar or chip row.
    pub(crate) const SM: f32 = 8.0;
    /// Inside compact containers such as list rows and popups.
    pub(crate) const MD: f32 = 12.0;
    /// The standard content padding of a pane.
    pub(crate) const LG: f32 = 16.0;
    /// The content padding of a reading page, such as a settings or dashboard page.
    pub(crate) const PAGE: f32 = 22.0;
}

/// Content widths at which layouts change shape. A surface compares the width it is given, not
/// the window's, so the same rules hold when it is docked into a narrow area.
pub(crate) mod breakpoint {
    /// Below this, chrome and conversation layouts use their single-column, touch-sized form.
    pub(crate) const COMPACT: f32 = 620.0;
    /// Below this, a navigation list and its detail page become one drill-down column.
    pub(crate) const MEDIUM: f32 = 700.0;
    /// Below this, a three-pane browser drops its side panes.
    pub(crate) const EXPANDED: f32 = 880.0;
}

/// A shared closure that resolves the current widget theme. It is threaded into every control so
/// an appearance change restyles the whole tree live, with no rebuild.
pub(crate) type ThemeReader = Rc<dyn Fn() -> DefaultTheme>;

/// Clone a theme reader into a fresh `Fn() -> DefaultTheme` for one control's `theme_when`.
pub(crate) fn clone_reader(reader: &ThemeReader) -> impl Fn() -> DefaultTheme + 'static {
    let reader = Rc::clone(reader);
    move || reader()
}

/// A theme reader over the shared app theme, for builders that only receive [`Shared`].
pub(crate) fn shared_reader(shared: &Shared) -> ThemeReader {
    let shared = shared.clone();
    Rc::new(move || shared.theme())
}

/// The app chrome palette of the current theme.
pub(crate) fn palette(shared: &Shared) -> SurfacePalette {
    shared.theme().surfaces
}

/// A step on the theme's type ramp. Labels resolve it whenever they lay out, so a text-size
/// change restyles them in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextSize {
    Xs,
    Sm,
    Base,
    Lg,
    Xl,
}

impl TextSize {
    pub(crate) fn token(self, theme: &DefaultTheme) -> ThemeTextToken {
        match self {
            TextSize::Xs => theme.text.xs,
            TextSize::Sm => theme.text.sm,
            TextSize::Base => theme.text.base,
            TextSize::Lg => theme.text.lg,
            TextSize::Xl => theme.text.xl,
        }
    }
}

/// The body text style at `size`, from the current theme.
pub(crate) fn body_text_style(shared: &Shared, size: TextSize) -> sui::TextStyle {
    let theme = shared.theme();
    let token = size.token(&theme);
    sui::TextStyle {
        font_size: token.size,
        line_height: token.line_height,
        ..theme.body_text_style()
    }
}

/// Style `label` as muted body text at `size`.
pub(crate) fn muted_text(shared: &Shared, label: Label, size: TextSize) -> Label {
    let style = shared.clone();
    let color = shared.clone();
    label
        .text_style_when(move || body_text_style(&style, size))
        .color_when(move || palette(&color).text_muted)
}

/// A muted `Label` at `size` whose style and color track the theme.
pub(crate) fn muted_label_with_token(
    shared: &Shared,
    text: impl Into<String>,
    size: TextSize,
) -> Label {
    muted_text(shared, Label::new(text), size)
}

/// Below this width a row stacks its control under its label.
const ROW_STACK_BELOW_W: f32 = 520.0;
const ROW_LABEL_MIN_W: f32 = 160.0;
const ROW_LABEL_SHARE: f32 = 0.45;

/// A card title or description: fixed, or following an observed value.
enum CardText {
    Fixed(String),
    Bound {
        current: Box<dyn Fn() -> String>,
        bind: Box<dyn FnOnce(Label) -> Label>,
    },
}

impl CardText {
    fn bound<O>(text: O) -> Self
    where
        O: Observable<String> + Clone + 'static,
    {
        let current = text.clone();
        Self::Bound {
            current: Box::new(move || current.get()),
            bind: Box::new(move |label: Label| label.text_from(text)),
        }
    }

    fn label(self) -> (Label, Option<Box<dyn Fn() -> String>>) {
        match self {
            CardText::Fixed(text) => (Label::new(text), None),
            CardText::Bound { current, bind } => {
                let label = bind(Label::new(current()));
                (label, Some(current))
            }
        }
    }
}

/// A titled card that fills the page column.
pub(crate) struct SectionCard {
    title: String,
    title_text: Option<CardText>,
    title_leading: Option<Boxed>,
    description: Option<CardText>,
    header_action: Option<Boxed>,
    rows: Vec<Boxed>,
}

impl SectionCard {
    pub(crate) fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            title_text: None,
            title_leading: None,
            description: None,
            header_action: None,
            rows: Vec::new(),
        }
    }

    pub(crate) fn title_leading(mut self, widget: impl Widget + 'static) -> Self {
        self.title_leading = Some(Boxed::new(widget));
        self
    }

    /// A title that follows `title`, such as a name being edited in the card.
    pub(crate) fn title_from<O>(mut self, title: O) -> Self
    where
        O: Observable<String> + Clone + 'static,
    {
        self.title_text = Some(CardText::bound(title));
        self
    }

    pub(crate) fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(CardText::Fixed(description.into()));
        self
    }

    /// A description that follows `description`, such as a count or a loading message.
    pub(crate) fn description_from<O>(mut self, description: O) -> Self
    where
        O: Observable<String> + Clone + 'static,
    {
        self.description = Some(CardText::bound(description));
        self
    }

    /// A control beside the title, such as an Add button or an Enabled switch.
    pub(crate) fn header_action(mut self, action: impl Widget + 'static) -> Self {
        self.header_action = Some(Boxed::new(action));
        self
    }

    pub(crate) fn row(mut self, row: impl Widget + 'static) -> Self {
        self.rows.push(Boxed::new(row));
        self
    }

    pub(crate) fn build(self, shared: &Shared, reader: &ThemeReader) -> impl Widget + use<> {
        let title_text = self
            .title_text
            .unwrap_or_else(|| CardText::Fixed(self.title.clone()));
        let (title, title_name) = title_text.label();
        let title = {
            let style = shared.clone();
            let color = shared.clone();
            title
                .text_style_when(move || {
                    let mut style = body_text_style(&style, TextSize::Base);
                    style.weight = sui::FontWeight::SEMIBOLD;
                    style
                })
                .color_when(move || palette(&color).text)
        };
        let header = Column::new(reader, |theme| theme.metrics.form_section_description_gap);
        let mut header = match self.title_leading {
            Some(icon) => header.with_child(
                Flex::horizontal().align_items(Alignment::Center).gap(8.)
                    .with_item(icon, FlexItem::new().no_shrink()).with_child(title),
            ),
            None => header.with_child(title),
        };
        if let Some(description) = self.description {
            let (label, _) = description.label();
            header = header.with_child(muted_text(shared, label, TextSize::Sm));
        }
        let header = match self.header_action {
            Some(action) => Boxed::new(RowLayout::new(reader, header, action)),
            None => Boxed::new(header),
        };
        let mut body =
            Column::new(reader, |theme| theme.metrics.form_section_body_gap).with_child(header);
        for row in self.rows {
            body = body.with_child(row);
        }
        let region = SemanticRegion::new(
            self.title,
            Surface::panel(ThemedPadding::new(
                reader,
                |theme| theme.metrics.form_section_padding,
                body,
            ))
            .fill_width(true)
            .theme_when(clone_reader(reader)),
        );
        match title_name {
            Some(name) => region.name_when(name),
            None => region,
        }
    }
}

/// One setting: a label with optional help text, and the control or value it describes.
pub(crate) struct SettingRow {
    label: String,
    help: Option<CardText>,
    help_widget: Option<Boxed>,
    control: Option<Boxed>,
}

impl SettingRow {
    pub(crate) fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            help: None,
            help_widget: None,
            control: None,
        }
    }

    pub(crate) fn help(mut self, help: impl Into<String>) -> Self {
        let help = help.into();
        if !help.trim().is_empty() {
            self.help = Some(CardText::Fixed(help));
        }
        self
    }

    /// Help that follows `help`, such as a status detail reported in the background.
    pub(crate) fn help_from<O>(mut self, help: O) -> Self
    where
        O: Observable<String> + Clone + 'static,
    {
        self.help = Some(CardText::bound(help));
        self
    }

    /// Help that changes while editing, such as validation feedback; shown after any help text.
    pub(crate) fn help_widget(mut self, help: impl Widget + 'static) -> Self {
        self.help_widget = Some(Boxed::new(help));
        self
    }

    pub(crate) fn control(mut self, control: impl Widget + 'static) -> Self {
        self.control = Some(Boxed::new(control));
        self
    }

    /// A read-only value, right-aligned and wrapped, in the label's text size.
    pub(crate) fn value(self, shared: &Shared, value: impl Into<String>) -> Self {
        let control = value_text(shared, value);
        self.control(control)
    }

    /// A read-only value that follows `value`.
    pub(crate) fn value_from<O>(self, shared: &Shared, value: O) -> Self
    where
        O: Observable<String> + Clone + 'static,
    {
        let control = value_text_from(shared, value);
        self.control(control)
    }

    /// A value paired with a status chip, such as "Connected" or "Disabled".
    pub(crate) fn status(
        self,
        reader: &ThemeReader,
        label: impl Into<String>,
        tone: SemanticTone,
    ) -> Self {
        let chip = StatusBadge::new(label)
            .tone(tone)
            .theme_when(clone_reader(reader));
        self.control(chip)
    }

    pub(crate) fn build(self, shared: &Shared) -> impl Widget + use<> {
        let reader = shared_reader(shared);
        let label = {
            let style = shared.clone();
            let color = shared.clone();
            Label::new(self.label.clone())
                .text_style_when(move || body_text_style(&style, TextSize::Base))
                .color_when(move || palette(&color).text)
        };
        let mut text = Column::new(&reader, |theme| theme.metrics.form_section_description_gap)
            .with_child(label);
        if let Some(help) = self.help {
            let (label, _) = help.label();
            text = text.with_child(muted_text(shared, label, TextSize::Sm));
        }
        if let Some(help) = self.help_widget {
            text = text.with_child(help);
        }
        let control = self.control.unwrap_or_else(|| Boxed::new(SizedBox::new()));
        SemanticRegion::new(self.label, RowLayout::new(&reader, text, control))
    }
}

/// A status chip whose label follows `label` and whose tone follows `tone`, kept mounted.
pub(crate) fn status_badge_from<L, T>(
    reader: &ThemeReader,
    label: L,
    tone: T,
) -> Restyle<StatusBadge, SemanticTone>
where
    L: Observable<String> + Clone + 'static,
    T: Observable<SemanticTone> + 'static,
{
    let badge = StatusBadge::new(label.get())
        .label_from(label)
        .theme_when(clone_reader(reader));
    Restyle::new(badge, tone, |badge, tone| badge.tone(*tone))
}

/// Right-aligned, wrapped value text that tracks the theme.
pub(crate) fn value_text(shared: &Shared, value: impl Into<String>) -> RichText {
    let value = value.into();
    let shared = shared.clone();
    let document = move || value_document(&shared, value.clone());
    RichText::new(document()).document_when(document)
}

/// [`value_text`] whose text follows `value`; the text stays mounted, so a selection survives
/// unrelated updates.
pub(crate) fn value_text_from<O>(shared: &Shared, value: O) -> Restyle<RichText, String>
where
    O: Observable<String> + Clone + 'static,
{
    let current = value.clone();
    let shared = shared.clone();
    let document = move || value_document(&shared, current.get());
    Restyle::new(
        RichText::new(document()).document_when(document),
        value,
        |text, _| text,
    )
}

fn value_document(shared: &Shared, value: String) -> TextDocument {
    let mut style = body_text_style(shared, TextSize::Base);
    style.color = palette(shared).text_muted;
    let mut document = TextDocument::from_plain_text(value, style);
    for paragraph in &mut document.paragraphs {
        paragraph.style.align = sui::TextAlign::Right;
    }
    document
}

/// A copyable identifier or path: a read-only field with a Copy button.
pub(crate) fn copy_control(
    reader: &ThemeReader,
    name: &str,
    label: &str,
    value: String,
) -> impl Widget + use<> {
    let selection = SelectionScope::new();
    let field = TextInput::new(name)
        .value(value.clone())
        .read_only(true)
        .selection_scope(selection.clone())
        .copy_to_clipboard(true)
        .theme_when(clone_reader(reader));
    let field = read_only_text_menu(reader, name, field, selection, !value.is_empty());
    let copy = sui::Button::new("Copy")
        .semantic_name(format!("Copy {label}"))
        .description(format!("Copy the full {label} to the clipboard"))
        .icon(IconGlyph::Restore)
        .theme_when(clone_reader(reader))
        .appearance(sui::ButtonAppearance::Tonal)
        .tone(SemanticTone::Neutral)
        .on_press_with_ctx(move |ctx| ctx.set_clipboard_text(&value));
    Flex::horizontal()
        .gap(space::SM)
        .align_items(Alignment::Center)
        .with_item(field, FlexItem::new().shrink(1.0))
        .with_item(copy, FlexItem::new().no_shrink())
}

/// A switch control for a setting row; the row shows the label, so the switch carries it only
/// as its accessible name.
pub(crate) fn setting_switch(
    reader: &ThemeReader,
    name: &str,
    checked: bool,
    on_change: impl FnMut(bool) + 'static,
) -> Switch {
    Switch::new("")
        .semantic_name(name)
        .checked(checked)
        .theme_when(clone_reader(reader))
        .on_change(on_change)
}

/// [`setting_switch`] that adopts `checked` whenever it changes elsewhere — a reset, a reload, or
/// another tree — while a toggle still shows at once, before any queued write completes.
pub(crate) fn setting_switch_from<O>(
    reader: &ThemeReader,
    name: &str,
    checked: O,
    on_change: impl FnMut(bool) + 'static,
) -> Restyle<Switch, bool>
where
    O: Observable<bool> + 'static,
{
    synced_switch(
        setting_switch(reader, name, checked.get(), on_change),
        checked,
    )
}

/// Keep `switch` mounted while adopting each new value of `checked`.
pub(crate) fn synced_switch<O>(switch: Switch, checked: O) -> Restyle<Switch, bool>
where
    O: Observable<bool> + 'static,
{
    Restyle::new(switch, checked, |mut switch, checked| {
        switch.set_checked(*checked);
        switch
    })
}

/// The chevron button that opens or closes a disclosure. `on_toggle` flips the owning state, and
/// the button's label and chevron follow `open`.
pub(crate) fn disclosure_toggle<O>(
    reader: &ThemeReader,
    open: O,
    show_label: &str,
    hide_label: &str,
    on_toggle: impl Fn() + 'static,
) -> Restyle<sui::Button, bool>
where
    O: Observable<bool> + 'static,
{
    disclosure_restyle(
        disclosure_button(reader, show_label, on_toggle),
        open,
        show_label,
        hide_label,
    )
}

/// The unstyled button behind [`disclosure_toggle`], for callers that add more builders.
pub(crate) fn disclosure_button(
    reader: &ThemeReader,
    show_label: &str,
    on_toggle: impl Fn() + 'static,
) -> sui::Button {
    sui::Button::new(show_label)
        .appearance(sui::ButtonAppearance::Ghost)
        .tone(SemanticTone::Neutral)
        .theme_when(clone_reader(reader))
        .on_press_with_ctx(move |ctx| {
            on_toggle();
            ctx.request_measure();
            ctx.request_arrange();
            ctx.request_paint();
            ctx.request_semantics();
        })
}

/// Keep a disclosure `button` mounted while its label and chevron follow `open`.
pub(crate) fn disclosure_restyle<O>(
    button: sui::Button,
    open: O,
    show_label: &str,
    hide_label: &str,
) -> Restyle<sui::Button, bool>
where
    O: Observable<bool> + 'static,
{
    let show_label = show_label.to_string();
    let hide_label = hide_label.to_string();
    Restyle::new(button, open, move |mut button, open| {
        let label = if *open { &hide_label } else { &show_label };
        button.set_label(label.clone());
        button.icon(if *open {
            IconGlyph::ChevronUp
        } else {
            IconGlyph::ChevronDown
        })
    })
}

/// A vertical stack whose gap is a theme metric, read on each layout. A child that takes no
/// height — content a `Presence` has hidden — takes no gap either, and while such a child grows
/// or shrinks its gap follows it, so the rows around it move smoothly.
pub(crate) struct Column {
    reader: ThemeReader,
    gap: fn(&DefaultTheme) -> f32,
    children: Vec<WidgetPod>,
}

impl Column {
    pub(crate) fn new(reader: &ThemeReader, gap: fn(&DefaultTheme) -> f32) -> Self {
        Self {
            reader: Rc::clone(reader),
            gap,
            children: Vec::new(),
        }
    }

    pub(crate) fn with_child(mut self, child: impl Widget + 'static) -> Self {
        self.push(child);
        self
    }

    pub(crate) fn push(&mut self, child: impl Widget + 'static) {
        self.children.push(WidgetPod::new(child));
    }

    /// The offset of each child from the top, and the total height.
    fn offsets(&self) -> (Vec<f32>, f32) {
        let gap = (self.gap)(&(self.reader)());
        let mut offsets = Vec::with_capacity(self.children.len());
        let mut y = 0.0;
        let mut content = false;
        for child in &self.children {
            let height = child.measured_size().height;
            if height > 0.0 && content {
                y += gap.min(height);
            }
            offsets.push(y);
            y += height;
            content |= height > 0.0;
        }
        (offsets, y)
    }
}

impl Widget for Column {
    fn measure(&mut self, ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        let finite = constraints.max.width.is_finite();
        let child_constraints = Constraints::new(
            Size::new(if finite { constraints.max.width } else { 0.0 }, 0.0),
            Size::new(constraints.max.width, f32::INFINITY),
        );
        let mut width: f32 = 0.0;
        for child in &mut self.children {
            width = width.max(child.measure(ctx, child_constraints).width);
        }
        let (_, height) = self.offsets();
        let width = if finite { constraints.max.width } else { width };
        constraints.clamp(Size::new(width, height))
    }

    fn arrange(&mut self, ctx: &mut ArrangeCtx, bounds: Rect) {
        let (offsets, _) = self.offsets();
        for (child, offset) in self.children.iter_mut().zip(offsets) {
            let height = child.measured_size().height;
            child.arrange(
                ctx,
                Rect::new(bounds.x(), bounds.y() + offset, bounds.width(), height),
            );
        }
    }

    fn paint(&self, ctx: &mut PaintCtx) {
        for child in &self.children {
            child.paint(ctx);
        }
    }

    fn semantics(&self, ctx: &mut SemanticsCtx) {
        for child in &self.children {
            child.semantics(ctx);
        }
    }

    fn visit_children(&self, visitor: &mut dyn WidgetPodVisitor) {
        for child in &self.children {
            visitor.visit(child);
        }
    }

    fn visit_children_mut(&mut self, visitor: &mut dyn WidgetPodMutVisitor) {
        for child in &mut self.children {
            visitor.visit(child);
        }
    }
}

/// Insets a child by a theme metric, read on each layout.
pub(crate) struct ThemedPadding {
    reader: ThemeReader,
    insets: fn(&DefaultTheme) -> sui::Insets,
    child: WidgetPod,
}

impl ThemedPadding {
    pub(crate) fn new(
        reader: &ThemeReader,
        insets: fn(&DefaultTheme) -> sui::Insets,
        child: impl Widget + 'static,
    ) -> Self {
        Self {
            reader: Rc::clone(reader),
            insets,
            child: WidgetPod::new(child),
        }
    }

    fn insets(&self) -> sui::Insets {
        (self.insets)(&(self.reader)())
    }
}

impl Widget for ThemedPadding {
    fn measure(&mut self, ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        let insets = self.insets();
        let horizontal = insets.left + insets.right;
        let vertical = insets.top + insets.bottom;
        let shrink = |size: Size| {
            Size::new(
                (size.width - horizontal).max(0.0),
                (size.height - vertical).max(0.0),
            )
        };
        let child = self.child.measure(
            ctx,
            Constraints::new(shrink(constraints.min), shrink(constraints.max)),
        );
        constraints.clamp(Size::new(child.width + horizontal, child.height + vertical))
    }

    fn arrange(&mut self, ctx: &mut ArrangeCtx, bounds: Rect) {
        let insets = self.insets();
        self.child.arrange(
            ctx,
            Rect::new(
                bounds.x() + insets.left,
                bounds.y() + insets.top,
                (bounds.width() - insets.left - insets.right).max(0.0),
                (bounds.height() - insets.top - insets.bottom).max(0.0),
            ),
        );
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

/// Gives a child a height computed from the theme on each layout, such as a list's rows plus its
/// theme viewport padding.
pub(crate) struct ThemedHeight {
    reader: ThemeReader,
    height: Box<dyn Fn(&DefaultTheme) -> f32>,
    child: WidgetPod,
}

impl ThemedHeight {
    pub(crate) fn new(
        reader: &ThemeReader,
        height: impl Fn(&DefaultTheme) -> f32 + 'static,
        child: impl Widget + 'static,
    ) -> Self {
        Self {
            reader: Rc::clone(reader),
            height: Box::new(height),
            child: WidgetPod::new(child),
        }
    }
}

impl Widget for ThemedHeight {
    fn measure(&mut self, ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        let height = (self.height)(&(self.reader)());
        let tight = constraints.clamp(Size::new(constraints.max.width, height));
        let child = self.child.measure(
            ctx,
            Constraints::new(
                Size::new(constraints.min.width, tight.height),
                Size::new(constraints.max.width, tight.height),
            ),
        );
        constraints.clamp(Size::new(child.width, tight.height))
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

/// Caps a page at the theme's form section width and centers it in the room it is given, so
/// settings read as one column in the middle of the page.
pub(crate) struct PageColumn {
    reader: ThemeReader,
    child: WidgetPod,
}

impl PageColumn {
    pub(crate) fn new(reader: &ThemeReader, child: impl Widget + 'static) -> Self {
        Self {
            reader: Rc::clone(reader),
            child: WidgetPod::new(child),
        }
    }

    fn max_width(&self) -> f32 {
        (self.reader)().metrics.form_section_max_width
    }
}

impl Widget for PageColumn {
    fn measure(&mut self, ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        let max_width = constraints.max.width.min(self.max_width());
        let child = Constraints::new(
            Size::new(constraints.min.width.min(max_width), constraints.min.height),
            Size::new(max_width, constraints.max.height),
        );
        self.child.measure(ctx, child)
    }

    fn arrange(&mut self, ctx: &mut ArrangeCtx, bounds: Rect) {
        // A stretching parent can arrange this wider than it measured; keep the child capped.
        let width = bounds.width().min(self.max_width());
        let x = bounds.x() + ((bounds.width() - width) * 0.5).max(0.0);
        self.child
            .arrange(ctx, Rect::new(x, bounds.y(), width, bounds.height()));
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

/// A field that takes the available width with a compact action after it, such as a Save icon
/// button. The action keeps the size its own theme gives it.
pub(crate) struct FieldWithAction {
    field: WidgetPod,
    action: WidgetPod,
    gap: f32,
}

impl FieldWithAction {
    pub(crate) fn new(field: impl Widget + 'static, action: impl Widget + 'static) -> Self {
        Self {
            field: WidgetPod::new(field),
            action: WidgetPod::new(action),
            gap: space::SM,
        }
    }

    pub(crate) fn gap(mut self, gap: f32) -> Self {
        self.gap = gap.max(0.0);
        self
    }
}

impl Widget for FieldWithAction {
    fn measure(&mut self, ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        let loose = Constraints::new(Size::ZERO, Size::new(constraints.max.width, f32::INFINITY));
        let action = self.action.measure(ctx, loose);
        let field_width = if constraints.max.width.is_finite() {
            (constraints.max.width - action.width - self.gap).max(0.0)
        } else {
            self.field.measure(ctx, loose).width
        };
        let field = self.field.measure(
            ctx,
            Constraints::new(
                Size::new(field_width, 0.0),
                Size::new(field_width, f32::INFINITY),
            ),
        );
        constraints.clamp(Size::new(
            field_width + self.gap + action.width,
            field.height.max(action.height),
        ))
    }

    fn arrange(&mut self, ctx: &mut ArrangeCtx, bounds: Rect) {
        let action = self.action.measured_size();
        let field = self.field.measured_size();
        let field_width = (bounds.width() - action.width - self.gap).max(0.0);
        self.field.arrange(
            ctx,
            Rect::new(
                bounds.x(),
                bounds.y() + (bounds.height() - field.height) * 0.5,
                field_width,
                field.height,
            ),
        );
        self.action.arrange(
            ctx,
            Rect::new(
                bounds.max_x() - action.width,
                bounds.y() + (bounds.height() - action.height) * 0.5,
                action.width,
                action.height,
            ),
        );
    }

    fn paint(&self, ctx: &mut PaintCtx) {
        self.field.paint(ctx);
        self.action.paint(ctx);
    }

    fn semantics(&self, ctx: &mut SemanticsCtx) {
        self.field.semantics(ctx);
        self.action.semantics(ctx);
    }

    fn visit_children(&self, visitor: &mut dyn WidgetPodVisitor) {
        visitor.visit(&self.field);
        visitor.visit(&self.action);
    }

    fn visit_children_mut(&mut self, visitor: &mut dyn WidgetPodMutVisitor) {
        visitor.visit(&mut self.field);
        visitor.visit(&mut self.action);
    }
}

/// Label column on the left, control on the right; stacked when narrow. The control is measured
/// first so short controls (switches, chips) leave the label more room. Gaps are the theme's form
/// row and stacked property row gaps.
struct RowLayout {
    reader: ThemeReader,
    text: WidgetPod,
    control: WidgetPod,
    stacked: bool,
}

impl RowLayout {
    fn new(reader: &ThemeReader, text: impl Widget + 'static, control: Boxed) -> Self {
        Self {
            reader: Rc::clone(reader),
            text: WidgetPod::new(text),
            control: WidgetPod::new(control),
            stacked: false,
        }
    }

    fn gaps(&self) -> (f32, f32) {
        let metrics = (self.reader)().metrics;
        (metrics.form_row_gap, metrics.property_row_stacked_gap)
    }
}

impl Widget for RowLayout {
    fn measure(&mut self, ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        let (row_gap, stack_gap) = self.gaps();
        let width = if constraints.max.width.is_finite() {
            constraints.max.width
        } else {
            (self.reader)().metrics.form_section_max_width
        };
        let loose = |max_width: f32| {
            Constraints::new(Size::ZERO, Size::new(max_width.max(0.0), f32::INFINITY))
        };
        self.stacked = width < ROW_STACK_BELOW_W;
        let height = if self.stacked {
            let text = self.text.measure(ctx, loose(width));
            let control = self.control.measure(ctx, loose(width));
            text.height + stack_gap + control.height
        } else {
            let label_w = (width * ROW_LABEL_SHARE).max(ROW_LABEL_MIN_W);
            let control = self.control.measure(ctx, loose(width - label_w - row_gap));
            let text = self
                .text
                .measure(ctx, loose(width - control.width - row_gap));
            text.height.max(control.height)
        };
        constraints.clamp(Size::new(width, height))
    }

    fn arrange(&mut self, ctx: &mut ArrangeCtx, bounds: Rect) {
        let (row_gap, stack_gap) = self.gaps();
        let text = self.text.measured_size();
        let control = self.control.measured_size();
        if self.stacked {
            self.text.arrange(
                ctx,
                Rect::new(bounds.x(), bounds.y(), bounds.width(), text.height),
            );
            self.control.arrange(
                ctx,
                Rect::new(
                    bounds.x(),
                    bounds.y() + text.height + stack_gap,
                    control.width,
                    control.height,
                ),
            );
            return;
        }
        let height = bounds.height();
        self.text.arrange(
            ctx,
            Rect::new(
                bounds.x(),
                bounds.y() + (height - text.height) * 0.5,
                (bounds.width() - control.width - row_gap).max(0.0),
                text.height,
            ),
        );
        self.control.arrange(
            ctx,
            Rect::new(
                bounds.max_x() - control.width,
                bounds.y() + (height - control.height) * 0.5,
                control.width,
                control.height,
            ),
        );
    }

    fn paint(&self, ctx: &mut PaintCtx) {
        self.text.paint(ctx);
        self.control.paint(ctx);
    }

    fn semantics(&self, ctx: &mut SemanticsCtx) {
        self.text.semantics(ctx);
        self.control.semantics(ctx);
    }

    fn visit_children(&self, visitor: &mut dyn WidgetPodVisitor) {
        visitor.visit(&self.text);
        visitor.visit(&self.control);
    }

    fn visit_children_mut(&mut self, visitor: &mut dyn WidgetPodMutVisitor) {
        visitor.visit(&mut self.text);
        visitor.visit(&mut self.control);
    }
}

/// The form row for code that builds rows from a label and a control, with the same builder
/// calls as SUI's `FormRow`: an inline row lays out like [`SettingRow`], and a stacked row puts
/// the label above a full-width control (text areas, long editors). The row is built on first
/// layout, after `theme_when` has supplied the theme; its label style and gaps follow the theme.
pub(crate) struct FormRow {
    label: String,
    control: Option<WidgetPod>,
    stacked: bool,
    reader: Option<ThemeReader>,
    built: Option<WidgetPod>,
}

impl FormRow {
    pub(crate) fn new(label: impl Into<String>, control: impl Widget + 'static) -> Self {
        Self {
            label: label.into(),
            control: Some(WidgetPod::new(control)),
            stacked: false,
            reader: None,
            built: None,
        }
    }

    pub(crate) fn stacked(mut self) -> Self {
        self.stacked = true;
        self
    }

    pub(crate) fn inline(mut self) -> Self {
        self.stacked = false;
        self
    }

    pub(crate) fn theme_when<F>(mut self, theme: F) -> Self
    where
        F: Fn() -> DefaultTheme + 'static,
    {
        self.reader = Some(Rc::new(theme));
        self
    }

    fn build(&mut self) -> WidgetPod {
        let reader: ThemeReader = self
            .reader
            .clone()
            .unwrap_or_else(|| Rc::new(DefaultTheme::default));
        let label = {
            let style = Rc::clone(&reader);
            let color = Rc::clone(&reader);
            Label::new(self.label.clone())
                .text_style_when(move || {
                    let theme = style();
                    sui::TextStyle {
                        font_size: theme.text.base.size,
                        line_height: theme.text.base.line_height,
                        ..theme.body_text_style()
                    }
                })
                .color_when(move || color().palette.text)
        };
        let control = self
            .control
            .take()
            .unwrap_or_else(|| WidgetPod::new(SizedBox::new()));
        let body = if self.stacked {
            Boxed::new(
                Column::new(&reader, |theme| theme.metrics.property_row_stacked_gap)
                    .with_child(label)
                    .with_child(PodWidget(control)),
            )
        } else {
            Boxed::new(RowLayout::new(
                &reader,
                label,
                Boxed::new(PodWidget(control)),
            ))
        };
        WidgetPod::new(SemanticRegion::new(self.label.clone(), body))
    }
}

impl Widget for FormRow {
    fn measure(&mut self, ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        if self.built.is_none() {
            self.built = Some(self.build());
        }
        self.built
            .as_mut()
            .map_or(Size::ZERO, |built| built.measure(ctx, constraints))
    }

    fn arrange(&mut self, ctx: &mut ArrangeCtx, bounds: Rect) {
        if let Some(built) = &mut self.built {
            built.arrange(ctx, bounds);
        }
    }

    fn paint(&self, ctx: &mut PaintCtx) {
        if let Some(built) = &self.built {
            built.paint(ctx);
        }
    }

    fn semantics(&self, ctx: &mut SemanticsCtx) {
        if let Some(built) = &self.built {
            built.semantics(ctx);
        }
    }

    fn visit_children(&self, visitor: &mut dyn WidgetPodVisitor) {
        if let Some(built) = &self.built {
            visitor.visit(built);
        }
    }

    fn visit_children_mut(&mut self, visitor: &mut dyn WidgetPodMutVisitor) {
        if let Some(built) = &mut self.built {
            visitor.visit(built);
        }
    }
}

/// Hosts an already-built pod as a widget.
struct PodWidget(WidgetPod);

impl Widget for PodWidget {
    fn measure(&mut self, ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        self.0.measure(ctx, constraints)
    }

    fn arrange(&mut self, ctx: &mut ArrangeCtx, bounds: Rect) {
        self.0.arrange(ctx, bounds);
    }

    fn paint(&self, ctx: &mut PaintCtx) {
        self.0.paint(ctx);
    }

    fn semantics(&self, ctx: &mut SemanticsCtx) {
        self.0.semantics(ctx);
    }

    fn visit_children(&self, visitor: &mut dyn WidgetPodVisitor) {
        visitor.visit(&self.0);
    }

    fn visit_children_mut(&mut self, visitor: &mut dyn WidgetPodMutVisitor) {
        visitor.visit(&mut self.0);
    }
}

/// Wrap a SUI text editor in its standard read-only selection menu.
///
/// The editor remains authoritative for pointer selection, hotkeys, clipboard
/// contents, and accessibility actions. Menu activation only posts the same
/// typed commands understood by `TextInput` and `TextArea`.
pub(crate) fn read_only_text_menu<W>(
    reader: &ThemeReader,
    name: &str,
    field: W,
    selection: SelectionScope,
    has_text: bool,
) -> ContextMenu
where
    W: Widget + 'static,
{
    let menu =
        ContextMenu::new(format!("{name}-context-menu"), field).theme_when(clone_reader(reader));
    let field_id = menu.trigger_id();

    menu.items_when(move || {
        let has_selection = selection.has_owner_selection(field_id);
        let copy = MenuItem::new("Copy").shortcut("Ctrl+C");
        let select_all = MenuItem::new("Select All")
            .shortcut("Ctrl+A")
            .separator_before(true);
        vec![
            if has_selection {
                copy
            } else {
                copy.enabled(false)
            },
            if has_text {
                select_all
            } else {
                select_all.enabled(false)
            },
        ]
    })
    .on_activate_with_ctx(move |ctx, _index, item| {
        let command = match item.label() {
            "Copy" => Some(TextCommand::Copy),
            "Select All" => Some(TextCommand::SelectAll),
            _ => None,
        };
        if let Some(command) = command {
            ctx.post_command(field_id, sui::TEXT_COMMAND, command);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Backend;
    use crate::state::AppState;
    use sui::{Align, Stack};

    fn node_bounds(snapshot: &sui_testing::WindowSnapshot, name: &str) -> Rect {
        snapshot
            .accessibility
            .nodes
            .iter()
            .find(|node| node.name.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("{name:?} should be present"))
            .bounds
    }

    fn kit_app(root: impl Widget + 'static, width: f32) -> sui::Result<sui_testing::TestApp> {
        let runtime = sui::Application::new()
            .window(
                sui::WindowBuilder::new()
                    .title("Kit widgets")
                    .root(SizedBox::new().size(Size::new(width, 400.0)).child(root)),
            )
            .build()?;
        sui_testing::TestApp::from_runtime(runtime)
    }

    fn ready_shared() -> Shared {
        Shared::new(AppState::ready(Backend::local_fallback()))
    }

    // The scale and the breakpoints are ordered; a misordered edit fails to compile.
    const _: () = {
        assert!(space::SM < space::MD && space::MD < space::LG && space::LG < space::PAGE);
        assert!(breakpoint::COMPACT < breakpoint::MEDIUM);
        assert!(breakpoint::MEDIUM < breakpoint::EXPANDED);
    };

    #[test]
    fn form_rows_lay_out_inline_or_stacked() -> sui::Result<()> {
        let shared = ready_shared();
        let reader: ThemeReader = {
            let shared = shared.clone();
            Rc::new(move || shared.theme())
        };
        let rows = Stack::vertical()
            .alignment(Alignment::Stretch)
            .with_child(
                FormRow::new("Inline field", TextInput::new("inline-field"))
                    .theme_when(clone_reader(&reader)),
            )
            .with_child(
                FormRow::new("Stacked field", TextInput::new("stacked-field"))
                    .stacked()
                    .theme_when(clone_reader(&reader)),
            );
        let app = kit_app(rows, 760.0)?;
        let snapshot = app.main_window()?.snapshot()?;
        let label = node_bounds(&snapshot, "Inline field");
        let input = node_bounds(&snapshot, "inline-field");
        assert!(
            input.x() > label.x() + 100.0 && input.y() < label.max_y(),
            "an inline row puts its control beside the label: {label:?} {input:?}"
        );
        let label = node_bounds(&snapshot, "Stacked field");
        let input = node_bounds(&snapshot, "stacked-field");
        assert!(
            input.y() > label.y() + 8.0 && (input.x() - label.x()).abs() <= 1.0,
            "a stacked row puts its control under the label: {label:?} {input:?}"
        );
        Ok(())
    }

    #[test]
    fn hidden_column_children_leave_no_gap() -> sui::Result<()> {
        let shared = ready_shared();
        let reader = shared_reader(&shared);
        let column = Column::new(&reader, |theme| theme.metrics.form_section_body_gap)
            .with_child(SizedBox::new().height(20.0))
            .with_child(SizedBox::new().height(0.0))
            .with_child(SemanticRegion::new(
                "last",
                SizedBox::new().height(20.0).width(20.0),
            ));
        let app = kit_app(
            Align::new(Alignment::Start, Alignment::Start, column),
            300.0,
        )?;
        let snapshot = app.main_window()?.snapshot()?;
        let last = node_bounds(&snapshot, "last");
        let gap = reader().metrics.form_section_body_gap;
        assert!(
            (last.y() - (20.0 + gap)).abs() <= 0.5,
            "one gap separates the two visible children: {last:?}"
        );
        Ok(())
    }
}
