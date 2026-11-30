//! Module contributions in the shell: the catalog watch, the body of a module's dock panel,
//! the running of module commands, and the reading of module status items. Discovery,
//! rendering, commands and status reads all run off the UI thread; the shell adopts their
//! results when it is woken.

use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use sinomo_runtime::module::UiExtensionCatalogResponse;
use sinomo_runtime::module_api::UiWidgetSizing;
use sinomo_runtime::module_api::app::{AppCommandContext, AppCommandRequest, StatusItemRequest};
use sui::{
    ArrangeCtx, Constraints, Event, EventCtx, Label, MeasureCtx, PaintCtx, Rect, SemanticsCtx,
    Size, Widget, WidgetPod, WidgetPodMutVisitor, WidgetPodVisitor,
};

use super::kit;
use super::module_widget::{ModuleWidget, ModuleWidgetSession};
use crate::state::Shared;

const DISCOVERY_INTERVAL: Duration = Duration::from_secs(2);
/// How long a status item's last report stands before it is read again.
const STATUS_INTERVAL: Duration = Duration::from_secs(5);

use crate::state::ModuleCommandResult as CommandResult;
use crate::state::ModuleStatusResult as StatusResult;

/// Keeps the app's module catalog in step with the daemon, and brings the results of module
/// commands back to the UI thread.
pub(crate) struct ModuleWatch {
    address: Option<String>,
    catalog: Option<Receiver<Result<UiExtensionCatalogResponse, String>>>,
    commands: (Sender<CommandResult>, Receiver<CommandResult>),
    /// The status read that is under way.
    statuses: Option<Receiver<Vec<StatusResult>>>,
    /// The catalog generation the status items were last read at, and when.
    statuses_read: Option<(u64, Instant)>,
}

impl ModuleWatch {
    pub(crate) fn new() -> Self {
        Self {
            address: None,
            catalog: None,
            commands: mpsc::channel(),
            statuses: None,
            statuses_read: None,
        }
    }

    /// Adopt whatever arrived since the last call, and start watching the daemon the app is
    /// connected to. `run_command` runs an app command by identifier.
    pub(crate) fn sync(&mut self, shared: &Shared, run_command: &dyn Fn(&str) -> bool) {
        if !shared.is_ready() {
            return;
        }
        if shared.borrow().modules.command_results.is_none() {
            shared.borrow_mut().modules.command_results = Some(self.commands.0.clone());
        }
        let (_, address, waker) = super::chat::module_panel_context(shared);
        if self.address != address {
            self.address = address.clone();
            self.catalog = None;
            self.statuses = None;
            self.statuses_read = None;
            if address.is_none() {
                // Without a daemon no module is active; panels keep their places.
                shared.adopt_module_catalog(UiExtensionCatalogResponse {
                    registry_generation: 0,
                    entries: Vec::new(),
                    warnings: Vec::new(),
                });
            }
        }
        while let Some(result) = self.catalog.as_ref().and_then(|rx| rx.try_recv().ok()) {
            match result {
                Ok(catalog) => shared.adopt_module_catalog(catalog),
                Err(error) => tracing::debug!(%error, "module catalog unavailable"),
            }
        }
        while let Ok((module_id, result)) = self.commands.1.try_recv() {
            shared.apply_module_effects(&module_id, result, run_command);
        }
        self.sync_statuses(shared, address.as_deref(), waker.as_ref());
        if self.catalog.is_none()
            && let Some(address) = address
        {
            let (tx, rx) = mpsc::sync_channel(1);
            let spawned = std::thread::Builder::new()
                .name("module-catalog".into())
                .spawn(move || {
                    loop {
                        let result = crate::backend::ui_extensions::ui_extension_catalog_at_address(
                            &address, None,
                        );
                        match tx.try_send(result) {
                            Ok(()) => {
                                if let Some(waker) = &waker {
                                    waker.wake();
                                }
                            }
                            Err(mpsc::TrySendError::Full(_)) => {}
                            Err(mpsc::TrySendError::Disconnected(_)) => break,
                        }
                        std::thread::sleep(DISCOVERY_INTERVAL);
                    }
                });
            match spawned {
                Ok(_) => self.catalog = Some(rx),
                Err(error) => tracing::warn!(%error, "failed to watch the module catalog"),
            }
        }
    }
}

impl ModuleWatch {
    /// Adopt a finished status read, and start the next one when the last is old or the
    /// catalog changed since. The catalog watch wakes the shell often enough to pace this.
    fn sync_statuses(
        &mut self,
        shared: &Shared,
        address: Option<&str>,
        waker: Option<&sui::UiHandle>,
    ) {
        if let Some(rx) = &self.statuses {
            match rx.try_recv() {
                Ok(results) => {
                    shared.adopt_module_statuses(results);
                    self.statuses = None;
                }
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => self.statuses = None,
            }
        }
        let (generation, requests) = {
            let app = shared.borrow();
            let generation = app.modules.generation;
            let requests: Vec<(String, StatusItemRequest)> = app
                .modules
                .status_items
                .iter()
                .map(|item| {
                    (
                        item.key.clone(),
                        StatusItemRequest {
                            module_id: item.entry.module_id.clone(),
                            contribution_id: item.entry.contribution.contribution_id.clone(),
                            expected_generation: Some(generation),
                        },
                    )
                })
                .collect();
            (generation, requests)
        };
        let fresh = self
            .statuses_read
            .is_some_and(|(read_at, at)| read_at == generation && at.elapsed() < STATUS_INTERVAL);
        let Some(address) = address.filter(|_| !requests.is_empty() && !fresh) else {
            return;
        };
        let address = address.to_string();
        let waker = waker.cloned();
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("module-status".into())
            .spawn(move || {
                let results = requests
                    .into_iter()
                    .map(|(key, request)| {
                        let result = crate::backend::ui_extensions::status_item_at_address(
                            &address, &request,
                        );
                        (key, result)
                    })
                    .collect();
                if tx.send(results).is_ok()
                    && let Some(waker) = waker
                {
                    waker.wake();
                }
            });
        match spawned {
            Ok(_) => {
                self.statuses = Some(rx);
                self.statuses_read = Some((generation, Instant::now()));
            }
            Err(error) => tracing::warn!(%error, "failed to read module status items"),
        }
    }
}

/// Run a module's command on a worker. Its effects are applied by [`ModuleWatch::sync`].
pub(crate) fn run_module_command(shared: &Shared, id: &str) {
    let (conversation_id, address, waker) = super::chat::module_panel_context(shared);
    let Some(address) = address else {
        return;
    };
    let (entry, generation, results) = {
        let app = shared.borrow();
        let Some(command) = app.modules.commands.iter().find(|command| command.id == id) else {
            return;
        };
        let Some(results) = app.modules.command_results.clone() else {
            return;
        };
        (command.entry.clone(), app.modules.generation, results)
    };
    let request = AppCommandRequest {
        module_id: entry.module_id.clone(),
        contribution_id: entry.contribution.contribution_id.clone(),
        expected_generation: Some(generation),
        context: AppCommandContext {
            conversation_id: (!conversation_id.is_empty()).then_some(conversation_id),
        },
    };
    let spawned = std::thread::Builder::new()
        .name("module-command".into())
        .spawn(move || {
            let result = crate::backend::ui_extensions::app_command_at_address(&address, &request);
            if results.send((request.module_id, result)).is_ok()
                && let Some(waker) = waker
            {
                waker.wake();
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "failed to run a module command");
    }
}

/// What a panel body was last built for.
#[derive(Clone, PartialEq)]
struct Built {
    generation: u64,
    available: bool,
    address: Option<String>,
    conversation: Option<String>,
}

/// The body of a module's dock panel: the module's rendered frames, or why there are none.
pub(crate) struct ModulePanelBody {
    shared: Shared,
    panel: u64,
    built: Option<Built>,
    pod: WidgetPod,
}

impl ModulePanelBody {
    pub(crate) fn new(shared: &Shared, panel: u64) -> Self {
        Self {
            shared: shared.clone(),
            panel,
            built: None,
            pod: WidgetPod::new(sui::SizedBox::new()),
        }
    }

    fn message(&self, text: String) -> WidgetPod {
        WidgetPod::new(sui::Padding::all(
            16.0,
            kit::muted_text(&self.shared, Label::new(text), kit::TextSize::Base),
        ))
    }

    /// Rebuild the body when the module, the daemon, or the chat it describes changed.
    fn sync(&mut self) -> bool {
        let (conversation_id, address, waker) = super::chat::module_panel_context(&self.shared);
        let (entry, title, follows_chat, generation) = {
            let app = self.shared.borrow();
            let Some(panel) = app.modules.panel(self.panel) else {
                return false;
            };
            (
                panel.entry.clone(),
                panel.title.clone(),
                panel.follows_chat,
                app.modules.generation,
            )
        };
        let built = Built {
            generation,
            available: entry.is_some(),
            address: address.clone(),
            conversation: follows_chat.then_some(conversation_id),
        };
        if self.built.as_ref() == Some(&built) {
            return false;
        }
        self.pod = match (entry, address) {
            (None, _) => self.message(format!(
                "{title} is unavailable because its module is not active."
            )),
            (Some(_), None) => self.message(format!("Connect to a daemon to show {title}.")),
            (Some(entry), Some(address)) => {
                let theme = kit::shared_reader(&self.shared);
                match ModuleWidgetSession::start_panel(
                    address,
                    built.conversation.clone(),
                    entry,
                    generation,
                    theme(),
                    waker,
                ) {
                    Ok(session) => WidgetPod::new(ModuleWidget::new(
                        session,
                        UiWidgetSizing {
                            minimum_width: 64,
                            minimum_height: 64,
                            // The panel fills whatever the dock gives it.
                            preferred_width: 8192,
                            preferred_height: 8192,
                        },
                        Rc::clone(&theme),
                    )),
                    Err(error) => self.message(error),
                }
            }
        };
        self.built = Some(built);
        true
    }
}

impl Widget for ModulePanelBody {
    fn event(&mut self, ctx: &mut EventCtx, _: &Event) {
        if self.sync() {
            ctx.request_measure();
            ctx.request_arrange();
            ctx.request_paint();
            ctx.request_semantics();
        }
    }

    fn measure(&mut self, ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        ctx.observe(&self.shared.signals().modules);
        ctx.observe(&self.shared.signals().workspace_selection);
        self.sync();
        self.pod.measure(ctx, constraints);
        constraints.max
    }

    fn arrange(&mut self, ctx: &mut ArrangeCtx, bounds: Rect) {
        self.pod.arrange(ctx, bounds);
    }

    fn paint(&self, ctx: &mut PaintCtx) {
        self.pod.paint(ctx);
    }

    fn semantics(&self, ctx: &mut SemanticsCtx) {
        self.pod.semantics(ctx);
    }

    fn visit_children(&self, visitor: &mut dyn WidgetPodVisitor) {
        visitor.visit(&self.pod);
    }

    fn visit_children_mut(&mut self, visitor: &mut dyn WidgetPodMutVisitor) {
        visitor.visit(&mut self.pod);
    }
}
