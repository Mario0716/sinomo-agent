//! Operator-selected, Sinomo-owned provider sources. External CLI homes and
//! environment overrides have independent owners.
use sinomo_runtime::{
    api::vault::{ApiKeyProvider, ItemRef, RenewalProtocol, SecretValue},
    local::SinomoDataDir,
};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

fn source_path(data: &SinomoDataDir, provider: &str, legacy: bool) -> Result<PathBuf, String> {
    if ApiKeyProvider::from_id(provider).is_none()
        && RenewalProtocol::from_provider(provider).is_none()
    {
        return Err("Unsupported provider file.".into());
    }
    Ok(if legacy {
        data.legacy_provider_credentials_file(provider)
    } else {
        data.provider_credentials_file(provider)
    })
}
fn read(path: &Path) -> Result<Zeroizing<Vec<u8>>, String> {
    if !fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file()) {
        return Err("Selected provider source is missing or is not a regular file.".into());
    }
    let mut bytes = Zeroizing::new(Vec::new());
    fs::File::open(path)
        .and_then(|f| f.take(1024 * 1024 + 1).read_to_end(&mut bytes))
        .map_err(|_| "Cannot read retained provider source.")?;
    if bytes.len() > 1024 * 1024 {
        return Err("Provider source exceeds the credential size limit.".into());
    }
    Ok(bytes)
}
fn decode(provider: &str, bytes: &[u8], path: &Path) -> Result<SecretValue, String> {
    let mut raw: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| "Invalid retained provider document.")?;
    if raw.get("key").is_some() {
        if raw["key"].as_str() != Some(&format!("lm.credentials.{provider}")) {
            return Err("Credential document belongs to another provider.".into());
        }
        raw = raw
            .get_mut("value")
            .map(serde_json::Value::take)
            .ok_or("Missing credential value.")?;
    }
    let text = match RenewalProtocol::from_provider(provider) {
        Some(RenewalProtocol::Codex) => {
            let tokens = crate::codex::decode_retained_tokens(raw, path)
                .map_err(|_| "Invalid Codex account.")?
                .ok_or("Codex sign-in required.")?;
            serde_json::to_string(&tokens).map_err(|_| "Invalid Codex account.")?
        }
        Some(RenewalProtocol::Claude) => {
            let tokens = crate::claude::parse_claude_tokens_value(&raw)
                .map_err(|_| "Invalid Claude account.")?
                .ok_or("Claude sign-in required.")?;
            serde_json::to_string(&tokens).map_err(|_| "Invalid Claude account.")?
        }
        Some(RenewalProtocol::GitHubCopilot) => {
            if !raw["github_token"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty())
            {
                return Err("Copilot sign-in required.".into());
            }
            raw.to_string()
        }
        Some(RenewalProtocol::GoogleCloud) => return Err("Module-owned source.".into()),
        None => {
            let key = raw.get_mut("api_key").map(serde_json::Value::take);
            match key {
                Some(serde_json::Value::String(key)) if !key.trim().is_empty() => key,
                _ => return Err("No retained API key in the selected file.".into()),
            }
        }
    };
    Ok(SecretValue::new(text))
}
pub fn read_selected(
    data: &SinomoDataDir,
    provider: &str,
    legacy: bool,
) -> Result<SecretValue, String> {
    let path = source_path(data, provider, legacy)?;
    decode(provider, &read(&path)?, &path)
}

/// Publish and verify the binding while the selected source is still intact.
/// A crash after the move resumes from the same staging name. A concurrently
/// replaced source is never unlinked in place.
pub fn bind_and_retire(
    data: &SinomoDataDir,
    provider: &str,
    legacy: bool,
    reference: &ItemRef,
    publish: impl FnOnce(Option<SecretValue>) -> Result<bool, String>,
) -> Result<bool, String> {
    let path = source_path(data, provider, legacy)?;
    let staged = path.with_file_name(format!(
        ".{}.vault-{}.retiring",
        path.file_name()
            .and_then(|v| v.to_str())
            .ok_or("Invalid credential path.")?,
        reference.item
    ));
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(data.vault_dir().join("provider-file-retirement.lock"))
        .map_err(|_| "Cannot open vault retirement lock.")?;
    fs2::FileExt::lock_exclusive(&lock).map_err(|_| "Cannot lock provider retirement.")?;
    let staged_exists = staged
        .try_exists()
        .map_err(|_| "Cannot inspect retained source.")?;
    if !staged_exists
        && !path
            .try_exists()
            .map_err(|_| "Cannot inspect original source.")?
    {
        return publish(None);
    }
    let original = read(if staged_exists { &staged } else { &path })?;
    let expected = decode(provider, &original, &path)?;
    if !publish(Some(expected))? {
        return Ok(false);
    }
    if !staged_exists {
        fs::rename(&path, &staged)
            .map_err(|_| "Binding published. Source retirement is pending.")?;
        sync_dir(&path)?;
    }
    if *read(&staged)? != *original {
        if !path
            .try_exists()
            .map_err(|_| "Cannot inspect replacement source.")?
        {
            // hard_link is create-only even when another writer races restoration.
            if fs::hard_link(&staged, &path).is_ok() {
                fs::remove_file(&staged).map_err(|_| "Changed source retained in staging.")?;
                sync_dir(&path)?;
            }
        }
        return Err(
            "Source changed during retirement. Review the retained file before retrying.".into(),
        );
    }
    fs::remove_file(&staged)
        .map_err(|_| "Binding verified. Removing the staged source is pending.")?;
    sync_dir(&path)?;
    if path
        .try_exists()
        .map_err(|_| "Cannot inspect replacement source.")?
    {
        return Err(
            "The approved source was retired. A replacement exists and requires separate review."
                .into(),
        );
    }
    Ok(true)
}
fn sync_dir(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    fs::File::open(path.parent().ok_or("Missing source directory.")?)
        .and_then(|p| p.sync_all())
        .map_err(|_| "Cannot make source retirement durable.")?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retire_selected_source_only_after_publication_and_preserve_replacement() {
        let root = tempfile::tempdir().unwrap();
        let data = SinomoDataDir::new(root.path());
        fs::create_dir_all(data.vault_dir()).unwrap();
        let path = source_path(&data, "openai", false).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let first = br#"{"api_key":"synthetic-before"}"#;
        let replacement = br#"{"api_key":"synthetic-after"}"#;
        fs::write(&path, first).unwrap();
        let reference = ItemRef {
            item: sinomo_runtime::core::Id::generate(),
            owner_key: [2; 32],
        };
        assert!(
            bind_and_retire(&data, "openai", false, &reference, |_| Err(
                "interrupted".into()
            ))
            .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), first);
        assert!(
            bind_and_retire(&data, "openai", false, &reference, |value| {
                assert_eq!(value.unwrap().expose_secret(), "synthetic-before");
                fs::write(&path, replacement).unwrap();
                Ok(true)
            })
            .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), replacement);
        assert!(
            bind_and_retire(&data, "openai", false, &reference, |value| {
                assert_eq!(value.unwrap().expose_secret(), "synthetic-after");
                Ok(true)
            })
            .unwrap()
        );
        assert!(!path.exists());
        assert!(
            bind_and_retire(&data, "openai", false, &reference, |v| {
                assert!(v.is_none());
                Ok(true)
            })
            .unwrap()
        );
    }
}
