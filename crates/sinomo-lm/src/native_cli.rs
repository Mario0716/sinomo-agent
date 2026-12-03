//! Installation-local profiles used only by the official delegated agent CLI.
use crate::{SinomoDataDir, TaskDelegate};
use fs2::FileExt;
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use sinomo_runtime::core::storage::durable_file::{
    DurableAtomicFileOptions, remove_file_if_exists_and_sync_parent, write_file_atomic,
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub mod codex;

pub struct CliChild(pub std::process::Child);
impl CliChild {
    pub fn spawn(cmd: &mut Command) -> Result<Self, String> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map(Self)
            .map_err(|e| e.to_string())
    }
}
impl Drop for CliChild {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            libc::kill(-(self.0.id() as i32), libc::SIGKILL);
        }
        #[cfg(windows)]
        if self.0.try_wait().ok().flatten().is_none() {
            if let Some(root) = std::env::var_os("SystemRoot") {
                let _ = Command::new(std::path::PathBuf::from(root).join("System32/taskkill.exe"))
                    .args(["/T", "/F", "/PID", &self.0.id().to_string()])
                    .output();
            }
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn profile_dir(data: &SinomoDataDir, kind: TaskDelegate, label: &str) -> PathBuf {
    let hash = digest::digest(&digest::SHA256, label.as_bytes());
    let id: String = hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    data.provider_dir(kind.id()).join("accounts").join(id)
}

pub fn generation(data: &SinomoDataDir, kind: TaskDelegate, label: &str) -> Result<String, String> {
    let path = profile_dir(data, kind, label).join("signed-in");
    let value = fs::read_to_string(&path)
        .map_err(|_| "Sign in to this CLI profile on the execution node.")?;
    if value.len() == 32 && value.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Ok(value);
    }
    if value.is_empty() && kind == TaskDelegate::Antigravity {
        let guard = Profile::open(data, kind, label)?;
        if fs::read(&path).map_err(|e| e.to_string())?.is_empty() {
            guard.finish_login()?;
        }
        return fs::read_to_string(path).map_err(|e| e.to_string());
    }
    Err("Invalid local sign-in marker. Sign in again.".into())
}

pub struct Profile {
    pub root: PathBuf,
    pub kind: TaskDelegate,
    _lock: fs::File,
}
impl Profile {
    pub fn open(data: &SinomoDataDir, kind: TaskDelegate, label: &str) -> Result<Self, String> {
        if label.trim().is_empty() || label.len() > 256 || label.chars().any(char::is_control) {
            return Err("Invalid CLI account label.".into());
        }
        let root =
            std::path::absolute(profile_dir(data, kind, label)).map_err(|e| e.to_string())?;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(root.join("home"))
            .map_err(|e| e.to_string())?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join("lock"))
            .map_err(|e| e.to_string())?;
        FileExt::try_lock_exclusive(&lock)
            .map_err(|_| "This provider profile is already in use on this device.")?;
        Ok(Self {
            root,
            kind,
            _lock: lock,
        })
    }
    pub fn invalidate(&self) -> Result<(), String> {
        remove_file_if_exists_and_sync_parent(&self.root.join("signed-in"))
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    pub fn finish_login(&self) -> Result<(), String> {
        let mut nonce = [0; 16];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| "Cannot create login identity.")?;
        let text: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
        write_file_atomic(
            &self.root.join("signed-in"),
            text.as_bytes(),
            DurableAtomicFileOptions::new("provider", "login"),
        )
        .map_err(|e| e.to_string())
    }
    pub fn executable(&self) -> Result<PathBuf, String> {
        let name = format!("{}{}", self.kind.program(), std::env::consts::EXE_SUFFIX);
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .filter(|p| p.is_absolute())
            .find_map(|dir| {
                let exe = dir.join(&name);
                if exe.is_file() {
                    return Some(exe);
                }
                // npm exposes a cmd shim on Windows. Resolve its official native
                // payload directly so sign-in never runs through an interactive shell.
                #[cfg(windows)]
                if self.kind == TaskDelegate::Codex && dir.join("codex.cmd").is_file() {
                    let (arch, triple) = match std::env::consts::ARCH {
                        "x86_64" => ("x64", "x86_64-pc-windows-msvc"),
                        "aarch64" => ("arm64", "aarch64-pc-windows-msvc"),
                        _ => return None,
                    };
                    let modules = dir.join("node_modules");
                    let package = modules.join("@openai/codex");
                    let platform = format!("@openai/codex-win32-{arch}");
                    return [
                        package.join("node_modules").join(&platform),
                        modules.join(&platform),
                        package,
                    ]
                    .into_iter()
                    .map(|p| p.join("vendor").join(triple).join("bin/codex.exe"))
                    .find(|p| p.is_file());
                }
                None
            })
            .ok_or_else(|| format!("Install {name} on the execution node."))
    }
    pub fn command(&self, cwd: &Path) -> Result<Command, String> {
        let paths: Vec<_> = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .filter(|p| p.is_absolute())
            .collect();
        let exe = self.executable()?;
        let home = self.root.join("home");
        let temp = cwd.join(".tmp");
        fs::create_dir_all(&temp).map_err(|e| e.to_string())?;
        let mut cmd = Command::new(exe);
        cmd.env_clear()
            .current_dir(cwd)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env(
                "PATH",
                std::env::join_paths(paths).map_err(|e| e.to_string())?,
            )
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("APPDATA", home.join("AppData/Roaming"))
            .env("LOCALAPPDATA", home.join("AppData/Local"))
            .env("TMPDIR", &temp)
            .env("TEMP", &temp)
            .env("TMP", &temp)
            .env("TERM", "dumb")
            .env("NO_COLOR", "1")
            .env("LANG", "C.UTF-8")
            .env("DBUS_SESSION_BUS_ADDRESS", "disabled:");
        #[cfg(windows)]
        for key in ["SystemRoot", "WINDIR", "ComSpec", "PATHEXT"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        match self.kind {
            TaskDelegate::Codex => {
                let config = home.join(".codex");
                fs::create_dir_all(&config).map_err(|e| e.to_string())?;
                cmd.env("CODEX_HOME", config).args([
                    "-c",
                    "cli_auth_credentials_store=\"file\"",
                    "-c",
                    "forced_login_method=\"chatgpt\"",
                ]);
            }
            TaskDelegate::ClaudeCode => {
                cmd.env("CLAUDE_CONFIG_DIR", home.join(".claude"))
                    .env("CLAUDE_SECURESTORAGE_CONFIG_DIR", home.join(".claude"))
                    .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
            }
            TaskDelegate::Antigravity => {
                cmd.env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1")
                    .env("ANTIGRAVITY_REMOTE_OOB_AUTH", "1");
            }
        }
        Ok(cmd)
    }
    pub fn login(&self, cwd: &Path) -> Result<Command, String> {
        let mut cmd = self.command(cwd)?;
        match self.kind {
            TaskDelegate::Codex => cmd.args(["login", "--device-auth"]),
            TaskDelegate::ClaudeCode => cmd.args(["auth", "login"]),
            TaskDelegate::Antigravity => cmd.args(["acp", "--login"]),
        };
        Ok(cmd)
    }
}

pub fn interactive_login(
    data: &SinomoDataDir,
    kind: TaskDelegate,
    label: &str,
) -> Result<(), String> {
    let profile = Profile::open(data, kind, label)?;
    let cwd = tempfile::tempdir().map_err(|e| e.to_string())?;
    let mut command = profile.login(cwd.path())?;
    profile.invalidate()?;
    if !command.status().map_err(|e| e.to_string())?.success() {
        return Err("Provider sign-in did not complete.".into());
    }
    profile.finish_login()
}

/// Read only the public identity the vendor CLI reports. No token store is opened.
pub fn reported_identity(data: &SinomoDataDir, kind: TaskDelegate, label: &str) -> Option<String> {
    let profile = Profile::open(data, kind, label).ok()?;
    profile_identity(&profile)
}

pub fn profile_identity(profile: &Profile) -> Option<String> {
    let cwd = tempfile::tempdir().ok()?;
    let kind = profile.kind;
    let mut cmd = profile.command(cwd.path()).ok()?;
    match kind {
        TaskDelegate::Codex => {
            let mut server = codex::Server::start(&mut cmd).ok()?;
            let deadline = Instant::now() + Duration::from_secs(15);
            server.initialize(deadline, &mut || Ok(())).ok()?;
            return server
                .account_identity(deadline, &mut || Ok(()))
                .ok()
                .flatten();
        }
        TaskDelegate::ClaudeCode => {
            cmd.args(["auth", "status", "--json"]);
        }
        TaskDelegate::Antigravity => {
            #[cfg(target_os = "linux")]
            {
                let agy = cmd.get_program().to_owned();
                let environment = cmd
                    .get_envs()
                    .filter_map(|(k, v)| Some((k.to_owned(), v?.to_owned())))
                    .collect::<Vec<_>>();
                cmd = Command::new("/usr/bin/python3");
                cmd.env_clear()
                    .envs(environment)
                    .current_dir(cwd.path())
                    .args(["-I", "-B", "-c", include_str!("agy/identity.py")])
                    .arg(agy);
            }
            #[cfg(not(target_os = "linux"))]
            return None;
        }
    }
    let log = tempfile::tempfile().ok()?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(log.try_clone().ok()?)
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match child.try_wait() {
            Ok(Some(s)) if s.success() => break,
            Ok(Some(_)) => return None,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(30)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    use std::io::{Read, Seek};
    let mut log = log;
    log.rewind().ok()?;
    let mut s = String::new();
    log.take(16385).read_to_string(&mut s).ok()?;
    let email = if kind == TaskDelegate::ClaudeCode {
        let v: serde_json::Value = serde_json::from_str(&s).ok()?;
        if v["loggedIn"] != true || v["authMethod"] != "claude.ai" {
            return None;
        }
        v["email"].as_str()?.to_owned()
    } else {
        s
    };
    normalize_email(&email)
}

fn normalize_email(email: &str) -> Option<String> {
    let email = email.trim().to_ascii_lowercase();
    (email.len() <= 320
        && email.contains('@')
        && !email.chars().any(|c| c.is_control() || c.is_whitespace()))
    .then_some(email)
}
