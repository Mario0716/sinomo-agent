use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};

use serde::{Deserialize, Serialize};
use sinomo_core::local::SinomoDataDir;
use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_DELETE_ON_CLOSE, FILE_READ_ATTRIBUTES,
    FILE_REMOTE_PROTOCOL_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FileRemoteProtocolInfo, GetFileInformationByHandleEx, GetLogicalDrives,
};
use windows_sys::Win32::Storage::InstallableFileSystems::WNNC_NET_MS_NFS;

use crate::{
    DfsNfsServerOptions, NFS_MOUNT_CONFIG_KEY, NfsMountConfig,
    native_mount::normalize_windows_drive, nfs_config_store,
};

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
struct Export {
    generation: String,
    drive: PathBuf,
    share: String,
    root: String,
    read_only: bool,
    supervisor_config: Option<NfsMountConfig>,
}

fn registration_path(data: &SinomoDataDir) -> PathBuf {
    data.module_runtime_dir()
        .join("dfs-nfs")
        .join("windows-drive.json")
}

/// The native mount helper requests anonymous AUTH_SYS. Windows uses -2 for
/// each unmapped ID unless the machine's Client for NFS setting overrides it.
pub(super) fn anonymous_create_owner() -> io::Result<(u32, u32)> {
    use windows_sys::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS,
    };
    use windows_sys::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_SUBKEY_WOW6464KEY, RegGetValueW,
    };
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    let key = wide(r"SOFTWARE\Microsoft\ClientForNFS\CurrentVersion\Default");
    let read = |name: &str| {
        let mut value = 0u32;
        let mut size = size_of::<u32>() as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                wide(name).as_ptr(),
                RRF_RT_REG_DWORD | RRF_SUBKEY_WOW6464KEY,
                std::ptr::null_mut(),
                (&raw mut value).cast(),
                &raw mut size,
            )
        };
        match status {
            ERROR_SUCCESS => Ok(value),
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok((-2i32) as u32),
            other => Err(io::Error::from_raw_os_error(other as i32)),
        }
    };
    Ok((read("AnonymousUid")?, read("AnonymousGid")?))
}

pub(super) fn register(
    options: &DfsNfsServerOptions,
    drive: &str,
    endpoint: SocketAddr,
    supervisor_config: Option<NfsMountConfig>,
) -> io::Result<File> {
    if endpoint != SocketAddr::from(([127, 0, 0, 1], 111)) {
        return Err(io::Error::other("native NFS requires 127.0.0.1:111"));
    }
    let drive = normalize_windows_drive(drive).map_err(io::Error::other)?;
    let drives = unsafe { GetLogicalDrives() };
    if drives == 0 {
        return Err(io::Error::last_os_error());
    }
    if drives & (1 << (drive.as_bytes()[0] - b'A')) != 0 {
        return Err(io::Error::other(format!("drive {drive} is already in use")));
    }
    let data = match &options.data_dir {
        Some(path) => SinomoDataDir::new(path),
        None => SinomoDataDir::from_env_or_home().map_err(io::Error::other)?,
    };
    let export = Export {
        generation: sinomo_core::Id::generate().to_string(),
        drive: PathBuf::from(format!(r"{drive}\")),
        share: options.export_name.clone(),
        root: crate::normalize_root_path(&options.root_path).map_err(io::Error::other)?,
        read_only: options.read_only,
        supervisor_config,
    };
    let path = registration_path(&data);
    fs::create_dir_all(path.parent().unwrap())?;
    // The bound server holds the sole writer. Windows deletes the registration
    // on last close, including process death. A borrower cannot replace it.
    let mut owner = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(path)?;
    owner.lock()?;
    serde_json::to_writer(&mut owner, &export)?;
    owner.flush()?;
    owner.unlock()?;
    Ok(owner)
}

/// A snapshot identifies an export. Each launch reacquires its live owner and
/// checks the mapped directory in the caller's Windows logon session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowsNfsMount {
    data: SinomoDataDir,
    export: Export,
}

impl WindowsNfsMount {
    fn open(data: &SinomoDataDir, pin: bool) -> io::Result<Option<(Self, File)>> {
        let path = registration_path(data);
        let mut reader = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if pin {
            reader.try_lock_shared().map_err(io::Error::from)?;
        }
        // Other borrowers have read access only. Denying write sharing must
        // conflict with the server, even when an old reader outlives its host.
        match OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .open(&path)
        {
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => (),
            Err(e) => return Err(e),
            Ok(_) => {
                return Err(io::Error::other(
                    "NFS drive registration has no live server",
                ));
            }
        }
        let mut bytes = Vec::new();
        (&mut reader).take(64 * 1024).read_to_end(&mut bytes)?;
        let export = serde_json::from_slice(&bytes)?;
        Ok(Some((
            Self {
                data: data.clone(),
                export,
            },
            reader,
        )))
    }

    pub fn discover(data: &SinomoDataDir) -> io::Result<Option<Self>> {
        Ok(Self::open(data, false)?.map(|(mount, _)| mount))
    }

    pub fn drive_root(&self) -> &Path {
        &self.export.drive
    }
    pub fn sifs_root(&self) -> &str {
        &self.export.root
    }
    pub fn read_only(&self) -> bool {
        self.export.read_only
    }

    fn share_relative<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        let mut components = path.components();
        let Component::Prefix(prefix) = components.next()? else {
            return None;
        };
        let (Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share)) = prefix.kind()
        else {
            return None;
        };
        if server != "127.0.0.1"
            || !share.eq_ignore_ascii_case(&self.export.share)
            || components.next() != Some(Component::RootDir)
        {
            return None;
        }
        Some(components.as_path())
    }

    pub fn host_path(&self, sifs: &str) -> io::Result<PathBuf> {
        let suffix = if sifs == self.sifs_root() {
            ""
        } else {
            sifs.strip_prefix(self.sifs_root().trim_end_matches('/'))
                .and_then(|s| s.strip_prefix('/'))
                .ok_or_else(|| io::Error::other("SIFS path is outside the NFS export"))?
        };
        let mut path = self.drive_root().to_owned();
        if !suffix.is_empty() {
            for name in suffix.split('/') {
                if !windows_name(name) {
                    return Err(io::Error::other(
                        "SIFS component cannot be represented on this Windows drive",
                    ));
                }
                path.push(name);
            }
        }
        Ok(path)
    }

    pub fn sifs_path(&self, host: &Path) -> io::Result<Option<String>> {
        let canonical = match fs::canonicalize(host) {
            Ok(path) => path,
            Err(e)
                if e.kind() == io::ErrorKind::NotFound
                    && !host.starts_with(self.drive_root())
                    && self.share_relative(host).is_none() =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let Some(relative) = self.share_relative(&canonical) else {
            if host.starts_with(self.drive_root()) {
                return Err(io::Error::other("NFS drive resolves to a different export"));
            }
            return Ok(None);
        };
        let mut logical = self.sifs_root().trim_end_matches('/').to_owned();
        for component in relative.components() {
            let Component::Normal(name) = component else {
                return Err(io::Error::other("invalid NFS path"));
            };
            let name = name
                .to_str()
                .filter(|s| windows_name(s))
                .ok_or_else(|| io::Error::other("invalid NFS path component"))?;
            logical.push('/');
            logical.push_str(name);
        }
        Ok(Some(if logical.is_empty() {
            "/".into()
        } else {
            logical
        }))
    }

    /// Pins the registration and the native directory. A command retains this
    /// guard until its Windows Job Object drains.
    pub fn pin_directory(&self, sifs: &str) -> io::Result<WindowsNfsDirectory> {
        let path = self.host_path(sifs)?;
        let directory = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&path)?;
        let Some((live, owner)) = Self::open(&self.data, true)? else {
            return Err(io::Error::other("NFS export is no longer running"));
        };
        if live != *self {
            return Err(io::Error::other("NFS export was replaced"));
        }
        if let Some(expected) = &self.export.supervisor_config {
            let config: NfsMountConfig = nfs_config_store()
                .map_err(io::Error::other)?
                .get_typed(&self.data, None, NFS_MOUNT_CONFIG_KEY)
                .map_err(io::Error::other)?;
            if !config.enabled || &config != expected {
                return Err(io::Error::other(
                    "operator changed the supervised NFS mount",
                ));
            }
        }
        let mut info = FILE_REMOTE_PROTOCOL_INFO::default();
        // Query the opened object, not its drive-letter spelling or a status cache.
        if unsafe {
            GetFileInformationByHandleEx(
                directory.as_raw_handle(),
                FileRemoteProtocolInfo,
                (&mut info as *mut FILE_REMOTE_PROTOCOL_INFO).cast(),
                size_of_val(&info) as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if info.Protocol != WNNC_NET_MS_NFS
            || !directory.metadata()?.is_dir()
            || self.sifs_path(&path)?.as_deref() != Some(sifs)
        {
            return Err(io::Error::other(
                "Windows directory does not match the live NFS export",
            ));
        }
        Ok(WindowsNfsDirectory {
            mount: self.clone(),
            source: sifs.to_owned(),
            path,
            _owner: owner,
            _directory: directory,
        })
    }
}

#[derive(Debug)]
pub struct WindowsNfsDirectory {
    mount: WindowsNfsMount,
    source: String,
    path: PathBuf,
    _owner: File,
    _directory: File,
}

impl WindowsNfsDirectory {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn subdirectory(&self, relative: &str) -> io::Result<PathBuf> {
        if relative.is_empty() {
            return Ok(self.path.clone());
        }
        let sifs = format!("{}/{relative}", self.source.trim_end_matches('/'));
        let path = self.mount.host_path(&sifs)?;
        if !path.is_dir() || self.mount.sifs_path(&path)?.as_deref() != Some(&sifs) {
            return Err(io::Error::other(
                "NFS working directory does not match the /work grant",
            ));
        }
        Ok(path)
    }
}

fn windows_name(name: &str) -> bool {
    if name.is_empty()
        || name.ends_with(['.', ' '])
        || name.contains(['\\', ':', '*', '?', '"', '<', '>', '|'])
        || name.chars().any(char::is_control)
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap()
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_paths_preserve_case_and_reject_windows_aliases() {
        let view = WindowsNfsMount {
            data: SinomoDataDir::new("unused"),
            export: Export {
                generation: "fixture".into(),
                drive: r"V:\".into(),
                share: "fixture".into(),
                root: "/projects/One".into(),
                read_only: true,
                supervisor_config: None,
            },
        };
        assert_eq!(
            view.host_path("/projects/One/Sub Dir").unwrap(),
            Path::new(r"V:\Sub Dir")
        );
        for bad in [
            "/projects/OneMore",
            "/projects/One/../Two",
            "/projects/One//tmp",
            "/projects/One/C:alternate",
            "/projects/One/a\\b",
            "/projects/One/a.",
            "/projects/One/aux.txt",
            "/projects/One/LPT²",
            "/projects/One/foo:stream",
        ] {
            assert!(view.host_path(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn borrowed_registration_cannot_attest_an_export_after_its_server_exits() {
        let root = sinomo_testdir::TestDir::new("nfs-owner");
        let data = SinomoDataDir::new(root.path());
        let opts = DfsNfsServerOptions {
            data_dir: Some(data.root()),
            ..Default::default()
        };
        let drives = unsafe { GetLogicalDrives() };
        let letter = (0..26).rev().find(|i| drives & (1 << i) == 0).unwrap();
        let drive = format!("{}:", (b'A' + letter) as char);
        let owner = register(&opts, &drive, "127.0.0.1:111".parse().unwrap(), None).unwrap();
        let (view, borrower) = WindowsNfsMount::open(&data, true).unwrap().unwrap();
        assert!(
            view.pin_directory("/").is_err(),
            "a receipt alone cannot supply a kernel drive"
        );
        drop(owner);
        assert!(!matches!(WindowsNfsMount::discover(&data), Ok(Some(_))));
        drop(borrower);
        assert!(WindowsNfsMount::discover(&data).unwrap().is_none());
    }
}
