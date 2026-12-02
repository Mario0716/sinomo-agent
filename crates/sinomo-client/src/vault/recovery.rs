//! File operations stay on the trusted foreground device. Only ciphertext may
//! be exported, and existing files are preserved on failed or repeated exports.
use super::*;
use age::secrecy::ExposeSecret;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use std::{io::Read, path::Path};
use zeroize::Zeroizing;
const MAX: usize = 8 * 1024 * 1024;
pub fn create_recovery_identity(data: &SinomoDataDir, path: &Path) -> Result<String, String> {
    let _lease = private_entry(data)?;
    let path = platform::external_path(data, path)?;
    let identity = age::x25519::Identity::generate();
    let encoded = identity.to_string();
    platform::write_new(&path, encoded.expose_secret().as_bytes())?;
    Ok(identity.to_public().to_string())
}
fn read_regular(path: &Path, limit: usize) -> Result<Zeroizing<Vec<u8>>, String> {
    let link = std::fs::symlink_metadata(path).map_err(|_| "Cannot inspect the selected file.")?;
    if !link.file_type().is_file() {
        return Err("Select a regular file.".into());
    }
    let mut bytes = Zeroizing::new(Vec::new());
    std::fs::File::open(path)
        .and_then(|f| f.take(limit as u64 + 1).read_to_end(&mut bytes))
        .map_err(|_| "Cannot read the selected file.")?;
    if bytes.len() > limit {
        return Err("Selected file exceeds the vault limit.".into());
    }
    Ok(bytes)
}
pub fn read_identity(data: &SinomoDataDir, path: &Path) -> Result<SecretValue, String> {
    let path = platform::external_path(data, path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(&path)
            .map_err(|_| "Recovery key is unavailable.")?
            .permissions()
            .mode()
            & 0o077
            != 0
        {
            return Err("The recovery identity must be private to its owner.".into());
        }
    }
    let raw = read_regular(&path, 4096)?;
    let identity = std::str::from_utf8(&raw)
        .map_err(|_| "Invalid recovery identity.")?
        .trim();
    identity
        .parse::<age::x25519::Identity>()
        .map_err(|_| "Invalid recovery identity.")?;
    Ok(SecretValue::new(identity.to_owned()))
}
pub fn backup(
    data: &SinomoDataDir,
    passphrase: SecretValue,
    path: &Path,
    recipient: String,
    refs: Vec<vault::ItemRef>,
) -> Result<OperatorReply, String> {
    let _lease = private_entry(data)?;
    let mut reply = manage(
        data,
        passphrase,
        OperatorCommand::Backup {
            references: refs,
            recipient,
        },
    )?;
    let archive = reply
        .archive
        .take()
        .ok_or("Vault returned no encrypted backup.")?;
    let bytes = STANDARD
        .decode(archive)
        .map_err(|_| "Invalid backup from the vault.")?;
    platform::write_new(path, &bytes)?;
    Ok(reply)
}
pub fn backup_local(
    data: &SinomoDataDir,
    passphrase: SecretValue,
    path: &Path,
    recipient: String,
    refs: Vec<vault::ItemRef>,
) -> Result<OperatorReply, String> {
    let _lease = private_entry(data)?;
    let archive = unlock_local_store(data, &passphrase)?
        .export_local_archive(refs, &recipient)
        .map_err(|e| e.to_string())?;
    platform::write_new(path, &archive)?;
    Ok(OperatorReply::default())
}

#[derive(Clone)]
pub enum RestoreDestination {
    Local,
    Cluster(Id),
}
impl From<Id> for RestoreDestination {
    fn from(node: Id) -> Self {
        Self::Cluster(node)
    }
}

pub fn restore(
    data: &SinomoDataDir,
    passphrase: SecretValue,
    path: &Path,
    key: SecretValue,
    node: Id,
) -> Result<OperatorReply, String> {
    restore_command(data, passphrase, path, |archive| OperatorCommand::Restore {
        archive,
        recovery: key,
        approve_node: node,
    })
}

pub fn preview_restore(
    data: &SinomoDataDir,
    passphrase: SecretValue,
    path: &Path,
    key: SecretValue,
    destination: impl Into<RestoreDestination>,
) -> Result<vault::RestorePreview, String> {
    reviewed_restore(data, passphrase, path, key, destination.into(), None)?
        .restore_preview
        .ok_or("The vault did not return a restore preview.".into())
}

pub fn confirm_restore(
    data: &SinomoDataDir,
    passphrase: SecretValue,
    path: &Path,
    key: SecretValue,
    destination: impl Into<RestoreDestination>,
    review: [u8; 32],
) -> Result<OperatorReply, String> {
    reviewed_restore(
        data,
        passphrase,
        path,
        key,
        destination.into(),
        Some(review),
    )
}

fn reviewed_restore(
    data: &SinomoDataDir,
    passphrase: SecretValue,
    path: &Path,
    key: SecretValue,
    destination: RestoreDestination,
    review: Option<[u8; 32]>,
) -> Result<OperatorReply, String> {
    match destination {
        RestoreDestination::Local => {
            let _lease = private_entry(data)?;
            let archive = read_regular(path, MAX)?;
            unlock_local_store(data, &passphrase)?
                .restore_local_archive(&archive, &key, review)
                .map_err(|e| e.to_string())
        }
        RestoreDestination::Cluster(approve_node) => {
            restore_command(data, passphrase, path, |archive| match review {
                Some(review) => OperatorCommand::ConfirmRestore {
                    archive,
                    recovery: key,
                    approve_node,
                    review,
                },
                None => OperatorCommand::PreviewRestore {
                    archive,
                    recovery: key,
                    approve_node,
                },
            })
        }
    }
}

fn restore_command(
    data: &SinomoDataDir,
    passphrase: SecretValue,
    path: &Path,
    command: impl FnOnce(String) -> OperatorCommand,
) -> Result<OperatorReply, String> {
    let _lease = private_entry(data)?;
    let archive = read_regular(path, MAX)?;
    manage(data, passphrase, command(STANDARD.encode(&archive)))
}
