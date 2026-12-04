use super::*;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::ptr;
use windows_sys::Win32::{
    Foundation::{ERROR_CANCELLED, ERROR_SERVICE_DOES_NOT_EXIST, WAIT_OBJECT_0},
    System::{
        Services::{
            CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_HANDLE,
            SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_STATUS,
            SERVICE_STOPPED,
        },
        SystemInformation::GetSystemDirectoryW,
        Threading::{CREATE_NEW_CONSOLE, GetExitCodeProcess, INFINITE, WaitForSingleObject},
    },
    UI::Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
};

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}

fn system_directory() -> io::Result<PathBuf> {
    let mut buffer = vec![0; 260];
    loop {
        let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        if len < buffer.len() {
            return Ok(PathBuf::from(OsString::from_wide(&buffer[..len])));
        }
        buffer.resize(len + 1, 0);
    }
}

struct Service(SC_HANDLE);
impl Drop for Service {
    fn drop(&mut self) {
        unsafe {
            CloseServiceHandle(self.0);
        }
    }
}

fn nfs_service() -> io::Result<Option<u32>> {
    let scm = unsafe { OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT) };
    if scm.is_null() {
        return Err(io::Error::last_os_error());
    }
    let scm = Service(scm);
    let name = wide(OsStr::new("NfsClnt"));
    let service = unsafe { OpenServiceW(scm.0, name.as_ptr(), SERVICE_QUERY_STATUS) };
    if service.is_null() {
        let e = io::Error::last_os_error();
        return if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) {
            Ok(None)
        } else {
            Err(e)
        };
    }
    let service = Service(service);
    let mut status = SERVICE_STATUS::default();
    if unsafe { QueryServiceStatus(service.0, &mut status) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(status.dwCurrentState))
}

fn nfs_status(helpers: bool, service: Option<u32>) -> Entry {
    let (status, detail, install) = match (helpers, service) {
        (true, Some(SERVICE_RUNNING)) => (
            Status::Ready,
            "Mount utilities are installed and the NFS client service is running.",
            None,
        ),
        (true, Some(SERVICE_STOPPED)) => (
            Status::NeedsAttention,
            "Installed. The NFS client service is stopped.",
            Some(Install::StartNfs),
        ),
        (_, None) | (false, _) => (
            Status::Missing,
            "Enable the Windows optional feature to use an NFS-backed SIFS workspace.",
            Some(Install::EnableNfs),
        ),
        _ => (
            Status::NeedsAttention,
            "The NFS client service is changing state or paused. Recheck its status.",
            None,
        ),
    };
    Entry {
        component: Component::Nfs,
        status,
        detail: detail.into(),
        install,
    }
}

pub(super) fn required() -> Vec<Entry> {
    let row = system_directory()
        .and_then(|dir| {
            let helpers = dir.join("mount.exe").is_file() && dir.join("umount.exe").is_file();
            nfs_service().map(|service| nfs_status(helpers, service))
        })
        .unwrap_or_else(|e| Entry {
            component: Component::Nfs,
            status: Status::NeedsAttention,
            detail: format!("Cannot inspect Windows Client for NFS: {e}"),
            install: None,
        });
    vec![row]
}

pub(super) fn installed_outside_path(tool: Component) -> Option<PathBuf> {
    let candidates = match tool {
        Component::Git => vec![
            std::env::var_os("ProgramFiles").map(|p| PathBuf::from(p).join("Git/cmd/git.exe")),
            std::env::var_os("LOCALAPPDATA")
                .map(|p| PathBuf::from(p).join("Programs/Git/cmd/git.exe")),
        ],
        Component::Rust => vec![
            std::env::var_os("CARGO_HOME").map(|p| PathBuf::from(p).join("bin/rustc.exe")),
            std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join(".cargo/bin/rustc.exe")),
        ],
        _ => return None,
    };
    candidates
        .into_iter()
        .flatten()
        .find(|p| p.is_absolute() && p.is_file())
}

pub(super) fn offer_install(row: &mut Entry) {
    let id = match row.component {
        Component::Git => "Git.Git",
        Component::Rust => "Rustlang.Rustup",
        _ => return,
    };
    let winget = std::env::var_os("LOCALAPPDATA")
        .map(|p| PathBuf::from(p).join("Microsoft/WindowsApps/winget.exe"));
    if let Some(binary) = winget.filter(|p| p.is_absolute() && p.is_file()) {
        row.install = Some(Install::Winget(binary, id));
    } else {
        row.detail
            .push_str(" Install Windows App Installer to enable setup with WinGet.");
    }
}

fn elevated(tool: &str, arguments: &str) -> Result<u32, String> {
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
    };
    // Shell elevation runs on a dedicated worker thread.
    let hr = unsafe {
        CoInitializeEx(
            ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    if hr < 0 {
        return Err(format!(
            "Cannot initialize the Windows installer prompt (0x{:08X}).",
            hr as u32
        ));
    }
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }
    let _apartment = Apartment;
    let system = system_directory().map_err(|e| e.to_string())?;
    let program = wide(system.join(tool).as_os_str());
    let cwd = wide(system.as_os_str());
    let verb = wide(OsStr::new("runas"));
    let args = wide(OsStr::new(arguments));
    let mut info = SHELLEXECUTEINFOW::default();
    info.cbSize = size_of_val(&info) as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
    info.lpVerb = verb.as_ptr();
    info.lpFile = program.as_ptr();
    info.lpParameters = args.as_ptr();
    info.lpDirectory = cwd.as_ptr();
    // SW_HIDE applies to the utility's console. Windows owns the UAC dialog.
    info.nShow = 0;
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        let error = io::Error::last_os_error();
        return Err(if error.raw_os_error() == Some(ERROR_CANCELLED as i32) {
            "Administrator approval was cancelled. You can retry setup.".into()
        } else {
            format!("Could not start {tool}: {error}")
        });
    }
    if info.hProcess.is_null() {
        return Err(format!(
            "Windows did not return a handle for {tool}. Recheck its status."
        ));
    }
    // SAFETY: SEE_MASK_NOCLOSEPROCESS transfers ownership of this process handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(info.hProcess) };
    let mut code = 0;
    if unsafe { WaitForSingleObject(handle.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0
        || unsafe { GetExitCodeProcess(handle.as_raw_handle(), &mut code) } == 0
    {
        return Err(format!(
            "Could not read {tool} completion: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(code)
}

pub(super) fn install(step: Install) -> Result<Completion, String> {
    let (name, code) = match step {
        Install::EnableNfs => (
            "DISM",
            elevated(
                "dism.exe",
                "/Online /Enable-Feature /FeatureName:ClientForNFS-Infrastructure /All /NoRestart",
            )?,
        ),
        Install::StartNfs => ("Service Control", elevated("sc.exe", "start NfsClnt")?),
        Install::Winget(program, id) => {
            // WinGet owns the interactive installer and its agreements. Run it as the current user.
            let status = Command::new(program)
                .args([
                    "install",
                    "--exact",
                    "--source",
                    "winget",
                    "--id",
                    id,
                    "--no-upgrade",
                ])
                .current_dir(std::env::temp_dir())
                .creation_flags(CREATE_NEW_CONSOLE)
                .status()
                .map_err(|e| format!("Could not launch WinGet: {e}"))?;
            ("WinGet", status.code().unwrap_or(-1) as u32)
        }
    };
    match code {
        0 => Ok(Completion::Applied),
        3010 => Ok(Completion::RestartRequired),
        _ => Err(format!(
            "{name} exited with code {code} (0x{code:08X}). Review the system installer and recheck."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn service_and_both_utilities_are_required_for_ready() {
        assert_eq!(
            nfs_status(true, Some(SERVICE_RUNNING)).status,
            Status::Ready
        );
        assert_eq!(
            nfs_status(false, Some(SERVICE_RUNNING)).install,
            Some(Install::EnableNfs)
        );
        assert_eq!(nfs_status(true, None).install, Some(Install::EnableNfs));
        assert_eq!(
            nfs_status(true, Some(SERVICE_STOPPED)).install,
            Some(Install::StartNfs)
        );
    }
    #[test]
    fn inspect_local_environment() {
        let rows = inspect();
        assert_eq!(rows.len(), 3);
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
