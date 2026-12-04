//! One local setup operation per desktop process. A check only observes the
//! host. Only the confirmation button can consume a reviewed installation plan.
use crate::backend::environment::{Component, Entry, Plan, Status, inspect};
use crate::state::{Shared, Tab};
use crate::ui::kit::{Column, SectionCard, SettingRow, ThemeReader, clone_reader, shared_reader};
use crate::ui::settings::SettingsSection;
use std::cell::RefCell;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use sui::{
    Alignment, Button, Flex, FlexWrap, Insets, Label, Padding, RebuildOnChange, Signal, SizedBox,
    SwitchView, Widget, WidgetPod,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct View {
    entries: Vec<Entry>,
    busy: Option<&'static str>,
    review: Option<Plan>,
    dismissed: bool,
    feedback: Option<String>,
}

impl View {
    fn needs_setup(&self) -> bool {
        !self.dismissed
            && self
                .entries
                .iter()
                .any(|e| e.component.required() && e.status != Status::Ready)
    }

    fn plan(&self, optional: Option<Component>) -> Option<Plan> {
        Plan::for_entries(self.entries.iter().filter(|e| match optional {
            Some(tool) => !tool.required() && e.component == tool,
            None => e.component.required(),
        }))
    }
}

type ResultMessage = (Vec<Entry>, Option<String>);
enum Reply {
    Checked(ResultMessage),
    Preview(Result<Plan, String>),
}

pub(crate) struct EnvironmentSetup {
    view: Signal<View>,
    worker: RefCell<Option<Receiver<Reply>>>,
    execute: fn(Option<Plan>) -> ResultMessage,
}

impl Default for EnvironmentSetup {
    fn default() -> Self {
        Self {
            view: Signal::named("local environment setup", View::default()),
            worker: Default::default(),
            execute: |plan| match plan {
                Some(plan) => {
                    let (rows, message) = plan.install_and_check();
                    (rows, Some(message))
                }
                None => (inspect(), None),
            },
        }
    }
}

impl EnvironmentSetup {
    fn change(&self, f: impl FnOnce(&mut View)) {
        let mut view = self.view.get();
        f(&mut view);
        self.view.set(view);
    }

    fn review(&self, optional: Option<Component>, wake: Option<sui::UiHandle>) {
        let view = self.view.get();
        if optional.is_none() {
            self.change(|v| v.dismissed = true);
        }
        if view.busy.is_some() {
            return;
        }
        let Some(plan) = view.plan(optional) else {
            return;
        };
        if plan.needs_preview() {
            self.spawn("Preparing setup…", wake, move || {
                Reply::Preview(plan.prepare())
            });
        } else {
            self.change(|v| {
                v.review = Some(plan);
                v.feedback = None;
            });
        }
    }

    fn run(&self, approved: Option<&Plan>, wake: Option<sui::UiHandle>) {
        self.run_with(approved, wake, self.execute);
    }

    fn run_with(
        &self,
        approved: Option<&Plan>,
        wake: Option<sui::UiHandle>,
        work: impl FnOnce(Option<Plan>) -> ResultMessage + Send + 'static,
    ) {
        let current = self.view.get();
        if current.busy.is_some() || self.worker.borrow().is_some() {
            return;
        }
        if let Some(plan) = approved
            && current.review.as_ref() != Some(plan)
        {
            return;
        }
        let plan = approved.cloned();
        self.spawn(
            if plan.is_some() {
                "Installing…"
            } else {
                "Checking…"
            },
            wake,
            move || Reply::Checked(work(plan)),
        );
    }

    fn spawn(
        &self,
        busy: &'static str,
        wake: Option<sui::UiHandle>,
        work: impl FnOnce() -> Reply + Send + 'static,
    ) {
        let (tx, rx) = mpsc::channel();
        *self.worker.borrow_mut() = Some(rx);
        self.change(|v| {
            v.review = None;
            v.feedback = None;
            v.busy = Some(busy);
        });
        let worker = std::thread::Builder::new()
            .name("sinomo-environment-setup".into())
            .spawn(move || {
                let _ = tx.send(work());
                if let Some(ui) = wake {
                    ui.wake();
                }
            });
        if let Err(e) = worker {
            self.worker.borrow_mut().take();
            self.change(|v| {
                v.busy = None;
                v.feedback = Some(format!("Could not start the setup worker: {e}"));
            });
        }
    }

    pub(crate) fn pump(&self) -> bool {
        let result = self.worker.borrow().as_ref().map(Receiver::try_recv);
        let Some(result) = result else { return false };
        if matches!(result, Err(TryRecvError::Empty)) {
            return false;
        }
        self.worker.borrow_mut().take();
        self.change(|v| {
            v.busy = None;
            match result {
                Ok(Reply::Checked((entries, feedback))) => {
                    v.entries = entries;
                    v.feedback = feedback;
                }
                Ok(Reply::Preview(Ok(plan))) => v.review = Some(plan),
                Ok(Reply::Preview(Err(message))) => v.feedback = Some(message),
                Err(_) => {
                    v.feedback = Some("The setup worker stopped. Recheck this computer.".into())
                }
            }
        });
        true
    }
}

pub(crate) fn refresh(shared: &Shared) {
    let (host, wake) = {
        let app = shared.borrow();
        (app.environment.clone(), app.waker.clone())
    };
    host.run(None, wake);
}

pub(crate) fn banner(shared: &Shared) -> impl Widget + use<> {
    let state = shared.borrow().environment.clone();
    let visible = state
        .view
        .select_named("show SIFS setup prompt", |v| usize::from(v.needs_setup()));
    let reader = shared_reader(shared);
    let review = shared.clone();
    let later = state.clone();
    let prompt = Padding::new(
        Insets {
            left: 12.0,
            top: 5.0,
            right: 12.0,
            bottom: 5.0,
        },
        Flex::horizontal()
            .wrap(FlexWrap::Wrap)
            .align_items(Alignment::Center)
            .main_gap(8.0)
            .with_child(
                Label::new("SIFS workspace tools need setup on this computer.")
                    .theme_when(clone_reader(&reader)),
            )
            .with_child(
                Button::new("Review setup")
                    .theme_when(clone_reader(&reader))
                    .on_press(move || {
                        review.settings_mut().open(SettingsSection::System);
                        review.set_active_tab(Tab::Settings);
                        let state = review.borrow().environment.clone();
                        let wake = review.borrow().waker.clone();
                        state.review(None, wake);
                    }),
            )
            .with_child(
                Button::new("Later")
                    .theme_when(clone_reader(&reader))
                    .on_press(move || later.change(|v| v.dismissed = true)),
            ),
    );
    SwitchView::new()
        .selected_from(visible)
        .with_child(SizedBox::new())
        .with_child(prompt)
}

pub(crate) fn card(shared: &Shared, reader: &ThemeReader) -> impl Widget + use<> {
    let host = shared.borrow().environment.clone();
    let s = shared.clone();
    let r = reader.clone();
    RebuildOnChange::key_from(host.view.clone(), move |view| {
        let refresh_app = s.clone();
        let idle = view.busy.is_none();
        let mut card = SectionCard::new("Environment setup")
            .description("Prerequisites for simple-native SIFS workspaces on this computer.")
            .header_action(
                Button::new("Recheck")
                    .theme_when(clone_reader(&r))
                    .enabled(idle)
                    .on_press(move || refresh(&refresh_app)),
            );
        if let Some(plan) = &view.review {
            let (confirm, cancel) = (host.clone(), host.clone());
            let app = s.clone();
            let plan = plan.clone();
            let summary = plan.description();
            let actions = Flex::horizontal()
                .wrap(FlexWrap::Wrap)
                .main_gap(8.0)
                .with_child(
                    Button::new("Confirm setup")
                        .theme_when(clone_reader(&r))
                        .on_press(move || {
                            let wake = app.borrow().waker.clone();
                            confirm.run(Some(&plan), wake);
                        }),
                )
                .with_child(Button::new("Cancel").theme_when(clone_reader(&r)).on_press(
                    move || {
                        cancel.change(|v| v.review = None);
                    },
                ));
            card = card.row(
                Column::new(&r, |_| 8.0)
                    .with_child(Label::new(summary).theme_when(clone_reader(&r)))
                    .with_child(actions),
            );
        }
        if let Some(message) = view.busy.or(view.feedback.as_deref()) {
            card = card.row(Label::new(message.to_owned()).theme_when(clone_reader(&r)));
        } else if view.entries.is_empty() {
            card = card.row(
                Label::new("Check which tools are available on this computer.")
                    .theme_when(clone_reader(&r)),
            );
        }
        for opt in [false, true] {
            if opt && !view.entries.is_empty() {
                card =
                    card.row(Label::new("Optional developer tools").theme_when(clone_reader(&r)));
            }
            for entry in view
                .entries
                .iter()
                .filter(|e| e.component.required() != opt)
            {
                let component = entry.component;
                let tone = match entry.status {
                    Status::Ready => sui::SemanticTone::Success,
                    Status::Missing if opt => sui::SemanticTone::Neutral,
                    _ => sui::SemanticTone::Warning,
                };
                let mut control = Flex::horizontal()
                    .wrap(FlexWrap::Wrap)
                    .align_items(Alignment::Center)
                    .main_gap(8.0)
                    .with_child(
                        sui::StatusBadge::new(entry.status.label())
                            .tone(tone)
                            .theme_when(clone_reader(&r)),
                    );
                if opt && view.plan(Some(component)).is_some() {
                    let setup = host.clone();
                    let app = s.clone();
                    control = control.with_child(
                        Button::new(format!("Set up {}…", component.name()))
                            .theme_when(clone_reader(&r))
                            .enabled(idle && view.review.is_none())
                            .on_press(move || {
                                let wake = app.borrow().waker.clone();
                                setup.review(Some(component), wake);
                            }),
                    );
                }
                card = card.row(
                    SettingRow::new(component.name())
                        .help(entry.detail.clone())
                        .control(control)
                        .build(&s),
                );
            }
            if !opt && view.plan(None).is_some() && view.review.is_none() {
                let setup = host.clone();
                let app = s.clone();
                card = card.row(
                    Button::new("Set up required components…")
                        .theme_when(clone_reader(&r))
                        .enabled(idle)
                        .on_press(move || {
                            let wake = app.borrow().waker.clone();
                            setup.review(None, wake);
                        }),
                );
            }
        }
        WidgetPod::new(card.build(&s, &r))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::environment::missing_fixture;

    #[test]
    fn only_the_reviewed_plan_can_start_one_installer_and_publish_a_recheck() {
        let state = EnvironmentSetup::default();
        state.change(|v| v.entries = missing_fixture());
        let required = state.view.get().plan(None).unwrap();
        let optional = state.view.get().plan(Some(Component::Git)).unwrap();
        let unexpected = |_| panic!("unapproved work");
        state.run_with(Some(&required), None, unexpected);
        assert!(state.worker.borrow().is_none());
        state.review(None, None);
        assert_eq!(state.view.get().review.as_ref(), Some(&required));
        state.run_with(Some(&optional), None, unexpected);
        assert!(state.worker.borrow().is_none());
        let (tx, rx) = mpsc::channel();
        let expected = required.clone();
        state.run_with(Some(&required), None, move |plan| {
            assert_eq!(plan, Some(expected));
            rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            let mut rows = missing_fixture();
            rows[0].status = Status::Ready;
            (rows, Some("Checked again".into()))
        });
        assert!(state.view.get().busy.is_some());
        state.run_with(Some(&required), None, unexpected);
        tx.send(()).unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !state.pump() {
            assert!(std::time::Instant::now() < until);
            std::thread::yield_now();
        }
        let done = state.view.get();
        assert!(
            !done.needs_setup(),
            "optional tools must not trigger the startup prompt"
        );
        assert!(done.plan(None).is_none());
        assert!(done.plan(Some(Component::Git)).is_some());
        assert!(done.busy.is_none() && done.review.is_none());
    }

    #[test]
    fn rendered_prompt_reviews_cancels_and_confirms_the_selected_component() -> sui::Result<()> {
        let shared = crate::boot(Tab::Sinomo);
        shared.borrow_mut().environment = std::rc::Rc::new(EnvironmentSetup {
            execute: |approved| {
                let mut rows = missing_fixture();
                assert_eq!(
                    approved,
                    Plan::for_entries(rows.iter().filter(|e| e.component == Component::Git))
                );
                rows[1].status = Status::Ready;
                (
                    rows,
                    Some("Git setup completed in the test installer.".into()),
                )
            },
            ..Default::default()
        });
        let setup = shared.borrow().environment.clone();
        setup.change(|v| v.entries = missing_fixture());
        let app = sui_testing::TestApp::from_runtime(crate::build_runtime(shared.clone())?)?;
        let window = app.main_window()?;
        let button = |name: &str| {
            window
                .get_by_role(sui::SemanticsRole::Button)
                .with_name(name)
        };
        button("Review setup").click()?;
        app.run_until_idle()?;
        assert_eq!(shared.settings().selected, Some(SettingsSection::System));
        assert_eq!(setup.view.get().review, setup.view.get().plan(None));
        button("Review setup").expect().to_be_hidden()?;
        button("Confirm setup").expect().to_be_visible()?;
        if let Some(dir) = std::env::var_os("SINOMO_APP_SHOTS") {
            window
                .capture_screenshot()?
                .write_png(std::path::Path::new(&dir).join("environment-review.png"))?;
        }
        button("Cancel").click()?;
        assert!(setup.worker.borrow().is_none() && setup.view.get().review.is_none());
        button("Set up Git…").click()?;
        assert_eq!(
            setup.view.get().review,
            setup.view.get().plan(Some(Component::Git))
        );
        button("Confirm setup").click()?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while setup.view.get().busy.is_some() {
            setup.pump();
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert_eq!(setup.view.get().entries[0].status, Status::Missing);
        assert_eq!(setup.view.get().entries[1].status, Status::Ready);
        if let Some(dir) = std::env::var_os("SINOMO_APP_SHOTS") {
            setup.change(|v| {
                v.entries = inspect();
                v.feedback = None;
            });
            app.run_until_idle()?;
            window
                .capture_screenshot()?
                .write_png(std::path::Path::new(&dir).join("environment-setup.png"))?;
        }
        Ok(())
    }
}
