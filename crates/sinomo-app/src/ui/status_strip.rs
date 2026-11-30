//! The status items of the top bar, beside the health control: the file tasks that are running
//! or failed, and the statuses active modules report.
//!
//! An item is shown only while it has something to say. The strip is rebuilt when the set of
//! items or what one of them says changes, which is rare next to how often it is painted.

use std::rc::Rc;

use sinomo_runtime::module_api::app::StatusTone;
use sui::{
    Alignment, Button, ButtonAppearance, Flex, IconGlyph, RebuildOnChange, SemanticTone, Tooltip,
    Widget, WidgetPod,
};

use super::dock::{self, ToolPanel};
use super::files;
use crate::state::{MODULE_COMMAND_PREFIX, Shared, Tab, WorkspaceTabId, WorkspaceTabKind};

/// The gap between two status items.
const ITEM_GAP: f32 = 6.0;

/// What pressing a status item does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StatusAction {
    /// The item only reports.
    None,
    /// Go to the file browser whose tasks these are, the Files destination's when `None`,
    /// and show its task queue.
    FileTasks(Option<WorkspaceTabId>),
    /// Run a module's command, by its app command identifier.
    ModuleCommand(String),
}

/// One status item, as the top bar shows it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StatusItem {
    pub text: String,
    pub tone: SemanticTone,
    /// The longer explanation in the item's tooltip.
    pub detail: String,
    pub glyph: Option<IconGlyph>,
    pub action: StatusAction,
}

fn count(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// The file tasks of every file browser, as one item. `None` while none is running or failed.
fn file_tasks(shared: &Shared) -> Option<StatusItem> {
    let mut active = 0;
    let mut failed = 0;
    // The browser to go to: one with a failure first, since that is what needs the user.
    let mut failing = None;
    let mut working = None;
    let scopes = std::iter::once(shared.root_scope()).chain(shared.workspace_scopes());
    for scope in scopes.filter(|scope| scope.workspace_kind() != Some(WorkspaceTabKind::Chat)) {
        let totals = files::task_totals(&scope.files());
        active += totals.active;
        failed += totals.failed;
        if totals.failed > 0 && failing.is_none() {
            failing = Some(scope.workspace_id());
        }
        if totals.active > 0 && working.is_none() {
            working = Some(scope.workspace_id());
        }
    }
    if active == 0 && failed == 0 {
        return None;
    }
    let running = count(active, "file task running", "file tasks running");
    let failures = count(failed, "file task failed", "file tasks failed");
    let (text, detail) = match (active, failed) {
        (_, 0) => (count(active, "file task", "file tasks"), running),
        (0, _) => (count(failed, "task failed", "tasks failed"), failures),
        _ => (
            format!(
                "{} · {failed} failed",
                count(active, "file task", "file tasks")
            ),
            format!("{running}, {failures}"),
        ),
    };
    Some(StatusItem {
        text,
        tone: if failed > 0 {
            SemanticTone::Warning
        } else {
            SemanticTone::Accent
        },
        detail,
        glyph: Some(IconGlyph::Hourglass),
        action: StatusAction::FileTasks(failing.or(working).flatten()),
    })
}

fn tone(tone: StatusTone) -> SemanticTone {
    match tone {
        StatusTone::Neutral => SemanticTone::Neutral,
        StatusTone::Accent => SemanticTone::Accent,
        StatusTone::Success => SemanticTone::Success,
        StatusTone::Warning => SemanticTone::Warning,
        StatusTone::Danger => SemanticTone::Danger,
    }
}

/// The statuses active modules report, in catalog order. A module whose status could not be
/// read, or whose text is empty, shows nothing.
fn module_items(shared: &Shared) -> Vec<StatusItem> {
    let app = shared.borrow();
    app.modules
        .status_items
        .iter()
        .filter_map(|item| {
            let status = item
                .status
                .as_ref()
                .filter(|status| !status.text.is_empty())?;
            // Only a command the same module contributes and that is active can be run.
            let command = status.command.as_ref().and_then(|contribution| {
                let id = format!(
                    "{MODULE_COMMAND_PREFIX}{}/{contribution}",
                    item.entry.module_id
                );
                app.modules
                    .commands
                    .iter()
                    .any(|command| command.id == id)
                    .then_some(id)
            });
            Some(StatusItem {
                text: status.text.clone(),
                tone: tone(status.tone),
                detail: match &status.detail {
                    Some(detail) => format!("{}: {detail}", item.label),
                    None => item.label.clone(),
                },
                glyph: None,
                action: command.map_or(StatusAction::None, StatusAction::ModuleCommand),
            })
        })
        .collect()
}

/// Every status item there is to show, module items first so the app's own stay beside the
/// health control.
pub(crate) fn items(shared: &Shared) -> Vec<StatusItem> {
    if !shared.is_ready() {
        return Vec::new();
    }
    let mut items = module_items(shared);
    items.extend(file_tasks(shared));
    items
}

/// Bring the published items in step with the app. Returns whether they changed.
pub(crate) fn publish(shared: &Shared) -> bool {
    let items = items(shared);
    let signal = &shared.signals().status_items;
    if signal.get() == items {
        return false;
    }
    signal.set(items);
    true
}

fn act(shared: &Shared, action: &StatusAction) {
    match action {
        StatusAction::None => {}
        StatusAction::ModuleCommand(id) => super::module_panels::run_module_command(shared, id),
        StatusAction::FileTasks(browser) => {
            let before = shared.active_layout();
            match browser {
                Some(tab) => {
                    shared.select_workspace_tab(*tab);
                }
                None => {
                    shared.set_active_tab(Tab::Files);
                }
            }
            // The tabbed workspace shows the queue from the file browser's own status bar.
            dock::show_tool_after(shared, before, ToolPanel::Tasks);
        }
    }
}

fn item(shared: &Shared, item: &StatusItem) -> Tooltip {
    let theme = {
        let shared = shared.clone();
        move || shared.theme_sized(sui::ControlSize::Small)
    };
    let mut button = Button::new(item.text.clone())
        .appearance(ButtonAppearance::Tonal)
        .tone(item.tone)
        .theme_when(theme.clone());
    if let Some(glyph) = item.glyph {
        button = button.icon(glyph);
    }
    let press = shared.clone();
    let action = item.action.clone();
    let button = button.on_press(move || act(&press, &action));
    Tooltip::new(item.detail.clone(), button).theme_when(theme)
}

/// The strip of status items. It takes no room while there is none.
pub(crate) fn strip(shared: &Shared) -> impl Widget + use<> {
    let shared = shared.clone();
    let source = Rc::new(shared.signals().status_items.clone());
    RebuildOnChange::key_from(source.as_ref().clone(), move |items| {
        let mut row = Flex::horizontal()
            .main_gap(ITEM_GAP)
            .align_items(Alignment::Center);
        for status in items {
            row = row.with_child(item(&shared, status));
        }
        WidgetPod::new(row)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Backend;
    use crate::state::{AppState, modules_fixtures as fixtures};
    use sinomo_runtime::module_api::app::StatusItemResponse;

    fn ready() -> Shared {
        Shared::new(AppState::ready(Backend::local_fallback()))
    }

    #[test]
    fn nothing_is_shown_while_there_is_nothing_to_report() {
        let shared = ready();
        assert!(items(&shared).is_empty());
        assert!(!publish(&shared));
    }

    #[test]
    fn file_tasks_of_every_browser_are_one_item() {
        let shared = ready();
        let tab = shared
            .new_workspace_tab(WorkspaceTabKind::Files)
            .expect("a new file browser");
        files::seed_tasks_for_test(&shared.root_scope(), 2, 0);
        let shown = items(&shared);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].text, "2 file tasks");
        assert_eq!(shown[0].tone, SemanticTone::Accent);
        assert_eq!(shown[0].action, StatusAction::FileTasks(None));

        // A failure anywhere asks for attention, and is where the item goes.
        let scope = shared.workspace_scope(tab).expect("the new file browser");
        files::seed_tasks_for_test(&scope, 0, 1);
        let shown = items(&shared);
        assert_eq!(shown[0].text, "2 file tasks · 1 failed");
        assert_eq!(shown[0].tone, SemanticTone::Warning);
        assert_eq!(shown[0].action, StatusAction::FileTasks(Some(tab)));
        assert!(publish(&shared));
        assert!(!publish(&shared), "unchanged items are not republished");
    }

    #[test]
    fn a_module_item_shows_what_its_module_last_reported() {
        let shared = ready();
        shared.adopt_module_catalog(fixtures::catalog(
            1,
            vec![
                fixtures::status_item("module.a", "queue", "Build queue"),
                fixtures::command("module.a", "open", "Open build queue", None),
            ],
        ));
        assert!(items(&shared).is_empty(), "nothing is read yet");

        let status = |text: &str, command: Option<&str>| StatusItemResponse {
            text: text.into(),
            tone: StatusTone::Success,
            detail: Some("All builds passed".into()),
            command: command.map(str::to_string),
        };
        shared.adopt_module_statuses(vec![(
            "module.a/queue".into(),
            Ok(status("Builds ok", Some("open"))),
        )]);
        let shown = items(&shared);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].text, "Builds ok");
        assert_eq!(shown[0].tone, SemanticTone::Success);
        assert_eq!(shown[0].detail, "Build queue: All builds passed");
        assert_eq!(
            shown[0].action,
            StatusAction::ModuleCommand("module/module.a/open".into())
        );

        // A command the module does not contribute is not run.
        shared.adopt_module_statuses(vec![(
            "module.a/queue".into(),
            Ok(status("Builds ok", Some("missing"))),
        )]);
        assert_eq!(items(&shared)[0].action, StatusAction::None);

        // An empty text, or a failed read, hides the item.
        shared.adopt_module_statuses(vec![("module.a/queue".into(), Ok(status("", None)))]);
        assert!(items(&shared).is_empty());
        shared.adopt_module_statuses(vec![("module.a/queue".into(), Err("offline".into()))]);
        assert!(items(&shared).is_empty());
    }
}
