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

pub(super) fn placement_client(
    data: &SinomoDataDir,
) -> Result<sinomo_client::ChatDaemonClient, CliError> {
    let daemon = sinomo_runtime::api::DaemonApiClient::connect_for_paths(
        &sinomo_runtime::api::DaemonPaths::new(data),
    )
    .map_err(|e| CliError::Parse {
        detail: e.to_string(),
    })?;
    Ok(sinomo_client::ChatDaemonClient::at_address(
        daemon.address(),
        NodeId::generate().to_string(),
    )
    .with_timeout(std::time::Duration::from_secs(60)))
}

pub(super) fn run_placed_agent(
    client: &sinomo_client::ChatDaemonClient,
    options: &AgentRunOptions,
    provider: &sinomo_runtime::api::app::chat::ProviderSessionRequest,
    node: NodeId,
    session: SessionId,
    resumed: bool,
) -> Result<(), CliError> {
    use sinomo_runtime::api::app::chat::{ChatEvent, ChatSessionCommand};
    let fail = |detail: String| CliError::Parse { detail };
    if options.compact_after
        || (options.provider_explicit
            && normalize_model_provider(&options.provider).as_deref() != Some(&provider.provider))
        || options
            .account
            .as_ref()
            .is_some_and(|a| a != &provider.account)
        || (options.model_explicit && options.model != provider.model)
        || (options.agent_explicit && provider.agent.as_ref() != Some(&options.agent))
    {
        return Err(fail("Hosted session settings must match its original agent, provider, account and model. Hosted sessions do not support --compact-after.".into()));
    }
    let open = client.open().map_err(|e| fail(e.to_string()))?;
    let id = session.to_string();
    eprintln!(
        "Session {session} on node {node} using {}/{}.",
        provider.provider, provider.account
    );
    let result = (|| {
        let request_id = NodeId::generate().to_string();
        let reply = client
            .command_with_id(
                // The hosted chat's request/reply turn also serves realtime
                // handoffs. Its correlation ID distinguishes concurrent turns.
                ChatSessionCommand::RealtimeHandoff {
                    request_id: request_id.clone(),
                    session_id: id.clone(),
                    input: options.prompt.clone(),
                },
                Some(request_id.clone()),
            )
            .map_err(|e| fail(format!("Check session {id} before sending again: {e}")))?;
        if !reply.accepted {
            return Err(fail(format!("Session {id} did not accept the turn.")));
        }
        let mut cursor = open.next_event_sequence.saturating_sub(1);
        loop {
            let page = client
                .events(cursor, 256, std::time::Duration::from_secs(3))
                .map_err(|e| fail(format!("Could not follow session {id}: {e}")))?;
            if !page.execution_available
                || page.generation != open.generation
                || page.first_available_sequence > cursor.saturating_add(1)
            {
                return Err(fail(format!(
                    "Event stream interrupted. Inspect session {id} before sending again."
                )));
            }
            cursor = page.next_sequence;
            for event in page.events {
                match event.event {
                    ChatEvent::Reattached { replay_gap: true } => {
                        return Err(fail(format!(
                            "The host restarted during this turn. Inspect session {id} before sending again."
                        )));
                    }
                    ChatEvent::Error { session_id, error }
                        if session_id.as_ref().is_none_or(|s| s == &id) =>
                    {
                        return Err(fail(error));
                    }
                    ChatEvent::RealtimeHandoffResult {
                        request_id: completed,
                        result,
                    } if completed == request_id => {
                        let output = result.map_err(fail)?;
                        if options.json {
                            println!(
                                "{}",
                                serde_json::json!({"session":session,"node":node,"provider":provider.provider,"account":provider.account,"account_id":provider.account_id,"model":provider.model,"agent":provider.agent,"resumed":resumed,"text":output})
                            );
                        } else {
                            println!("{output}");
                        }
                        return Ok(());
                    }
                    _ => {}
                }
            }
        }
    })();
    let _ = client.close();
    result
}

pub(super) fn run_provider_command(command: ProviderCliCommand) -> Result<(), CliError> {
    match command {
        ProviderCliCommand::Delegate {
            provider,
            account,
            task,
            tools,
        } => {
            let data = SinomoDataDir::from_env_or_home()?;
            let value = crate::delegated_tasks::run_cli(data, provider, &account, task, tools)
                .map_err(|detail| CliError::AuthProvider { detail })?;
            println!("{value}");
            Ok(())
        }
        ProviderCliCommand::McpBridge => {
            crate::delegated_tasks::mcp_stdio().map_err(|detail| CliError::Parse { detail })
        }
        ProviderCliCommand::Link {
            provider,
            account,
            account_id,
            allow_from,
        } => {
            let data = SinomoDataDir::from_env_or_home()?;
            let shared = sinomo_lm::node_accounts::link(
                &data,
                &provider,
                &account,
                account_id.as_ref(),
                &allow_from,
            )
            .map_err(|detail| CliError::AuthProvider { detail })?;
            println!(
                "Linked {provider}/{account} on this node. Shared account ID {}",
                shared.id
            );
            Ok(())
        }
        ProviderCliCommand::Unlink { provider, account } => {
            sinomo_lm::node_accounts::unlink(
                &SinomoDataDir::from_env_or_home()?,
                &provider,
                &account,
            )
            .map_err(|detail| CliError::AuthProvider { detail })?;
            println!("Unlinked {provider}/{account} on this node.");
            Ok(())
        }
        ProviderCliCommand::Locations { provider, account } => {
            let row = sinomo_lm::node_accounts::account(
                &SinomoDataDir::from_env_or_home()?,
                &provider,
                &account,
            )
            .map_err(|detail| CliError::AuthProvider { detail })?;
            if let Some(shared) = row.node_account {
                println!("{provider}/{account}  {}", shared.id);
                for (node, login) in shared.nodes {
                    println!(
                        "{node}  {}{}",
                        login.binding,
                        if sinomo_lm::TaskDelegate::for_provider(&provider).is_some()
                            && !login.identity_observed
                        {
                            " (identity unverified)"
                        } else {
                            ""
                        }
                    );
                }
            } else {
                println!("{provider}/{account} has no linked execution nodes.");
            }
            Ok(())
        }
        ProviderCliCommand::Auth(options) => match options.provider {
            ProviderName::GitHubCopilot => auth_github_copilot_account(&options.account),
            ProviderName::Codex => auth_codex_account(&options.account),
            ProviderName::Claude => auth_oauth_account(
                sinomo_runtime::api::vault::RenewalProtocol::Claude,
                &options.account,
                print_device_prompt,
            ),
            ProviderName::Delegate(native) => {
                let data = SinomoDataDir::from_env_or_home()?;
                sinomo_lm::native_cli::interactive_login(&data, native, &options.account)
                    .map_err(|detail| CliError::AuthProvider { detail })?;
                if ClusterPaths::new(&data).state.try_exists().map_err(|e| {
                    CliError::AuthProvider {
                        detail: e.to_string(),
                    }
                })? {
                    let (config, _) = sinomo_lm::vault::provider_configuration(&data)?;
                    let identity =
                        sinomo_lm::native_cli::reported_identity(&data, native, &options.account);
                    if let Some(shared) = sinomo_lm::node_accounts::suggested_account(
                        &config,
                        native,
                        &options.account,
                        identity.as_deref(),
                    )
                    .and_then(|a| a.node_account.as_ref())
                    {
                        println!(
                            "Sign-in complete. Confirm this profile in Settings or link it with --account-id {}.",
                            shared.id
                        );
                    } else {
                        let shared = sinomo_lm::node_accounts::link(
                            &data,
                            native.id(),
                            &options.account,
                            None,
                            &[],
                        )
                        .map_err(|detail| CliError::AuthProvider { detail })?;
                        println!("Shared account ID {}", shared.id);
                    }
                } else {
                    register_device_login_provider_account(&data, native.id(), &options.account)?;
                }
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
            ProviderName::OpenRouter => connect_api_key(
                "OpenRouter",
                "openrouter",
                &options.account,
                None,
                options.upstreams.as_deref(),
            ),
            ProviderName::Qwen => connect_api_key(
                "Qwen",
                "qwen",
                &options.account,
                options.base_url.as_deref(),
                None,
            ),
            ProviderName::Zai => auth_api_key_provider("Z.ai", "zai", &options.account),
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
            ProviderName::Delegate(native) => {
                let data = SinomoDataDir::from_env_or_home()?;
                let row = sinomo_lm::node_accounts::account(&data, native.id(), &options.account)
                    .map_err(|detail| CliError::AuthProvider { detail })?;
                sinomo_lm::node_accounts::inspect_local(&data, &row)
                    .map_err(|detail| CliError::AuthProvider { detail })?;
                println!("This device is linked for task delegation.");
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
            ProviderName::OpenRouter => {
                test_api_key_provider("OpenRouter", "openrouter", &options.account)
            }
            ProviderName::Qwen => test_api_key_provider("Qwen", "qwen", &options.account),
            ProviderName::Zai => test_api_key_provider("Z.ai", "zai", &options.account),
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
        return Err(err("Use a trusted cluster member for sign-in.".into()));
    }
    let (config, _) = load_model_config_for_node(&data)?;
    if config.accounts.iter().any(|a| a.api_key.is_some()) {
        return Err(err(
            "Complete the provider configuration cutover before sign-in.".into(),
        ));
    }
    let passphrase = vault::operator_passphrase(&data).map_err(|e| err(e.to_string()))?;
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
    let target = sinomo_runtime::api::vault::provider::ProviderAccountTarget::for_config(
        &config,
        protocol.provider(),
        account,
    );
    let scopes = sinomo_lm::vault::provider_connection_scopes(&target).map_err(err)?;
    let reference = connect_provider_target(&data, target, scopes, passphrase, value)?;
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
        let pass = vault::operator_passphrase(&data).map_err(|e| CliError::AuthProvider {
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

pub(crate) fn register_device_login_provider_account(
    data_dir: &SinomoDataDir,
    provider: &str,
    account: &str,
) -> Result<PathBuf, CliError> {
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
            node_account: None,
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
    connect_api_key(provider_name, provider_id, account, None, None)
}
fn connect_api_key(
    provider_name: &str,
    provider_id: &str,
    account: &str,
    base: Option<&str>,
    upstreams: Option<&str>,
) -> Result<(), CliError> {
    use sinomo_runtime::api::vault::ApiKeyProvider;
    let error = |detail: String| CliError::AuthProvider { detail };
    ApiKeyProvider::from_id(provider_id)
        .ok_or_else(|| error("This provider does not use an API key.".into()))?;
    let data = SinomoDataDir::from_env_or_home()?;
    if !sinomo_client::vault::private_entry_available(&data) {
        return Err(error("Use a trusted node for provider setup.".into()));
    }
    let (config, _) = load_model_config_for_node(&data)?;
    if config.accounts.iter().any(|a| a.api_key.is_some()) {
        return Err(error(
            "Existing inline account keys require migration before updating this configuration."
                .into(),
        ));
    }
    use sinomo_runtime::api::vault::provider::{ProviderAccountTarget, AccountExpectation};
    let mut target = ProviderAccountTarget::for_config(&config, provider_id, account);
    if matches!(target.expected, AccountExpectation::New) {
        target.base = base.map(|url| url.trim().to_owned());
        target.openrouter_upstreams = upstreams.unwrap_or_default().into();
    } else {
        if let Some(url) = base {
            let current = target
                .base
                .as_deref()
                .unwrap_or(sinomo_lm::vault::QWEN_SINGAPORE_BASE);
            if current.trim_end_matches('/') != url.trim().trim_end_matches('/') {
                return Err(error(
                    "Edit the existing account’s endpoint in Settings before reconnecting.".into(),
                ));
            }
        }
        if let Some(input) = upstreams {
            let selected = config
                .accounts
                .iter()
                .find(|a| a.provider == provider_id && a.account == target.account)
                .ok_or_else(|| error("Provider account changed.".into()))?;
            let mut current = selected
                .options
                .openrouter_only()
                .map_err(error)?
                .unwrap_or_default();
            let mut requested =
                sinomo_runtime::api::lm::openrouter_upstreams(input).map_err(error)?;
            current.sort();
            requested.sort();
            if requested != current {
                return Err(error("Edit the existing account’s allowed upstream providers in Settings before reconnecting.".into()));
            }
        }
    }
    let scopes = sinomo_lm::vault::provider_connection_scopes(&target).map_err(error)?;
    if matches!(provider_id, "openrouter" | "qwen" | "zai") {
        for (action, url) in &scopes {
            println!("{action} → {url}");
        }
    }
    let passphrase = vault::operator_passphrase(&data).map_err(|e| error(e.to_string()))?;
    let value =
        vault::prompt(&format!("{provider_name} API key: ")).map_err(|e| error(e.to_string()))?;
    if value.expose_secret().is_empty() {
        return Err(error("Empty API key.".into()));
    }
    let reference = connect_provider_target(&data, target, scopes, passphrase, value)?;
    println!(
        "{provider_name} account saved. Vault reference {}",
        reference.encode()
    );
    Ok(())
}

fn connect_provider_target(
    data: &SinomoDataDir,
    target: sinomo_runtime::api::vault::provider::ProviderAccountTarget,
    scopes: Vec<(String, String)>,
    passphrase: sinomo_runtime::api::vault::SecretValue,
    value: sinomo_runtime::api::vault::SecretValue,
) -> Result<sinomo_runtime::api::vault::ItemRef, CliError> {
    use sinomo_runtime::api::vault::{OperatorCommand, provider::ProviderCredential};
    let error = |detail: String| CliError::AuthProvider { detail };
    sinomo_client::vault::manage(
        data,
        passphrase,
        OperatorCommand::ConnectProvider {
            target,
            credential: ProviderCredential::New(value),
            scopes,
        },
    )
    .map_err(error)?
    .reference
    .ok_or_else(|| error("Vault returned no provider binding.".into()))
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
    if provider_id == "openrouter" {
        sinomo_lm::test_provider_account_credentials_in_data_dir(
            &data_dir,
            provider_id,
            Some(account_config),
        )?;
        println!("{provider_name} connection verified.");
        return Ok(());
    }
    if let Some(encoded) = &account_config.credential_ref {
        use sinomo_runtime::api::vault::{ApiKeyProvider, ItemRef, OperatorCommand};
        let error = |detail: String| CliError::AuthProvider { detail };
        let reference =
            ItemRef::parse(encoded).ok_or_else(|| error("Invalid vault reference.".into()))?;
        let provider = ApiKeyProvider::from_id(provider_id)
            .ok_or_else(|| error("Unsupported vault verification.".into()))?;
        let passphrase = vault::operator_passphrase(&data_dir).map_err(|e| error(e.to_string()))?;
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
