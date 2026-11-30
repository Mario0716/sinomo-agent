//! OS-owned wrapping material and explicit headless unlock. Every key is
//! dedicated to a fresh vault slot and is independent of the vault passphrase.
use super::*;
use sinomo_runtime::api::vault::unlock::{Mechanism, UnlockPolicy};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;
pub fn info(data: &SinomoDataDir) -> Result<Option<UnlockPolicy>, String> {
    use sinomo_runtime::api::vault::unlock::INFO;
    let client = api::DaemonApiClient::connect_for_paths(&api::DaemonPaths::new(data))
        .map_err(|_| "Local daemon unavailable.")?;
    let call =
        ObjectRpcRequest::encode_body(INFO, "vault", &()).map_err(|_| "Invalid unlock request.")?;
    api::send_daemon_rpc(client.address(), &call, Duration::from_secs(5))
        .map_err(|_| "Vault unavailable.")?
        .decode_body()
        .map_err(|_| "Unlock information unavailable.".into())
}
pub fn configure(
    data: &SinomoDataDir,
    passphrase: SecretValue,
    file: Option<&Path>,
    unattended: bool,
) -> Result<OperatorReply, String> {
    let _entry = private_entry(data)?;
    manage(
        data,
        SecretValue::new(passphrase.expose_secret().to_owned()),
        OperatorCommand::VerifyLocal,
    )?;
    let prior = info(data)?;
    let id = Id::generate();
    let mut seed = Zeroizing::new([0u8; 32]);
    getrandom::fill(seed.as_mut()).map_err(|_| "Local entropy unavailable.")?;
    let encoded = SecretValue::new(URL_SAFE_NO_PAD.encode(seed.as_slice()));
    let (mechanism, locator) = if let Some(path) = file {
        (
            Mechanism::ExternalFile,
            create_external(data, path, encoded.expose_secret().as_bytes())?,
        )
    } else {
        native_store(&id, seed.as_slice())?
    };
    let policy = UnlockPolicy {
        id,
        mechanism,
        locator,
        unattended,
    };
    let check = read_key(data, &policy)?;
    if check.expose_secret() != encoded.expose_secret() {
        return Err("OS unlock verification failed.".into());
    }
    let reply = manage(
        data,
        passphrase,
        OperatorCommand::EnableUnlock {
            policy: policy.clone(),
            expected: prior.as_ref().map(|p| p.id.clone()),
            key: encoded,
        },
    )?;
    if let Some(prior) = prior {
        remove_native(&prior).map_err(
            |_| "New unlock method is active. The previous OS keyring entry still needs removal.",
        )?;
    }
    Ok(reply)
}
pub fn unlock(data: &SinomoDataDir) -> Result<OperatorReply, String> {
    let _entry = private_entry(data)?;
    let policy = info(data)?.ok_or("Configure an unlock method first.")?;
    let key = read_key(data, &policy)?;
    manage(data, key, OperatorCommand::UnlockExternal { id: policy.id })
}
pub fn disable(data: &SinomoDataDir, passphrase: SecretValue) -> Result<OperatorReply, String> {
    let prior = info(data)?.ok_or("No OS or headless unlock method is configured.")?;
    let result = manage(
        data,
        passphrase,
        OperatorCommand::DisableUnlock {
            id: prior.id.clone(),
        },
    )?;
    remove_native(&prior)
        .map_err(|_| "Unlock was disabled. The previous OS keyring entry still needs removal.")?;
    Ok(result)
}
pub fn read_key(data: &SinomoDataDir, policy: &UnlockPolicy) -> Result<SecretValue, String> {
    let bytes = Zeroizing::new(match policy.mechanism {
        Mechanism::ExternalFile => {
            let text = read_external(data, Path::new(&policy.locator))?;
            URL_SAFE_NO_PAD
                .decode(text.as_slice())
                .map_err(|_| "Invalid external unlock file.")?
        }
        _ => native_load(policy)?,
    });
    if bytes.len() != 32 {
        return Err("Invalid OS unlock key.".into());
    }
    Ok(SecretValue::new(URL_SAFE_NO_PAD.encode(bytes.as_slice())))
}

pub fn write_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(dir)
        .map_err(|_| "Cannot stage a private file in the selected directory.")?;
    temp.write_all(bytes)
        .and_then(|_| temp.as_file().sync_all())
        .map_err(|_| "Cannot persist the private file.")?;
    temp.persist_noclobber(path)
        .map_err(|_| "The destination exists or cannot be installed.")?;
    #[cfg(unix)]
    std::fs::File::open(dir)
        .and_then(|f| f.sync_all())
        .map_err(|_| "Cannot confirm private file installation.")?;
    Ok(())
}
pub(super) fn external_path(data: &SinomoDataDir, path: &Path) -> Result<PathBuf, String> {
    let data = data
        .root()
        .canonicalize()
        .map_err(|_| "Cannot resolve the vault directory.")?;
    let parent = path
        .parent()
        .ok_or("Select an absolute external key path.")?
        .canonicalize()
        .map_err(|_| "Cannot resolve the external key directory.")?;
    if !path.is_absolute() || parent.starts_with(&data) {
        return Err("Select an absolute path outside the Sinomo data directory.".into());
    }
    Ok(parent.join(path.file_name().ok_or("Invalid external filename.")?))
}
fn create_external(data: &SinomoDataDir, path: &Path, bytes: &[u8]) -> Result<String, String> {
    #[cfg(not(unix))]
    {
        let _ = (data, path, bytes);
        return Err("Select the device unlock method on this platform.".into());
    }
    #[cfg(unix)]
    {
        let path = external_path(data, path)?;
        write_new(&path, bytes)?;
        path.into_os_string()
            .into_string()
            .map_err(|_| "Invalid external file path.".into())
    }
}
fn read_external(data: &SinomoDataDir, path: &Path) -> Result<Zeroizing<Vec<u8>>, String> {
    #[cfg(not(unix))]
    {
        let _ = (data, path);
        Err("External-file unlock is unavailable.".into())
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let path = external_path(data, path)?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| "External unlock file unavailable.")?;
        let info = file
            .metadata()
            .map_err(|_| "Cannot verify external key permissions.")?;
        if !info.is_file() || info.uid() != unsafe { libc::geteuid() } || info.mode() & 0o077 != 0 {
            return Err("External key must be private to the service account.".into());
        }
        let mut bytes = Zeroizing::new(Vec::new());
        file.take(64)
            .read_to_end(&mut bytes)
            .map_err(|_| "Cannot read external unlock key.")?;
        Ok(bytes)
    }
}

const SERVICE: &str = "net.sinomo.credential-vault.v1";
#[cfg(target_os = "linux")]
fn secret_tool(command: &str, id: &Id, input: Option<&[u8]>) -> Result<Zeroizing<Vec<u8>>, String> {
    use std::process::{Command, Stdio};
    let mut cmd = Command::new("/usr/bin/secret-tool");
    cmd.arg(command);
    if command == "store" {
        cmd.arg("--label=Sinomo credential vault");
    }
    let mut child = cmd
        .args(["service", SERVICE, "vault-id", id.as_str()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "Install libsecret tools and unlock the desktop Secret Service.")?;
    if let Some(mut pipe) = child.stdin.take()
        && let Some(bytes) = input
    {
        pipe.write_all(bytes)
            .map_err(|_| "Desktop keyring refused the new key.")?;
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while child
        .try_wait()
        .map_err(|_| "Cannot read desktop keyring status.")?
        .is_none()
    {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Desktop keyring request expired.".into());
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    let output = child
        .wait_with_output()
        .map_err(|_| "Desktop keyring unavailable.")?;
    if !output.status.success() {
        return Err("Desktop keyring is locked or unavailable.".into());
    }
    Ok(Zeroizing::new(output.stdout))
}

fn native_store(id: &Id, seed: &[u8]) -> Result<(Mechanism, String), String> {
    #[cfg(target_os = "linux")]
    {
        let encoded = Zeroizing::new(URL_SAFE_NO_PAD.encode(seed));
        secret_tool("store", id, Some(encoded.as_bytes()))?;
        Ok((Mechanism::SecretService, String::new()))
    }
    #[cfg(target_os = "macos")]
    {
        security_framework::passwords::set_generic_password(SERVICE, id.as_str(), seed)
            .map_err(|_| "Keychain refused the vault key.")?;
        Ok((Mechanism::Keychain, String::new()))
    }
    #[cfg(windows)]
    {
        Ok((
            Mechanism::Dpapi,
            URL_SAFE_NO_PAD.encode(dpapi(true, id, seed)?),
        ))
    }
    #[cfg(target_os = "android")]
    {
        Ok((
            Mechanism::AndroidKeystore,
            URL_SAFE_NO_PAD.encode(mobile(0, id, seed)?),
        ))
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "linux",
        target_os = "android",
        windows
    )))]
    {
        let _ = (id, seed);
        Err("Device unlock is unavailable on this OS.".into())
    }
}
fn native_load(policy: &UnlockPolicy) -> Result<Vec<u8>, String> {
    match policy.mechanism {
        #[cfg(target_os = "linux")]
        Mechanism::SecretService => {
            let raw = secret_tool("lookup", &policy.id, None)?;
            let text = std::str::from_utf8(&raw).map_err(|_| "Invalid desktop keyring data.")?;
            URL_SAFE_NO_PAD
                .decode(text.trim_end())
                .map_err(|_| "Invalid desktop keyring data.".into())
        }
        #[cfg(target_os = "macos")]
        Mechanism::Keychain => {
            security_framework::passwords::get_generic_password(SERVICE, policy.id.as_str())
                .map_err(|_| "Keychain is locked or the vault key is missing.".into())
        }
        #[cfg(windows)]
        Mechanism::Dpapi => dpapi(
            false,
            &policy.id,
            &URL_SAFE_NO_PAD
                .decode(&policy.locator)
                .map_err(|_| "Invalid Windows key blob.")?,
        ),
        #[cfg(target_os = "android")]
        Mechanism::AndroidKeystore => mobile(
            1,
            &policy.id,
            &URL_SAFE_NO_PAD
                .decode(&policy.locator)
                .map_err(|_| "Invalid device key blob.")?,
        ),
        _ => Err("The selected vault key belongs to a different platform.".into()),
    }
}
fn remove_native(policy: &UnlockPolicy) -> Result<(), String> {
    match policy.mechanism {
        #[cfg(target_os = "linux")]
        Mechanism::SecretService => secret_tool("clear", &policy.id, None).map(drop),
        #[cfg(target_os = "macos")]
        Mechanism::Keychain => {
            security_framework::passwords::delete_generic_password(SERVICE, policy.id.as_str())
                .map_err(|_| {
                    "Unlock was disabled. The old Keychain entry could not be removed.".into()
                })
        }
        #[cfg(target_os = "android")]
        Mechanism::AndroidKeystore => mobile(2, &policy.id, &[]).map(drop),
        _ => Ok(()),
    }
}
#[cfg(windows)]
fn dpapi(seal: bool, id: &Id, data: &[u8]) -> Result<Vec<u8>, String> {
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN,
        },
    };
    use std::ptr::{null, null_mut};
    use zeroize::Zeroize;
    let blob = |v: &[u8]| CRYPT_INTEGER_BLOB {
        cbData: v.len() as u32,
        pbData: v.as_ptr().cast_mut(),
    };
    if data.len() > 16384 {
        return Err("Invalid DPAPI input.".into());
    }
    let input = blob(data);
    let entropy = blob(id.as_str().as_bytes());
    let mut out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    let ok = unsafe {
        if seal {
            CryptProtectData(
                &input,
                null(),
                &entropy,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                &entropy,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        }
    };
    if ok == 0 || out.pbData.is_null() {
        return Err("The Windows account cannot access this vault key.".into());
    }
    let bytes = unsafe { std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize) };
    let owned = bytes.to_vec();
    bytes.zeroize();
    unsafe {
        LocalFree(out.pbData.cast());
    }
    Ok(owned)
}
#[cfg(target_os = "android")]
type AndroidBridge = fn(i32, &str, &[u8]) -> Result<Vec<u8>, String>;
#[cfg(target_os = "android")]
static ANDROID: std::sync::OnceLock<AndroidBridge> = std::sync::OnceLock::new();
#[cfg(target_os = "android")]
pub fn install_android_bridge(bridge: AndroidBridge) {
    let _ = ANDROID.set(bridge);
}
#[cfg(target_os = "android")]
fn mobile(op: i32, id: &Id, data: &[u8]) -> Result<Vec<u8>, String> {
    ANDROID
        .get()
        .ok_or("Android Keystore bridge unavailable.")?(op, id.as_str(), data)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn separate_file_is_required_and_must_be_private() {
        let dir = tempfile::tempdir().unwrap();
        let data = SinomoDataDir::new(dir.path().join("data"));
        std::fs::create_dir(data.root()).unwrap();
        let seed = URL_SAFE_NO_PAD.encode([7u8; 32]);
        let path = dir.path().join("external.key");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert!(create_external(&data, &data.root().join("key"), seed.as_bytes()).is_err());
            let locator = create_external(&data, &path, seed.as_bytes()).unwrap();
            let policy = UnlockPolicy {
                id: Id::generate(),
                unattended: true,
                mechanism: Mechanism::ExternalFile,
                locator,
            };
            assert_eq!(read_key(&data, &policy).unwrap().expose_secret(), seed);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(read_key(&data, &policy).is_err());
            std::fs::remove_file(path).unwrap();
            assert!(read_key(&data, &policy).is_err());
        }
    }
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "run under an isolated Secret Service desktop session"]
    fn desktop_secret_service_round_trip() {
        let id = Id::generate();
        let seed = [13u8; 32];
        let (mechanism, locator) = native_store(&id, &seed).unwrap();
        let policy = UnlockPolicy {
            id,
            mechanism,
            locator,
            unattended: false,
        };
        assert_eq!(native_load(&policy).unwrap(), seed);
        remove_native(&policy).unwrap();
        assert!(native_load(&policy).is_err());
    }
}

#[cfg(all(test, target_os = "macos"))]
mod keychain_tests {
    use super::*;
    #[test]
    #[ignore = "requires a disposable unlocked macOS login Keychain"]
    fn keychain_unlock_and_removal() {
        let id = Id::generate();
        let seed = [31u8; 32];
        let (mechanism, locator) = native_store(&id, &seed).unwrap();
        let policy = UnlockPolicy {
            id,
            mechanism,
            locator,
            unattended: false,
        };
        let loaded = native_load(&policy);
        remove_native(&policy).unwrap();
        assert_eq!(loaded.unwrap(), seed);
        assert!(native_load(&policy).is_err());
    }
}
#[cfg(all(test, windows))]
mod dpapi_tests {
    use super::*;
    #[test]
    fn windows_account_key_is_bound_to_the_vault_slot() {
        let id = Id::generate();
        let seed = [17u8; 32];
        let (mechanism, locator) = native_store(&id, &seed).unwrap();
        let mut policy = UnlockPolicy {
            id,
            mechanism,
            locator,
            unattended: false,
        };
        assert_eq!(native_load(&policy).unwrap(), seed);
        policy.id = Id::generate();
        assert!(native_load(&policy).is_err());
    }
}
