//! Model settings, provider identities and value validation shared by app and daemon.
//! Provider HTTP clients, credentials and execution remain in sinomo-lm.

use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;
use std::str::FromStr;
use thiserror::Error;

pub const ANTHROPIC_DEFAULT_MODEL: &str = "claude-sonnet-5-5";
pub const ANTHROPIC_PROVIDER_ID: &str = "anthropic";
pub const CLAUDE_CODE_PROVIDER_ID: &str = "claude-code";
pub const AGY_PROVIDER_ID: &str = "agy";
pub const CODEX_DELEGATE_ID: &str = "codex-agent";
pub const CLAUDE_DELEGATE_ID: &str = "claude-code-agent";

/// CLI accounts run a complete delegated task with the vendor's own agent loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskDelegate {
    ClaudeCode,
    Antigravity,
    Codex,
}
impl TaskDelegate {
    pub fn for_provider(id: &str) -> Option<Self> {
        match id {
            CODEX_DELEGATE_ID => Some(Self::Codex),
            CLAUDE_DELEGATE_ID => Some(Self::ClaudeCode),
            AGY_PROVIDER_ID | "antigravity" => Some(Self::Antigravity),
            _ => None,
        }
    }
    pub const fn id(self) -> &'static str {
        match self {
            Self::Codex => CODEX_DELEGATE_ID,
            Self::ClaudeCode => CLAUDE_DELEGATE_ID,
            Self::Antigravity => AGY_PROVIDER_ID,
        }
    }
    pub const fn program(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::ClaudeCode => "claude",
            Self::Antigravity => "agy",
        }
    }
}
pub const CODEX_CLI_PROVIDER_ID: &str = "codex-cli";
pub const DEEPSEEK_PROVIDER_ID: &str = "deepseek";
pub const GEMINI_DEFAULT_MODEL: &str = "gemini-3.8-flash";
pub const GEMINI_PROVIDER_ID: &str = "gemini";
pub const GROK_PROVIDER_ID: &str = "grok";
pub const GROK_DEFAULT_MODEL: &str = "grok-4.7";
pub const OPENROUTER_PROVIDER_ID: &str = "openrouter";
pub const OPENROUTER_DEFAULT_MODEL: &str = "openrouter/auto";
pub const QWEN_PROVIDER_ID: &str = "qwen";
pub const QWEN_DEFAULT_MODEL: &str = "qwen-plus";
pub const ZAI_PROVIDER_ID: &str = "zai";
pub const ZAI_DEFAULT_MODEL: &str = "glm-5.4";
pub const KIMI_PROVIDER_ID: &str = "kimi";
pub const KIMI_DEFAULT_MODEL: &str = "kimi-k3";
pub const GITHUB_COPILOT_CLI_DEFAULT_MODEL: &str = "copilot-default";
pub const GITHUB_COPILOT_CLI_PROVIDER_ID: &str = "github-copilot-cli";
pub const GITHUB_COPILOT_DEFAULT_MODEL: &str = "gpt-6.1-sol";
pub const GITHUB_COPILOT_PROVIDER_ID: &str = "github-copilot";
pub const NVIDIA_PROVIDER_ID: &str = "nvidia";
pub const OPENAI_PROVIDER_ID: &str = "openai";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LanguageModelProviderUsage {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    pub captured_at_unix: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limits: Vec<LanguageModelUsageLimit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<LanguageModelCreditUsage>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LanguageModelUsageLimit {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unlimited: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exhausted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entitlement: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at_unix: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LanguageModelCreditUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_credits: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unlimited: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balance: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq, Default)]
pub struct ModelConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<ProviderAccountConfig>,
}

/// Public locations for an explicitly shared account. Profiles and authorization
/// to execute for another node are held by each individual installation.
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct NodeProviderAccount {
    pub id: sinomo_core::Id,
    pub nodes: BTreeMap<sinomo_core::Id, ProviderLoginLocation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_hint: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct ProviderLoginLocation {
    pub binding: sinomo_core::Id,
    pub member_key: String,
    pub identity_observed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct ProviderAccountConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_account: Option<NodeProviderAccount>,
    pub provider: String,
    #[serde(default = "default_provider_account_name")]
    pub account: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_ref: Option<String>,
    /// Provider-scoped digest of the signed-in user and workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_identity: Option<String>,
    #[serde(default = "provider_account_enabled_default")]
    pub enabled: bool,
    #[serde(
        default,
        skip_serializing_if = "LanguageModelProviderOptions::is_default"
    )]
    pub options: LanguageModelProviderOptions,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_options: Vec<LanguageModelModelOptions>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, Eq, PartialEq)]
pub struct LanguageModelProviderOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ProviderReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_budget_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_verbosity: Option<ProviderTextVerbosity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_context_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact_token_limit: Option<u32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub vendor_options: BTreeMap<String, String>,
}

pub const OPENROUTER_ONLY: &str = "provider.only";

/// OpenRouter accepts provider slugs and optional endpoint variants such as google-vertex/us-east5.
fn valid_openrouter_slug(slug: &str) -> bool {
    slug.len() <= 128
        && slug.split('/').all(|part| {
            part.bytes()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric())
                && part.bytes().all(|c| {
                    c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_' | b'.')
                })
        })
}
pub fn openrouter_upstreams(input: &str) -> Result<Vec<String>, String> {
    if input.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut providers = Vec::new();
    for slug in input.split(',').map(str::trim) {
        if !valid_openrouter_slug(slug) {
            return Err("Enter comma-separated OpenRouter provider slugs, such as anthropic or google-vertex.".into());
        }
        if !providers.iter().any(|p| p == slug) {
            providers.push(slug.to_owned());
        }
    }
    Ok(providers)
}

impl LanguageModelProviderOptions {
    pub fn openrouter_only(&self) -> Result<Option<Vec<String>>, String> {
        let Some(raw) = self.vendor_options.get(OPENROUTER_ONLY) else {
            return Ok(None);
        };
        let providers: Vec<String> = serde_json::from_str(raw)
            .map_err(|_| "OpenRouter provider.only must be a list of provider slugs.")?;
        if providers.is_empty() || !providers.iter().all(|s| valid_openrouter_slug(s)) {
            return Err("OpenRouter provider.only must contain valid provider slugs.".into());
        }
        Ok(Some(providers))
    }

    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }

    pub fn merge(&self, overrides: &Self) -> Self {
        let mut merged = self.clone();
        if overrides.reasoning_effort.is_some() {
            merged.reasoning_effort = overrides.reasoning_effort;
        }
        if overrides.reasoning_budget_tokens.is_some() {
            merged.reasoning_budget_tokens = overrides.reasoning_budget_tokens;
        }
        if overrides.text_verbosity.is_some() {
            merged.text_verbosity = overrides.text_verbosity;
        }
        if overrides.max_context_tokens.is_some() {
            merged.max_context_tokens = overrides.max_context_tokens;
        }
        if overrides.auto_compact_token_limit.is_some() {
            merged.auto_compact_token_limit = overrides.auto_compact_token_limit;
        }
        for (key, value) in &overrides.vendor_options {
            merged.vendor_options.insert(key.clone(), value.clone());
        }
        merged
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct LanguageModelModelOptions {
    pub model: String,
    #[serde(
        default,
        skip_serializing_if = "LanguageModelProviderOptions::is_default"
    )]
    pub options: LanguageModelProviderOptions,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh", alias = "x-high", alias = "extra-high")]
    XHigh,
    Max,
    Ultra,
}

impl ProviderReasoningEffort {
    pub const VALUES: &'static [&'static str] = &[
        "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
    ];

    pub fn as_config_value(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
            Self::Ultra => "ultra",
        }
    }

    pub fn as_openai_responses_value(self) -> Option<&'static str> {
        match self {
            Self::None => Some("none"),
            Self::Minimal => Some("minimal"),
            Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
            Self::XHigh | Self::Max | Self::Ultra => Some("xhigh"),
        }
    }

    pub fn as_codex_cli_value(self) -> Option<&'static str> {
        match self {
            Self::None => Some("none"),
            Self::Minimal => Some("minimal"),
            Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
            Self::XHigh => Some("xhigh"),
            Self::Max => Some("max"),
            Self::Ultra => Some("ultra"),
        }
    }

    pub fn as_claude_code_value(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Minimal | Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
            Self::XHigh => Some("xhigh"),
            Self::Max | Self::Ultra => Some("max"),
        }
    }

    pub fn as_anthropic_effort_value(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Minimal | Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
            Self::XHigh => Some("xhigh"),
            Self::Max | Self::Ultra => Some("max"),
        }
    }
}

impl std::fmt::Display for ProviderReasoningEffort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_config_value())
    }
}

impl FromStr for ProviderReasoningEffort {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "none" | "off" | "disabled" => Ok(Self::None),
            "minimal" | "min" => Ok(Self::Minimal),
            "low" => Ok(Self::Low),
            "medium" | "med" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" | "x-high" | "extra-high" => Ok(Self::XHigh),
            "max" | "maximum" => Ok(Self::Max),
            "ultra" => Ok(Self::Ultra),
            _ => Err(format!(
                "invalid reasoning effort `{value}`; expected one of {}",
                Self::VALUES.join("|")
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderTextVerbosity {
    Low,
    Medium,
    High,
}

impl ProviderTextVerbosity {
    pub const VALUES: &'static [&'static str] = &["low", "medium", "high"];

    pub fn as_config_value(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

impl std::fmt::Display for ProviderTextVerbosity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_config_value())
    }
}

impl FromStr for ProviderTextVerbosity {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "low" => Ok(Self::Low),
            "medium" | "med" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            _ => Err(format!(
                "invalid text verbosity `{value}`; expected one of {}",
                Self::VALUES.join("|")
            )),
        }
    }
}

pub const DEFAULT_PROVIDER_ACCOUNT: &str = "default";

pub const LM_PROVIDER_CONFIG_KEY: &str = "lm.providers";

pub const LM_PROVIDER_HEALTH_CONFIG_KEY: &str = "lm.provider_health";

fn default_provider_account_name() -> String {
    DEFAULT_PROVIDER_ACCOUNT.to_string()
}

fn provider_account_enabled_default() -> bool {
    true
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct LanguageModelProviderHealthConfig {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub accounts: BTreeMap<String, LanguageModelProviderHealthSnapshot>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LanguageModelProviderHealthSnapshot {
    pub provider: String,
    pub account: String,
    pub checked_at_unix: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verified_at_unix: Option<i64>,
    pub healthy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_discovery_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<LanguageModelProviderUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_error: Option<String>,
    #[serde(default)]
    pub stale: bool,
}

/// The chat selection presented to clients and used to start a runtime.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedDefaultModel {
    pub provider: String,
    pub account: String,
    pub configured_model: String,
    pub model: String,
}

/// Read-only projection. Verification is per provider account and never starts
/// an authentication request. Configuration order breaks ties.
pub fn configured_chat_default(
    config: Option<&ModelConfig>,
    fallback: Option<&ModelConfig>,
    health: Option<&LanguageModelProviderHealthConfig>,
) -> Option<ResolvedDefaultModel> {
    let configs = [config, fallback];
    let explicit = configs.iter().flatten().find_map(|c| {
        c.default_provider
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    });
    let accounts = || {
        configs
            .into_iter()
            .flatten()
            .flat_map(|c| &c.accounts)
            .filter(|a| a.enabled && TaskDelegate::for_provider(&a.provider).is_none())
    };
    let (provider, account, model) = if let Some(provider) = explicit {
        let account = normalize_provider_account_name(
            configs
                .iter()
                .flatten()
                .find_map(|c| c.default_account.as_deref()),
        );
        let selected_key = provider_health_account_key(provider, &account);
        if TaskDelegate::for_provider(provider).is_some() {
            return None;
        }
        let model = configs
            .iter()
            .flatten()
            .find_map(|c| c.default_model.as_deref())
            .or_else(|| {
                accounts()
                    .find(|a| provider_health_account_key(&a.provider, &a.account) == selected_key)
                    .and_then(|a| a.default_model.as_deref())
            });
        (provider, account, model)
    } else {
        let verified = health.and_then(|h| {
            accounts().find(|a| {
                h.accounts
                    .get(&provider_health_account_key(&a.provider, &a.account))
                    .is_some_and(|snapshot| {
                        snapshot.healthy
                            && !snapshot.stale
                            && snapshot.last_verified_at_unix.is_some()
                    })
            })
        });
        let selected = verified.or_else(|| accounts().next())?;
        (
            selected.provider.as_str(),
            normalize_provider_account_name(Some(&selected.account)),
            selected.default_model.as_deref(),
        )
    };
    let provider = normalize_model_provider(provider).unwrap_or_else(|| provider.trim().to_owned());
    let configured_model = model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(PROVIDER_DEFAULT_MODEL)
        .to_owned();
    Some(ResolvedDefaultModel {
        model: effective_model_name(&provider, &configured_model),
        provider,
        account,
        configured_model,
    })
}

pub fn provider_health_account_key(provider: &str, account: &str) -> String {
    let provider =
        normalize_model_provider(provider).unwrap_or_else(|| provider.trim().to_string());
    let account = normalize_provider_account_name(Some(account));
    format!("{provider}:{account}")
}

pub fn unused_provider_account_name(label: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(label) {
        return label.to_owned();
    }
    (2..)
        .map(|n| format!("{label} ({n})"))
        .find(|candidate| !taken(candidate))
        .expect("account names have a free suffix")
}

pub fn normalize_provider_account_name(account: Option<&str>) -> String {
    account
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_PROVIDER_ACCOUNT)
        .to_string()
}

pub fn upsert_provider_account_config(
    config: &mut ModelConfig,
    account: ProviderAccountConfig,
) -> Result<(), LanguageModelError> {
    let provider = normalize_model_provider(&account.provider).ok_or_else(|| {
        LanguageModelError::ProviderInvocationFailed {
            provider: account.provider.clone(),
            model: PROVIDER_DEFAULT_MODEL.to_string(),
            detail: format!("unknown provider `{}`", account.provider),
        }
    })?;
    let mut account = ProviderAccountConfig {
        provider,
        account: normalize_provider_account_name(Some(&account.account)),
        ..account
    };
    account.default_model = account
        .default_model
        .map(|model| normalize_model_id_for_provider(&account.provider, &model));
    if let Some(existing) = config
        .accounts
        .iter_mut()
        .filter(|existing| {
            model_transport_id(&existing.provider) == account.provider
                && normalize_provider_account_name(Some(&existing.account)) == account.account
        })
        .min_by_key(|existing| existing.provider != account.provider)
    {
        *existing = account;
    } else {
        config.accounts.push(account);
    }
    Ok(())
}

/// Historical CLI selections use the corresponding Sinomo-managed inference transport.
pub fn model_transport_id(provider: &str) -> &str {
    match provider {
        "antigravity" => AGY_PROVIDER_ID,
        CODEX_CLI_PROVIDER_ID => CODEX_PROVIDER_ID,
        CLAUDE_CODE_PROVIDER_ID | "anthropic-claude-code" => CLAUDE_PROVIDER_ID,
        GITHUB_COPILOT_CLI_PROVIDER_ID => GITHUB_COPILOT_PROVIDER_ID,
        _ => provider,
    }
}

/// Map a retired CLI default sentinel to the provider-owned default on the wire.
pub fn transport_model_id<'a>(provider: &str, model: &'a str) -> &'a str {
    match (model_transport_id(provider), model) {
        (CODEX_PROVIDER_ID, CODEX_CLI_DEFAULT_MODEL)
        | (CLAUDE_PROVIDER_ID, CLAUDE_CODE_DEFAULT_MODEL)
        | (GITHUB_COPILOT_PROVIDER_ID, GITHUB_COPILOT_CLI_DEFAULT_MODEL) => PROVIDER_DEFAULT_MODEL,
        _ => model,
    }
}

pub fn effective_model_name(provider: &str, configured_model: &str) -> String {
    let provider = model_transport_id(provider);
    let configured_model = transport_model_id(provider, configured_model);
    if configured_model != PROVIDER_DEFAULT_MODEL {
        return normalize_model_id_for_provider(provider, configured_model);
    }
    match provider {
        GITHUB_COPILOT_PROVIDER_ID => GITHUB_COPILOT_DEFAULT_MODEL.to_string(),
        CODEX_PROVIDER_ID => CODEX_DEFAULT_MODEL.to_string(),
        CLAUDE_PROVIDER_ID => CLAUDE_DEFAULT_MODEL.to_string(),
        ANTHROPIC_PROVIDER_ID => ANTHROPIC_DEFAULT_MODEL.to_string(),
        OPENAI_PROVIDER_ID => OPENAI_DEFAULT_MODEL.to_string(),
        OLLAMA_PROVIDER_ID => OLLAMA_DEFAULT_MODEL.to_string(),
        LM_STUDIO_PROVIDER_ID => LM_STUDIO_DEFAULT_MODEL.to_string(),
        DEEPSEEK_PROVIDER_ID => DEEPSEEK_DEFAULT_MODEL.to_string(),
        GEMINI_PROVIDER_ID => GEMINI_DEFAULT_MODEL.to_string(),
        GROK_PROVIDER_ID => GROK_DEFAULT_MODEL.to_string(),
        OPENROUTER_PROVIDER_ID => OPENROUTER_DEFAULT_MODEL.to_string(),
        QWEN_PROVIDER_ID => QWEN_DEFAULT_MODEL.to_string(),
        ZAI_PROVIDER_ID => ZAI_DEFAULT_MODEL.to_string(),
        KIMI_PROVIDER_ID => KIMI_DEFAULT_MODEL.to_string(),
        NVIDIA_PROVIDER_ID => NVIDIA_DEFAULT_MODEL.to_string(),
        _ => configured_model.to_string(),
    }
}

pub fn normalize_model_id_for_provider(provider: &str, model: &str) -> String {
    match provider {
        NVIDIA_PROVIDER_ID => normalize_nvidia_model_id(model),
        _ => model.to_string(),
    }
}

pub fn normalize_model_provider(provider: &str) -> Option<String> {
    match model_transport_id(provider) {
        GITHUB_COPILOT_PROVIDER_ID => Some(GITHUB_COPILOT_PROVIDER_ID.to_string()),
        AGY_PROVIDER_ID => Some(AGY_PROVIDER_ID.to_string()),
        CODEX_DELEGATE_ID => Some(CODEX_DELEGATE_ID.into()),
        CLAUDE_DELEGATE_ID => Some(CLAUDE_DELEGATE_ID.into()),
        CODEX_PROVIDER_ID => Some(CODEX_PROVIDER_ID.to_string()),
        CLAUDE_PROVIDER_ID | "claude-subscription" | "anthropic-oauth" => {
            Some(CLAUDE_PROVIDER_ID.to_string())
        }
        ANTHROPIC_PROVIDER_ID => Some(ANTHROPIC_PROVIDER_ID.to_string()),
        OPENAI_PROVIDER_ID | "openai-api" => Some(OPENAI_PROVIDER_ID.to_string()),
        OLLAMA_PROVIDER_ID => Some(OLLAMA_PROVIDER_ID.to_string()),
        LM_STUDIO_PROVIDER_ID | "lm-studio" => Some(LM_STUDIO_PROVIDER_ID.to_string()),
        DEEPSEEK_PROVIDER_ID | "deepseek-api" => Some(DEEPSEEK_PROVIDER_ID.to_string()),
        GEMINI_PROVIDER_ID | "google-gemini" => Some(GEMINI_PROVIDER_ID.to_string()),
        GROK_PROVIDER_ID | "xai" | "x-ai" => Some(GROK_PROVIDER_ID.to_string()),
        OPENROUTER_PROVIDER_ID => Some(OPENROUTER_PROVIDER_ID.into()),
        QWEN_PROVIDER_ID => Some(QWEN_PROVIDER_ID.into()),
        ZAI_PROVIDER_ID => Some(ZAI_PROVIDER_ID.into()),
        KIMI_PROVIDER_ID | "moonshot" | "moonshot-ai" => Some(KIMI_PROVIDER_ID.to_string()),
        NVIDIA_PROVIDER_ID | "nvidia-nim" => Some(NVIDIA_PROVIDER_ID.to_string()),
        _ => None,
    }
}

/// Whether a reasoning-effort setting is meaningful for `provider`/`model`.
///
/// This is the single source of truth for reasoning-effort applicability and is kept
/// consistent with the per-provider request builders — only the providers whose modules
/// actually apply a [`ProviderReasoningEffort`] (anthropic, openai, codex, codex-cli,
/// claude-code, github-copilot) can return `true`, and within those it is further gated
/// to the models that support reasoning. UIs use this to decide whether to surface a
/// reasoning-effort control at all.
pub fn model_supports_reasoning_effort(provider: &str, model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    // OpenAI-style reasoning model families (also the ones Copilot proxies).
    let openai_reasoning = model.contains("gpt-5")
        || model.contains("gpt-6")
        || model.contains("codex")
        || model.starts_with("o1")
        || model.starts_with("o3")
        || model.starts_with("o4");

    match model_transport_id(provider) {
        CODEX_PROVIDER_ID => true,
        // Anthropic extended-thinking models (the Claude 4 family).
        ANTHROPIC_PROVIDER_ID | CLAUDE_PROVIDER_ID => {
            model.contains("opus")
                || model.contains("sonnet")
                || model.contains("fable")
                || model.contains("mythos")
                || model.contains("haiku-4")
        }
        // OpenAI: reasoning models only (not gpt-4*, etc.).
        OPENAI_PROVIDER_ID => openai_reasoning,
        // Copilot proxies many backends; gate on the underlying reasoning model.
        GITHUB_COPILOT_PROVIDER_ID => {
            openai_reasoning
                || model.contains("claude")
                || model.contains("gemini-2.5")
                || model.contains("gemini-3")
        }
        GEMINI_PROVIDER_ID => model.starts_with("gemini-3") || model.starts_with("gemini-2.5"),
        DEEPSEEK_PROVIDER_ID => model.starts_with("deepseek"),
        GROK_PROVIDER_ID => ["grok-4.5", "grok-4.6", "grok-4.7"]
            .iter()
            .any(|prefix| model.starts_with(prefix)),
        KIMI_PROVIDER_ID => model.starts_with("kimi-k3") || model.starts_with("kimi-k2."),
        _ => false,
    }
}

pub const PROVIDER_DEFAULT_MODEL: &str = "provider-default";

#[derive(Debug, Error, Clone, Eq, PartialEq)]
pub enum LanguageModelError {
    #[error("failed to serialize model request: {detail}")]
    RequestSerialization { detail: String },
    #[error("authentication required for {provider}: {detail}")]
    AuthenticationRequired { provider: String, detail: String },
    #[error("unsupported token for {provider}: {detail}")]
    UnsupportedToken { provider: String, detail: String },
    #[error("token store error at {path}: {detail}")]
    TokenStore { path: String, detail: String },
    #[error("model config store error at {path}: {detail}")]
    ConfigStore { path: String, detail: String },
    #[error("failed to spawn provider {provider} command {program}: {detail}")]
    ProviderSpawnFailed {
        provider: String,
        program: String,
        detail: String,
    },
    #[error("model invocation failed for {provider}/{model}: {detail}")]
    ProviderInvocationFailed {
        provider: String,
        model: String,
        detail: String,
    },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum LanguageModelErrorCategory {
    PromptTooLarge,
    OutputTooLarge,
    RateLimit,
    Authentication,
    MalformedResponse,
    UnsupportedToolFormat,
    RepairNeeded,
    ProviderUnavailable,
    ProviderUnsupported,
    Config,
    Unknown,
}

impl LanguageModelError {
    pub fn category(&self) -> LanguageModelErrorCategory {
        match self {
            Self::RequestSerialization { detail } => classify_language_model_error_detail(detail)
                .unwrap_or(LanguageModelErrorCategory::MalformedResponse),
            Self::AuthenticationRequired { .. } | Self::UnsupportedToken { .. } => {
                LanguageModelErrorCategory::Authentication
            }
            Self::TokenStore { .. } | Self::ConfigStore { .. } => {
                LanguageModelErrorCategory::Config
            }
            Self::ProviderSpawnFailed { .. } => LanguageModelErrorCategory::ProviderUnavailable,
            Self::ProviderInvocationFailed { detail, .. } => {
                classify_language_model_error_detail(detail)
                    .unwrap_or(LanguageModelErrorCategory::Unknown)
            }
        }
    }
}

pub fn classify_language_model_error_detail(detail: &str) -> Option<LanguageModelErrorCategory> {
    let detail = detail.to_ascii_lowercase();
    if detail.contains("repair") {
        return Some(LanguageModelErrorCategory::RepairNeeded);
    }
    if detail.contains("rate limit")
        || detail.contains("too many requests")
        || detail.contains("http 429")
        || detail.contains("status 429")
    {
        return Some(LanguageModelErrorCategory::RateLimit);
    }
    if detail.contains("max output")
        || detail.contains("output too large")
        || detail.contains("too many output tokens")
        || detail.contains("completion token limit")
    {
        return Some(LanguageModelErrorCategory::OutputTooLarge);
    }
    if detail.contains("context_length")
        || detail.contains("context length")
        || detail.contains("maximum context")
        || detail.contains("input too large")
        || detail.contains("prompt too large")
        || detail.contains("too many input tokens")
        || detail.contains("token limit")
    {
        return Some(LanguageModelErrorCategory::PromptTooLarge);
    }
    if detail.contains("api key")
        || detail.contains("unauthorized")
        || detail.contains("forbidden")
        || detail.contains("authentication")
        || detail.contains("auth")
        || detail.contains("http 401")
        || detail.contains("http 403")
        || detail.contains("status 401")
        || detail.contains("status 403")
    {
        return Some(LanguageModelErrorCategory::Authentication);
    }
    if detail.contains("unknown language model provider")
        || detail.contains("unsupported provider")
        || detail.contains("unknown provider")
    {
        return Some(LanguageModelErrorCategory::ProviderUnsupported);
    }
    if detail.contains("tool")
        && (detail.contains("unsupported")
            || detail.contains("not supported")
            || detail.contains("does not support"))
    {
        return Some(LanguageModelErrorCategory::UnsupportedToolFormat);
    }
    if detail.contains("invalid json")
        || detail.contains("malformed")
        || detail.contains("failed to parse")
        || detail.contains("missing field")
        || detail.contains("no choices")
        || detail.contains("no output")
    {
        return Some(LanguageModelErrorCategory::MalformedResponse);
    }
    if detail.contains("connection refused")
        || detail.contains("connection reset")
        || detail.contains("timed out")
        || detail.contains("timeout")
        || detail.contains("dns")
        || detail.contains("network")
        || detail.contains("failed to send")
    {
        return Some(LanguageModelErrorCategory::ProviderUnavailable);
    }
    None
}

pub const NVIDIA_DEFAULT_MODEL: &str = "nvidia/nemotron-3-super-120b-a12b";

pub fn normalize_nvidia_model_id(model: &str) -> String {
    let mut normalized = model.trim().to_string();
    while let Some(rest) = normalized.strip_prefix("nvidia/nvidia/") {
        normalized = format!("nvidia/{rest}");
    }
    if let Some(rest) = normalized.strip_prefix("nvidia/")
        && rest.contains('/')
    {
        return rest.to_string();
    }
    normalized
}

pub const DEEPSEEK_V4_FLASH_MODEL: &str = "deepseek-v4-flash";

pub const DEEPSEEK_DEFAULT_MODEL: &str = "deepseek-flash";

pub const OLLAMA_PROVIDER_ID: &str = "ollama";

pub const LM_STUDIO_PROVIDER_ID: &str = "lmstudio";

pub const OLLAMA_DEFAULT_MODEL: &str = "gpt-oss:20b";

pub const LM_STUDIO_DEFAULT_MODEL: &str = "openai/gpt-oss-20b";

pub const OPENAI_DEFAULT_MODEL: &str = "gpt-6.1-sol";

pub const CLAUDE_CODE_DEFAULT_MODEL: &str = "claude-code-default";

pub const CLAUDE_PROVIDER_ID: &str = "claude";

pub const CLAUDE_DEFAULT_MODEL: &str = ANTHROPIC_DEFAULT_MODEL;

pub const CODEX_DEFAULT_MODEL: &str = "gpt-6.1-sol";

pub const CODEX_PROVIDER_ID: &str = "codex";

pub const CODEX_CLI_DEFAULT_MODEL: &str = "codex-default";

#[cfg(test)]
mod chat_default_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolved_account_uses_explicit_then_first_verified_then_first_enabled() {
        let mut config: ModelConfig = serde_json::from_value(json!({
            "default_provider":"  ", "default_account":"orphan", "default_model":"orphan",
            "accounts":[
                {"provider":"openai","account":"off","enabled":false},
                {"provider":"deepseek","account":"first","default_model":"deepseek-flash"},
                {"provider":"openai","account":"work","default_model":"work-model"},
                {"provider":"openai","account":"later","default_model":"later-model"}
            ]
        }))
        .unwrap();
        let mut health: LanguageModelProviderHealthConfig = Default::default();
        for account in ["off", "later", "work"] {
            health.accounts.insert(
                provider_health_account_key("openai", account),
                serde_json::from_value(
                    json!({"provider":"openai","account":account,"checked_at_unix":5,
                    "last_verified_at_unix":5,"healthy":true}),
                )
                .unwrap(),
            );
        }
        fn selected(
            c: &ModelConfig,
            h: &LanguageModelProviderHealthConfig,
        ) -> (String, String, String) {
            let v = configured_chat_default(Some(c), None, Some(h)).unwrap();
            (v.provider, v.account, v.model)
        }
        assert_eq!(
            selected(&config, &health),
            ("openai".into(), "work".into(), "work-model".into())
        );
        health.accounts.get_mut("openai:work").unwrap().stale = true;
        assert_eq!(selected(&config, &health).1, "later");
        health.accounts.get_mut("openai:later").unwrap().healthy = false;
        assert_eq!(
            selected(&config, &health),
            ("deepseek".into(), "first".into(), "deepseek-flash".into())
        );
        health.accounts.get_mut("openai:work").unwrap().stale = false;
        config.default_provider = Some("deepseek".into());
        config.default_account = Some("first".into());
        config.default_model = None;
        assert_eq!(selected(&config, &health).2, "deepseek-flash");
        config.default_provider = None;
        for a in &mut config.accounts {
            a.enabled = false;
        }
        assert!(configured_chat_default(Some(&config), None, Some(&health)).is_none());
    }
}
