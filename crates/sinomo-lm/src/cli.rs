//! Model, provider, usage, and realtime command registration.
pub mod models;
pub mod voice;
use crate::{normalize_provider_account_name, subscription_usage_provider_ids};
use sinomo_runtime::cli_registry::{
    CliAutocompleteChoice, CliCommandMatches, CliCommandParseOutcome, CliCommandPolicy,
    CliCommandRegistry, CliCommandSpec, CliOptionSpec, CliParseError, CliPositionalSpec,
    CliValueSpec, DeclarativeCommandHandler,
};
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderName {
    GitHubCopilot,
    Codex,
    Claude,
    Anthropic,
    OpenAi,
    DeepSeek,
    Gemini,
    Delegate(crate::TaskDelegate),
    Nvidia,
    Grok,
    Kimi,
    OpenRouter,
    Qwen,
    Zai,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderCliCommand {
    McpBridge,
    Delegate {
        provider: crate::TaskDelegate,
        account: String,
        task: String,
        tools: Vec<String>,
    },
    Auth(ProviderCommandOptions),
    Test(ProviderCommandOptions),
    Link {
        provider: String,
        account: String,
        account_id: Option<sinomo_runtime::core::Id>,
        allow_from: Vec<sinomo_runtime::core::Id>,
    },
    Unlink {
        provider: String,
        account: String,
    },
    Locations {
        provider: String,
        account: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderCommandOptions {
    pub base_url: Option<String>,
    pub upstreams: Option<String>,
    pub provider: ProviderName,
    pub account: String,
}

fn provider_value() -> CliValueSpec {
    CliValueSpec::new("provider", "provider id")
        .with_choices([
            CliAutocompleteChoice::new("github-copilot", "GitHub Copilot provider"),
            CliAutocompleteChoice::new("github-copilot-cli", "Alias for github-copilot"),
            CliAutocompleteChoice::new("codex", "Codex subscription provider"),
            CliAutocompleteChoice::new("codex-cli", "Alias for codex"),
            CliAutocompleteChoice::new("claude", "Claude subscription provider"),
            CliAutocompleteChoice::new("claude-code", "Alias for claude"),
            CliAutocompleteChoice::new("anthropic", "Anthropic API provider"),
            CliAutocompleteChoice::new("openai", "OpenAI API provider"),
            CliAutocompleteChoice::new("deepseek", "DeepSeek API provider"),
            CliAutocompleteChoice::new("codex-agent", "Codex task delegation"),
            CliAutocompleteChoice::new("claude-code-agent", "Claude Code task delegation"),
            CliAutocompleteChoice::new("agy", "Isolated Antigravity CLI"),
            CliAutocompleteChoice::new("antigravity", "Isolated Antigravity CLI"),
            CliAutocompleteChoice::new("gemini", "Gemini API provider"),
            CliAutocompleteChoice::new("nvidia", "NVIDIA API provider"),
            CliAutocompleteChoice::new("grok", "Grok API provider"),
            CliAutocompleteChoice::new("xai", "Grok API provider alias"),
            CliAutocompleteChoice::new("openrouter", "OpenRouter model gateway"),
            CliAutocompleteChoice::new("qwen", "Qwen on Alibaba Cloud Model Studio"),
            CliAutocompleteChoice::new("zai", "Z.ai standard API"),
            CliAutocompleteChoice::new("kimi", "Kimi API provider"),
            CliAutocompleteChoice::new("moonshot", "Kimi API provider alias"),
        ])
        .restricted()
}

fn providers_cli_spec() -> CliCommandSpec {
    let action = |name: &'static str, about: &'static str| {
        let mut options = vec![CliOptionSpec::value(
            "--account",
            "provider account",
            CliValueSpec::new("account", "provider account"),
        )];
        if name == "auth" {
            options.extend([
                CliOptionSpec::value(
                    "--base-url",
                    "regional Qwen Model Studio endpoint",
                    CliValueSpec::new("url", "HTTPS workspace base URL"),
                ),
                CliOptionSpec::value(
                    "--upstreams",
                    "allowed OpenRouter providers",
                    CliValueSpec::new("slugs", "comma-separated routing slugs"),
                ),
            ]);
        }
        CliCommandSpec::new(name, about)
            .with_options(options)
            .with_positionals([CliPositionalSpec::required(provider_value())])
    };
    CliCommandSpec::new("providers", "manage model provider credentials")
        .help_on_empty()
        .with_children([
            CliCommandSpec::new("delegate", "run one task on a linked CLI account")
                .with_positionals([CliPositionalSpec::required(
                    CliValueSpec::new("provider", "task provider")
                        .with_choices(
                            ["claude-code-agent", "codex-agent", "agy"]
                                .into_iter()
                                .map(|s| CliAutocompleteChoice::new(s, "task delegate"))
                                .collect::<Vec<_>>(),
                        )
                        .restricted(),
                )])
                .with_options([
                    CliOptionSpec::value(
                        "--task",
                        "instructions for the delegate",
                        CliValueSpec::new("text", "task"),
                    ),
                    CliOptionSpec::value(
                        "--tools",
                        "comma-separated Sinomo workspace tools to grant",
                        CliValueSpec::new("tools", "tool names"),
                    ),
                    CliOptionSpec::value(
                        "--account",
                        "shared account name",
                        CliValueSpec::new("name", "account"),
                    ),
                ]),
            CliCommandSpec::new(
                "mcp-bridge",
                "serve the task-scoped Sinomo MCP tools over stdio",
            )
            .hidden(),
            action("auth", "store or refresh provider credentials"),
            action("test", "test configured provider credentials"),
            node_account_action(
                "link",
                "enroll this installation in a shared provider account",
            )
            .with_options([
                CliOptionSpec::value(
                    "--account",
                    "shared account name",
                    CliValueSpec::new("account", "provider account"),
                ),
                CliOptionSpec::value(
                    "--account-id",
                    "confirm the existing shared account to link",
                    CliValueSpec::new("id", "cluster account ID"),
                ),
                CliOptionSpec::value(
                    "--allow-from",
                    "allow agent placement from these comma-separated member IDs",
                    CliValueSpec::new("nodes", "node IDs"),
                ),
            ]),
            node_account_action("unlink", "withdraw this installation’s account binding"),
            node_account_action("locations", "show the shared account ID and enrolled nodes"),
        ])
}

fn node_account_action(name: &'static str, about: &'static str) -> CliCommandSpec {
    CliCommandSpec::new(name, about)
        .with_options([CliOptionSpec::value(
            "--account",
            "shared account name",
            CliValueSpec::new("account", "provider account"),
        )])
        .with_positionals([CliPositionalSpec::required(
            CliValueSpec::new("provider", "node-local provider")
                .with_choices(
                    ["agy", "claude-code-agent", "codex-agent", "ollama", "lmstudio"]
                        .into_iter()
                        .map(|p| CliAutocompleteChoice::new(p, "node-local provider"))
                        .collect::<Vec<_>>(),
                )
                .restricted(),
        )])
}

fn parse_provider_matches(
    matches: &CliCommandMatches,
) -> Result<ProviderCliCommand, CliParseError> {
    if matches.command_name() == "delegate" {
        let invalid = || CliParseError::Parse {
            detail: "Specify a CLI provider and --task.".into(),
        };
        return Ok(ProviderCliCommand::Delegate {
            provider: matches
                .positionals()
                .first()
                .and_then(|s| crate::TaskDelegate::for_provider(s))
                .ok_or_else(invalid)?,
            account: normalize_provider_account_name(matches.value("--account")),
            tools: matches
                .value("--tools")
                .into_iter()
                .flat_map(|v| v.split(','))
                .map(|s| s.trim().into())
                .collect(),
            task: matches
                .value("--task")
                .filter(|t| !t.trim().is_empty())
                .ok_or_else(invalid)?
                .into(),
        });
    }
    if matches.command_name() == "mcp-bridge" {
        return Ok(ProviderCliCommand::McpBridge);
    }
    if matches!(matches.command_name(), "link" | "unlink" | "locations") {
        let provider = matches.positionals()[0].clone();
        let account = normalize_provider_account_name(matches.value("--account"));
        let parse_id = |raw: &str| {
            sinomo_runtime::core::Id::new(raw).map_err(|e| CliParseError::Parse {
                detail: e.to_string(),
            })
        };
        return Ok(match matches.command_name() {
            "link" => ProviderCliCommand::Link {
                provider,
                account,
                account_id: matches.value("--account-id").map(parse_id).transpose()?,
                allow_from: matches
                    .value("--allow-from")
                    .into_iter()
                    .flat_map(|s| s.split(','))
                    .map(parse_id)
                    .collect::<Result<_, _>>()?,
            },
            "unlink" => ProviderCliCommand::Unlink { provider, account },
            _ => ProviderCliCommand::Locations { provider, account },
        });
    }
    let provider = match matches
        .positionals()
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliParseError::Parse {
            detail: "provider is required".into(),
        })? {
        "github-copilot" | "github-copilot-cli" => ProviderName::GitHubCopilot,
        "codex" | "codex-cli" => ProviderName::Codex,
        "claude" | "claude-code" => ProviderName::Claude,
        "anthropic" => ProviderName::Anthropic,
        "openai" => ProviderName::OpenAi,
        "deepseek" => ProviderName::DeepSeek,
        "gemini" => ProviderName::Gemini,
        id if let Some(kind) = crate::TaskDelegate::for_provider(id) => ProviderName::Delegate(kind),
        "nvidia" => ProviderName::Nvidia,
        "grok" | "xai" => ProviderName::Grok,
        "openrouter" => ProviderName::OpenRouter,
        "qwen" => ProviderName::Qwen,
        "zai" => ProviderName::Zai,
        "kimi" | "moonshot" => ProviderName::Kimi,
        value => {
            return Err(CliParseError::Parse {
                detail: format!("unknown provider `{value}`"),
            });
        }
    };
    let account = normalize_provider_account_name(matches.value("--account"));
    let base_url = matches.value("--base-url").map(str::to_owned);
    let upstreams = matches.value("--upstreams").map(str::to_owned);
    if base_url.is_some() && provider != ProviderName::Qwen {
        return Err(CliParseError::Parse {
            detail: "--base-url applies to Qwen setup.".into(),
        });
    }
    if let Some(value) = &upstreams {
        if provider != ProviderName::OpenRouter {
            return Err(CliParseError::Parse {
                detail: "--upstreams applies to OpenRouter setup.".into(),
            });
        }
        sinomo_runtime::api::lm::openrouter_upstreams(value)
            .map_err(|detail| CliParseError::Parse { detail })?;
    }
    let options = ProviderCommandOptions {
        provider,
        account,
        base_url,
        upstreams,
    };
    match matches.command_name() {
        "auth" => Ok(ProviderCliCommand::Auth(options)),
        "test" => Ok(ProviderCliCommand::Test(options)),
        _ => Err(CliParseError::Parse {
            detail: "providers requires a subcommand".to_string(),
        }),
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UsageOptions {
    pub provider: Option<String>,
    pub json: bool,
}

fn usage_cli_spec() -> CliCommandSpec {
    CliCommandSpec::new("usage", "show provider subscription usage").with_options([
        CliOptionSpec::value(
            "--provider",
            "provider id",
            CliValueSpec::new("provider", "provider id").with_choices(
                subscription_usage_provider_ids()
                    .iter()
                    .map(|provider| CliAutocompleteChoice::new(*provider, "usage provider")),
            ),
        ),
        CliOptionSpec::flag("--json", "print JSON output"),
    ])
}

fn parse_usage_matches(matches: &CliCommandMatches) -> Result<UsageOptions, CliParseError> {
    Ok(UsageOptions {
        provider: matches.value("--provider").map(str::to_string),
        json: matches.contains("--json"),
    })
}
pub fn register_cli_commands<E: Into<sinomo_runtime::cli_registry::CliCommandError> + 'static>(
    registry: CliCommandRegistry,
    run_provider: fn(ProviderCliCommand) -> Result<(), E>,
    run_usage: fn(UsageOptions) -> Result<(), E>,
    run_models: models::ModelCommandRunner,
    run_voice: fn(voice::VoiceCliCommand) -> Result<(), E>,
) -> Result<CliCommandRegistry, String> {
    registry
        .try_register(DeclarativeCommandHandler::new(
            "providers",
            CliCommandPolicy::local_capable(),
            providers_cli_spec,
            parse_provider_matches,
            run_provider,
        ))?
        .try_register(DeclarativeCommandHandler::new(
            "usage",
            CliCommandPolicy::local_capable(),
            usage_cli_spec,
            parse_usage_matches,
            run_usage,
        ))?
        .try_register(models::models_cli_command_handler(run_models))?
        .try_register(voice::voice_cli_command_handler(run_voice))
}

pub fn parse_provider_command(args: &[String]) -> Result<ProviderCliCommand, CliParseError> {
    match providers_cli_spec().parse(args)? {
        CliCommandParseOutcome::Matches(matches) => parse_provider_matches(&matches),
        CliCommandParseOutcome::Help(_) => Err(CliParseError::Parse {
            detail: "help has no provider invocation".into(),
        }),
    }
}
pub fn parse_usage_command(args: &[String]) -> Result<UsageOptions, CliParseError> {
    match usage_cli_spec().parse(args)? {
        CliCommandParseOutcome::Matches(matches) => parse_usage_matches(&matches),
        CliCommandParseOutcome::Help(_) => Err(CliParseError::Parse {
            detail: "help has no usage invocation".into(),
        }),
    }
}
