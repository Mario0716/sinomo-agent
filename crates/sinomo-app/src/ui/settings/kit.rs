//! Settings-specific building blocks on top of the shared [`crate::ui::kit`].
//!
//! Every page uses the same frame: a left-aligned column holding the page header and its cards.
//! Technical detail that operators need but most people do not — identifiers, schema names, raw
//! flags — goes behind a [`details`] disclosure whose open state lives in [`SettingsState`], so it
//! survives page rebuilds.

use super::*;
use crate::ui::widgets::Boxed;

/// The page header: the section title and its one-line description.
pub(super) fn page_header(shared: &Shared, section: SettingsSection) -> impl Widget + use<> {
    let reader = shared_reader(shared);
    let title = {
        let s = shared.clone();
        Label::new(section.title())
            .text_style_when(move || {
                let mut style = body_text_style(&s, TextSize::Xl);
                style.weight = sui::FontWeight::SEMIBOLD;
                style
            })
            .color_when({
                let s = shared.clone();
                move || palette(&s).text
            })
    };
    let header = Column::new(&reader, |theme| theme.metrics.form_section_description_gap)
        .with_child(title)
        .with_child(muted_label_with_token(
            shared,
            section.description(),
            TextSize::Sm,
        ));
    SemanticRegion::new(section.title(), header)
        .description(section.description())
        .role(SemanticsRole::Heading)
}

/// Technical rows behind a "Show …" toggle. `id` names the disclosure; its open state is kept in
/// [`SettingsState`] so a page rebuild does not collapse it. `subject` says what the toggle reveals
/// ("Show identifiers", "Hide setting key"), so several disclosures on one card stay distinct.
/// The toggle's accessible description is [`details_toggle_description`] of the id.
pub(super) fn details(
    shared: &Shared,
    reader: &ThemeReader,
    id: &str,
    subject: &str,
    rows: Vec<Boxed>,
) -> impl Widget + use<> {
    let id: Rc<str> = Rc::from(id);
    let subject: Rc<str> = Rc::from(subject);
    let toggle = |open: bool| {
        let s = shared.clone();
        let id = Rc::clone(&id);
        sui::Button::new(if open {
            format!("Hide {subject}")
        } else {
            format!("Show {subject}")
        })
        // The visible label is the accessible name; the id rides in the description so tests and
        // automation can address one disclosure among several with the same subject.
        .description(details_toggle_description(&id))
        .icon(if open {
            IconGlyph::ChevronUp
        } else {
            IconGlyph::ChevronDown
        })
        .appearance(sui::ButtonAppearance::Ghost)
        .tone(SemanticTone::Neutral)
        .theme_when(clone_reader(reader))
        .on_press_with_ctx(move |ctx| {
            s.settings_mut().toggle_details(&id);
            ctx.request_measure();
            ctx.request_arrange();
            ctx.request_paint();
            ctx.request_semantics();
        })
    };
    let mut open_body = Column::new(reader, |theme| theme.metrics.form_section_body_gap)
        .with_child(Align::new(
            Alignment::Start,
            Alignment::Center,
            toggle(true),
        ));
    for row in rows {
        open_body = open_body.with_child(row);
    }
    let selected = {
        let s = shared.clone();
        let id = Rc::clone(&id);
        move || usize::from(s.settings().details_open(&id))
    };
    SwitchView::new()
        .selected_when(selected)
        .with_child(Align::new(
            Alignment::Start,
            Alignment::Center,
            toggle(false),
        ))
        .with_child(open_body)
}

/// The accessible description of the toggle for disclosure `id`.
pub(super) fn details_toggle_description(id: &str) -> String {
    format!("Details · {id}")
}

impl SettingsState {
    pub(super) fn details_open(&self, id: &str) -> bool {
        self.details_open.contains(id)
    }

    pub(super) fn toggle_details(&mut self, id: &str) {
        if !self.details_open.remove(id) {
            self.details_open.insert(id.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Backend;
    use crate::state::AppState;

    fn node_bounds(snapshot: &sui_testing::WindowSnapshot, name: &str) -> Rect {
        snapshot
            .accessibility
            .nodes
            .iter()
            .find(|node| node.name.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("{name:?} should be present"))
            .bounds
    }

    fn settings_app(shared: &Shared, width: f32) -> sui::Result<sui_testing::TestApp> {
        let runtime = sui::Application::new()
            .window(
                sui::WindowBuilder::new()
                    .title("Settings kit")
                    .root(view(shared.clone())),
            )
            .build()?;
        let app = sui_testing::TestApp::from_runtime(runtime)?;
        app.main_window()?
            .root()
            .dispatch_event(sui::Event::Window(sui::WindowEvent::Resized(Size::new(
                width, 900.0,
            ))))?;
        app.run_until_idle()?;
        Ok(app)
    }

    fn appearance_shared() -> Shared {
        let shared = Shared::new(AppState::ready(Backend::local_fallback()));
        {
            let mut app = shared.borrow_mut();
            app.active_tab = Tab::Settings;
            app.ready
                .as_mut()
                .expect("ready state")
                .settings
                .open(SettingsSection::Appearance);
        }
        shared
    }

    #[test]
    fn page_header_and_cards_share_one_left_aligned_column() -> sui::Result<()> {
        let shared = appearance_shared();
        let app = settings_app(&shared, 1440.0)?;
        let snapshot = app.main_window()?.snapshot()?;
        let header = snapshot
            .accessibility
            .nodes
            .iter()
            .find(|node| {
                node.role == SemanticsRole::Heading
                    && node.name.as_deref() == Some(SettingsSection::Appearance.title())
            })
            .expect("page heading")
            .bounds;
        let card = node_bounds(&snapshot, "Theme and text");
        assert!(
            (header.x() - card.x()).abs() <= 1.0,
            "the title {header:?} and the first card {card:?} start at the same edge"
        );
        let column = shared
            .theme_sized(ControlSize::Small)
            .metrics
            .form_section_max_width;
        assert!(
            card.width() <= column + 0.5,
            "cards stay in the theme's reading column, not the full window: {card:?}"
        );
        Ok(())
    }

    #[test]
    fn rows_put_the_control_beside_the_label_and_stack_when_narrow() -> sui::Result<()> {
        let shared = appearance_shared();
        let app = settings_app(&shared, 1440.0)?;
        let snapshot = app.main_window()?.snapshot()?;
        let label = node_bounds(&snapshot, "Text size");
        let control = node_bounds(&snapshot, "text-scale");
        assert!(
            control.x() > label.x() + 100.0 && control.y() < label.max_y(),
            "wide rows place the control on the right: label {label:?}, control {control:?}"
        );

        // The stacked layout engages below ROW_STACK_BELOW_W of row width.
        let shared = appearance_shared();
        let app = settings_app(&shared, 460.0)?;
        let snapshot = app.main_window()?.snapshot()?;
        let label = node_bounds(&snapshot, "Text size");
        let control = node_bounds(&snapshot, "text-scale");
        assert!(
            control.y() >= label.y() + 16.0,
            "narrow rows put the control under the label: label {label:?}, control {control:?}"
        );
        Ok(())
    }

    fn kit_app(root: impl Widget + 'static, width: f32) -> sui::Result<sui_testing::TestApp> {
        let runtime = sui::Application::new()
            .window(
                sui::WindowBuilder::new()
                    .title("Settings kit widgets")
                    .root(SizedBox::new().size(Size::new(width, 400.0)).child(root)),
            )
            .build()?;
        sui_testing::TestApp::from_runtime(runtime)
    }

    #[test]
    fn disclosures_name_what_they_reveal() -> sui::Result<()> {
        let shared = appearance_shared();
        let reader: ThemeReader = {
            let shared = shared.clone();
            Rc::new(move || shared.theme())
        };
        let rows = Stack::vertical()
            .alignment(Alignment::Stretch)
            .with_child(details(
                &shared,
                &reader,
                "kit-a",
                "setting key",
                Vec::new(),
            ))
            .with_child(details(
                &shared,
                &reader,
                "kit-b",
                "module ID and backend",
                Vec::new(),
            ));
        let app = kit_app(rows, 760.0)?;
        let window = app.main_window()?;
        window
            .get_by_text("Show setting key")
            .expect()
            .to_be_visible()?;
        window
            .get_by_text("Show module ID and backend")
            .expect()
            .to_be_visible()?;
        window
            .get_by_role(SemanticsRole::Button)
            .with_description(details_toggle_description("kit-a"))
            .click()?;
        app.run_until_idle()?;
        window
            .get_by_text("Hide setting key")
            .expect()
            .to_be_visible()?;
        assert!(shared.settings().details_open("kit-a"));
        assert!(!shared.settings().details_open("kit-b"));
        Ok(())
    }

    #[test]
    fn details_stay_open_across_page_rebuilds() {
        let shared = appearance_shared();
        assert!(!shared.settings().details_open("about-runtime"));
        shared.settings_mut().toggle_details("about-runtime");
        assert!(shared.settings().details_open("about-runtime"));
        // A rebuild reads the state again rather than resetting a widget-local flag.
        shared.publish_settings_signals();
        assert!(shared.settings().details_open("about-runtime"));
        shared.settings_mut().toggle_details("about-runtime");
        assert!(!shared.settings().details_open("about-runtime"));
    }
}
