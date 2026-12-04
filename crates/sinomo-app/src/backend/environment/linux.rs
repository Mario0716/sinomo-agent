use super::*;
use std::os::unix::fs::FileTypeExt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Manager {
    Apt,
    Dnf,
    Pacman,
}

impl Manager {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Apt => "apt-get",
            Self::Dnf => "dnf",
            Self::Pacman => "pacman",
        }
    }
    fn path(self) -> PathBuf {
        Path::new("/usr/bin").join(self.name())
    }

    fn packages(self, tool: Component) -> &'static [&'static str] {
        match tool {
            Component::Bubblewrap => &["bubblewrap"],
            Component::FuseHelper => &["fuse3"],
            Component::Git => &["git"],
            Component::Rust if self == Self::Apt => &["rustc"],
            Component::Rust => &["rust"],
            Component::FuseDevice => &[],
        }
    }

    fn arguments(self) -> &'static [&'static str] {
        match self {
            Self::Apt => &["-y", "install"],
            Self::Dnf => &["-y", "install"],
            Self::Pacman => &["-S", "--needed", "--noconfirm"],
        }
    }
}

fn manager() -> Option<Manager> {
    let release = std::fs::read_to_string("/etc/os-release")
        .or_else(|_| std::fs::read_to_string("/usr/lib/os-release"))
        .ok()?;
    distribution_manager(&release).filter(|m| executable(&m.path()))
}

fn distribution_manager(release: &str) -> Option<Manager> {
    // ID takes precedence over ID_LIKE on derivative distributions.
    for key in ["ID=", "ID_LIKE="] {
        if let Some(value) = release
            .lines()
            .find_map(|line| line.trim().strip_prefix(key))
        {
            for family in value.trim_matches(['"', '\'']).split_whitespace() {
                match family {
                    "debian" | "ubuntu" => return Some(Manager::Apt),
                    "fedora" | "rhel" | "centos" => return Some(Manager::Dnf),
                    "arch" => return Some(Manager::Pacman),
                    _ => {}
                }
            }
        }
    }
    None
}

fn can_elevate() -> bool {
    // SAFETY: geteuid only reads the effective identity of this process.
    (unsafe { libc::geteuid() == 0 }) || executable(Path::new("/usr/bin/pkexec"))
}

pub(super) fn offer_install(row: &mut Entry) {
    if let Some(manager) = manager() {
        let packages = manager.packages(row.component);
        if can_elevate() {
            row.install = Some(Install::Packages(manager, packages.to_vec()));
        } else {
            row.detail.push_str(&format!(
                " Install {} using {} with administrator privileges.",
                packages.join(" "),
                manager.name()
            ));
        }
    } else {
        row.detail
            .push_str(" Install it with your distribution’s package manager.");
    }
}

pub(super) fn required() -> Vec<Entry> {
    let (mut bwrap, path) = version(Component::Bubblewrap, "bwrap", &["--version"]);
    if let Some(path) = path
        && bwrap.status == Status::Ready
    {
        if let Err(reason) = probe_command(&path, &["--dev-bind", "/", "/", "--", "/bin/true"]) {
            bwrap.status = Status::NeedsAttention;
            bwrap.detail = format!("Mount namespace check failed. {reason}");
        }
    }
    let (mut fuse, _) = version(Component::FuseHelper, "fusermount3", &["--version"]);
    for tool in [&mut bwrap, &mut fuse] {
        if tool.status == Status::Missing {
            offer_install(tool);
        }
    }
    let path = Path::new("/dev/fuse");
    let (status, detail) = match path.metadata() {
        Ok(m) if m.file_type().is_char_device() => {
            match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
            {
                Ok(_) => (Status::Ready, "/dev/fuse is accessible.".into()),
                Err(e) => (
                    Status::NeedsAttention,
                    format!(
                        "Direct access to /dev/fuse is unavailable ({e}). Check the mount helper and this account’s device access."
                    ),
                ),
            }
        }
        Ok(_) => (
            Status::NeedsAttention,
            "/dev/fuse must be a character device.".into(),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (
            Status::Missing,
            "Enable the FUSE kernel device and expose /dev/fuse to this session.".into(),
        ),
        Err(e) => (
            Status::NeedsAttention,
            format!("Cannot inspect /dev/fuse: {e}"),
        ),
    };
    let mut device = Entry {
        component: Component::FuseDevice,
        status,
        detail,
        install: None,
    };
    if status == Status::Missing
        && can_elevate()
        && let Some(path) = ["/usr/sbin/modprobe", "/sbin/modprobe"]
            .into_iter()
            .map(Path::new)
            .find(|p| executable(p))
    {
        device.install = Some(Install::LoadFuse(path.to_owned()));
    }
    vec![bwrap, fuse, device]
}

pub(super) fn installed_outside_path(tool: Component) -> Option<PathBuf> {
    if tool != Component::Rust {
        return None;
    }
    let cargo = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")))?;
    let path = cargo.join("bin/rustc");
    (path.is_absolute() && executable(&path)).then_some(path)
}

pub(super) fn apt_removals(packages: &[&str]) -> Result<Vec<String>, String> {
    let out = Command::new(Manager::Apt.path())
        .args(["--simulate", "install"])
        .args(packages)
        .env("LC_ALL", "C")
        .env_remove("APT_CONFIG")
        .current_dir("/")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Could not preview the APT transaction: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "APT could not prepare the packages. {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let mut removals: Vec<_> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            line.strip_prefix("Remv ")
                .or_else(|| line.strip_prefix("Purg "))
        })
        .filter_map(|line| line.split_whitespace().next().map(str::to_string))
        .collect();
    removals.sort();
    removals.dedup();
    Ok(removals)
}

pub(super) fn install(
    step: Install,
    approved_removals: Option<&[String]>,
) -> Result<Completion, String> {
    let (tool, args) = match step {
        Install::Packages(manager, packages) => {
            let mut args = manager.arguments().to_vec();
            if manager == Manager::Apt {
                let current = apt_removals(&packages)?;
                if Some(current.as_slice()) != approved_removals {
                    return Err("APT’s proposed removals changed. Review setup again.".into());
                }
                if current.is_empty() {
                    args.insert(0, "--no-remove");
                }
            }
            args.extend(packages);
            (manager.path(), args)
        }
        Install::LoadFuse(path) => {
            if Path::new("/dev/fuse").exists() {
                return Ok(Completion::Applied);
            }
            (path, vec!["fuse"])
        }
    };
    // Never resolve an elevated executable or any of its arguments from the
    // workspace or from a user-editable command string.
    let mut cmd = if unsafe { libc::geteuid() } == 0 {
        Command::new(&tool)
    } else {
        let mut elevation = Command::new("/usr/bin/pkexec");
        elevation.arg("--disable-internal-agent").arg(&tool);
        elevation
    };
    cmd.args(args)
        .env_remove("APT_CONFIG")
        .current_dir("/")
        .stdin(Stdio::null());
    use std::io::{Read, Seek, SeekFrom};
    let mut log = tempfile::tempfile().map_err(|e| e.to_string())?;
    let status = cmd
        .stdout(Stdio::null())
        .stderr(log.try_clone().map_err(|e| e.to_string())?)
        .status()
        .map_err(|e| format!("Could not launch {}: {e}", tool.display()))?;
    match status.code() {
        Some(0) => Ok(Completion::Applied),
        Some(126) => Err("Administrator approval was cancelled. You can retry setup.".into()),
        _ => {
            let size = log.metadata().map_err(|e| e.to_string())?.len();
            log.seek(SeekFrom::Start(size.saturating_sub(2048)))
                .map_err(|e| e.to_string())?;
            let mut bytes = Vec::new();
            log.take(2048)
                .read_to_end(&mut bytes)
                .map_err(|e| e.to_string())?;
            let detail = String::from_utf8_lossy(&bytes);
            Err(format!(
                "{} exited with {}. {}",
                tool.display(),
                status,
                detail
                    .trim()
                    .lines()
                    .last()
                    .unwrap_or("Check your package manager and system authorization agent.")
                    .chars()
                    .take(320)
                    .collect::<String>()
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installer_matches_the_native_distribution() {
        assert_eq!(
            distribution_manager("ID=ubuntu\nID_LIKE=debian"),
            Some(Manager::Apt)
        );
        assert_eq!(
            distribution_manager("ID=rocky\nID_LIKE=\"rhel centos fedora\""),
            Some(Manager::Dnf)
        );
        assert_eq!(
            distribution_manager("ID_LIKE=debian\nID=arch"),
            Some(Manager::Pacman)
        );
        assert_eq!(distribution_manager("ID=nixos"), None);
    }

    #[test]
    fn required_linux_setup_combines_packages_and_excludes_optional_tools() {
        let mut entries = missing_fixture();
        entries[0].install = Some(Install::Packages(Manager::Apt, vec!["bubblewrap"]));
        entries.push(Entry {
            component: Component::FuseHelper,
            status: Status::Missing,
            detail: String::new(),
            install: Some(Install::Packages(Manager::Apt, vec!["fuse3"])),
        });
        let plan = Plan::for_entries(entries.iter().filter(|e| e.component.required())).unwrap();
        assert_eq!(
            plan.steps,
            [Install::Packages(Manager::Apt, vec!["bubblewrap", "fuse3"])]
        );
        assert_eq!(Manager::Dnf.packages(Component::Rust), ["rust"]);
        assert_eq!(Manager::Pacman.packages(Component::FuseHelper), ["fuse3"]);
        assert_eq!(Manager::Apt.path(), Path::new("/usr/bin/apt-get"));
    }

    #[test]
    fn inspect_local_environment() {
        let rows = inspect();
        assert_eq!(rows.len(), 5);
        for row in rows {
            println!(
                "{}: {} ({})",
                row.component.name(),
                row.status.label(),
                row.detail
            );
        }
    }
}
