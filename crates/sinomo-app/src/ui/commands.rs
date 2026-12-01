//! Application commands: one registry behind the command palette and the keyboard.
//!
//! A [`Command`] is a named action on [`Shared`] with an optional default shortcut. Everything
//! that offers the action — the palette, the keymap, and later menus and toolbars — runs the same
//! entry, so its title, availability, and shortcut cannot drift apart.
//!
//! Shortcuts are [`KeyChord`]s. `Mod` in a chord is the platform's command modifier: Command on
//! macOS and Control elsewhere. [`Keymap`] starts from each command's default chords and applies
//! the overrides in `configs/app/keymap.json`, which map a command id to a chord, or to `null`
//! to leave the command unbound:
//!
//! ```json
//! { "bindings": { "tabs.close": "Ctrl+F4", "theme.dark": "Mod+Alt+D", "view.files": null } }
//! ```
//!
//! A chord must hold Control, Alt, or Command, or be a function key, so a shortcut never takes a
//! character someone is typing.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use serde::{Deserialize, Serialize};
use sinomo_runtime::local::SinomoDataDir;
use sui::{
    ArrangeCtx, CommandPalette, Constraints, Event, EventCtx, EventPhase, IconGlyph, KeyState,
    KeyboardEvent, ListItem, ListView, MeasureCtx, PaintCtx, RebuildOnChange, Rect, SemanticsCtx,
    Signal, Size, TextInput, Widget, WidgetId, WidgetPod, WidgetPodMutVisitor, WidgetPodVisitor,
};

use crate::backend::app_config::{FilesViewMode, WorkspaceMode, ui_config_file};
use crate::state::{LayoutId, Shared, Tab, WorkspaceTabKind};
use crate::theme::{AppTextScale, AppThemeMode};
use crate::ui::cluster::{self, ClusterSubview};
use crate::ui::dock::{self, ToolPanel};
use crate::ui::kit::{
    Column, TextSize, ThemeReader, clone_reader, muted_label_with_token, shared_reader, space,
};
use crate::ui::settings::SettingsSection;

/// The command that opens and closes the palette. The shell handles it, because the palette is
/// shell state rather than application state.
pub(crate) const PALETTE_COMMAND: &str = "palette.toggle";

/// Results shown at once; the window follows the highlighted row.
const VISIBLE_RESULTS: usize = 9;
const RESULT_ROW_H: f32 = 34.0;
const PALETTE_MAX_W: f32 = 620.0;

/// A key with its modifiers, such as `Ctrl+Shift+P`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct KeyChord {
    control: bool,
    shift: bool,
    alt: bool,
    meta: bool,
    /// The key's name: one lowercase character, or a named key such as `Tab` or `F5`.
    key: String,
}

impl KeyChord {
    /// Parse `Mod+K`, `Ctrl+Shift+Tab`, `F5`. Modifier and key names ignore case.
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let mut chord = Self {
            control: false,
            shift: false,
            alt: false,
            meta: false,
            key: String::new(),
        };
        for part in text.split('+').map(str::trim) {
            match part.to_ascii_lowercase().as_str() {
                "" => return Err(format!("\"{text}\" has an empty part")),
                "ctrl" | "control" => chord.control = true,
                "shift" => chord.shift = true,
                "alt" | "option" => chord.alt = true,
                "cmd" | "command" | "meta" | "super" | "win" => chord.meta = true,
                "mod" => {
                    if cfg!(target_os = "macos") {
                        chord.meta = true;
                    } else {
                        chord.control = true;
                    }
                }
                _ if !chord.key.is_empty() => {
                    return Err(format!("\"{text}\" names more than one key"));
                }
                _ => chord.key = normalize_key(part),
            }
        }
        if chord.key.is_empty() {
            return Err(format!("\"{text}\" names no key"));
        }
        if !(chord.control || chord.alt || chord.meta || is_function_key(&chord.key)) {
            return Err(format!(
                "\"{text}\" needs Ctrl, Alt, or Cmd unless it is a function key"
            ));
        }
        Ok(chord)
    }

    /// The chord a key press makes, for setting a shortcut by pressing it. `None` for a
    /// modifier pressed on its own. A chord every shortcut must satisfy is not checked here;
    /// see [`Self::is_bindable`].
    pub(crate) fn from_event(event: &KeyboardEvent) -> Option<Self> {
        if matches!(
            event.key.as_str(),
            "Control" | "Shift" | "Alt" | "Meta" | "Super" | "AltGraph" | "CapsLock" | "Fn"
        ) || event.key.is_empty()
        {
            return None;
        }
        let modifiers = event.modifiers;
        // With a modifier held some platforms report a different character; the physical
        // key names the one meant.
        let key = code_key(&event.code).unwrap_or_else(|| normalize_key(&event.key));
        Some(Self {
            control: modifiers.control,
            shift: modifiers.shift,
            alt: modifiers.alt,
            meta: modifiers.meta,
            key,
        })
    }

    /// Whether the chord may be a shortcut: it holds Control, Alt, or Command, or is a
    /// function key, so it never takes a character someone is typing.
    pub(crate) fn is_bindable(&self) -> bool {
        self.control || self.alt || self.meta || is_function_key(&self.key)
    }

    /// Whether a key press is this chord.
    pub(crate) fn matches(&self, event: &KeyboardEvent) -> bool {
        let modifiers = event.modifiers;
        modifiers.control == self.control
            && modifiers.shift == self.shift
            && modifiers.alt == self.alt
            && modifiers.meta == self.meta
            && (normalize_key(&event.key) == self.key
                || code_key(&event.code).is_some_and(|key| key == self.key))
    }

    /// The chord as shown beside a command, such as `Ctrl+Shift+P`.
    pub(crate) fn label(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.control {
            parts.push("Ctrl".into());
        }
        if self.alt {
            parts.push(
                if cfg!(target_os = "macos") {
                    "Option"
                } else {
                    "Alt"
                }
                .into(),
            );
        }
        if self.shift {
            parts.push("Shift".into());
        }
        if self.meta {
            parts.push(
                if cfg!(target_os = "macos") {
                    "Cmd"
                } else {
                    "Win"
                }
                .into(),
            );
        }
        let mut key = self.key.clone();
        if key.chars().count() == 1 {
            key = key.to_uppercase();
        }
        parts.push(key);
        parts.join("+")
    }
}

/// One spelling per key: a single character in lowercase, a named key in its canonical case.
fn normalize_key(key: &str) -> String {
    if key.chars().count() == 1 {
        return key.to_lowercase();
    }
    const NAMED: [&str; 16] = [
        "Tab",
        "Enter",
        "Escape",
        "Space",
        "Backspace",
        "Delete",
        "Insert",
        "Home",
        "End",
        "PageUp",
        "PageDown",
        "ArrowUp",
        "ArrowDown",
        "ArrowLeft",
        "ArrowRight",
        "BrowserBack",
    ];
    let lower = key.to_ascii_lowercase();
    let alias = match lower.as_str() {
        "esc" => "escape",
        "up" => "arrowup",
        "down" => "arrowdown",
        "left" => "arrowleft",
        "right" => "arrowright",
        "comma" => return ",".into(),
        "period" => return ".".into(),
        other => other,
    };
    if let Some(named) = NAMED.iter().find(|name| name.eq_ignore_ascii_case(alias)) {
        return (*named).to_string();
    }
    if is_function_key(alias) {
        return alias.to_ascii_uppercase();
    }
    key.to_string()
}

fn is_function_key(key: &str) -> bool {
    key.strip_prefix(['F', 'f'])
        .and_then(|number| number.parse::<u8>().ok())
        .is_some_and(|number| (1..=24).contains(&number))
}

/// The key a physical key code names, for layouts and platforms where holding a modifier changes
/// the reported character.
fn code_key(code: &str) -> Option<String> {
    if let Some(letter) = code.strip_prefix("Key") {
        return (letter.chars().count() == 1).then(|| letter.to_lowercase());
    }
    if let Some(digit) = code.strip_prefix("Digit") {
        return (digit.chars().count() == 1).then(|| digit.to_string());
    }
    match code {
        "Comma" => Some(",".into()),
        "Period" => Some(".".into()),
        _ => None,
    }
}

/// A named action a person can run from the palette or a shortcut.
#[derive(Clone)]
pub(crate) struct Command {
    /// Stable dotted identifier, used by the keymap file.
    pub(crate) id: String,
    pub(crate) title: String,
    /// The group shown beside the title, such as "Settings" or "Tabs".
    pub(crate) category: &'static str,
    /// Extra words the palette search matches.
    keywords: &'static str,
    default_chords: &'static [&'static str],
    /// The chord a module suggests for its command. It is bound only while nothing else
    /// wants the same keys.
    suggested_chord: Option<String>,
    /// Extra search words that are not known until the app runs.
    extra_keywords: String,
    enabled: Rc<dyn Fn(&Shared) -> bool>,
    run: Rc<dyn Fn(&Shared)>,
}

impl Command {
    fn new(
        id: impl Into<String>,
        category: &'static str,
        title: impl Into<String>,
        run: impl Fn(&Shared) + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            category,
            keywords: "",
            default_chords: &[],
            suggested_chord: None,
            extra_keywords: String::new(),
            enabled: Rc::new(|_| true),
            run: Rc::new(run),
        }
    }

    fn keywords(mut self, keywords: &'static str) -> Self {
        self.keywords = keywords;
        self
    }

    fn chords(mut self, chords: &'static [&'static str]) -> Self {
        self.default_chords = chords;
        self
    }

    fn enabled_when(mut self, enabled: impl Fn(&Shared) -> bool + 'static) -> Self {
        self.enabled = Rc::new(enabled);
        self
    }

    pub(crate) fn is_enabled(&self, shared: &Shared) -> bool {
        (self.enabled)(shared)
    }
}

/// Every command the app offers, in palette order.
pub(crate) struct CommandRegistry {
    commands: Vec<Command>,
}

impl CommandRegistry {
    /// The app's own commands, then the commands of the active modules.
    pub(crate) fn for_app(shared: &Shared) -> Self {
        let mut registry = Self::builtin();
        let modules = shared.borrow().modules.commands.clone();
        for module in modules {
            let id = module.id.clone();
            let mut command = Command::new(module.id, "Modules", module.title, move |shared| {
                super::module_panels::run_module_command(shared, &id);
            })
            .enabled_when(Shared::is_ready);
            command.suggested_chord = module.suggested_shortcut;
            command.extra_keywords = format!("{} {}", module.keywords, module.entry.module_id);
            registry.commands.push(command);
        }
        registry
    }

    /// The app's own commands.
    pub(crate) fn builtin() -> Self {
        let mut commands = vec![
            Command::new(PALETTE_COMMAND, "App", "Show all commands", |_| {})
                .keywords("palette search actions")
                .chords(&["Mod+K", "Mod+Shift+P"]),
        ];
        const VIEW_CHORDS: [&[&str]; 5] = [
            &["Mod+1"],
            &["Mod+2"],
            &["Mod+3"],
            &["Mod+4"],
            &["Mod+5", "Mod+,"],
        ];
        for tab in Tab::ALL {
            commands.push(
                Command::new(
                    format!("view.{}", slug(tab.title())),
                    "Go to",
                    tab.title(),
                    move |shared| {
                        shared.set_active_tab(tab);
                    },
                )
                .keywords("open show switch")
                .chords(VIEW_CHORDS[tab.index()]),
            );
        }

        commands.push(
            Command::new("tabs.new-chat", "Tabs", "New conversation tab", |shared| {
                shared.new_workspace_tab(WorkspaceTabKind::Chat);
            })
            .keywords("chat open")
            .chords(&["Mod+T"])
            .enabled_when(Shared::is_ready),
        );
        commands.push(
            Command::new("tabs.new-files", "Tabs", "New file browser tab", |shared| {
                shared.new_workspace_tab(WorkspaceTabKind::Files);
            })
            .keywords("files open")
            .enabled_when(Shared::is_ready),
        );
        commands.push(
            Command::new("tabs.close", "Tabs", "Close tab", |shared| {
                let open = shared.borrow().active_workspace_tab;
                if let Some(id) = open {
                    shared.close_workspace_tab(id);
                }
            })
            .chords(&["Mod+W"])
            // The Chat destination's layout keeps its chat.
            .enabled_when(|shared| {
                let open = shared.borrow().active_workspace_tab;
                open.is_some_and(|id| !shared.is_chat_layouts_only_chat(id))
            }),
        );
        commands.push(
            Command::new("tabs.next", "Tabs", "Next tab", |shared| {
                cycle_tab(shared, 1)
            })
            .chords(&["Ctrl+Tab"]),
        );
        commands.push(
            Command::new("tabs.previous", "Tabs", "Previous tab", |shared| {
                cycle_tab(shared, -1)
            })
            .chords(&["Ctrl+Shift+Tab"]),
        );

        for section in SettingsSection::ALL {
            commands.push(
                Command::new(
                    format!("settings.{}", slug(section.title())),
                    "Settings",
                    section.title(),
                    move |shared| {
                        shared.settings_mut().open(section);
                        shared.set_active_tab(Tab::Settings);
                    },
                )
                .keywords("preferences options")
                .enabled_when(Shared::is_ready),
            );
        }
        for subview in ClusterSubview::ALL {
            commands.push(
                Command::new(
                    format!("cluster.{}", slug(subview.title())),
                    "Cluster",
                    subview.title(),
                    move |shared| {
                        shared.set_active_tab(Tab::Cluster);
                        cluster::show_subview(shared, subview);
                    },
                )
                .enabled_when(Shared::is_ready),
            );
        }

        for mode in [
            AppThemeMode::Light,
            AppThemeMode::Dark,
            AppThemeMode::Void,
            AppThemeMode::System,
        ] {
            commands.push(
                Command::new(
                    format!("theme.{}", slug(mode.label())),
                    "Theme",
                    mode.label(),
                    move |shared| shared.set_theme_mode(mode),
                )
                .keywords("appearance color"),
            );
        }
        for accent in crate::theme::AppAccent::ALL {
            commands.push(
                Command::new(
                    format!("accent.{}", slug(accent.label())),
                    "Accent",
                    accent.label(),
                    move |shared| shared.set_accent(accent),
                )
                .keywords("appearance color theme highlight"),
            );
        }
        for density in crate::theme::AppDensity::ALL {
            commands.push(
                Command::new(
                    format!("density.{}", slug(density.label())),
                    "Density",
                    density.label(),
                    move |shared| shared.set_density(density),
                )
                .keywords("appearance size spacing compact comfortable"),
            );
        }
        for mode in WorkspaceMode::ALL {
            commands.push(
                Command::new(
                    format!("workspace.{}", slug(mode.label())),
                    "Workspace",
                    mode.label(),
                    move |shared| shared.set_workspace_mode(mode),
                )
                .keywords("layout arrange split panels docking"),
            );
        }
        commands.push(
            Command::new(
                "workspace.panel-drawer",
                "Workspace",
                "Open the add menu",
                |shared| {
                    shared.signals().panel_drawer_open.set(true);
                },
            )
            .keywords("panels drawer new layout add show list docking")
            .enabled_when(|shared| shared.borrow().dock.is_some()),
        );
        commands.push(
            Command::new(
                "workspace.rename-layout",
                "Workspace",
                "Rename this layout",
                |shared| {
                    if let LayoutId::Custom(id) = shared.active_layout() {
                        shared.begin_layout_rename(id);
                    }
                },
            )
            .keywords("layout tab name title")
            // Destinations keep their names; the prompt lives in the docked workspace.
            .enabled_when(|shared| {
                shared.borrow().dock.is_some()
                    && matches!(shared.active_layout(), LayoutId::Custom(_))
            }),
        );
        commands.push(
            Command::new(
                "workspace.reset-arrangement",
                "Workspace",
                "Reset this layout",
                dock::reset_arrangement,
            )
            .keywords("layout default restore panels docking")
            .enabled_when(|shared| shared.borrow().dock.is_some()),
        );
        for tool in ToolPanel::ALL {
            commands.push(
                Command::new(
                    format!("panels.{}", slug(tool.title())),
                    "Panels",
                    tool.title(),
                    move |shared| dock::toggle_tool(shared, tool),
                )
                .keywords("show hide toggle files sidebar")
                .enabled_when(|shared| shared.borrow().dock.is_some()),
            );
        }
        for scale in AppTextScale::ALL {
            commands.push(
                Command::new(
                    format!("text-size.{}", slug(scale.label())),
                    "Text size",
                    scale.label(),
                    move |shared| shared.set_text_scale(scale),
                )
                .keywords("appearance font zoom"),
            );
        }
        for (index, label) in FilesViewMode::OPTIONS.into_iter().enumerate() {
            let mode = FilesViewMode::from_selected_index(index);
            commands.push(
                Command::new(
                    format!("files.view.{}", slug(label)),
                    "File view",
                    label,
                    move |shared| shared.active_scope().files_mut().set_view_mode(mode),
                )
                .keywords("layout list grid thumbnails")
                .enabled_when(|shared| shared.is_ready() && shared.active_tab() == Tab::Files),
            );
        }

        commands.push(
            Command::new(
                "app.check-connection",
                "App",
                "Check connection",
                |shared| {
                    shared.request_connection_probe(true);
                },
            )
            .keywords("daemon reconnect status health")
            .enabled_when(Shared::is_ready),
        );
        Self { commands }
    }

    pub(crate) fn get(&self, id: &str) -> Option<&Command> {
        self.commands.iter().find(|command| command.id == id)
    }

    /// Run `id` if it exists and is available. Returns whether it ran.
    pub(crate) fn run(&self, shared: &Shared, id: &str) -> bool {
        let Some(command) = self.get(id).filter(|command| command.is_enabled(shared)) else {
            return false;
        };
        (command.run)(shared);
        true
    }

    /// Available commands matching `query`, best match first. Every word of the query must
    /// appear in the command's group, title, or keywords; an empty query lists everything.
    pub(crate) fn search(&self, shared: &Shared, query: &str) -> Vec<&Command> {
        let query = query.trim().to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();
        let mut matches: Vec<(u8, usize, &Command)> = self
            .commands
            .iter()
            .enumerate()
            .filter(|(_, command)| command.is_enabled(shared))
            .filter_map(|(order, command)| {
                let title = command.title.to_lowercase();
                let haystack = format!(
                    "{} {title} {} {}",
                    command.category.to_lowercase(),
                    command.keywords,
                    command.extra_keywords.to_lowercase()
                );
                if !words.iter().all(|word| haystack.contains(word)) {
                    return None;
                }
                let rank = if query.is_empty() || title.starts_with(&query) {
                    0
                } else if title
                    .split_whitespace()
                    .any(|word| word.starts_with(&query))
                {
                    1
                } else if title.contains(&query) {
                    2
                } else {
                    3
                };
                Some((rank, order, command))
            })
            .collect();
        matches.sort_by_key(|(rank, order, _)| (*rank, *order));
        matches.into_iter().map(|(_, _, command)| command).collect()
    }
}

fn slug(title: &str) -> String {
    title.to_lowercase().replace(' ', "-")
}

/// Move to the next or previous tab: the five destinations, then the open workspace tabs.
fn cycle_tab(shared: &Shared, delta: isize) {
    // The ring is the destinations, then the open tabs. The Chat destination stands for its
    // layout's chat, so that chat is not listed a second time among the tabs.
    let home_chat = shared.chat_layout_chat();
    let (open, active_open, active_tab) = {
        let app = shared.borrow();
        (
            app.workspace_tabs
                .iter()
                .map(|tab| tab.id)
                .filter(|id| Some(*id) != home_chat)
                .collect::<Vec<_>>(),
            app.active_workspace_tab,
            app.active_tab,
        )
    };
    let pinned = Tab::ALL.len();
    let current = match active_open {
        Some(id) if Some(id) == home_chat => Tab::Sinomo.index(),
        Some(id) => pinned + open.iter().position(|open| *open == id).unwrap_or(0),
        None => active_tab.index(),
    };
    let count = (pinned + open.len()) as isize;
    let next = (current as isize + delta).rem_euclid(count) as usize;
    if next < pinned {
        shared.set_active_tab(Tab::ALL[next]);
    } else {
        shared.select_workspace_tab(open[next - pinned]);
    }
}

/// Which chord runs which command.
pub(crate) struct Keymap {
    bindings: Vec<(KeyChord, String)>,
}

#[derive(Default, Deserialize, Serialize)]
struct KeymapFile {
    #[serde(default)]
    bindings: std::collections::BTreeMap<String, Option<String>>,
}

/// The shortcut overrides saved on this device: a command id mapped to its chord, or to
/// `None` when the command is left without a shortcut.
pub(crate) fn load_overrides(data_dir: &SinomoDataDir) -> HashMap<String, Option<String>> {
    let path = keymap_file(data_dir);
    match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<KeymapFile>(&text) {
            Ok(file) => file.bindings.into_iter().collect(),
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "ignoring unreadable keymap");
                HashMap::new()
            }
        },
        Err(_) => HashMap::new(),
    }
}

fn save_overrides(
    data_dir: &SinomoDataDir,
    overrides: &HashMap<String, Option<String>>,
) -> Result<(), String> {
    let path = keymap_file(data_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let file = KeymapFile {
        bindings: overrides
            .iter()
            .map(|(id, chord)| (id.clone(), chord.clone()))
            .collect(),
    };
    let text = serde_json::to_string_pretty(&file).map_err(|error| error.to_string())?;
    std::fs::write(&path, text).map_err(|error| error.to_string())
}

/// A command as the shortcut editor lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ShortcutRow {
    pub id: String,
    pub category: &'static str,
    pub title: String,
    /// The shortcut in effect, as shown.
    pub shortcut: Option<String>,
    /// Whether the shortcut was changed from the command's default.
    pub changed: bool,
}

/// Every command with the shortcut in effect on this device.
pub(crate) fn shortcut_rows(shared: &Shared) -> Vec<ShortcutRow> {
    let registry = CommandRegistry::for_app(shared);
    let overrides = load_overrides(&shared.borrow().data_dir);
    let (keymap, _) = Keymap::new(&registry, &overrides);
    registry
        .commands
        .iter()
        .map(|command| ShortcutRow {
            id: command.id.clone(),
            category: command.category,
            title: command.title.clone(),
            shortcut: keymap.label_for(&command.id),
            changed: overrides.contains_key(&command.id),
        })
        .collect()
}

/// What to do with a command's shortcut.
pub(crate) enum ShortcutChange {
    /// Run the command with this chord.
    Set(KeyChord),
    /// Leave the command without a shortcut.
    Clear,
    /// Go back to the command's default.
    Reset,
}

/// Change a command's shortcut and save it. A chord another command already uses is
/// refused, naming that command, so no shortcut is taken away silently.
pub(crate) fn change_shortcut(
    shared: &Shared,
    id: &str,
    change: ShortcutChange,
) -> Result<(), String> {
    let registry = CommandRegistry::for_app(shared);
    if registry.get(id).is_none() {
        return Err(format!("unknown command \"{id}\""));
    }
    let data_dir = shared.borrow().data_dir.clone();
    let mut overrides = load_overrides(&data_dir);
    match change {
        ShortcutChange::Set(chord) => {
            if !chord.is_bindable() {
                return Err(format!(
                    "{} needs Ctrl, Alt, or Cmd unless it is a function key",
                    chord.label()
                ));
            }
            let (keymap, _) = Keymap::new(&registry, &overrides);
            let taken = keymap
                .bindings
                .iter()
                .find(|(bound, command)| *bound == chord && command != id)
                .and_then(|(_, command)| registry.get(command));
            if let Some(other) = taken {
                return Err(format!(
                    "{} is already the shortcut of \"{}: {}\"",
                    chord.label(),
                    other.category,
                    other.title
                ));
            }
            overrides.insert(id.to_string(), Some(chord.label()));
        }
        ShortcutChange::Clear => {
            overrides.insert(id.to_string(), None);
        }
        ShortcutChange::Reset => {
            overrides.remove(id);
        }
    }
    save_overrides(&data_dir, &overrides)?;
    let signal = &shared.signals().shortcut_editor;
    signal.set((signal.get().0.wrapping_add(1), None));
    Ok(())
}

/// Where a person's shortcut overrides live.
pub(crate) fn keymap_file(data_dir: &SinomoDataDir) -> std::path::PathBuf {
    ui_config_file(data_dir).with_file_name("keymap.json")
}

impl Keymap {
    /// The default chords of `registry`, with `overrides` applied: a command id mapped to a
    /// chord replaces that command's defaults, and one mapped to `None` unbinds it. An override
    /// takes its chord from any command that had it by default. Problems are returned as
    /// messages and leave the affected command on its defaults.
    pub(crate) fn new(
        registry: &CommandRegistry,
        overrides: &HashMap<String, Option<String>>,
    ) -> (Self, Vec<String>) {
        let mut problems = Vec::new();
        let mut custom: Vec<(KeyChord, String)> = Vec::new();
        let mut replaced: Vec<&str> = Vec::new();
        let mut ids: Vec<&String> = overrides.keys().collect();
        ids.sort();
        for id in ids {
            if registry.get(id).is_none() {
                // A shortcut chosen for a module command is kept while its module is away.
                if !id.starts_with(crate::state::MODULE_COMMAND_PREFIX) {
                    problems.push(format!("unknown command \"{id}\""));
                }
                continue;
            }
            match &overrides[id] {
                None => replaced.push(id),
                Some(text) => match KeyChord::parse(text) {
                    Ok(chord) if custom.iter().any(|(taken, _)| *taken == chord) => {
                        problems.push(format!("{} is bound more than once", chord.label()));
                    }
                    Ok(chord) => {
                        replaced.push(id);
                        custom.push((chord, id.clone()));
                    }
                    Err(problem) => problems.push(format!("{id}: {problem}")),
                },
            }
        }
        let mut bindings = custom;
        for command in &registry.commands {
            if replaced.contains(&command.id.as_str()) {
                continue;
            }
            for text in command.default_chords {
                let chord = KeyChord::parse(text).expect("default chords are valid");
                if !bindings.iter().any(|(taken, _)| *taken == chord) {
                    bindings.push((chord, command.id.clone()));
                }
            }
        }
        // A module's suggestion is taken only when the keys are free and no other module
        // suggests them too: which module was installed first never decides.
        let suggestions: Vec<(KeyChord, &str)> = registry
            .commands
            .iter()
            .filter(|command| !replaced.contains(&command.id.as_str()))
            .filter_map(|command| {
                let chord = KeyChord::parse(command.suggested_chord.as_deref()?).ok()?;
                chord.is_bindable().then_some((chord, command.id.as_str()))
            })
            .collect();
        for (chord, id) in &suggestions {
            let contested = suggestions
                .iter()
                .any(|(other, other_id)| other == chord && other_id != id);
            if !contested && !bindings.iter().any(|(taken, _)| taken == chord) {
                bindings.push((chord.clone(), id.to_string()));
            }
        }
        (Self { bindings }, problems)
    }

    /// The keymap for this device: defaults plus the overrides file, if there is one.
    pub(crate) fn load(registry: &CommandRegistry, data_dir: &SinomoDataDir) -> Self {
        let path = keymap_file(data_dir);
        let overrides = load_overrides(data_dir);
        let (keymap, problems) = Self::new(registry, &overrides);
        for problem in problems {
            tracing::warn!(path = %path.display(), %problem, "ignoring keymap entry");
        }
        keymap
    }

    /// The command a key press runs.
    pub(crate) fn command_for(&self, event: &KeyboardEvent) -> Option<&str> {
        if event.state != KeyState::Pressed || event.is_composing {
            return None;
        }
        self.bindings
            .iter()
            .find(|(chord, _)| chord.matches(event))
            .map(|(_, id)| id.as_str())
    }

    /// The first chord bound to `id`, as shown beside the command.
    pub(crate) fn label_for(&self, id: &str) -> Option<String> {
        self.bindings
            .iter()
            .find(|(_, command)| command == id)
            .map(|(chord, _)| chord.label())
    }
}

/// The registry, the keymap, and the palette's state, shared by the shell and the palette view.
pub(crate) struct CommandCenter {
    registry: RefCell<Rc<CommandRegistry>>,
    keymap: RefCell<Keymap>,
    open: Cell<bool>,
    query: RefCell<String>,
    /// The highlighted result, as an index into the current matches.
    highlighted: Cell<usize>,
    /// The first result shown.
    first_visible: Cell<usize>,
    /// Bumped whenever the query or the highlight changes, so the results rebuild.
    revision: Signal<u64>,
    /// The search field, focused when the palette opens.
    input: Cell<Option<WidgetId>>,
    /// Counts requests to open the palette from a control. The shell observes it, because
    /// opening also moves focus, which only the shell can schedule.
    open_requests: Signal<u64>,
    open_requests_handled: Cell<u64>,
}

impl CommandCenter {
    pub(crate) fn new(shared: &Shared) -> Rc<Self> {
        let registry = CommandRegistry::for_app(shared);
        let keymap = Keymap::load(&registry, &shared.borrow().data_dir);
        Rc::new(Self {
            registry: RefCell::new(Rc::new(registry)),
            keymap: RefCell::new(keymap),
            open: Cell::new(false),
            query: RefCell::new(String::new()),
            highlighted: Cell::new(0),
            first_visible: Cell::new(0),
            revision: Signal::named("command palette results", 0),
            input: Cell::new(None),
            open_requests: Signal::named("command palette open requests", 0),
            open_requests_handled: Cell::new(0),
        })
    }

    /// Ask the shell to open the palette, from a button rather than a shortcut.
    pub(crate) fn request_open(&self) {
        self.open_requests
            .set(self.open_requests.get().wrapping_add(1));
    }

    /// The signal the shell observes for [`Self::request_open`].
    pub(crate) fn open_requests(&self) -> &Signal<u64> {
        &self.open_requests
    }

    /// Whether a control asked for the palette since the last call.
    pub(crate) fn take_open_request(&self) -> bool {
        let requested = self.open_requests.get();
        self.open_requests_handled.replace(requested) != requested
    }

    /// The commands the app offers now.
    pub(crate) fn registry(&self) -> Rc<CommandRegistry> {
        self.registry.borrow().clone()
    }

    /// Read the commands and the overrides again: after the data directory is known, the
    /// keymap file changed, or the modules' commands did.
    pub(crate) fn reload_keymap(&self, shared: &Shared) {
        let registry = Rc::new(CommandRegistry::for_app(shared));
        *self.keymap.borrow_mut() = Keymap::load(&registry, &shared.borrow().data_dir);
        *self.registry.borrow_mut() = registry;
        self.bump();
    }

    pub(crate) fn is_open(&self) -> bool {
        self.open.get()
    }

    /// Open the palette on an empty query, or close it. Returns the search field to focus.
    pub(crate) fn set_open(&self, open: bool) -> Option<WidgetId> {
        self.open.set(open);
        self.query.borrow_mut().clear();
        self.highlighted.set(0);
        self.first_visible.set(0);
        self.bump();
        if open { self.input.get() } else { None }
    }

    /// The command a key press runs, if any.
    pub(crate) fn command_for(&self, event: &KeyboardEvent) -> Option<String> {
        self.keymap.borrow().command_for(event).map(str::to_string)
    }

    fn bump(&self) {
        self.revision.set(self.revision.get().wrapping_add(1));
    }

    fn set_query(&self, query: String) {
        if *self.query.borrow() == query {
            return;
        }
        *self.query.borrow_mut() = query;
        self.highlighted.set(0);
        self.first_visible.set(0);
        self.bump();
    }

    fn matches(&self, shared: &Shared) -> Vec<Command> {
        self.registry()
            .search(shared, &self.query.borrow())
            .into_iter()
            .filter(|command| command.id != PALETTE_COMMAND)
            .cloned()
            .collect()
    }

    /// Move the highlight to `index`, clamped, and keep it inside the visible window.
    fn highlight(&self, index: isize, count: usize) {
        let index = index.clamp(0, count.saturating_sub(1) as isize) as usize;
        self.highlighted.set(index);
        let first = self.first_visible.get();
        if index < first {
            self.first_visible.set(index);
        } else if index >= first + VISIBLE_RESULTS {
            self.first_visible.set(index + 1 - VISIBLE_RESULTS);
        }
        self.bump();
    }

    /// Close the palette, then run the result at `index`.
    fn run_match(&self, shared: &Shared, index: usize) {
        let id = self
            .matches(shared)
            .get(index)
            .map(|command| command.id.clone());
        self.set_open(false);
        if let Some(id) = id {
            self.registry().run(shared, &id);
        }
    }
}

fn request_refresh(ctx: &mut EventCtx) {
    ctx.request_measure();
    ctx.request_arrange();
    ctx.request_semantics();
    ctx.request_paint();
}

/// The palette overlay: a search field over the matching commands.
pub(crate) fn palette(shared: &Shared, center: &Rc<CommandCenter>) -> impl Widget + use<> {
    let reader = shared_reader(shared);
    let input = {
        let center = Rc::clone(center);
        TextInput::new("Search commands")
            .placeholder("Search commands")
            .leading_icon(IconGlyph::Search)
            .theme_when(clone_reader(&reader))
            .on_change_with_ctx(move |ctx, query: String| {
                center.set_query(query);
                request_refresh(ctx);
            })
    };
    let input = WidgetPod::new(input);
    center.input.set(Some(input.id()));

    let results = {
        let revision = center.revision.clone();
        let center = Rc::clone(center);
        let shared = shared.clone();
        let reader = Rc::clone(&reader);
        RebuildOnChange::key_from(revision, move |_| {
            WidgetPod::new(results_list(&shared, &center, &reader))
        })
    };
    let hint = muted_label_with_token(
        shared,
        "Up and Down to choose, Enter to run, Esc to close",
        TextSize::Xs,
    );
    let body = Column::new(&reader, |_| space::SM)
        .with_child(PodHost(input))
        .with_child(results)
        .with_child(hint);
    let keys = PaletteKeys {
        shared: shared.clone(),
        center: Rc::clone(center),
        child: WidgetPod::new(body),
    };

    let open = Rc::clone(center);
    let dismiss = Rc::clone(center);
    CommandPalette::new("Commands", keys)
        .description("Search and run commands")
        .max_width(PALETTE_MAX_W)
        .theme_when(clone_reader(&reader))
        .open_when(move || open.is_open())
        .on_dismiss_with_ctx(move |ctx| {
            dismiss.set_open(false);
            request_refresh(ctx);
        })
}

fn results_list(shared: &Shared, center: &Rc<CommandCenter>, reader: &ThemeReader) -> ListView {
    let matches = center.matches(shared);
    let first = center.first_visible.get().min(matches.len());
    let keymap = center.keymap.borrow();
    let mut list = ListView::new("Matching commands")
        .row_height(RESULT_ROW_H)
        .theme_when(clone_reader(reader));
    if matches.is_empty() {
        return list.item(ListItem::new("No matching commands").enabled(false));
    }
    for command in matches.iter().skip(first).take(VISIBLE_RESULTS) {
        let mut item = ListItem::new(format!("{}: {}", command.category, command.title));
        if let Some(shortcut) = keymap.label_for(&command.id) {
            item = item.trailing(shortcut);
        }
        list = list.item(item);
    }
    let run_center = Rc::clone(center);
    let run_shared = shared.clone();
    list = list
        .selected(center.highlighted.get().checked_sub(first))
        .on_change_with_ctx(move |ctx, index, _label| {
            run_center.run_match(&run_shared, first + index);
            request_refresh(ctx);
        });
    list
}

/// Keeps the search field focused while the arrow keys, Enter, and Escape drive the results.
struct PaletteKeys {
    shared: Shared,
    center: Rc<CommandCenter>,
    child: WidgetPod,
}

impl Widget for PaletteKeys {
    fn event(&mut self, ctx: &mut EventCtx, event: &Event) {
        if ctx.phase() != EventPhase::Capture || !self.center.is_open() {
            return;
        }
        let Event::Keyboard(key) = event else { return };
        if key.state != KeyState::Pressed {
            return;
        }
        let count = self.center.matches(&self.shared).len();
        let current = self.center.highlighted.get() as isize;
        let page = VISIBLE_RESULTS as isize;
        match key.key.as_str() {
            "ArrowDown" => self.center.highlight(current + 1, count),
            "ArrowUp" => self.center.highlight(current - 1, count),
            "PageDown" => self.center.highlight(current + page, count),
            "PageUp" => self.center.highlight(current - page, count),
            "Enter" => self.center.run_match(&self.shared, current as usize),
            "Escape" => {
                self.center.set_open(false);
            }
            _ => return,
        }
        request_refresh(ctx);
        ctx.set_handled();
    }

    fn measure(&mut self, ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        self.child.measure(ctx, constraints)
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

/// Hosts a pod whose id was read before it was placed in the tree.
struct PodHost(WidgetPod);

impl Widget for PodHost {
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

/// The Shortcuts page of Settings: every command with its shortcut, which a click lets the
/// person replace by pressing a new one.
pub(crate) fn shortcuts_section(shared: &Shared, reader: &ThemeReader) -> impl Widget + use<> {
    let notice = Signal::named("shortcut editor notice", String::new());
    let build_shared = shared.clone();
    let build_reader = Rc::clone(reader);
    let build_notice = notice.clone();
    // The list is rebuilt when a shortcut is saved and when one starts or stops being typed.
    let list = RebuildOnChange::key_from(
        shared.signals().shortcut_editor.clone(),
        move |(_, capturing)| {
            WidgetPod::new(shortcut_cards(
                &build_shared,
                &build_reader,
                &build_notice,
                capturing.as_deref(),
            ))
        },
    );
    let hint = muted_label_with_token(
        shared,
        "Select a shortcut, then press the keys for the new one. Backspace leaves the command \
         without a shortcut and Escape keeps the old one. A shortcut holds Ctrl, Alt, or Cmd, \
         or is a function key.",
        TextSize::Sm,
    );
    let problem_color = shared.clone();
    // The problem line takes no room until there is one to show.
    let shown = notice.select_named("shortcut editor notice shown", |text| {
        usize::from(!text.is_empty())
    });
    let problem = sui::SwitchView::new()
        .selected_from(shown)
        .with_child(sui::SizedBox::new())
        .with_child(
            sui::Label::new(notice.get())
                .text_from(notice)
                .color_when(move || problem_color.theme().palette.danger),
        );
    Column::new(reader, |_| space::LG)
        .with_child(hint)
        .with_child(problem)
        .with_child(list)
}

fn shortcut_cards(
    shared: &Shared,
    reader: &ThemeReader,
    notice: &Signal<String>,
    capturing: Option<&str>,
) -> impl Widget + use<> {
    use crate::ui::kit::{SectionCard, SettingRow};

    let rows = shortcut_rows(shared);
    let mut categories: Vec<&'static str> = Vec::new();
    for row in &rows {
        if !categories.contains(&row.category) {
            categories.push(row.category);
        }
    }
    let mut column = Column::new(reader, |_| space::LG);
    for category in categories {
        let mut card = SectionCard::new(category);
        for row in rows.iter().filter(|row| row.category == category) {
            let control = if capturing == Some(row.id.as_str()) {
                crate::ui::widgets::Boxed::new(ShortcutCapture::new(shared, &row.id, notice))
            } else {
                crate::ui::widgets::Boxed::new(shortcut_buttons(shared, reader, row, notice))
            };
            card = card.row(
                SettingRow::new(row.title.clone())
                    .control(control)
                    .build(shared),
            );
        }
        column.push(card.build(shared, reader));
    }
    column
}

/// A command's shortcut as a button that starts typing a new one, with Reset beside it when
/// the shortcut is not the default.
fn shortcut_buttons(
    shared: &Shared,
    reader: &ThemeReader,
    row: &ShortcutRow,
    notice: &Signal<String>,
) -> impl Widget + use<> {
    let label = row.shortcut.clone().unwrap_or_else(|| "None".to_string());
    let begin = shared.clone();
    let begin_notice = notice.clone();
    let id = row.id.clone();
    let change = sui::Button::new(label)
        .semantic_name(format!("Shortcut of {}", row.title))
        .appearance(sui::ButtonAppearance::Outline)
        .theme_when(clone_reader(reader))
        .on_press(move || {
            begin_notice.set(String::new());
            let signal = &begin.signals().shortcut_editor;
            signal.set((signal.get().0, Some(id.clone())));
        });
    let mut buttons = sui::Flex::horizontal()
        .gap(space::SM)
        .align_items(sui::Alignment::Center);
    if row.changed {
        let reset = shared.clone();
        let reset_notice = notice.clone();
        let id = row.id.clone();
        buttons = buttons.with_child(
            sui::Button::new("Reset")
                .semantic_name(format!("Reset the shortcut of {}", row.title))
                .appearance(sui::ButtonAppearance::Ghost)
                .theme_when(clone_reader(reader))
                .on_press(move || {
                    let result = change_shortcut(&reset, &id, ShortcutChange::Reset);
                    reset_notice.set(result.err().unwrap_or_default());
                }),
        );
    }
    buttons.with_child(change)
}

/// The field that takes the keys of a command's new shortcut.
struct ShortcutCapture {
    shared: Shared,
    id: String,
    notice: Signal<String>,
    label: WidgetPod,
    focus_pending: bool,
}

impl ShortcutCapture {
    fn new(shared: &Shared, id: &str, notice: &Signal<String>) -> Self {
        let color = shared.clone();
        let style = shared.clone();
        let label = sui::Label::new("Press the new shortcut…")
            .text_style_when(move || crate::ui::kit::body_text_style(&style, TextSize::Base))
            .color_when(move || color.theme().palette.accent_soft_text);
        Self {
            shared: shared.clone(),
            id: id.to_string(),
            notice: notice.clone(),
            label: WidgetPod::new(
                sui::SemanticRegion::new(
                    "New shortcut",
                    sui::containers::Padding::symmetric(10.0, 5.0, label),
                )
                .description("Press the keys of the new shortcut")
                .role(sui::SemanticsRole::Button),
            ),
            focus_pending: true,
        }
    }

    fn finish(&self) {
        let signal = &self.shared.signals().shortcut_editor;
        let (revision, capturing) = signal.get();
        if capturing.as_deref() == Some(self.id.as_str()) {
            signal.set((revision, None));
        }
    }
}

impl Widget for ShortcutCapture {
    fn event(&mut self, ctx: &mut EventCtx, event: &Event) {
        match event {
            Event::Wake(sui::WakeEvent::AnimationFrame { .. }) if self.focus_pending => {
                self.focus_pending = false;
                ctx.request_focus();
            }
            Event::Keyboard(key) if ctx.is_focused() && key.state == KeyState::Pressed => {
                ctx.set_handled();
                let plain = !(key.modifiers.control || key.modifiers.alt || key.modifiers.meta);
                let change = match key.key.as_str() {
                    "Escape" if plain => {
                        self.notice.set(String::new());
                        self.finish();
                        return;
                    }
                    "Backspace" | "Delete" if plain => ShortcutChange::Clear,
                    _ => match KeyChord::from_event(key) {
                        Some(chord) => ShortcutChange::Set(chord),
                        // A modifier on its own: wait for the key.
                        None => return,
                    },
                };
                // On a problem the field stays open for another try.
                let problem = change_shortcut(&self.shared, &self.id, change)
                    .err()
                    .unwrap_or_default();
                self.notice.set(problem);
                ctx.request_measure();
            }
            _ => {}
        }
    }

    fn accepts_focus(&self) -> bool {
        true
    }

    fn focus_changed(&mut self, ctx: &mut EventCtx, focused: bool) {
        if !focused && !self.focus_pending {
            // Clicking elsewhere keeps the old shortcut.
            self.finish();
        }
        ctx.request_paint();
    }

    fn measure(&mut self, ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        if self.focus_pending {
            // Focus moves in an event pass, so ask for one.
            ctx.request_animation_frame();
        }
        self.label.measure(ctx, constraints)
    }

    fn arrange(&mut self, ctx: &mut ArrangeCtx, bounds: Rect) {
        self.label.arrange(ctx, bounds);
    }

    fn paint(&self, ctx: &mut PaintCtx) {
        let theme = self.shared.theme();
        crate::ui::widgets::fill_round_rect(
            ctx,
            ctx.bounds(),
            theme.palette.accent_soft,
            theme.radius.md,
        );
        ctx.stroke(
            sui::Path::rounded_rect(ctx.bounds().inflate(-0.75, -0.75), theme.radius.md),
            theme.palette.accent,
            sui::StrokeStyle::new(1.5),
        );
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Backend;
    use crate::state::AppState;
    use sui::Modifiers;

    fn press(key: &str, modifiers: Modifiers) -> KeyboardEvent {
        let mut event = KeyboardEvent::new(key, KeyState::Pressed);
        event.modifiers = modifiers;
        event
    }

    fn mod_only() -> Modifiers {
        Modifiers {
            control: !cfg!(target_os = "macos"),
            meta: cfg!(target_os = "macos"),
            ..Modifiers::NONE
        }
    }

    fn ready_shared() -> Shared {
        Shared::new(AppState::ready(Backend::local_fallback()))
    }

    #[test]
    fn chords_parse_match_and_label() {
        let chord = KeyChord::parse("ctrl + shift + p").expect("valid chord");
        assert_eq!(chord.label(), "Ctrl+Shift+P");
        let modifiers = Modifiers {
            control: true,
            shift: true,
            ..Modifiers::NONE
        };
        // Shift reports the capital letter; the chord still matches.
        assert!(chord.matches(&press("P", modifiers)));
        assert!(!chord.matches(&press("p", Modifiers::NONE)));

        // A platform that reports another character still matches by physical key.
        let mut by_code = press("\u{10}", modifiers);
        by_code.code = "KeyP".into();
        assert!(chord.matches(&by_code));

        assert_eq!(KeyChord::parse("F5").expect("function key").label(), "F5");
        assert_eq!(
            KeyChord::parse("Alt+Left").expect("alias").label(),
            if cfg!(target_os = "macos") {
                "Option+ArrowLeft"
            } else {
                "Alt+ArrowLeft"
            }
        );
    }

    #[test]
    fn chords_that_would_take_typing_are_rejected() {
        assert!(KeyChord::parse("K").is_err());
        assert!(KeyChord::parse("Shift+K").is_err());
        assert!(KeyChord::parse("Ctrl+").is_err());
        assert!(KeyChord::parse("Ctrl+K+J").is_err());
    }

    #[test]
    fn command_ids_and_default_chords_are_unique() {
        let registry = CommandRegistry::builtin();
        let mut ids: Vec<&str> = registry.commands.iter().map(|c| c.id.as_str()).collect();
        ids.sort_unstable();
        let total = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), total, "command ids are unique");

        let mut chords: Vec<KeyChord> = registry
            .commands
            .iter()
            .flat_map(|command| command.default_chords.iter())
            .map(|text| KeyChord::parse(text).expect("default chords are valid"))
            .collect();
        let total = chords.len();
        chords.sort_by_key(KeyChord::label);
        chords.dedup();
        assert_eq!(
            chords.len(),
            total,
            "no chord is a default for two commands"
        );
    }

    #[test]
    fn keymap_overrides_replace_unbind_and_report_problems() {
        let registry = CommandRegistry::builtin();
        let (defaults, problems) = Keymap::new(&registry, &HashMap::new());
        assert!(problems.is_empty());
        assert_eq!(
            defaults.command_for(&press("k", mod_only())),
            Some(PALETTE_COMMAND)
        );
        assert_eq!(defaults.command_for(&press("k", Modifiers::NONE)), None);

        let overrides = HashMap::from([
            ("tabs.close".to_string(), Some("Mod+K".to_string())),
            ("view.files".to_string(), None),
            ("theme.dark".to_string(), Some("D".to_string())),
            ("no.such-command".to_string(), Some("Mod+J".to_string())),
        ]);
        let (keymap, problems) = Keymap::new(&registry, &overrides);
        // The override takes the chord from the command that had it by default.
        assert_eq!(
            keymap.command_for(&press("k", mod_only())),
            Some("tabs.close")
        );
        assert_eq!(keymap.command_for(&press("w", mod_only())), None);
        assert_eq!(keymap.command_for(&press("4", mod_only())), None);
        assert_eq!(keymap.label_for("view.files"), None);
        assert_eq!(problems.len(), 2, "{problems:?}");
    }

    #[test]
    fn a_module_command_is_offered_and_its_suggested_shortcut_never_takes_keys() {
        use crate::state::modules_fixtures::{catalog, command};

        let shared = ready_shared();
        shared.adopt_module_catalog(catalog(
            1,
            vec![
                command("module.a", "free", "Refresh timeline", Some("Mod+Shift+L")),
                command("module.a", "builtin", "Take the palette", Some("Mod+K")),
                command("module.a", "contested", "One of two", Some("Mod+Shift+J")),
                command("module.b", "contested", "Two of two", Some("Mod+Shift+J")),
                command("module.b", "plain", "Needs a modifier", Some("L")),
            ],
        ));
        let registry = CommandRegistry::for_app(&shared);
        let found = registry.search(&shared, "refresh timeline");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "module/module.a/free");
        assert_eq!(found[0].category, "Modules");
        // The module's name finds its commands too.
        assert_eq!(registry.search(&shared, "module.b").len(), 2);

        let (keymap, problems) = Keymap::new(&registry, &HashMap::new());
        assert!(problems.is_empty(), "{problems:?}");
        assert!(keymap.label_for("module/module.a/free").is_some());
        // A built-in command keeps its keys, two modules that want the same keys both go
        // without, and a bare letter is never bound.
        assert_eq!(keymap.label_for("module/module.a/builtin"), None);
        assert_eq!(keymap.label_for("module/module.a/contested"), None);
        assert_eq!(keymap.label_for("module/module.b/contested"), None);
        assert_eq!(keymap.label_for("module/module.b/plain"), None);
        assert_eq!(
            keymap.command_for(&press("k", mod_only())),
            Some(PALETTE_COMMAND)
        );

        // The user's own choice replaces the suggestion, and is kept quietly while the
        // module is away.
        let overrides = HashMap::from([
            ("module/module.a/free".to_string(), None),
            (
                "module/module.gone/command".to_string(),
                Some("Mod+Shift+G".to_string()),
            ),
        ]);
        let (keymap, problems) = Keymap::new(&registry, &overrides);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(keymap.label_for("module/module.a/free"), None);
    }

    #[test]
    fn a_module_commands_effects_act_as_the_user_would() {
        use crate::state::modules_fixtures::{catalog, command};
        use sinomo_runtime::module_api::app::{AppCommandResponse, AppEffect};

        let shared = ready_shared();
        shared.adopt_module_catalog(catalog(
            1,
            vec![command("module.a", "again", "Run again", None)],
        ));
        let registry = CommandRegistry::for_app(&shared);
        let ran = std::cell::RefCell::new(Vec::new());
        let run = |id: &str| {
            ran.borrow_mut().push(id.to_string());
            registry.run(&shared, id)
        };
        shared.apply_module_effects(
            "module.a",
            Ok(AppCommandResponse {
                effects: vec![
                    AppEffect::RunCommand {
                        command_id: "theme.light".into(),
                    },
                    // A module command cannot start a module command.
                    AppEffect::RunCommand {
                        command_id: "module/module.a/again".into(),
                    },
                    AppEffect::RunCommand {
                        command_id: "no.such-command".into(),
                    },
                    AppEffect::Notice {
                        text: "Done".into(),
                    },
                ],
            }),
            &run,
        );
        assert_eq!(*ran.borrow(), ["theme.light", "no.such-command"]);
        assert_eq!(
            shared.borrow().theme_mode,
            crate::theme::AppThemeMode::Light
        );
        assert_eq!(shared.borrow().modules.notice.as_deref(), Some("Done"));
        shared.dismiss_module_notice();
        assert_eq!(shared.borrow().modules.notice, None);

        shared.apply_module_effects("module.a", Err("provider stopped".into()), &run);
        assert!(
            shared
                .borrow()
                .modules
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("provider stopped"))
        );
    }

    #[test]
    fn search_requires_every_word_and_prefers_title_matches() {
        let shared = ready_shared();
        let registry = CommandRegistry::builtin();

        let all = registry.search(&shared, "");
        assert!(all.iter().any(|command| command.id == "settings.providers"));
        assert!(
            !all.iter().any(|command| command.id == "tabs.close"),
            "a command that cannot run now is not offered"
        );

        let dark = registry.search(&shared, "theme dark");
        assert_eq!(dark.len(), 1);
        assert_eq!(dark[0].id, "theme.dark");

        let cluster = registry.search(&shared, "cluster");
        assert_eq!(
            cluster[0].title, "Cluster",
            "a title match outranks a group match"
        );
        assert!(registry.search(&shared, "no such command").is_empty());
    }

    #[test]
    fn commands_run_through_the_registry() {
        let shared = ready_shared();
        let registry = CommandRegistry::builtin();

        assert!(registry.run(&shared, "settings.providers"));
        assert_eq!(shared.active_tab(), Tab::Settings);
        assert_eq!(shared.settings().selected, Some(SettingsSection::Providers));

        assert!(registry.run(&shared, "theme.light"));
        assert_eq!(shared.borrow().theme_mode, AppThemeMode::Light);

        assert!(!registry.run(&shared, "tabs.close"), "no open tab to close");
        shared.set_active_tab(Tab::Sinomo);
        let home = shared.borrow().active_workspace_tab;
        assert!(home.is_some(), "the Chat destination shows its chat tab");
        assert!(
            !registry.run(&shared, "tabs.close"),
            "the Chat destination keeps its chat"
        );
        assert!(registry.run(&shared, "tabs.new-chat"));
        assert_ne!(shared.borrow().active_workspace_tab, home);
        assert!(registry.run(&shared, "tabs.close"));
        assert_eq!(shared.borrow().active_workspace_tab, home);

        assert!(!registry.run(&shared, "no.such-command"));
    }

    #[test]
    fn next_and_previous_tab_wrap_through_destinations_and_open_tabs() {
        let shared = ready_shared();
        let registry = CommandRegistry::builtin();
        shared.set_active_tab(Tab::Settings);
        let open = shared
            .new_workspace_tab(WorkspaceTabKind::Chat)
            .expect("open a tab");
        shared.set_active_tab(Tab::Settings);

        let home = shared.chat_layout_chat();
        assert!(home.is_some());

        registry.run(&shared, "tabs.next");
        assert_eq!(shared.borrow().active_workspace_tab, Some(open));
        // Past the last tab the ring comes round to Chat, which shows its own chat.
        registry.run(&shared, "tabs.next");
        assert_eq!(shared.borrow().active_workspace_tab, home);
        assert_eq!(shared.active_tab(), Tab::Sinomo);
        registry.run(&shared, "tabs.previous");
        assert_eq!(shared.borrow().active_workspace_tab, Some(open));
    }

    fn shell_app(shared: &Shared) -> sui::Result<sui_testing::TestApp> {
        let app = sui_testing::TestApp::from_runtime(crate::build_runtime(shared.clone())?)?;
        app.main_window()?
            .root()
            .dispatch_event(Event::Window(sui::WindowEvent::Resized(Size::new(
                1100.0, 760.0,
            ))))?;
        app.run_until_idle()?;
        Ok(app)
    }

    fn open_palette(app: &sui_testing::TestApp) -> sui::Result<()> {
        app.main_window()?
            .root()
            .dispatch_event(Event::Keyboard(press("k", mod_only())))?;
        app.advance_time(0.05)?;
        app.run_until_idle()
    }

    fn row(shared: &Shared, id: &str) -> ShortcutRow {
        shortcut_rows(shared)
            .into_iter()
            .find(|row| row.id == id)
            .unwrap_or_else(|| panic!("command {id} is listed"))
    }

    #[test]
    fn shortcuts_are_changed_cleared_and_reset_and_a_taken_one_is_refused() {
        let shared = ready_shared();
        let data_dir = shared.borrow().data_dir.clone();
        assert_eq!(
            row(&shared, "tabs.close").shortcut.as_deref(),
            Some("Ctrl+W")
        );
        assert!(!row(&shared, "tabs.close").changed);
        let revision = shared.signals().shortcut_editor.get().0;

        let chord = KeyChord::parse("Ctrl+F4").unwrap();
        change_shortcut(&shared, "tabs.close", ShortcutChange::Set(chord)).expect("free chord");
        assert_eq!(
            row(&shared, "tabs.close").shortcut.as_deref(),
            Some("Ctrl+F4")
        );
        assert!(row(&shared, "tabs.close").changed);
        assert_ne!(shared.signals().shortcut_editor.get().0, revision);
        // It is saved where the keymap is read from.
        let registry = CommandRegistry::builtin();
        let keymap = Keymap::load(&registry, &data_dir);
        let ctrl = Modifiers {
            control: true,
            ..Modifiers::NONE
        };
        assert_eq!(keymap.command_for(&press("F4", ctrl)), Some("tabs.close"));
        assert_eq!(keymap.command_for(&press("w", ctrl)), None);

        // Another command's shortcut is not taken away: the change is refused and names it.
        let taken = KeyChord::parse("Ctrl+F4").unwrap();
        let problem = change_shortcut(&shared, "tabs.new-chat", ShortcutChange::Set(taken))
            .expect_err("the chord is in use");
        assert!(
            problem.contains("Ctrl+F4") && problem.contains("Close tab"),
            "{problem}"
        );
        assert!(!row(&shared, "tabs.new-chat").changed);
        // A key that could be typed into a field is refused too.
        let typed = KeyChord::from_event(&press("j", Modifiers::NONE)).unwrap();
        assert!(change_shortcut(&shared, "tabs.new-chat", ShortcutChange::Set(typed)).is_err());

        change_shortcut(&shared, "tabs.close", ShortcutChange::Clear).unwrap();
        assert_eq!(row(&shared, "tabs.close").shortcut, None);
        assert!(row(&shared, "tabs.close").changed);

        change_shortcut(&shared, "tabs.close", ShortcutChange::Reset).unwrap();
        assert_eq!(
            row(&shared, "tabs.close").shortcut.as_deref(),
            Some("Ctrl+W")
        );
        assert!(!row(&shared, "tabs.close").changed);
    }

    #[test]
    fn a_chord_is_read_from_the_keys_pressed() {
        let ctrl_shift = Modifiers {
            control: true,
            shift: true,
            ..Modifiers::NONE
        };
        let chord = KeyChord::from_event(&press("P", ctrl_shift)).expect("a key with modifiers");
        assert_eq!(chord.label(), "Ctrl+Shift+P");
        assert!(chord.is_bindable());
        assert_eq!(KeyChord::parse(&chord.label()).unwrap(), chord);
        // A modifier on its own is not a chord yet.
        assert_eq!(KeyChord::from_event(&press("Control", ctrl_shift)), None);
        // A function key needs no modifier; a letter does.
        assert!(
            KeyChord::from_event(&press("F6", Modifiers::NONE))
                .unwrap()
                .is_bindable()
        );
        assert!(
            !KeyChord::from_event(&press("a", Modifiers::NONE))
                .unwrap()
                .is_bindable()
        );
    }

    #[test]
    fn the_shortcuts_page_sets_a_shortcut_by_pressing_it() -> sui::Result<()> {
        let shared = ready_shared();
        shared.set_active_tab(Tab::Settings);
        shared.settings_mut().open(SettingsSection::Shortcuts);
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        let key = |event: KeyboardEvent| -> sui::Result<()> {
            window.root().dispatch_event(Event::Keyboard(event))?;
            app.run_until_idle()?;
            app.pump_frames(2)?;
            app.run_until_idle()
        };
        let shortcut = || {
            window
                .get_by_role(sui::SemanticsRole::Button)
                .with_name("Shortcut of Close tab")
        };
        let ctrl = Modifiers {
            control: true,
            ..Modifiers::NONE
        };

        shortcut().click()?;
        app.pump_frames(2)?;
        app.run_until_idle()?;
        assert_eq!(
            shared.signals().shortcut_editor.get().1.as_deref(),
            Some("tabs.close")
        );
        // While a shortcut is being typed, the keys set it rather than running a command.
        key(press("k", mod_only()))?;
        assert_eq!(
            shared.signals().shortcut_editor.get().1.as_deref(),
            Some("tabs.close"),
            "a chord in use keeps the field open"
        );
        key(press("F4", ctrl))?;
        assert_eq!(shared.signals().shortcut_editor.get().1, None);
        assert_eq!(
            row(&shared, "tabs.close").shortcut.as_deref(),
            Some("Ctrl+F4")
        );
        shortcut().expect().to_be_visible()?;

        // The new shortcut works at once.
        let open = shared
            .new_workspace_tab(WorkspaceTabKind::Files)
            .expect("open a tab");
        app.run_until_idle()?;
        key(press("F4", ctrl))?;
        assert!(
            shared.workspace_scope(open).is_none(),
            "Ctrl+F4 closed the tab"
        );

        // Reset brings the default back.
        shared.set_active_tab(Tab::Settings);
        app.run_until_idle()?;
        window
            .get_by_role(sui::SemanticsRole::Button)
            .with_name("Reset the shortcut of Close tab")
            .click()?;
        app.run_until_idle()?;
        assert_eq!(
            row(&shared, "tabs.close").shortcut.as_deref(),
            Some("Ctrl+W")
        );
        Ok(())
    }

    #[test]
    fn the_palette_opens_from_the_keyboard_and_runs_the_chosen_command() -> sui::Result<()> {
        let shared = ready_shared();
        shared.set_theme_mode(AppThemeMode::Light);
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        open_palette(&app)?;

        let field = window
            .get_by_role(sui::SemanticsRole::TextInput)
            .with_name("Search commands");
        field.expect().to_be_focused()?;
        window
            .get_by_text("Up and Down to choose, Enter to run, Esc to close")
            .expect()
            .to_be_visible()?;

        field.fill("theme")?;
        app.run_until_idle()?;
        let result = |name: &str| {
            window
                .get_by_role(sui::SemanticsRole::ListItem)
                .with_name(name)
        };
        result("Theme: Light").expect().to_be_visible()?;
        // The second match is highlighted with the arrow key and run with Enter.
        field.press("ArrowDown")?;
        field.press("Enter")?;
        app.run_until_idle()?;

        assert_eq!(shared.borrow().theme_mode, AppThemeMode::Dark);
        result("Theme: Light").expect().to_have_count(0)?;
        Ok(())
    }

    #[test]
    fn shortcuts_run_commands_and_wait_while_the_palette_is_open() -> sui::Result<()> {
        let shared = ready_shared();
        let app = shell_app(&shared)?;
        let window = app.main_window()?;

        window
            .root()
            .dispatch_event(Event::Keyboard(press("4", mod_only())))?;
        app.run_until_idle()?;
        assert_eq!(shared.active_tab(), Tab::Files);

        open_palette(&app)?;
        window
            .focused()
            .dispatch_event(Event::Keyboard(press("2", mod_only())))?;
        app.run_until_idle()?;
        assert_eq!(
            shared.active_tab(),
            Tab::Files,
            "a shortcut does not act behind the open palette"
        );

        window.focused().press("Escape")?;
        app.run_until_idle()?;
        window
            .root()
            .dispatch_event(Event::Keyboard(press("2", mod_only())))?;
        app.run_until_idle()?;
        assert_eq!(shared.active_tab(), Tab::Cluster);
        Ok(())
    }

    #[test]
    fn clicking_a_result_runs_it_and_closes_the_palette() -> sui::Result<()> {
        let shared = ready_shared();
        let app = shell_app(&shared)?;
        let window = app.main_window()?;
        open_palette(&app)?;

        window
            .get_by_role(sui::SemanticsRole::ListItem)
            .with_name("Go to: Cluster")
            .click()?;
        app.run_until_idle()?;
        assert_eq!(shared.active_tab(), Tab::Cluster);
        window
            .get_by_role(sui::SemanticsRole::Dialog)
            .with_name("Commands")
            .expect()
            .to_have_count(0)?;
        Ok(())
    }

    /// Writes the open palette to `$SINOMO_APP_SHOTS` (default: the temp directory).
    #[test]
    #[ignore = "writes screenshots for visual inspection"]
    fn capture_command_palette() -> sui::Result<()> {
        let dir = std::env::var("SINOMO_APP_SHOTS")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir());
        for (mode, query, name) in [
            (AppThemeMode::Dark, "", "dark"),
            (AppThemeMode::Light, "the", "light-query"),
        ] {
            let shared = ready_shared();
            shared.set_theme_mode(mode);
            let app = shell_app(&shared)?;
            let window = app.main_window()?;
            open_palette(&app)?;
            if !query.is_empty() {
                window.focused().fill(query)?;
                window.focused().press("ArrowDown")?;
                app.run_until_idle()?;
            }
            let path = dir.join(format!("sinomo-app-command-palette-{name}.png"));
            window.capture_screenshot()?.write_png(&path)?;
            println!("wrote {}", path.display());
        }
        Ok(())
    }
}
