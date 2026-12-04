//! Local desktop prerequisites for simple-native SIFS workspaces.
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Component {
    #[cfg(windows)]
    Nfs,
    #[cfg(target_os = "linux")]
    Bubblewrap,
    #[cfg(target_os = "linux")]
    FuseHelper,
    #[cfg(target_os = "linux")]
    FuseDevice,
    Git,
    Rust,
}

impl Component {
    pub fn name(self) -> &'static str {
        match self {
            #[cfg(windows)]
            Self::Nfs => "Windows Client for NFS",
            #[cfg(target_os = "linux")]
            Self::Bubblewrap => "Bubblewrap",
            #[cfg(target_os = "linux")]
            Self::FuseHelper => "FUSE mount helper",
            #[cfg(target_os = "linux")]
            Self::FuseDevice => "FUSE kernel device",
            Self::Git => "Git",
            Self::Rust => "Rust compiler",
        }
    }

    pub fn required(self) -> bool {
        !matches!(self, Self::Git | Self::Rust)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Ready,
    Missing,
    NeedsAttention,
    #[cfg(windows)]
    RestartRequired,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ready => "Ready",
            Self::Missing => "Missing",
            Self::NeedsAttention => "Needs attention",
            #[cfg(windows)]
            Self::RestartRequired => "Restart required",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub component: Component,
    pub status: Status,
    pub detail: String,
    install: Option<Install>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Install {
    #[cfg(windows)]
    EnableNfs,
    #[cfg(windows)]
    StartNfs,
    #[cfg(windows)]
    Winget(PathBuf, &'static str),
    #[cfg(target_os = "linux")]
    Packages(linux::Manager, Vec<&'static str>),
    #[cfg(target_os = "linux")]
    LoadFuse(PathBuf),
}

impl Install {
    fn description(&self) -> String {
        match self {
            #[cfg(windows)]
            Self::EnableNfs => "Enable Windows Client for NFS and its parent feature using DISM. Windows may request administrator approval. If a restart is required, you choose when.".into(),
            #[cfg(windows)]
            Self::StartNfs => "Start the Windows Client for NFS service. Windows may request administrator approval.".into(),
            #[cfg(windows)]
            Self::Winget(_, id) => format!("Install {id} from the winget source. Windows Package Manager will open for any installer prompts."),
            #[cfg(target_os = "linux")]
            Self::Packages(manager, packages) => format!("Install {} and their dependencies using {}. Administrator approval may be required.", packages.join(", "), manager.name()),
            #[cfg(target_os = "linux")]
            Self::LoadFuse(_) => "Load the FUSE kernel module using modprobe fuse. Administrator approval may be required.".into(),
        }
    }
}

// Plans contain only actions produced by this computer's probe. No command
// text comes from the selected node, a workspace, or a Settings text field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    components: Vec<Component>,
    steps: Vec<Install>,
    #[cfg(target_os = "linux")]
    apt_removals: Option<Vec<String>>,
}

#[derive(PartialEq, Eq)]
enum Completion {
    Applied,
    #[cfg(windows)]
    RestartRequired,
}

impl Plan {
    pub fn for_entries<'a>(entries: impl Iterator<Item = &'a Entry>) -> Option<Self> {
        let mut steps = Vec::new();
        let mut components = Vec::new();
        for entry in entries.filter(|e| e.status != Status::Ready) {
            let Some(action) = &entry.install else {
                continue;
            };
            components.push(entry.component);
            #[cfg(target_os = "linux")]
            {
                if let Install::Packages(manager, packages) = action
                    && let Some(Install::Packages(_, group)) = steps
                        .iter_mut()
                        .find(|a| matches!(a, Install::Packages(m, _) if m == manager))
                {
                    for &pkg in packages {
                        if !group.contains(&pkg) {
                            group.push(pkg);
                        }
                    }
                    continue;
                }
            }
            if !steps.contains(action) {
                steps.push(action.clone());
            }
        }
        (!steps.is_empty()).then_some(Self {
            components,
            steps,
            #[cfg(target_os = "linux")]
            apt_removals: None,
        })
    }

    pub fn description(&self) -> String {
        let description = self
            .steps
            .iter()
            .map(Install::description)
            .collect::<Vec<_>>()
            .join("\n");
        #[cfg(target_os = "linux")]
        if let Some(removals) = &self.apt_removals
            && !removals.is_empty()
        {
            return format!(
                "{description}\nAPT will also remove {}.",
                removals.join(", ")
            );
        }
        description
    }

    pub fn needs_preview(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.steps
                .iter()
                .any(|s| matches!(s, Install::Packages(linux::Manager::Apt, _)))
        }
        #[cfg(windows)]
        {
            false
        }
    }

    pub fn prepare(self) -> Result<Self, String> {
        #[cfg(target_os = "linux")]
        {
            let mut plan = self;
            for step in &plan.steps {
                if let Install::Packages(linux::Manager::Apt, packages) = step {
                    plan.apt_removals = Some(linux::apt_removals(packages)?);
                }
            }
            Ok(plan)
        }
        #[cfg(windows)]
        {
            Ok(self)
        }
    }

    pub fn install_and_check(self) -> (Vec<Entry>, String) {
        let mut result = Ok(Completion::Applied);
        for step in self.steps {
            result = platform::install(
                step,
                #[cfg(target_os = "linux")]
                self.apt_removals.as_deref(),
            );
            if !matches!(result, Ok(Completion::Applied)) {
                break;
            }
        }
        let entries = inspect();
        #[cfg(windows)]
        let mut entries = entries;
        let feedback = match result {
            #[cfg(windows)]
            Ok(Completion::RestartRequired) => {
                if let Some(row) = entries
                    .iter_mut()
                    .find(|e| self.components.contains(&e.component))
                {
                    row.status = Status::RestartRequired;
                    row.detail = "Restart Windows when convenient, then recheck.".into();
                    row.install = None;
                }
                "Windows requires a restart to finish setup.".into()
            }
            Ok(Completion::Applied)
                if self.components.iter().all(|component| {
                    entries
                        .iter()
                        .any(|e| e.component == *component && e.status == Status::Ready)
                }) =>
            {
                "The selected components are ready.".into()
            }
            Ok(Completion::Applied) => "The installer finished. Review the remaining items.".into(),
            Err(message) => message,
        };
        (entries, feedback)
    }
}

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(windows)]
use windows as platform;

pub(crate) fn inspect() -> Vec<Entry> {
    let mut rows = platform::required();
    for (component, tool) in [(Component::Git, "git"), (Component::Rust, "rustc")] {
        let mut row = version(component, tool, &["--version"]).0;
        if row.status == Status::Missing {
            if let Some(installed) = platform::installed_outside_path(component) {
                row.status = Status::NeedsAttention;
                row.detail = format!(
                    "Found at {}. Make it available on PATH and reopen Sinomo.",
                    installed.display()
                );
            } else {
                platform::offer_install(&mut row);
            }
        } else if row.status == Status::NeedsAttention && component == Component::Rust {
            row.detail
                .push_str(" Check your Rust toolchain, then recheck here.");
        }
        rows.push(row);
    }
    rows
}

fn find_program(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let filename = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(&filename))
        .find(|path| executable(path))
}

fn executable(path: &Path) -> bool {
    let Ok(meta) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    meta.is_file()
}

fn version(component: Component, name: &str, args: &[&str]) -> (Entry, Option<PathBuf>) {
    let program = find_program(name);
    let (status, detail) = match &program {
        None => (
            Status::Missing,
            format!("{name} is missing from the app’s PATH."),
        ),
        Some(path) => match probe_command(path, args) {
            Ok(text) if !text.is_empty() => (Status::Ready, text),
            Ok(_) => (
                Status::NeedsAttention,
                format!("{name} returned no version information."),
            ),
            Err(text) => (Status::NeedsAttention, text),
        },
    };
    (
        Entry {
            component,
            status,
            detail,
            install: None,
        },
        program,
    )
}

fn probe_command(program: &Path, args: &[&str]) -> Result<String, String> {
    use std::io::{Read, Seek};
    let probe = || -> std::io::Result<String> {
        let mut log = tempfile::tempfile()?;
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(std::env::temp_dir())
            // A version check must never install a toolchain.
            .env("RUSTUP_AUTO_INSTALL", "0")
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log.try_clone()?);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = cmd.spawn()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "check timed out",
                ));
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        log.rewind()?;
        let mut bytes = Vec::new();
        log.take(512).read_to_end(&mut bytes)?;
        let output = String::from_utf8_lossy(&bytes);
        let first = output.lines().next().unwrap_or("").trim();
        if status.success() {
            Ok(first.to_owned())
        } else {
            Err(std::io::Error::other(if first.is_empty() {
                status.to_string()
            } else {
                first.to_owned()
            }))
        }
    };
    probe().map_err(|e| format!("{}: {e}", program.display()))
}

#[cfg(test)]
pub(crate) fn missing_fixture() -> Vec<Entry> {
    #[cfg(windows)]
    let (required, required_install, optional_install) = (
        Component::Nfs,
        Install::EnableNfs,
        Install::Winget("winget.exe".into(), "Git.Git"),
    );
    #[cfg(target_os = "linux")]
    let (required, required_install, optional_install) = (
        Component::Bubblewrap,
        Install::Packages(linux::Manager::Dnf, vec!["bubblewrap"]),
        Install::Packages(linux::Manager::Dnf, vec!["git"]),
    );
    [
        (required, required_install),
        (Component::Git, optional_install),
    ]
    .into_iter()
    .map(|(component, install)| Entry {
        component,
        status: Status::Missing,
        detail: match component {
            Component::Git => "git is missing from the app’s PATH.",
            _ => "Setup is required for an SIFS workspace.",
        }
        .into(),
        install: Some(install),
    })
    .collect()
}
