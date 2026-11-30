use super::*;
#[cfg(test)]
pub(super) use sinomo_lm::cli::ProviderCommandOptions;
pub(super) use sinomo_lm::cli::{ProviderCliCommand, ProviderName};
#[cfg(test)]
pub(super) fn parse_provider_schema_for_test(
    args: &[String],
) -> Result<ProviderCliCommand, CliError> {
    sinomo_lm::cli::parse_provider_command(args).map_err(Into::into)
}

/// A missing named Antigravity profile must never select the default login.
pub(super) fn selected_model_account<'a>(
    config: &'a ModelConfig,
    provider: &str,
    name: &str,
) -> Result<Option<&'a ProviderAccountConfig>, CliError> {
    let account = provider_account_config(config, provider, Some(name));
    if normalize_model_provider(provider).as_deref() == Some(sinomo_lm::AGY_PROVIDER_ID)
        && account.is_none()
    {
        return Err(CliError::AuthProvider {
            detail: format!("Antigravity account {name:?} is not configured or enabled"),
        });
    }
    Ok(account)
}

pub(super) fn run_provider_command(command: ProviderCliCommand) -> Result<(), CliError> {
    match command {
        ProviderCliCommand::Auth(options) => match options.provider {
            ProviderName::GitHubCopilot => auth_github_copilot_account(&options.account),
            ProviderName::Codex => auth_codex_account(&options.account),
            ProviderName::Claude => auth_oauth_account(
                sinomo_runtime::api::vault::RenewalProtocol::Claude,
                &options.account,
                print_device_prompt,
            ),
            ProviderName::Agy => {
                let data = SinomoDataDir::from_env_or_home()?;
                sinomo_lm::authenticate_agy_account(&data, &options.account)?;
                register_device_login_provider_account(
                    sinomo_lm::AGY_PROVIDER_ID,
                    &options.account,
                )?;
                println!(
                    "Antigravity sign-in saved for account {:?} on this node.",
                    options.account
                );
                Ok(())
            }
            ProviderName::Anthropic => auth_api_key_provider(
                "Anthropic",
                AnthropicProvider::PROVIDER_ID,
                &options.account,
            ),
            ProviderName::OpenAi => {
                auth_api_key_provider("OpenAI", OpenAiProvider::PROVIDER_ID, &options.account)
            }
            ProviderName::DeepSeek => {
                auth_api_key_provider("DeepSeek", DeepSeekProvider::PROVIDER_ID, &options.account)
            }
            ProviderName::Gemini => {
                auth_api_key_provider("Gemini", GeminiProvider::PROVIDER_ID, &options.account)
            }
            ProviderName::Grok => {
                auth_api_key_provider("Grok", sinomo_lm::GROK_PROVIDER_ID, &options.account)
            }
            ProviderName::Kimi => {
                auth_api_key_provider("Kimi", sinomo_lm::KIMI_PROVIDER_ID, &options.account)
            }
            ProviderName::Nvidia => {
                auth_api_key_provider("NVIDIA", NvidiaProvider::PROVIDER_ID, &options.account)
            }
        },
        ProviderCliCommand::Test(options) => match options.provider {
            ProviderName::GitHubCopilot => test_oauth_account(
                sinomo_runtime::api::vault::RenewalProtocol::GitHubCopilot,
                &options.account,
            ),
            ProviderName::Codex => test_oauth_account(
                sinomo_runtime::api::vault::RenewalProtocol::Codex,
                &options.account,
            ),
            ProviderName::Claude => test_oauth_account(
                sinomo_runtime::api::vault::RenewalProtocol::Claude,
                &options.account,
            ),
            ProviderName::Agy => {
                let data = SinomoDataDir::from_env_or_home()?;
                let (config, _) = load_model_config_for_node(&data)?;
                let account = provider_account_config(
                    &config,
                    sinomo_lm::AGY_PROVIDER_ID,
                    Some(&options.account),
                )
                .ok_or_else(|| CliError::AuthProvider {
                    detail: format!(
                        "Antigravity account {:?} is not configured or enabled",
                        options.account
                    ),
                })?;
                sinomo_lm::test_provider_account_credentials_in_data_dir(
                    &data,
                    sinomo_lm::AGY_PROVIDER_ID,
                    Some(account),
                )?;
                println!("Isolated Antigravity turn succeeded.");
                Ok(())
            }
            ProviderName::Anthropic => test_api_key_provider(
                "Anthropic",
                AnthropicProvider::PROVIDER_ID,
                &options.account,
            ),
            ProviderName::OpenAi => {
                test_api_key_provider("OpenAI", OpenAiProvider::PROVIDER_ID, &options.account)
            }
            ProviderName::DeepSeek => {
                test_api_key_provider("DeepSeek", DeepSeekProvider::PROVIDER_ID, &options.account)
            }
            ProviderName::Gemini => {
                test_api_key_provider("Gemini", GeminiProvider::PROVIDER_ID, &options.account)
            }
            ProviderName::Grok => {
                test_api_key_provider("Grok", sinomo_lm::GROK_PROVIDER_ID, &options.account)
            }
            ProviderName::Kimi => {
                test_api_key_provider("Kimi", sinomo_lm::KIMI_PROVIDER_ID, &options.account)
            }
            ProviderName::Nvidia => {
                test_api_key_provider("NVIDIA", NvidiaProvider::PROVIDER_ID, &options.account)
            }
        },
    }
}

/// The user-facing prompt for an OAuth device-login flow.
pub struct DeviceLoginPrompt {
    pub verification_uri: String,
    pub user_code: String,
}

/// Whether `provider` authenticates via the OAuth device-login flow rather than an API key.
pub fn provider_uses_device_login(provider: &str) -> bool {
    matches!(provider, "codex" | "github-copilot")
}

/// Whether a device-login provider has stored credentials (cheap local check; no network).
pub fn provider_signed_in(provider: &str) -> bool {
    let path = match provider {
        "codex" => codex_provider().ok().map(|(_, path)| path),
        "claude" => claude_provider().ok().map(|(_, path)| path),
        "github-copilot" => github_copilot_provider().ok().map(|(_, path)| path),
        _ => None,
    };
    match provider {
        "claude" => claude_provider()
            .ok()
            .map(|(provider, _)| provider.has_oauth_tokens())
            .unwrap_or(false),
        _ => path.is_some_and(|path| {
            std::fs::metadata(&path)
                .map(|meta| meta.len() > 0)
                .unwrap_or(false)
        }),
    }
}

/// Run a provider's OAuth device-login flow: start it (calling `on_prompt` with the URL + user
/// code the user must enter), then poll until authorized or expired, saving credentials on
/// success. Blocks while polling — run it off the UI thread.
pub fn run_device_login(
    provider: &str,
    on_prompt: impl FnOnce(DeviceLoginPrompt),
) -> Result<(), CliError> {
    let protocol = sinomo_runtime::api::vault::RenewalProtocol::from_provider(provider)
        .ok_or_else(|| CliError::AuthProvider {
            detail: "Unsupported provider sign-in.".into(),
        })?;
    auth_oauth_account(protocol, DEFAULT_PROVIDER_ACCOUNT, on_prompt)
}

fn auth_oauth_account(
    protocol: sinomo_runtime::api::vault::RenewalProtocol,
    account: &str,
    on_prompt: impl FnOnce(DeviceLoginPrompt),
) -> Result<(), CliError> {
    use sinomo_runtime::api::vault::{RenewalProtocol, OperatorCommand, SecretValue};
    let err = |detail: String| CliError::AuthProvider { detail };
    let data = SinomoDataDir::from_env_or_home()?;
    if !sinomo_client::vault::private_entry_available(&data) {
        return Err(err("Use an enrolled private node for sign-in.".into()));
    }
    let (mut config, _) = load_model_config_for_node(&data)?;
    if config.accounts.iter().any(|a| a.api_key.is_some()) {
        return Err(err(
            "Complete the provider configuration cutover before sign-in.".into(),
        ));
    }
    let passphrase = vault::prompt("Vault passphrase: ").map_err(|e| err(e.to_string()))?;
    sinomo_client::vault::manage(
        &data,
        SecretValue::new(passphrase.expose_secret().into()),
        OperatorCommand::Identity,
    )
    .map_err(err)?;
    let value = if protocol == RenewalProtocol::Claude {
        let provider = sinomo_lm::ClaudeProvider::new(sinomo_lm::ClaudeConfig {
            credentials_path: None,
            ..Default::default()
        });
        let login = provider.begin_pkce_login()?;
        println!(
            "Open {} and return the authorization code with its state suffix.",
            login.authorization_url
        );
        let code = vault::prompt("Authorization code: ").map_err(|e| err(e.to_string()))?;
        let tokens = provider
            .exchange_pkce_login(&login, code.expose_secret())
            .map_err(|_| err("Provider authorization failed.".into()))?;
        SecretValue::new(
            serde_json::to_string(&tokens)
                .map_err(|_| err("Invalid provider authorization.".into()))?,
        )
    } else {
        sinomo_lm::vault::acquire_device_credential(protocol, |verification_uri, user_code| {
            on_prompt(DeviceLoginPrompt {
                verification_uri,
                user_code,
            })
        })
        .map_err(err)?
    };
    let existing = provider_account_config(&config, protocol.provider(), Some(account));
    let model = sinomo_lm::effective_model_name(
        protocol.provider(),
        existing
            .and_then(|a| a.default_model.as_deref())
            .unwrap_or(sinomo_lm::PROVIDER_DEFAULT_MODEL),
    );
    let base = existing
        .and_then(|a| a.api_base_url.clone())
        .map(Ok)
        .unwrap_or_else(|| sinomo_lm::vault::oauth_base(protocol))
        .map_err(|_| err("Unsupported OAuth provider.".into()))?;
    let reference = sinomo_client::vault::store_oauth_account(
        &data,
        passphrase,
        existing.and_then(|a| a.credential_ref.as_deref()),
        format!("{} {account}", protocol.provider()),
        protocol,
        sinomo_lm::vault::oauth_grants(protocol, &base, &model),
        value,
    )
    .map_err(err)?;
    sinomo_lm::bind_vault_provider_account(
        &mut config,
        protocol.provider(),
        Some(account),
        &reference,
    )?;
    write_model_config_for_node(&data, &config)?;
    println!("Account connected. Vault reference {}", reference.encode());
    Ok(())
}
fn test_oauth_account(
    protocol: sinomo_runtime::api::vault::RenewalProtocol,
    account: &str,
) -> Result<(), CliError> {
    use sinomo_runtime::api::vault::{ItemRef, OAuthOperation, OperatorCommand};
    let data = SinomoDataDir::from_env_or_home()?;
    let (config, _) = load_model_config_for_node(&data)?;
    let Some(a) = provider_account_config(&config, protocol.provider(), Some(account)) else {
        return Err(CliError::AuthProvider {
            detail: "Provider account is not configured.".into(),
        });
    };
    if let Some(reference) = a.credential_ref.as_deref() {
        let reference = ItemRef::parse(reference).ok_or_else(|| CliError::AuthProvider {
            detail: "Invalid vault reference.".into(),
        })?;
        let pass = vault::prompt("Vault passphrase: ").map_err(|e| CliError::AuthProvider {
            detail: e.to_string(),
        })?;
        let action = sinomo_lm::vault::oauth_action(
            a,
            protocol,
            OAuthOperation::Models,
            sinomo_lm::PROVIDER_DEFAULT_MODEL,
            serde_json::Value::Null,
        )?;
        sinomo_client::vault::manage(
            &data,
            pass,
            OperatorCommand::InspectProvider { reference, action },
        )
        .map_err(|detail| CliError::AuthProvider { detail })?;
    } else {
        sinomo_lm::test_provider_account_credentials(protocol.provider(), Some(a))?;
    }
    println!("{} account {} authenticated.", protocol.provider(), account);
    Ok(())
}

fn print_device_prompt(prompt: DeviceLoginPrompt) {
    println!("Open this URL in your browser:");
    println!("{}", prompt.verification_uri);
    println!();
    println!("Enter this code:");
    println!("{}", prompt.user_code);
    println!();
    println!("Waiting for authorization...");
}

pub fn auth_github_copilot() -> Result<(), CliError> {
    auth_github_copilot_account(DEFAULT_PROVIDER_ACCOUNT)
}

fn auth_github_copilot_account(account: &str) -> Result<(), CliError> {
    auth_oauth_account(
        sinomo_runtime::api::vault::RenewalProtocol::GitHubCopilot,
        account,
        print_device_prompt,
    )
}

pub fn test_github_copilot() -> Result<(), CliError> {
    test_oauth_account(
        sinomo_runtime::api::vault::RenewalProtocol::GitHubCopilot,
        DEFAULT_PROVIDER_ACCOUNT,
    )
}

pub fn auth_anthropic() -> Result<(), CliError> {
    auth_api_key_provider(
        "Anthropic",
        AnthropicProvider::PROVIDER_ID,
        DEFAULT_PROVIDER_ACCOUNT,
    )
}

pub fn test_anthropic() -> Result<(), CliError> {
    test_api_key_provider(
        "Anthropic",
        AnthropicProvider::PROVIDER_ID,
        DEFAULT_PROVIDER_ACCOUNT,
    )
}

pub fn auth_openai() -> Result<(), CliError> {
    auth_api_key_provider(
        "OpenAI",
        OpenAiProvider::PROVIDER_ID,
        DEFAULT_PROVIDER_ACCOUNT,
    )
}

pub fn test_openai() -> Result<(), CliError> {
    test_api_key_provider(
        "OpenAI",
        OpenAiProvider::PROVIDER_ID,
        DEFAULT_PROVIDER_ACCOUNT,
    )
}

pub fn auth_codex() -> Result<(), CliError> {
    auth_codex_account(DEFAULT_PROVIDER_ACCOUNT)
}

fn auth_codex_account(account: &str) -> Result<(), CliError> {
    auth_oauth_account(
        sinomo_runtime::api::vault::RenewalProtocol::Codex,
        account,
        print_device_prompt,
    )
}

fn register_device_login_provider_account(
    provider: &str,
    account: &str,
) -> Result<PathBuf, CliError> {
    let data_dir = SinomoDataDir::from_env_or_home()?;
    let account = normalize_provider_account_name(Some(account));
    let (mut config, config_path) = load_model_config_for_node(&data_dir)?;
    if config.accounts.iter().any(|candidate| {
        candidate.provider == provider
            && normalize_provider_account_name(Some(&candidate.account)) == account
    }) {
        return Ok(config_path);
    }
    upsert_provider_account_config(
        &mut config,
        ProviderAccountConfig {
            provider: provider.to_string(),
            account: account.clone(),
            default_model: None,
            api_base_url: None,
            credential_ref: None,
            api_key: None,
            enabled: true,
            options: LanguageModelProviderOptions::default(),
            model_options: Vec::new(),
        },
    )
    .map_err(CliError::LanguageModel)?;
    write_model_config_for_node(&data_dir, &config)
}

pub fn auth_claude() -> Result<(), CliError> {
    auth_oauth_account(
        sinomo_runtime::api::vault::RenewalProtocol::Claude,
        DEFAULT_PROVIDER_ACCOUNT,
        print_device_prompt,
    )
}

pub fn test_codex() -> Result<(), CliError> {
    test_oauth_account(
        sinomo_runtime::api::vault::RenewalProtocol::Codex,
        DEFAULT_PROVIDER_ACCOUNT,
    )
}

pub fn test_claude() -> Result<(), CliError> {
    test_oauth_account(
        sinomo_runtime::api::vault::RenewalProtocol::Claude,
        DEFAULT_PROVIDER_ACCOUNT,
    )
}

pub fn auth_gemini() -> Result<(), CliError> {
    auth_api_key_provider(
        "Gemini",
        GeminiProvider::PROVIDER_ID,
        DEFAULT_PROVIDER_ACCOUNT,
    )
}

pub fn test_gemini() -> Result<(), CliError> {
    test_api_key_provider(
        "Gemini",
        GeminiProvider::PROVIDER_ID,
        DEFAULT_PROVIDER_ACCOUNT,
    )
}

pub fn auth_nvidia() -> Result<(), CliError> {
    auth_api_key_provider(
        "NVIDIA",
        NvidiaProvider::PROVIDER_ID,
        DEFAULT_PROVIDER_ACCOUNT,
    )
}

pub fn test_nvidia() -> Result<(), CliError> {
    test_api_key_provider(
        "NVIDIA",
        NvidiaProvider::PROVIDER_ID,
        DEFAULT_PROVIDER_ACCOUNT,
    )
}

fn auth_api_key_provider(
    provider_name: &str,
    provider_id: &str,
    account: &str,
) -> Result<(), CliError> {
    use sinomo_runtime::api::vault::{
        ApiKeyProvider, Item, ItemEdit, ItemRef, OperatorCommand, SecretValue,
    };
    let error = |detail: String| CliError::AuthProvider { detail };
    let provider = ApiKeyProvider::from_id(provider_id)
        .ok_or_else(|| error("This provider does not use an API key.".into()))?;
    let data = SinomoDataDir::from_env_or_home()?;
    if !sinomo_client::vault::private_entry_available(&data) {
        return Err(error("Use a trusted node for provider setup.".into()));
    }
    let (mut config, _) = load_model_config_for_node(&data)?;
    if config.accounts.iter().any(|a| a.api_key.is_some()) {
        return Err(error(
            "Existing inline account keys require migration before updating this configuration."
                .into(),
        ));
    }
    let existing = provider_account_config(&config, provider_id, Some(account)).cloned();
    let record = existing.unwrap_or_else(|| ProviderAccountConfig {
        provider: provider_id.into(),
        account: normalize_provider_account_name(Some(account)),
        default_model: None,
        api_base_url: None,
        credential_ref: None,
        api_key: None,
        enabled: true,
        options: Default::default(),
        model_options: vec![],
    });
    let passphrase = vault::prompt("Vault passphrase: ").map_err(|e| error(e.to_string()))?;
    let value =
        vault::prompt(&format!("{provider_name} API key: ")).map_err(|e| error(e.to_string()))?;
    if value.expose_secret().is_empty() {
        return Err(error("Empty API key.".into()));
    }
    let command = if let Some(encoded) = &record.credential_ref {
        let reference = ItemRef::parse(encoded)
            .ok_or_else(|| error("Invalid existing vault reference.".into()))?;
        OperatorCommand::Edit {
            reference,
            change: ItemEdit::Rotate(value),
        }
    } else {
        let identity = sinomo_client::vault::manage(
            &data,
            SecretValue::new(passphrase.expose_secret().into()),
            OperatorCommand::Identity,
        )
        .map_err(error)?;
        let node = identity
            .node
            .ok_or_else(|| error("This node is not enrolled.".into()))?;
        let recipient = identity
            .recipient
            .ok_or_else(|| error("This node is not enrolled.".into()))?;
        let base = record
            .api_base_url
            .clone()
            .unwrap_or_else(|| sinomo_lm::vault::api_key_provider_base(provider));
        let model = sinomo_lm::effective_model_name(
            provider_id,
            record
                .default_model
                .as_deref()
                .unwrap_or(sinomo_lm::PROVIDER_DEFAULT_MODEL),
        );
        let grants =
            sinomo_lm::vault::account_grants(provider, &base, &model, &node, &recipient.member_key);
        OperatorCommand::Create {
            item: Item {
                record: None,
                module_owner: None,
                renewal: None,
                label: format!("{provider_name} {}", record.account),
                value,
                grants,
            },
            recipients: [(node, recipient)].into(),
        }
    };
    let reply = sinomo_client::vault::manage(&data, passphrase, command).map_err(error)?;
    let reference = reply
        .reference
        .ok_or_else(|| error("Vault returned no item reference.".into()))?;
    sinomo_lm::bind_vault_provider_account(&mut config, provider_id, Some(account), &reference)?;
    write_model_config_for_node(&data, &config)?;
    println!(
        "{provider_name} account saved. Vault reference {}",
        reference.encode()
    );
    Ok(())
}

fn test_api_key_provider(
    provider_name: &str,
    provider_id: &str,
    account: &str,
) -> Result<(), CliError> {
    let data_dir = SinomoDataDir::from_env_or_home()?;
    let (config, config_path) = load_model_config_for_node(&data_dir)?;
    let account_config =
        provider_account_config(&config, provider_id, Some(account)).ok_or_else(|| {
            CliError::AuthProvider {
                detail: format!(
                    "{provider_name} account `{account}` is not configured in lm.providers"
                ),
            }
        })?;
    if let Some(encoded) = &account_config.credential_ref {
        use sinomo_runtime::api::vault::{ApiKeyProvider, ItemRef, OperatorCommand};
        let error = |detail: String| CliError::AuthProvider { detail };
        let reference =
            ItemRef::parse(encoded).ok_or_else(|| error("Invalid vault reference.".into()))?;
        let provider = ApiKeyProvider::from_id(provider_id)
            .ok_or_else(|| error("Unsupported vault verification.".into()))?;
        let passphrase = vault::prompt("Vault passphrase: ").map_err(|e| error(e.to_string()))?;
        let base = account_config
            .api_base_url
            .clone()
            .unwrap_or_else(|| sinomo_lm::vault::api_key_provider_base(provider));
        let model = sinomo_lm::effective_model_name(
            provider_id,
            account_config
                .default_model
                .as_deref()
                .unwrap_or(sinomo_lm::PROVIDER_DEFAULT_MODEL),
        );
        let endpoint = sinomo_lm::vault::completion_endpoint(provider, &base, &model);
        sinomo_client::vault::manage(
            &data_dir,
            passphrase,
            OperatorCommand::ProbeProvider {
                reference,
                provider,
                endpoint,
                model,
            },
        )
        .map_err(error)?;
        println!("{provider_name} provider connection: ok");
        return Ok(());
    }
    let source_label = if model_config_uses_cluster(&data_dir) {
        LM_PROVIDER_CONFIG_KV_KEY
    } else {
        LM_PROVIDER_CONFIG_KEY
    };
    println!(
        "Testing {provider_name} account `{account}` from {} ({source_label})",
        config_path.display(),
    );
    test_provider_account_credentials(provider_id, Some(account_config))?;
    println!("{provider_name} API key: ok");
    println!("{provider_name} provider connection: ok");
    Ok(())
}
