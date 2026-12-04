//! App configuration access, expressed entirely against the `sinomo-config`
//! [`ConfigClient`] service boundary.
//!
//! The app is a *client*: it never resolves config locally itself. Reads and writes go
//! through `backend.config` — a [`ConfigClient`] that is either the in-process node store
//! (embedded) or an RPC connection to the daemon. Either way the cluster/local layering is
//! resolved server-side, so the app stays on the same configuration source of truth as the
//! daemon and CLI. This module just builds the registry (for the embedded client) and adapts
//! the client into flat, UI-friendly views.

use std::time::{Duration, Instant};

use serde_json::Value;
use sinomo_client::chat_contract::{ProviderCapabilities, ProviderSummary};
use sinomo_runtime::api::lm::{
    CODEX_PROVIDER_ID, DEFAULT_PROVIDER_ACCOUNT, GITHUB_COPILOT_PROVIDER_ID,
    LM_PROVIDER_CONFIG_KEY, LM_PROVIDER_HEALTH_CONFIG_KEY, LM_STUDIO_PROVIDER_ID,
    LanguageModelProviderHealthConfig, LanguageModelProviderHealthSnapshot,
    LanguageModelProviderOptions, ModelConfig, OLLAMA_PROVIDER_ID, ProviderAccountConfig,
    ProviderReasoningEffort, ProviderTextVerbosity, model_supports_reasoning_effort,
    normalize_model_provider, normalize_provider_account_name, provider_health_account_key,
    upsert_provider_account_config,
};
use sinomo_runtime::config::{
    ConfigClient, ConfigClusterMode, ConfigOperationalErrorPresentation, ConfigSchema, ConfigStore,
    ConfigValueSource, ConfigValueType, ConfigWriteTarget,
};
use sinomo_runtime::local::SinomoDataDir;

/// How a config value is edited in the Advanced settings UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigEditKind {
    /// A boolean — rendered as a toggle, never text-edited.
    Bool,
    /// A free-form string — edited as raw text.
    Text,
    /// A number — edited as text and parsed as JSON (i64/u64/f64).
    Number,
    /// A list / object / arbitrary JSON — edited as a JSON string.
    Json,
}

impl ConfigEditKind {
    fn from_value_type(value_type: &ConfigValueType) -> Self {
        match value_type {
            ConfigValueType::Bool => Self::Bool,
            ConfigValueType::I64 { .. }
            | ConfigValueType::U64 { .. }
            | ConfigValueType::F64 { .. } => Self::Number,
            ConfigValueType::String { .. } => Self::Text,
            ConfigValueType::StringList
            | ConfigValueType::Object { .. }
            | ConfigValueType::Json => Self::Json,
        }
    }
}

/// One resolved configuration key.
#[derive(Clone, Debug)]
pub struct ConfigItem {
    pub key: String,
    pub owner: String,
    /// Explicit module lifecycle identity supplied by the config catalog.
    /// Settings surfaces must not infer this association from crate/owner names.
    pub module_id: Option<String>,
    pub module_label: Option<String>,
    pub module_description: Option<String>,
    pub operational_error: Option<ConfigOperationalErrorPresentation>,
    pub description: String,
    pub value: String,
    pub source: &'static str,
    /// Human-readable authority/synchronization scope declared by the catalog.
    pub scope: &'static str,
    pub node_scoped: bool,
    /// `Some` when the value is a boolean (rendered as a toggle).
    pub bool_value: Option<bool>,
    /// How the value is edited in the Advanced editor.
    pub edit_kind: ConfigEditKind,
    /// The full (non-elided) editable representation seeded into the inline editor.
    pub edit_value: String,
    /// Full resolved value used to seed schema-driven, whole-definition drafts.
    pub raw_value: Value,
    /// Optional structured schema declared by the owner crate/module.
    pub schema: Option<ConfigSchema>,
    /// Catalog intent for operational documents that may be inspected but not
    /// edited from the user-facing settings surface.
    pub read_only: bool,
}

impl ConfigItem {
    pub fn update_value(&mut self, value: Value) {
        self.bool_value = value.as_bool();
        self.edit_value = editable_repr(self.edit_kind, &value);
        self.value = compact(&value);
        self.raw_value = value;
    }
}

/// Build the config registry/store the app knows about (mirrors the CLI wiring).
#[cfg(any(test, target_os = "android"))]
pub fn build_config_store() -> Result<ConfigStore, String> {
    let data_dir = sinomo_runtime::local::SinomoDataDir::from_env_or_home()
        .map_err(|e| format!("resolve product data directory: {e}"))?;
    build_config_store_for_data_dir(&data_dir)
}

#[cfg(any(test, target_os = "android"))]
fn build_config_store_for_data_dir(data_dir: &SinomoDataDir) -> Result<ConfigStore, String> {
    let builder = sinomo_runtime::config::ConfigRegistry::builder();
    let builder = sinomo_runtime::module::register_config_definitions(builder)
        .map_err(|e| format!("module config: {e}"))?;
    let cluster_initialized = sinomo_runtime::network::ClusterPaths::new(data_dir)
        .state
        .exists();
    let catalog = sinomo_product_profile::base_component_catalog(
        data_dir,
        sinomo_product_profile::ProductComponentProfile::embedded(cluster_initialized),
    )
    .map_err(|e| format!("build embedded product component catalog: {e}"))?;
    let builder = catalog
        .register_config_definitions(builder)
        .map_err(|e| format!("product component config: {e}"))?;
    let builder =
        sinomo_lm::register_config_definitions(builder).map_err(|e| format!("lm config: {e:?}"))?;
    Ok(ConfigStore::new(builder.build()))
}

/// Resolve every known config key through the config client.
pub fn resolve_items(client: &dyn ConfigClient) -> Vec<ConfigItem> {
    resolve_items_for_scope(client, false).unwrap_or_default()
}

/// A failed target read must not become an editable null/default value.
pub fn resolve_node_items(client: &dyn ConfigClient) -> Result<Vec<ConfigItem>, String> {
    resolve_items_for_scope(client, true)
}

fn resolve_items_for_scope(
    client: &dyn ConfigClient,
    node_only: bool,
) -> Result<Vec<ConfigItem>, String> {
    let mut definitions = client.catalog(None).map_err(|error| error.to_string())?;
    definitions.sort_by(|a, b| a.key.as_str().cmp(b.key.as_str()));

    let mut items = Vec::new();
    for def in definitions {
        if node_only
            && !matches!(
                def.cluster_mode,
                ConfigClusterMode::LocalOnly | ConfigClusterMode::LocalOverrideCluster
            )
        {
            continue;
        }
        let key = def.key.as_str().to_string();
        let (value, source) = match client.get(&key) {
            Ok(resolution) => (resolution.value, source_label(resolution.source)),
            // Older RPC clients carry the owner's MissingValue error as text.
            // This exact absence is distinct from a failed remote read.
            Err(error)
                if def.default_value.is_none()
                    && error.to_string().ends_with(&format!(
                        "missing config value for `{key}` and no default is registered"
                    )) =>
            {
                (Value::Null, "unset")
            }
            Err(error) if node_only => {
                return Err(format!(
                    "could not read {key} on the selected node: {error}"
                ));
            }
            Err(_) => (Value::Null, "unset"),
        };
        let bool_value = value.as_bool();
        let edit_kind = ConfigEditKind::from_value_type(&def.value_type);
        let edit_value = editable_repr(edit_kind, &value);
        items.push(ConfigItem {
            key,
            owner: def.owner.clone(),
            module_id: def.module_id.clone(),
            module_label: def.module_label.clone(),
            module_description: def.module_description.clone(),
            operational_error: def.operational_error.clone(),
            description: def.description.clone(),
            value: compact(&value),
            source,
            scope: scope_label(def.cluster_mode),
            node_scoped: matches!(
                def.cluster_mode,
                ConfigClusterMode::LocalOnly | ConfigClusterMode::LocalOverrideCluster
            ),
            bool_value,
            edit_kind,
            edit_value,
            raw_value: value,
            schema: def.schema.clone(),
            read_only: def.read_only,
        });
    }
    Ok(items)
}

/// The full, editable representation of a value for the inline editor (no elision): raw text for
/// strings, the number literal for numbers, compact JSON for everything else.
fn editable_repr(kind: ConfigEditKind, value: &Value) -> String {
    match kind {
        ConfigEditKind::Bool => String::new(),
        ConfigEditKind::Text => value.as_str().unwrap_or_default().to_string(),
        ConfigEditKind::Number => match value {
            Value::Null => String::new(),
            other => other.to_string(),
        },
        ConfigEditKind::Json => match value {
            Value::Null => String::new(),
            other => serde_json::to_string(other).unwrap_or_default(),
        },
    }
}

/// Write an edited config value. `raw` is parsed per `kind` (string verbatim, otherwise JSON) and
/// written with `Auto` target so the service routes it to the cluster or local layer.
pub fn set_value(
    client: &dyn ConfigClient,
    key: &str,
    kind: ConfigEditKind,
    raw: &str,
) -> Result<(), String> {
    let value = match kind {
        ConfigEditKind::Bool => Value::Bool(raw.trim().eq_ignore_ascii_case("true")),
        ConfigEditKind::Text => Value::String(raw.to_string()),
        ConfigEditKind::Number | ConfigEditKind::Json => {
            serde_json::from_str(raw.trim()).map_err(|e| format!("invalid value: {e}"))?
        }
    };
    client
        .set(key, value, ConfigWriteTarget::Auto)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Toggle a boolean config key. The write target is `Auto`, so the service routes it to the
/// cluster or local layer per the key's definition.
pub fn set_bool(client: &dyn ConfigClient, key: &str, value: bool) -> Result<(), String> {
    client
        .set(key, Value::Bool(value), ConfigWriteTarget::Auto)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The provider accounts offered in the chat composer: exactly the accounts configured and
/// enabled in the cluster's `lm.providers` configuration (resolved cluster-over-local,
/// the same registry the Settings tab reads). Returns an empty list when the cluster
/// has no providers configured. Each catalog starts with its effective default and includes
/// offline suggestions, per-model settings and the last account-specific discovery.
pub fn cluster_provider_summaries(client: &dyn ConfigClient) -> Vec<ProviderSummary> {
    let Some(config) = load_provider_config(client) else {
        return Vec::new();
    };

    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    for account in config.accounts.iter().filter(|account| account.enabled) {
        let provider =
            normalize_model_provider(&account.provider).unwrap_or_else(|| account.provider.clone());
        *counts.entry(provider).or_default() += 1;
    }

    let health = load_provider_health(client);
    let mut summaries: Vec<ProviderSummary> = Vec::new();
    for account in config.accounts.iter().filter(|account| account.enabled) {
        let provider =
            normalize_model_provider(&account.provider).unwrap_or_else(|| account.provider.clone());
        let account_name = normalize_provider_account_name(Some(&account.account));
        if sinomo_lm::TaskDelegate::for_provider(&provider).is_some() {
            continue;
        }
        let mut models = vec![sinomo_runtime::api::lm::effective_model_name(
            &provider,
            account
                .default_model
                .as_deref()
                .filter(|m| !m.trim().is_empty())
                .unwrap_or(sinomo_runtime::api::lm::PROVIDER_DEFAULT_MODEL),
        )];
        let stored = health
            .accounts
            .get(&provider_health_account_key(&provider, &account_name));
        models.push(provider_default_model(&provider));
        models.extend(sinomo_lm::provider_known_model_ids(&provider));
        models.extend(
            account
                .model_options
                .iter()
                .map(|entry| entry.model.clone()),
        );
        models.extend(
            stored
                .into_iter()
                .flat_map(|snapshot| snapshot.models.iter().cloned()),
        );
        let mut seen = std::collections::HashSet::new();
        models.retain(|m| !m.trim().is_empty() && seen.insert(m.clone()));
        summaries.push(ProviderSummary {
            shared_account_id: account.node_account.as_ref().map(|s| s.id.clone()),
            id: provider.clone(),
            account: account_name.clone(),
            name: provider_account_display_name(
                &provider,
                &account_name,
                counts.get(&provider).copied().unwrap_or(0),
            ),
            models,
            capabilities: provider_capabilities(&provider),
        });
    }
    summaries
}

#[cfg(test)]
mod tests {
    fn fixture_vault_reference(name: &str) -> String {
        sinomo_runtime::api::vault::ItemRef {
            item: sinomo_runtime::core::Id::derived("vault-test-account", name.as_bytes()),
            owner_key: [5; 32],
        }
        .encode()
    }

    use super::*;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use sinomo_runtime::config::LocalConfigClient;
    use sinomo_runtime::local::SinomoDataDir;

    #[test]
    fn node_config_reads_distinguish_unset_values_from_transport_failures() {
        use sinomo_runtime::config::{
            ConfigDefinition, ConfigError, ConfigResolution, ConfigWriteResult,
        };
        struct Client {
            missing: bool,
            default: bool,
        }
        impl ConfigClient for Client {
            fn catalog(&self, _: Option<&str>) -> Result<Vec<ConfigDefinition>, ConfigError> {
                let mut definition = ConfigDefinition::new(
                    "test.node",
                    "test",
                    ConfigValueType::Bool,
                    "Node setting",
                    ConfigClusterMode::LocalOnly,
                )?;
                if self.default {
                    definition = definition.with_default(&false)?;
                }
                Ok(vec![definition])
            }
            fn get(&self, _: &str) -> Result<ConfigResolution, ConfigError> {
                Err(ConfigError::Client {
                    detail: if self.missing {
                        "daemon request failed: missing config value for `test.node` and no default is registered".into()
                    } else {
                        "connection reset".into()
                    },
                })
            }
            fn set(
                &self,
                _: &str,
                _: Value,
                _: ConfigWriteTarget,
            ) -> Result<ConfigWriteResult, ConfigError> {
                panic!("resolving settings must not write them")
            }
        }
        let unset = resolve_node_items(&Client {
            missing: true,
            default: false,
        })
        .unwrap();
        assert_eq!(unset[0].source, "unset");
        assert_eq!(unset[0].raw_value, Value::Null);
        assert!(
            resolve_node_items(&Client {
                missing: false,
                default: false
            })
            .is_err()
        );
        assert!(
            resolve_node_items(&Client {
                missing: true,
                default: true
            })
            .is_err()
        );
    }

    fn test_client(name: &str) -> (LocalConfigClient, std::path::PathBuf) {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "sinomo-app-config-{name}-{}-{stamp}",
            std::process::id()
        ));
        let data_dir = SinomoDataDir::new(root.clone());
        let store = Arc::new(build_config_store_for_data_dir(&data_dir).expect("config store"));
        (LocalConfigClient::new(store, data_dir, None), root)
    }

    #[cfg(not(windows))]
    #[test]
    fn app_fallback_registry_includes_sifs_mount_config_and_read_only_status() {
        let root = sinomo_testdir::TestDir::new("app-fallback-mount-catalog");
        let store = build_config_store_for_data_dir(&SinomoDataDir::new(&root))
            .expect("isolated config store");
        let mount = store
            .registry()
            .get(sinomo_runtime::dfs::SIFS_MOUNT_CONFIG_KEY)
            .expect("SIFS mount config definition");
        assert_eq!(mount.cluster_mode, ConfigClusterMode::LocalOnly);
        assert!(!mount.read_only);
        assert!(mount.schema.is_some());
        let expected_module_id = sinomo_runtime::dfs::sifs_mount_settings_module_id();
        assert_eq!(
            mount.module_id.as_deref(),
            Some(expected_module_id.as_str()),
            "the generic module settings UI must place the mount editor on the active platform adapter card"
        );

        let status = store
            .registry()
            .get(sinomo_runtime::dfs::SIFS_MOUNT_STATUS_CONFIG_KEY)
            .expect("SIFS mount status definition");
        assert_eq!(status.cluster_mode, ConfigClusterMode::LocalOnly);
        assert!(status.read_only);
        assert!(status.schema.is_some());
        assert_eq!(status.module_id, mount.module_id);
    }

    #[cfg(windows)]
    #[test]
    fn app_fallback_registry_requires_an_installed_windows_mount_provider() {
        let root = sinomo_testdir::TestDir::new("app-fallback-no-mount-provider");
        let store = build_config_store_for_data_dir(&SinomoDataDir::new(&root))
            .expect("isolated config store");
        for key in [
            sinomo_runtime::dfs::SIFS_MOUNT_CONFIG_KEY,
            sinomo_runtime::dfs::SIFS_MOUNT_STATUS_CONFIG_KEY,
        ] {
            assert!(
                store.registry().get(key).is_err(),
                "Windows mount settings must be contributed by an installed adapter"
            );
        }
    }

    #[test]
    fn app_fallback_registry_discovers_nfs_module_ui_from_surfaces() {
        let root = sinomo_testdir::TestDir::new("app-fallback-nfs-catalog");
        let store = build_config_store_for_data_dir(&SinomoDataDir::new(&root))
            .expect("isolated config store");
        let config = store
            .registry()
            .get(sinomo_runtime::dfs_nfs::NFS_MOUNT_CONFIG_KEY)
            .expect("NFS config definition");
        assert_eq!(
            config.module_id.as_deref(),
            Some(sinomo_runtime::dfs_nfs::nfs_module_id().as_str())
        );
        assert_eq!(
            config.module_label.as_deref(),
            Some(sinomo_runtime::dfs_nfs::NFS_MODULE_LABEL)
        );
        let status = store
            .registry()
            .get(sinomo_runtime::dfs_nfs::NFS_MOUNT_STATUS_CONFIG_KEY)
            .expect("NFS status definition");
        assert!(status.read_only);
        assert!(status.operational_error.is_some());
    }

    #[test]
    fn provider_config_supports_multiple_accounts_for_same_provider() {
        let (client, _root) = test_client("multiple-accounts");

        add_provider_account(
            &client,
            "openai",
            "work",
            &fixture_vault_reference("sk-work"),
            "gpt-5",
            "",
        )
        .expect("add work account");
        add_provider_account(
            &client,
            "openai",
            "personal",
            &fixture_vault_reference("sk-personal"),
            "gpt-5-mini",
            "",
        )
        .expect("add personal account");

        let config = load_provider_config(&client).expect("provider config");
        assert_eq!(config.accounts.len(), 2);
        assert!(config.accounts.iter().any(|account| {
            account.provider == "openai"
                && account.account == "work"
                && account.api_key.is_none()
                && account.credential_ref.as_deref()
                    == Some(fixture_vault_reference("sk-work").as_str())
        }));
        assert!(config.accounts.iter().any(|account| {
            account.provider == "openai"
                && account.account == "personal"
                && account.api_key.is_none()
                && account.credential_ref.as_deref()
                    == Some(fixture_vault_reference("sk-personal").as_str())
        }));

        let forms = provider_forms(&client);
        assert_eq!(forms.len(), 2);
        assert!(forms.iter().any(|form| form.account == "work"));
        assert!(forms.iter().any(|form| form.account == "personal"));

        let summaries = cluster_provider_summaries(&client);
        assert_eq!(summaries.len(), 2);
        assert!(summaries.iter().any(|summary| {
            summary.id == "openai" && summary.account == "work" && summary.name.contains("work")
        }));
        assert!(summaries.iter().any(|summary| {
            summary.id == "openai"
                && summary.account == "personal"
                && summary.name.contains("personal")
        }));
    }

    #[test]
    fn legacy_codex_credentials_create_the_initial_provider_account() {
        let (client, root) = test_client("legacy-codex-account");
        let data_dir = SinomoDataDir::new(root);
        let credentials = data_dir.provider_credentials_file(CODEX_PROVIDER_ID);
        std::fs::create_dir_all(credentials.parent().expect("credential parent"))
            .expect("create credential parent");
        std::fs::write(&credentials, b"legacy-codex-token-document")
            .expect("write legacy credential marker");

        assert!(
            migrate_legacy_device_login_provider_accounts(&client, &data_dir)
                .expect("migrate provider account")
        );
        let config = load_provider_config(&client).expect("migrated provider config");
        assert_eq!(config.default_provider.as_deref(), Some(CODEX_PROVIDER_ID));
        assert_eq!(
            config.default_account.as_deref(),
            Some(DEFAULT_PROVIDER_ACCOUNT)
        );
        assert!(config.accounts.iter().any(|account| {
            account.provider == CODEX_PROVIDER_ID
                && account.account == DEFAULT_PROVIDER_ACCOUNT
                && account.enabled
                && account.api_key.is_none()
        }));
        assert_eq!(cluster_provider_summaries(&client).len(), 1);
    }

    #[test]
    fn explicit_empty_provider_config_is_not_repopulated_from_credentials() {
        let (client, root) = test_client("explicit-empty-provider-config");
        let data_dir = SinomoDataDir::new(root);
        let credentials = data_dir.provider_credentials_file(CODEX_PROVIDER_ID);
        std::fs::create_dir_all(credentials.parent().expect("credential parent"))
            .expect("create credential parent");
        std::fs::write(&credentials, b"retained-codex-token-document")
            .expect("write retained credential marker");
        write_provider_config(&client, &ModelConfig::default())
            .expect("write explicit empty provider config");

        assert!(
            !migrate_legacy_device_login_provider_accounts(&client, &data_dir)
                .expect("respect explicit provider config")
        );
        assert!(
            load_provider_config(&client)
                .expect("explicit provider config")
                .accounts
                .is_empty()
        );
    }

    #[test]
    fn codex_context_limits_persist_and_validate_known_model_bounds() {
        let (client, _root) = test_client("codex-context-limits");
        add_provider_account(
            &client,
            CODEX_PROVIDER_ID,
            DEFAULT_PROVIDER_ACCOUNT,
            "",
            sinomo_runtime::api::lm::CODEX_DEFAULT_MODEL,
            "",
        )
        .expect("add Codex account");

        set_provider_max_context_tokens(
            &client,
            CODEX_PROVIDER_ID,
            DEFAULT_PROVIDER_ACCOUNT,
            "872000",
        )
        .expect("save long context cap");
        set_provider_auto_compact_token_limit(
            &client,
            CODEX_PROVIDER_ID,
            DEFAULT_PROVIDER_ACCOUNT,
            "750000",
        )
        .expect("save compaction threshold");

        set_provider_effort(
            &client,
            CODEX_PROVIDER_ID,
            DEFAULT_PROVIDER_ACCOUNT,
            reasoning_effort_index(Some("ultra")),
        )
        .expect("save ultra selection");
        let form = provider_forms(&client).pop().expect("provider form");
        assert_eq!(form.reasoning_effort.as_deref(), Some("ultra"));
        assert!(form.known_models.iter().any(|model| model == "gpt-6-astra"));
        assert_eq!(form.max_context_tokens, Some(872_000));
        assert_eq!(form.auto_compact_token_limit, Some(750_000));
        assert!(
            set_provider_max_context_tokens(
                &client,
                CODEX_PROVIDER_ID,
                DEFAULT_PROVIDER_ACCOUNT,
                "900000",
            )
            .is_err()
        );
        assert!(
            set_provider_auto_compact_token_limit(
                &client,
                CODEX_PROVIDER_ID,
                DEFAULT_PROVIDER_ACCOUNT,
                "1000001",
            )
            .is_err()
        );
    }

    #[test]
    fn linked_accounts_have_one_settings_card_and_only_inference_accounts_enter_chat() {
        use sinomo_runtime::core::Id;
        let (client, _root) = test_client("linked-provider-cards");
        let model_account = Id::generate();
        let provider = |provider: &str, id: Id| {
            serde_json::json!({
                "provider":provider,"account":"work","node_account":{
                    "id":id,"nodes":{
                        (Id::generate().to_string()):{"binding":Id::generate(),"member_key":"a","identity_observed":false},
                        (Id::generate().to_string()):{"binding":Id::generate(),"member_key":"b","identity_observed":false}
                    }
                }
            })
        };
        client.set(sinomo_lm::LM_PROVIDER_CONFIG_KEY,serde_json::json!({"accounts":[provider("ollama",model_account.clone()),provider("agy",Id::generate())]}),ConfigWriteTarget::Auto).unwrap();
        let forms = provider_forms(&client);
        assert_eq!(forms.len(), 2);
        assert!(
            forms
                .iter()
                .all(|f| f.node_account.as_ref().unwrap().nodes.len() == 2)
        );
        let picker = cluster_provider_summaries(&client);
        assert_eq!(picker.len(), 1);
        assert_eq!(picker[0].shared_account_id, Some(model_account));
    }

    #[test]
    fn provider_forms_include_complete_known_model_catalogs() {
        let (client, _root) = test_client("known-models");
        add_provider_account(
            &client,
            "deepseek",
            "default",
            &fixture_vault_reference("sk-test"),
            sinomo_runtime::api::lm::DEEPSEEK_DEFAULT_MODEL,
            "",
        )
        .expect("add provider");

        let form = provider_forms(&client).pop().expect("provider form");
        assert_eq!(
            form.known_models,
            vec![
                sinomo_runtime::api::lm::DEEPSEEK_DEFAULT_MODEL.to_string(),
                sinomo_lm::DEEPSEEK_V4_PRO_MODEL.to_string()
            ]
        );
    }

    #[test]
    fn local_responses_providers_need_no_api_key_and_are_visible_to_the_app() {
        let (client, _root) = test_client("local-responses");

        for provider in [OLLAMA_PROVIDER_ID, LM_STUDIO_PROVIDER_ID] {
            add_provider_account(
                &client,
                provider,
                DEFAULT_PROVIDER_ACCOUNT,
                "",
                &provider_default_model(provider),
                "",
            )
            .expect("add local Responses provider");
        }

        let forms = provider_forms(&client);
        for provider in [OLLAMA_PROVIDER_ID, LM_STUDIO_PROVIDER_ID] {
            let form = forms
                .iter()
                .find(|form| form.provider == provider)
                .expect("local provider form");
            assert!(!provider_requires_api_key(&form.provider));
            assert!(!form.uses_device_login);
            assert!(form.signed_in);
            assert!(!form.has_api_key);
        }
        assert_eq!(provider_display_name(OLLAMA_PROVIDER_ID), "Ollama");
        assert_eq!(provider_display_name(LM_STUDIO_PROVIDER_ID), "LM Studio");
        assert!(
            load_provider_config(&client)
                .expect("provider config")
                .accounts
                .iter()
                .all(|account| account.api_key.is_none())
        );
    }

    #[test]
    fn resolved_config_items_include_declared_schema() {
        let (client, _root) = test_client("schema-catalog");
        let items = resolve_items(&client);
        let item = items
            .iter()
            .find(|item| item.key == sinomo_runtime::module::MODULE_NODE_CONFIG_KEY)
            .expect("module node config");
        let schema = item.schema.as_ref().expect("module config schema");
        assert!(!item.scope.is_empty(), "catalog scope should reach the UI");
        assert_eq!(schema.name, "ModuleRuntimeConfig");
        assert!(matches!(
            &schema.value,
            sinomo_runtime::config::ConfigSchemaValue::Object { fields, .. }
                if fields.iter().any(|field| field.name == "modules")
        ));
    }

    #[test]
    fn disabling_one_provider_account_keeps_other_accounts_available() {
        let (client, _root) = test_client("disable-one-account");
        add_provider_account(
            &client,
            "openai",
            "work",
            &fixture_vault_reference("sk-work"),
            "gpt-5",
            "",
        )
        .expect("add work account");
        add_provider_account(
            &client,
            "openai",
            "personal",
            &fixture_vault_reference("sk-personal"),
            "gpt-5-mini",
            "",
        )
        .expect("add personal account");

        set_provider_enabled(&client, "openai", "work", false).expect("disable work");

        let summaries = cluster_provider_summaries(&client);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].account, "personal");
    }

    #[test]
    fn removing_one_provider_account_keeps_other_accounts_available() {
        let (client, _root) = test_client("remove-one-account");
        add_provider_account(
            &client,
            "openai",
            "work",
            &fixture_vault_reference("sk-work"),
            "gpt-5",
            "",
        )
        .expect("add work account");
        add_provider_account(
            &client,
            "openai",
            "personal",
            &fixture_vault_reference("sk-personal"),
            "gpt-5-mini",
            "",
        )
        .expect("add personal account");

        remove_provider_account(&client, "openai", "work").expect("remove work account");

        let config = load_provider_config(&client).expect("provider config");
        assert_eq!(config.accounts.len(), 1);
        assert_eq!(config.accounts[0].account, "personal");
        assert!(config.accounts[0].api_key.is_none());
        assert_eq!(
            config.accounts[0].credential_ref.as_deref(),
            Some(fixture_vault_reference("sk-personal").as_str())
        );

        let summaries = cluster_provider_summaries(&client);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].account, "personal");
    }

    #[test]
    fn deepseek_setup_persists_only_a_vault_reference() {
        let (client, _root) = test_client("vault-provider-binding");
        assert!(
            add_provider_account(
                &client,
                "deepseek",
                "work",
                "synthetic-inline-key",
                "deepseek-v4-flash",
                ""
            )
            .is_err()
        );
        let reference = sinomo_runtime::api::vault::ItemRef {
            item: sinomo_runtime::core::Id::generate(),
            owner_key: [4; 32],
        }
        .encode();
        add_provider_account(
            &client,
            "deepseek",
            "work",
            &reference,
            "deepseek-v4-flash",
            "",
        )
        .unwrap();
        assert!(set_provider_api_key(&client, "deepseek", "work", "synthetic-inline-key").is_err());
        let model = load_provider_config(&client).unwrap();
        assert_eq!(
            model.accounts[0].credential_ref.as_deref(),
            Some(reference.as_str())
        );
        assert!(model.accounts[0].api_key.is_none());
    }

    #[test]
    fn removing_default_provider_account_repairs_defaults() {
        let (client, _root) = test_client("remove-default-account");
        add_provider_account(
            &client,
            "openai",
            "work",
            &fixture_vault_reference("sk-work"),
            "gpt-5",
            "",
        )
        .expect("add work account");
        add_provider_account(
            &client,
            "deepseek",
            "default",
            &sinomo_runtime::api::vault::ItemRef {
                item: sinomo_runtime::core::Id::generate(),
                owner_key: [3; 32],
            }
            .encode(),
            "deepseek-v4-flash",
            "",
        )
        .expect("add deepseek account");

        set_provider_chat_default(&client, "openai", "work").unwrap();
        remove_provider_account(&client, "openai", "work").expect("remove default account");

        let config = load_provider_config(&client).expect("provider config");
        assert_eq!(config.accounts.len(), 1);
        assert!(config.default_provider.is_none());
        let selected = provider_forms(&client)
            .into_iter()
            .find(|a| a.chat_default_model.is_some())
            .unwrap();
        assert_eq!(
            (
                selected.provider.as_str(),
                selected.account.as_str(),
                selected.default_model.as_str()
            ),
            ("deepseek", "default", "deepseek-v4-flash")
        );
    }

    #[test]
    fn setting_provider_chat_default_updates_account_and_model() {
        let (client, _root) = test_client("set-chat-default-account");
        add_provider_account(
            &client,
            "openai",
            "work",
            &fixture_vault_reference("sk-work"),
            "gpt-5",
            "",
        )
        .expect("add work account");
        add_provider_account(
            &client,
            "openai",
            "personal",
            &fixture_vault_reference("sk-personal"),
            "gpt-5-mini",
            "",
        )
        .expect("add personal account");

        set_provider_chat_default(&client, "openai", "personal")
            .expect("set personal as chat default");

        let config = load_provider_config(&client).expect("provider config");
        assert_eq!(config.default_provider.as_deref(), Some("openai"));
        assert_eq!(config.default_account.as_deref(), Some("personal"));
        assert_eq!(config.default_model.as_deref(), Some("gpt-5-mini"));

        let forms = provider_forms(&client);
        assert!(forms.iter().any(|form| {
            form.account == "personal" && form.default_model == "gpt-5-mini" && form.chat_default_model.is_some()
        }));
        assert!(
            forms
                .iter()
                .any(|form| form.account == "work" && !form.chat_default_model.is_some())
        );
    }

    #[test]
    fn provider_options_round_trip_through_settings_helpers() {
        let (client, _root) = test_client("provider-options");
        add_provider_account(
            &client,
            "anthropic",
            "default",
            &fixture_vault_reference("sk-test"),
            "claude-sonnet-4-20250514",
            "",
        )
        .expect("add provider");

        set_provider_effort(&client, "anthropic", "default", 4).expect("effort");
        set_provider_reasoning_budget(&client, "anthropic", "default", "8192").expect("budget");
        set_provider_text_verbosity(&client, "anthropic", "default", 2).expect("verbosity");
        set_provider_vendor_options(
            &client,
            "anthropic",
            "default",
            r#"{"metadata.trace":"enabled"}"#,
        )
        .expect("vendor options");

        let form = provider_forms(&client).pop().expect("provider form");
        assert_eq!(form.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(form.reasoning_budget_tokens, Some(8192));
        assert_eq!(form.text_verbosity.as_deref(), Some("medium"));
        assert_eq!(form.vendor_options, r#"{"metadata.trace":"enabled"}"#);
    }

    #[test]
    fn provider_health_persists_across_config_clients_and_can_be_invalidated() {
        let (client, root) = test_client("provider-health-persistence");
        let key = provider_health_account_key("openai", "work");
        let snapshot = LanguageModelProviderHealthSnapshot {
            provider: "openai".to_string(),
            account: "work".to_string(),
            checked_at_unix: 1_700_000_000,
            last_verified_at_unix: Some(1_700_000_000),
            healthy: true,
            error: None,
            models: vec!["gpt-5".to_string()],
            model_discovery_error: None,
            usage: None,
            usage_error: Some("usage unavailable".to_string()),
            stale: false,
        };
        let mut health = LanguageModelProviderHealthConfig::default();
        health.accounts.insert(key.clone(), snapshot);

        write_provider_health(&client, &health).expect("persist health");
        mark_provider_health_stale(&client, "openai", "work").expect("invalidate health");

        let store = Arc::new(build_config_store().expect("config store"));
        let reloaded_client = LocalConfigClient::new(store, SinomoDataDir::new(root.clone()), None);
        let reloaded = load_provider_health(&reloaded_client);
        let snapshot = reloaded.accounts.get(&key).expect("persisted health");

        assert!(snapshot.healthy);
        assert!(snapshot.stale);
        assert_eq!(snapshot.last_verified_at_unix, Some(1_700_000_000));
        assert_eq!(snapshot.models, ["gpt-5"]);
        assert_eq!(snapshot.usage_error.as_deref(), Some("usage unavailable"));

        remove_provider_health(&reloaded_client, "openai", "work").expect("remove health");
        assert!(load_provider_health(&reloaded_client).accounts.is_empty());
    }
}

/// Resolve the `lm.providers` config object into a `ModelConfig` via the client.
/// Returns `None` when unset or unparsable.
pub fn load_provider_config(client: &dyn ConfigClient) -> Option<ModelConfig> {
    let resolution = client.get(LM_PROVIDER_CONFIG_KEY).ok()?;
    serde_json::from_value(resolution.value).ok()
}

/// Upgrade pre-account OAuth setup into the authoritative `lm.providers` document.
///
/// Older Codex and GitHub Copilot authentication flows wrote only a node-local token file. Once
/// provider accounts became explicit, those installations looked signed in but Chat had no
/// enabled account to select. Migrate only while the resolved provider document still comes from
/// the schema default; an explicitly empty local or cluster document represents operator intent
/// and must never be repopulated from leftover credentials.
pub fn migrate_legacy_device_login_provider_accounts(
    client: &dyn ConfigClient,
    data_dir: &SinomoDataDir,
) -> Result<bool, String> {
    let resolution = client
        .get(LM_PROVIDER_CONFIG_KEY)
        .map_err(|error| error.to_string())?;
    if resolution.source != ConfigValueSource::Default {
        return Ok(false);
    }
    let mut config: ModelConfig =
        serde_json::from_value(resolution.value).map_err(|error| error.to_string())?;
    if !config.accounts.is_empty() {
        return Ok(false);
    }

    let providers = [GITHUB_COPILOT_PROVIDER_ID, CODEX_PROVIDER_ID]
        .into_iter()
        .filter(|provider| {
            std::fs::metadata(data_dir.provider_credentials_file(provider))
                .is_ok_and(|metadata| metadata.len() > 0)
        })
        .collect::<Vec<_>>();
    let Some(default_provider) = providers.first().copied() else {
        return Ok(false);
    };

    for provider in providers {
        upsert_provider_account_config(
            &mut config,
            ProviderAccountConfig {
                login_identity: None,
                node_account: None,
                provider: provider.to_string(),
                account: DEFAULT_PROVIDER_ACCOUNT.to_string(),
                default_model: None,
                api_base_url: None,
                credential_ref: None,
                api_key: None,
                enabled: true,
                options: LanguageModelProviderOptions::default(),
                model_options: Vec::new(),
            },
        )
        .map_err(|error| error.to_string())?;
    }
    config.default_provider = Some(default_provider.to_string());
    config.default_account = Some(DEFAULT_PROVIDER_ACCOUNT.to_string());
    config.default_model = None;
    write_provider_config(client, &config)?;
    Ok(true)
}

/// A human-friendly label for a provider id (falls back to the id itself).
pub fn provider_display_name(id: &str) -> String {
    match sinomo_runtime::api::lm::model_transport_id(id) {
        "claude" => "Claude",
        "anthropic" => "Anthropic",
        "openai" => "OpenAI",
        "gemini" => "Google Gemini",
        "deepseek" => "DeepSeek",
        "nvidia" => "NVIDIA",
        "grok" => "Grok (xAI)",
        "kimi" => "Kimi (Moonshot)",
        "openrouter" => "OpenRouter",
        "qwen" => "Qwen",
        "zai" => "Z.ai",
        "agy" => "Antigravity (task delegation)",
        "codex-agent" => "Codex (task delegation)",
        "claude-code-agent" => "Claude Code (task delegation)",
        "codex" => "Codex",
        "github-copilot" => "GitHub Copilot",
        OLLAMA_PROVIDER_ID => "Ollama",
        LM_STUDIO_PROVIDER_ID => "LM Studio",
        other => other,
    }
    .to_string()
}

#[cfg(all(not(test), not(target_os = "android")))]
pub fn build_config_store() -> Result<ConfigStore, String> {
    // A disconnected desktop frontend has no authority-owning implementation
    // catalog. Once a daemon is connected, RemoteConfigClient supplies the
    // complete live schema.
    Ok(ConfigStore::new(
        sinomo_runtime::config::ConfigRegistry::builder().build(),
    ))
}

pub fn provider_capabilities(provider: &str) -> ProviderCapabilities {
    let capabilities = sinomo_lm::provider_capabilities(provider);
    ProviderCapabilities {
        task_delegation: capabilities.task_delegation,
        responses_http: capabilities.responses_http,
        responses_websocket: capabilities.responses_websocket,
        realtime_websocket: capabilities.realtime_websocket,
        realtime_webrtc: capabilities.realtime_webrtc,
        web_search: capabilities.web_search,
        image_generation: capabilities.image_generation,
        image_editing: capabilities.image_editing,
        transcription: capabilities.transcription,
        local_model_management: capabilities.local_model_management,
        mcp: capabilities.mcp,
    }
}

pub fn provider_default_model(id: &str) -> String {
    normalize_model_provider(id)
        .map(|provider| {
            sinomo_runtime::api::lm::effective_model_name(
                &provider,
                sinomo_runtime::api::lm::PROVIDER_DEFAULT_MODEL,
            )
        })
        .unwrap_or_default()
}

fn provider_account_display_name(provider: &str, account: &str, provider_count: usize) -> String {
    let provider_name = provider_display_name(provider);
    if provider_count > 1 || account != DEFAULT_PROVIDER_ACCOUNT {
        format!("{provider_name} ({account})")
    } else {
        provider_name
    }
}

/// The providers shown in the Providers settings form. Some use API keys; `codex` and
/// `github-copilot` use OAuth device login, while local Responses runtimes need no credential.
pub const CONFIGURABLE_PROVIDERS: &[&str] = &[
    "anthropic",
    "openai",
    "gemini",
    "agy",
    "deepseek",
    "nvidia",
    "grok",
    "kimi",
    "openrouter",
    "qwen",
    "zai",
    "codex",
    "github-copilot",
    "claude",
    OLLAMA_PROVIDER_ID,
    LM_STUDIO_PROVIDER_ID,
    sinomo_lm::CLAUDE_DELEGATE_ID,
    sinomo_lm::CODEX_DELEGATE_ID,
];

pub fn provider_requires_api_key(provider: &str) -> bool {
    let Some(provider) = normalize_model_provider(provider) else {
        return true;
    };
    sinomo_lm::TaskDelegate::for_provider(&provider).is_none()
        && provider != OLLAMA_PROVIDER_ID
        && provider != LM_STUDIO_PROVIDER_ID
        && provider != "claude"
        && !provider_uses_device_login(&provider)
}

pub fn provider_uses_device_login(provider: &str) -> bool {
    matches!(provider, "codex" | "github-copilot")
}

/// A provider's editable configuration, flattened for the Settings UI.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderForm {
    pub node_account: Option<sinomo_runtime::api::lm::NodeProviderAccount>,
    /// Public binding. The private item label stays on a protected surface.
    pub credential_ref: Option<String>,
    pub chat_access: Option<sinomo_runtime::api::vault::provider::ChatAccess>,
    pub binding_status: Option<sinomo_runtime::api::vault::provider::BindingStatus>,
    pub provider: String,
    pub account: String,
    pub display_name: String,
    pub account_label: String,
    /// Model selected by the runtime when this account is the chat default.
    pub chat_default_model: Option<String>,
    pub enabled: bool,
    pub default_model: String,
    /// Complete built-in model options available without credential or network discovery.
    pub known_models: Vec<String>,
    pub api_base_url: String,
    /// The configured reasoning effort (e.g. "high"), or `None` for the provider default.
    pub reasoning_effort: Option<String>,
    pub reasoning_budget_tokens: Option<u32>,
    pub text_verbosity: Option<String>,
    pub max_context_tokens: Option<u32>,
    pub auto_compact_token_limit: Option<u32>,
    pub vendor_options: String,
    pub openrouter_upstreams: String,
    /// Whether reasoning effort applies to this provider/model at all.
    pub supports_reasoning: bool,
    /// Whether an API-key credential is stored for this account.
    pub has_api_key: bool,
    /// Whether this provider authenticates via OAuth device login (vs an API key).
    pub uses_device_login: bool,
    /// Whether the provider is authenticated (device-login tokens stored, or an API key set).
    pub signed_in: bool,
}

/// Build the per-account configuration forms from `lm.providers`.
pub fn provider_forms(client: &dyn ConfigClient) -> Vec<ProviderForm> {
    let config = load_provider_config(client).unwrap_or_default();
    let health = load_provider_health(client);
    let selected =
        sinomo_runtime::api::lm::configured_chat_default(Some(&config), None, Some(&health));
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    for account in &config.accounts {
        let provider =
            normalize_model_provider(&account.provider).unwrap_or_else(|| account.provider.clone());
        *counts.entry(provider).or_default() += 1;
    }

    let mut forms = Vec::new();
    for account in &config.accounts {
        let provider =
            normalize_model_provider(&account.provider).unwrap_or_else(|| account.provider.clone());
        if !CONFIGURABLE_PROVIDERS.contains(&provider.as_str()) {
            continue;
        }
        let account_name = normalize_provider_account_name(Some(&account.account));
        let default_model = account.default_model.clone().unwrap_or_default();
        let uses_device_login = provider_uses_device_login(&provider);
        let requires_api_key = provider_requires_api_key(&provider);
        let has_inline_api_key = account
            .api_key
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty());
        let has_api_key = has_inline_api_key || account.credential_ref.is_some();
        let signed_in = if let Some(shared) = &account.node_account {
            SinomoDataDir::from_env_or_home()
                .ok()
                .and_then(|data| {
                    sinomo_runtime::cluster::read_cluster_state_without_kv_cached_shared(
                        &sinomo_runtime::network::ClusterPaths::new(&data),
                    )
                    .ok()
                })
                .is_some_and(|state| shared.nodes.contains_key(&state.local_node_id))
        } else if let Some(kind) = sinomo_lm::TaskDelegate::for_provider(&provider) {
            SinomoDataDir::from_env_or_home().is_ok_and(|data| {
                sinomo_lm::native_cli::generation(&data, kind, &account_name).is_ok()
            })
        } else if uses_device_login || provider == "claude" {
            account.credential_ref.is_some()
        } else if requires_api_key {
            has_api_key
        } else {
            true
        };
        forms.push(ProviderForm {
            node_account: account.node_account.clone(),
            credential_ref: account.credential_ref.clone(),
            binding_status: None,
            chat_access: None,
            provider: provider.clone(),
            account: account_name.clone(),
            display_name: provider_account_display_name(
                &provider,
                &account_name,
                counts.get(&provider).copied().unwrap_or(0),
            ),
            account_label: if account_name == DEFAULT_PROVIDER_ACCOUNT {
                "Default".to_string()
            } else {
                account_name.clone()
            },
            chat_default_model: selected.as_ref()
                .filter(|s| s.provider == provider && s.account == account_name)
                .map(|s| s.model.clone()),
            enabled: account.enabled,
            supports_reasoning: model_supports_reasoning_effort(
                &provider,
                &sinomo_runtime::api::lm::effective_model_name(
                    &provider,
                    account
                        .default_model
                        .as_deref()
                        .unwrap_or(sinomo_runtime::api::lm::PROVIDER_DEFAULT_MODEL),
                ),
            ),
            known_models: sinomo_lm::provider_known_model_ids(&provider)
                .into_iter()
                .chain(
                    account
                        .model_options
                        .iter()
                        .map(|entry| entry.model.clone()),
                )
                .collect(),
            default_model,
            api_base_url: account.api_base_url.clone().unwrap_or_default(),
            reasoning_effort: account
                .options
                .reasoning_effort
                .map(|e| e.as_config_value().to_string()),
            reasoning_budget_tokens: account.options.reasoning_budget_tokens,
            max_context_tokens: account.options.max_context_tokens,
            auto_compact_token_limit: account.options.auto_compact_token_limit,
            text_verbosity: account
                .options
                .text_verbosity
                .map(|value| value.as_config_value().to_string()),
            openrouter_upstreams: account
                .options
                .openrouter_only()
                .map(|v| v.unwrap_or_default().join(", "))
                .unwrap_or_else(|_| {
                    account
                        .options
                        .vendor_options
                        .get(sinomo_runtime::api::lm::OPENROUTER_ONLY)
                        .cloned()
                        .unwrap_or_default()
                }),
            vendor_options: serde_json::to_string(&account.options.vendor_options)
                .unwrap_or_else(|_| "{}".to_string()),
            has_api_key,
            uses_device_login,
            signed_in: signed_in && account.credential_ref.is_none(),
        });
    }
    for form in &mut forms {
        if form.credential_ref.is_some() && chat_scope(form).is_none() {
            form.chat_access = Some(ChatAccess::Unavailable);
            form.binding_status = Some(sinomo_runtime::api::vault::provider::BindingStatus::Unavailable);
        }
    }
    forms
}

pub fn load_provider_health(client: &dyn ConfigClient) -> LanguageModelProviderHealthConfig {
    client
        .get(LM_PROVIDER_HEALTH_CONFIG_KEY)
        .ok()
        .and_then(|resolution| serde_json::from_value(resolution.value).ok())
        .unwrap_or_default()
}

fn write_provider_health(
    client: &dyn ConfigClient,
    health: &LanguageModelProviderHealthConfig,
) -> Result<(), String> {
    let value = serde_json::to_value(health).map_err(|error| error.to_string())?;
    client
        .set(
            LM_PROVIDER_HEALTH_CONFIG_KEY,
            value,
            ConfigWriteTarget::Auto,
        )
        .map(|_| ())
        .map_err(|error| error.to_string())
}

pub fn mark_provider_health_stale(
    client: &dyn ConfigClient,
    provider: &str,
    account: &str,
) -> Result<(), String> {
    let mut health = load_provider_health(client);
    if let Some(snapshot) = health
        .accounts
        .get_mut(&provider_health_account_key(provider, account))
    {
        snapshot.stale = snapshot.last_verified_at_unix.is_some();
        write_provider_health(client, &health)?;
    }
    Ok(())
}

pub fn remove_provider_health(
    client: &dyn ConfigClient,
    provider: &str,
    account: &str,
) -> Result<(), String> {
    let mut health = load_provider_health(client);
    if health
        .accounts
        .remove(&provider_health_account_key(provider, account))
        .is_some()
    {
        write_provider_health(client, &health)?;
    }
    Ok(())
}

pub fn test_provider_connection(
    data_dir: &SinomoDataDir,
    client: &dyn ConfigClient,
    provider: &str,
    account: &str,
) -> Result<LanguageModelProviderHealthSnapshot, String> {
    let provider = normalize_configurable_provider(provider)?;
    let account_name = normalize_provider_account_name(Some(account));
    let config = load_provider_config(client).unwrap_or_default();
    let account_config = config.accounts.iter().find(|candidate| {
        normalize_model_provider(&candidate.provider).as_deref() == Some(provider.as_str())
            && normalize_provider_account_name(Some(&candidate.account)) == account_name
    });
    let account_config = account_config.ok_or_else(|| {
        format!(
            "{} account {} was not found",
            provider_display_name(&provider),
            account_name
        )
    })?;

    if account_config.node_account.is_some() {
        let models = sinomo_lm::node_accounts::inspect_local(data_dir, account_config)?;
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        // This check describes one installation. Publishing it as a shared
        // account health result would overwrite the other nodes' observations.
        return Ok(LanguageModelProviderHealthSnapshot {
            provider,
            account: account_name,
            checked_at_unix: now,
            last_verified_at_unix: Some(now),
            healthy: true,
            error: None,
            models,
            model_discovery_error: None,
            usage: None,
            usage_error: None,
            stale: false,
        });
    }
    let key = provider_health_account_key(&provider, &account_name);
    let mut health = load_provider_health(client);
    let previous = health.accounts.get(&key).cloned();
    let checked_at_unix = time::OffsetDateTime::now_utc().unix_timestamp();
    let verification = sinomo_lm::test_provider_account_credentials_in_data_dir(
        data_dir,
        &provider,
        Some(account_config),
    );
    let snapshot = match verification {
        Ok(()) => {
            let (models, model_discovery_error) =
                match sinomo_lm::provider_available_model_ids_for_account_in_data_dir(
                    data_dir,
                    &provider,
                    Some(account_config),
                ) {
                    Ok(models) => (models, None),
                    Err(error) => (Vec::new(), Some(error.to_string())),
                };
            let (usage, usage_error) =
                if sinomo_lm::subscription_usage_provider_ids().contains(&provider.as_str()) {
                    match sinomo_lm::provider_usage_for_account_in_data_dir(
                        data_dir,
                        &provider,
                        Some(account_config),
                    ) {
                        Ok(usage) => (Some(usage), None),
                        Err(error) => (None, Some(error.to_string())),
                    }
                } else {
                    (None, None)
                };
            LanguageModelProviderHealthSnapshot {
                provider,
                account: account_name,
                checked_at_unix,
                last_verified_at_unix: Some(checked_at_unix),
                healthy: true,
                error: None,
                models,
                model_discovery_error,
                usage,
                usage_error,
                stale: false,
            }
        }
        Err(error) => LanguageModelProviderHealthSnapshot {
            provider,
            account: account_name,
            checked_at_unix,
            last_verified_at_unix: previous
                .as_ref()
                .and_then(|snapshot| snapshot.last_verified_at_unix),
            healthy: false,
            error: Some(error.to_string()),
            models: previous
                .as_ref()
                .map(|snapshot| snapshot.models.clone())
                .unwrap_or_default(),
            model_discovery_error: previous
                .as_ref()
                .and_then(|snapshot| snapshot.model_discovery_error.clone()),
            usage: previous
                .as_ref()
                .and_then(|snapshot| snapshot.usage.clone()),
            usage_error: previous
                .as_ref()
                .and_then(|snapshot| snapshot.usage_error.clone()),
            stale: previous
                .as_ref()
                .is_some_and(|snapshot| snapshot.last_verified_at_unix.is_some()),
        },
    };
    health.accounts.insert(key, snapshot.clone());
    write_provider_health(client, &health)?;
    Ok(snapshot)
}

use sinomo_runtime::api::vault::provider::{ChatAccess, ChatScope, ProviderAccountTarget, AccountExpectation};
pub type ProviderAccessResults = Vec<(ChatScope, ChatAccess)>;

pub(crate) fn chat_scope(form: &ProviderForm) -> Option<ChatScope> {
    let reference = sinomo_runtime::api::vault::ItemRef::parse(form.credential_ref.as_deref()?)?;
    let target = ProviderAccountTarget {
        provider: form.provider.clone(),
        account: form.account.clone(),
        model: Some(form.default_model.clone()).filter(|s| !s.is_empty()),
        base: Some(form.api_base_url.clone()).filter(|s| !s.is_empty()),
        openrouter_upstreams: String::new(),
        expected: AccountExpectation::Existing {
            reference: form.credential_ref.clone(),
        },
    };
    let (operation, destination) = sinomo_lm::vault::provider_connection_scopes(&target)
        .ok()?
        .into_iter()
        .find(|(op, _)| op.ends_with(".chat"))?;
    Some(ChatScope {
        reference,
        operation,
        destination,
    })
}

pub fn provider_chat_scopes(forms: &[ProviderForm]) -> Vec<ChatScope> {
    forms.iter().filter_map(chat_scope).collect()
}

pub fn provider_access_statuses(
    data: &SinomoDataDir,
    scopes: Vec<ChatScope>,
) -> ProviderAccessResults {
    scopes
        .into_iter()
        .map(|scope| {
            let status = sinomo_client::vault::provider_chat_access(data, &scope)
                .unwrap_or(ChatAccess::Unavailable);
            (scope, status)
        })
        .collect()
}

pub fn apply_provider_access(forms: &mut [ProviderForm], results: &ProviderAccessResults) {
    use sinomo_runtime::api::vault::provider::BindingStatus;
    for form in forms.iter_mut().filter(|f| f.credential_ref.is_some()) {
        let scope = chat_scope(form);
        let Some((_, access)) = results.iter().find(|(q, _)| Some(q) == scope.as_ref()) else {
            continue;
        };
        form.binding_status = Some(match access {
            ChatAccess::Missing => BindingStatus::Missing,
            ChatAccess::Unavailable => BindingStatus::Unavailable,
            _ => BindingStatus::Present,
        });
        form.has_api_key = *access != ChatAccess::Missing;
        form.signed_in = *access == ChatAccess::Authorized;
        form.chat_access = Some(access.clone());
    }
}
/// Run a provider's OAuth device-login flow (codex / github-copilot). Blocks while polling — call
/// it off the UI thread. `on_prompt(verification_uri, user_code)` is invoked once the device code
/// is issued so the UI can show it.
pub fn run_provider_device_login(
    data: &SinomoDataDir,
    target: sinomo_runtime::api::vault::provider::ProviderAccountTarget,
    passphrase: sinomo_runtime::api::vault::SecretValue,
    on_prompt: impl FnOnce(String, String),
) -> Result<String, String> {
    use sinomo_runtime::api::vault::{RenewalProtocol, SecretValue, OperatorCommand};
    let protocol =
        RenewalProtocol::from_provider(&target.provider).ok_or("Unsupported provider sign-in.")?;
    sinomo_client::vault::manage(
        data,
        SecretValue::new(passphrase.expose_secret().into()),
        OperatorCommand::Identity,
    )?;
    let token = sinomo_lm::vault::acquire_device_credential(protocol, on_prompt)?;
    use sinomo_runtime::api::vault::provider::ProviderCredential;
    let scopes = sinomo_lm::vault::provider_connection_scopes(&target)?;
    let requested_name = target.account.clone();
    let reply = sinomo_client::vault::manage(
        data,
        passphrase,
        OperatorCommand::ConnectProvider {
            target,
            scopes,
            credential: ProviderCredential::New(token),
        },
    )?;
    Ok(reply.provider_account.unwrap_or(requested_name))
}

/// Toggle a provider account enabled/disabled in `lm.providers`.
pub fn set_provider_enabled(
    client: &dyn ConfigClient,
    provider: &str,
    account: &str,
    enabled: bool,
) -> Result<(), String> {
    update_provider_account(client, provider, account, |account| {
        account.enabled = enabled
    })
}

/// Remove a provider account from `lm.providers`.
pub fn remove_provider_account(
    client: &dyn ConfigClient,
    provider: &str,
    account: &str,
) -> Result<(), String> {
    let provider = normalize_configurable_provider(provider)?;
    let account_name = normalize_provider_account_name(Some(account));
    let mut config = editable_provider_config(client)?;
    let before = config.accounts.len();
    config.accounts.retain(|candidate| {
        normalize_model_provider(&candidate.provider).as_deref() != Some(provider.as_str())
            || normalize_provider_account_name(Some(&candidate.account)) != account_name
    });
    if config.accounts.len() == before {
        return Err(format!(
            "{} account {} was not found",
            provider_display_name(&provider),
            account_name
        ));
    }

    repair_provider_defaults_after_removal(&mut config);
    write_provider_config(client, &config)
}

fn repair_provider_defaults_after_removal(config: &mut ModelConfig) {
    if let Some(provider) = config
        .default_provider
        .as_deref()
        .and_then(normalize_model_provider)
    {
        let account = normalize_provider_account_name(config.default_account.as_deref());
        if config.accounts.iter().any(|a| {
            normalize_model_provider(&a.provider).as_ref() == Some(&provider)
                && normalize_provider_account_name(Some(&a.account)) == account
        }) {
            return;
        }
    }
    // Automatic selection tracks future verification changes without pinning a replacement.
    config.default_provider = None;
    config.default_account = None;
    config.default_model = None;
}

/// Set a provider's default model in `lm.providers` (empty clears it).
pub fn set_provider_model(
    client: &dyn ConfigClient,
    provider: &str,
    account: &str,
    model: &str,
) -> Result<sinomo_runtime::config::ConfigWriteResult, String> {
    let mut config = editable_provider_config(client)?;
    let selected = config
        .accounts
        .iter_mut()
        .find(|candidate| {
            normalize_model_provider(&candidate.provider).as_deref() == Some(provider)
                && normalize_provider_account_name(Some(&candidate.account)) == account
        })
        .ok_or("Provider account was removed.")?;
    let model = optional_trimmed(model)
        .map(|model| sinomo_runtime::api::lm::normalize_model_id_for_provider(provider, &model));
    if config.default_provider.as_deref().and_then(normalize_model_provider).as_deref() == Some(provider)
        && normalize_provider_account_name(config.default_account.as_deref()) == account
        && config.default_model == selected.default_model
    {
        config.default_model.clone_from(&model);
    }
    selected.default_model = model;
    let value = serde_json::to_value(config).map_err(|e| e.to_string())?;
    client
        .set(LM_PROVIDER_CONFIG_KEY, value, ConfigWriteTarget::Auto)
        .map_err(|e| e.to_string())
}

impl ConfigItem {
    pub fn apply_write(&mut self, write: sinomo_runtime::config::ConfigWriteResult) {
        self.source = source_label(write.source);
        self.value = compact(&write.value);
        self.edit_value = editable_repr(self.edit_kind, &write.value);
        self.bool_value = write.value.as_bool();
        self.raw_value = write.value;
    }
}

/// Set a provider account as the configured chat default in `lm.providers`.
pub fn set_provider_chat_default(
    client: &dyn ConfigClient,
    provider: &str,
    account: &str,
) -> Result<(), String> {
    let provider = normalize_configurable_provider(provider)?;
    if sinomo_lm::TaskDelegate::for_provider(&provider).is_some() {
        return Err("Select an inference provider for chat.".into());
    }
    let account_name = normalize_provider_account_name(Some(account));
    let mut config = editable_provider_config(client)?;
    let default_model = config
        .accounts
        .iter()
        .find(|candidate| {
            normalize_model_provider(&candidate.provider).as_deref() == Some(provider.as_str())
                && normalize_provider_account_name(Some(&candidate.account)) == account_name
        })
        .map(|candidate| candidate.default_model.clone())
        .ok_or_else(|| {
            format!(
                "{} account {} was not found",
                provider_display_name(&provider),
                account_name
            )
        })?;

    config.default_provider = Some(provider);
    config.default_account = Some(account_name);
    config.default_model = default_model;
    write_provider_config(client, &config)
}

/// Set a provider's API base URL in `lm.providers` (empty clears it).
pub fn set_provider_base_url(
    client: &dyn ConfigClient,
    provider: &str,
    account: &str,
    url: &str,
) -> Result<(), String> {
    let url = url.trim().to_string();
    update_provider_account(client, provider, account, move |account| {
        account.api_base_url = (!url.is_empty()).then_some(url);
    })
}

pub fn set_provider_max_context_tokens(
    client: &dyn ConfigClient,
    provider: &str,
    account: &str,
    raw: &str,
) -> Result<(), String> {
    let value = parse_optional_positive_u32("maximum context tokens", raw)?;
    update_provider_context_options(client, provider, account, |options| {
        options.max_context_tokens = value;
    })
}

pub fn set_provider_auto_compact_token_limit(
    client: &dyn ConfigClient,
    provider: &str,
    account: &str,
    raw: &str,
) -> Result<(), String> {
    let value = parse_optional_positive_u32("automatic compaction token limit", raw)?;
    update_provider_context_options(client, provider, account, |options| {
        options.auto_compact_token_limit = value;
    })
}

fn parse_optional_positive_u32(label: &str, raw: &str) -> Result<Option<u32>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let value = raw
        .parse::<u32>()
        .map_err(|error| format!("invalid {label} `{raw}`: {error}"))?;
    if value == 0 {
        return Err(format!("{label} must be greater than zero"));
    }
    Ok(Some(value))
}

fn update_provider_context_options(
    client: &dyn ConfigClient,
    provider: &str,
    account: &str,
    edit: impl FnOnce(&mut LanguageModelProviderOptions),
) -> Result<(), String> {
    let provider = normalize_configurable_provider(provider)?;
    let account_name = normalize_provider_account_name(Some(account));
    let mut config = editable_provider_config(client)?;
    let mut account = config
        .accounts
        .iter()
        .find(|candidate| {
            normalize_model_provider(&candidate.provider).as_deref() == Some(provider.as_str())
                && normalize_provider_account_name(Some(&candidate.account)) == account_name
        })
        .cloned()
        .ok_or_else(|| format!("provider account `{provider}/{account_name}` was not found"))?;
    edit(&mut account.options);
    let model = account
        .default_model
        .as_deref()
        .unwrap_or(sinomo_runtime::api::lm::PROVIDER_DEFAULT_MODEL);
    let effective_default = sinomo_lm::inferred_model_context_window_tokens(&provider, model);
    let effective_max = sinomo_lm::inferred_model_max_context_window_tokens(&provider, model);
    if let (Some(limit), Some(max)) = (account.options.max_context_tokens, effective_max)
        && limit as usize > max
    {
        return Err(format!(
            "maximum context tokens {limit} exceeds the known {max}-token window for {}",
            sinomo_runtime::api::lm::effective_model_name(&provider, model)
        ));
    }
    let active_limit = account
        .options
        .max_context_tokens
        .map(|value| value as usize)
        .or(effective_default);
    if let (Some(compact), Some(limit)) = (account.options.auto_compact_token_limit, active_limit)
        && compact as usize > limit
    {
        return Err(format!(
            "automatic compaction token limit {compact} exceeds the active {limit}-token context limit"
        ));
    }
    upsert_provider_account_config(&mut config, account).map_err(|error| error.to_string())?;
    write_provider_config(client, &config)
}

/// Advance a provider's reasoning effort to the next option (default → low → medium → high → max →
/// default), stored in the provider account options.
pub fn cycle_provider_reasoning_effort(
    client: &dyn ConfigClient,
    provider: &str,
    account: &str,
) -> Result<(), String> {
    update_provider_account(client, provider, account, |account| {
        account.options.reasoning_effort = next_reasoning_effort(account.options.reasoning_effort);
    })
}

/// The reasoning-effort options offered in the Settings Select, in order. Index 0 (`"default"`)
/// clears the override; the rest map to a concrete [`ProviderReasoningEffort`].
pub const REASONING_EFFORT_OPTIONS: &[&str] = &[
    "default", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];

pub const TEXT_VERBOSITY_OPTIONS: &[&str] = &["default", "low", "medium", "high"];

pub fn text_verbosity_index(verbosity: Option<&str>) -> usize {
    verbosity
        .and_then(|value| {
            TEXT_VERBOSITY_OPTIONS
                .iter()
                .position(|option| *option == value)
        })
        .unwrap_or(0)
}

/// Resolve a provider form's current reasoning effort to its index into
/// [`REASONING_EFFORT_OPTIONS`] (0 = default / unset).
pub fn reasoning_effort_index(effort: Option<&str>) -> usize {
    match effort {
        None => 0,
        Some(value) => REASONING_EFFORT_OPTIONS
            .iter()
            .position(|opt| *opt == value)
            .unwrap_or(0),
    }
}

/// Set a provider's reasoning effort to the option at `index` into [`REASONING_EFFORT_OPTIONS`]
/// (index 0 clears the override). Stored in the provider account options.
pub fn set_provider_effort(
    client: &dyn ConfigClient,
    provider: &str,
    account: &str,
    index: usize,
) -> Result<(), String> {
    let effort = match REASONING_EFFORT_OPTIONS.get(index) {
        Some(&"default") | None => None,
        Some(value) => Some(value.parse::<ProviderReasoningEffort>()?),
    };
    update_provider_account(client, provider, account, move |account| {
        account.options.reasoning_effort = effort;
    })
}

pub fn set_provider_text_verbosity(
    client: &dyn ConfigClient,
    provider: &str,
    account: &str,
    index: usize,
) -> Result<(), String> {
    let verbosity = match TEXT_VERBOSITY_OPTIONS.get(index) {
        Some(&"default") | None => None,
        Some(value) => Some(value.parse::<ProviderTextVerbosity>()?),
    };
    update_provider_account(client, provider, account, move |account| {
        account.options.text_verbosity = verbosity;
    })
}

pub fn set_provider_reasoning_budget(
    client: &dyn ConfigClient,
    provider: &str,
    account: &str,
    raw: &str,
) -> Result<(), String> {
    let value = raw.trim();
    let budget = if value.is_empty() {
        None
    } else {
        Some(
            value
                .parse::<u32>()
                .map_err(|_| "reasoning budget must be a positive whole number".to_string())?,
        )
    };
    if budget == Some(0) {
        return Err("reasoning budget must be greater than zero".to_string());
    }
    update_provider_account(client, provider, account, move |account| {
        account.options.reasoning_budget_tokens = budget;
    })
}

pub fn set_openrouter_upstreams(
    client: &dyn ConfigClient,
    account: &str,
    raw: &str,
) -> Result<(), String> {
    use sinomo_runtime::api::lm::{OPENROUTER_ONLY, OPENROUTER_PROVIDER_ID, openrouter_upstreams};
    let providers = openrouter_upstreams(raw)?;
    update_provider_account(client, OPENROUTER_PROVIDER_ID, account, move |a| {
        if providers.is_empty() {
            a.options.vendor_options.remove(OPENROUTER_ONLY);
        } else {
            a.options.vendor_options.insert(
                OPENROUTER_ONLY.into(),
                serde_json::json!(providers).to_string(),
            );
        }
    })
}

pub fn set_provider_vendor_options(
    client: &dyn ConfigClient,
    provider: &str,
    account: &str,
    raw: &str,
) -> Result<(), String> {
    let value = raw.trim();
    let options = if value.is_empty() {
        std::collections::BTreeMap::new()
    } else {
        serde_json::from_str::<std::collections::BTreeMap<String, String>>(value).map_err(
            |error| format!("provider options must be a JSON object of strings: {error}"),
        )?
    };
    update_provider_account(client, provider, account, move |account| {
        account.options.vendor_options = options;
    })
}

fn next_reasoning_effort(
    current: Option<ProviderReasoningEffort>,
) -> Option<ProviderReasoningEffort> {
    use ProviderReasoningEffort::{High, Low, Max, Medium};
    match current {
        None => Some(Low),
        Some(Low) => Some(Medium),
        Some(Medium) => Some(High),
        Some(High) => Some(Max),
        _ => None,
    }
}

/// Store an API-key credential on a specific provider account.
pub fn set_provider_api_key(
    client: &dyn ConfigClient,
    provider: &str,
    account: &str,
    api_key: &str,
) -> Result<(), String> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err("API key cannot be empty".to_string());
    }
    if sinomo_runtime::api::vault::ApiKeyProvider::from_id(provider).is_none() {
        return Err("This provider uses its own sign-in flow.".into());
    }
    let reference = sinomo_runtime::api::vault::ItemRef::parse(api_key)
        .ok_or("Enter a vault item reference for this provider account.")?
        .encode();
    update_provider_account(client, provider, account, move |account| {
        account.login_identity = None;
        account.credential_ref = Some(reference);
        account.api_key = None;
    })
}

/// Add a provider account and write its initial credentials/defaults.
pub fn add_provider_account(
    client: &dyn ConfigClient,
    provider: &str,
    account: &str,
    api_key: &str,
    model: &str,
    api_base_url: &str,
) -> Result<(), String> {
    let provider = normalize_configurable_provider(provider)?;
    let account_name = normalize_provider_account_name(Some(account));
    let requires_api_key = provider_requires_api_key(&provider);
    let api_key = api_key.trim().to_string();
    if requires_api_key && api_key.is_empty() {
        return Err("API key cannot be empty".to_string());
    }

    let mut config = editable_provider_config(client)?;
    if config.accounts.iter().any(|candidate| {
        normalize_model_provider(&candidate.provider).as_deref() == Some(provider.as_str())
            && normalize_provider_account_name(Some(&candidate.account)) == account_name
    }) {
        return Err(format!(
            "{} already has an account named {}",
            provider_display_name(&provider),
            account_name
        ));
    }

    let reference = if sinomo_runtime::api::vault::ApiKeyProvider::from_id(&provider).is_some() {
        Some(
            sinomo_runtime::api::vault::ItemRef::parse(&api_key)
                .ok_or("Enter a vault item reference for this provider account.")?
                .encode(),
        )
    } else {
        None
    };
    let account_config = ProviderAccountConfig {
        login_identity: None,
        node_account: None,
        provider: provider.clone(),
        account: account_name.clone(),
        default_model: optional_trimmed(model),
        api_base_url: if provider == sinomo_lm::AGY_PROVIDER_ID { None } else { optional_trimmed(api_base_url) },
        api_key: (requires_api_key && reference.is_none()).then_some(api_key),
        credential_ref: reference,
        enabled: true,
        options: LanguageModelProviderOptions::default(),
        model_options: Vec::new(),
    };
    upsert_provider_account_config(&mut config, account_config).map_err(|e| e.to_string())?;
    write_provider_config(client, &config)
}

/// Load `lm.providers`, mutate (or create) the account for `provider`/`account`, and write it back.
fn update_provider_account(
    client: &dyn ConfigClient,
    provider: &str,
    account: &str,
    edit: impl FnOnce(&mut ProviderAccountConfig),
) -> Result<(), String> {
    let provider = normalize_configurable_provider(provider)?;
    let account_name = normalize_provider_account_name(Some(account));
    let mut config = editable_provider_config(client)?;
    let mut account = config
        .accounts
        .iter()
        .find(|a| {
            normalize_model_provider(&a.provider).as_deref() == Some(provider.as_str())
                && normalize_provider_account_name(Some(&a.account)) == account_name
        })
        .cloned()
        .unwrap_or_else(|| ProviderAccountConfig {
            login_identity: None,
            node_account: None,
            provider: provider.clone(),
            account: account_name.clone(),
            default_model: None,
            api_base_url: None,
            credential_ref: None,
            api_key: None,
            enabled: true,
            options: LanguageModelProviderOptions::default(),
            model_options: Vec::new(),
        });
    edit(&mut account);
    upsert_provider_account_config(&mut config, account).map_err(|e| e.to_string())?;
    write_provider_config(client, &config)
}

fn normalize_configurable_provider(provider: &str) -> Result<String, String> {
    let provider = normalize_model_provider(provider)
        .ok_or_else(|| format!("unknown provider `{}`", provider.trim()))?;
    if CONFIGURABLE_PROVIDERS.contains(&provider.as_str()) {
        Ok(provider)
    } else {
        Err(format!(
            "provider `{provider}` is not configurable in the app"
        ))
    }
}

fn optional_trimmed(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn editable_provider_config(client: &dyn ConfigClient) -> Result<ModelConfig, String> {
    let resolved = client
        .get(LM_PROVIDER_CONFIG_KEY)
        .map_err(|_| "Could not read current provider accounts.")?;
    let config: ModelConfig = serde_json::from_value(resolved.value)
        .map_err(|_| "Invalid provider account configuration.")?;
    if config
        .accounts
        .iter()
        .any(|account| account.api_key.is_some())
    {
        return Err(
            "Retained provider keys require vault migration before editing these accounts.".into(),
        );
    }
    Ok(config)
}

fn write_provider_config(client: &dyn ConfigClient, config: &ModelConfig) -> Result<(), String> {
    let value = serde_json::to_value(config).map_err(|e| e.to_string())?;
    client
        .set(LM_PROVIDER_CONFIG_KEY, value, ConfigWriteTarget::Auto)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn source_label(source: ConfigValueSource) -> &'static str {
    match source {
        ConfigValueSource::Default => "default",
        ConfigValueSource::Local => "local",
        ConfigValueSource::Cluster => "cluster",
        ConfigValueSource::MigratedLocal => "local",
        ConfigValueSource::LegacyCluster => "cluster",
    }
}

fn scope_label(mode: ConfigClusterMode) -> &'static str {
    match mode {
        ConfigClusterMode::LocalOnly => "node",
        ConfigClusterMode::LocalOverrideCluster => "node override",
        ConfigClusterMode::ClusterOverrideLocal => "cluster override",
        ConfigClusterMode::Synced => "synced",
        ConfigClusterMode::ClusterOnly => "cluster",
    }
}

fn compact(value: &Value) -> String {
    match value {
        Value::Null => "—".to_string(),
        Value::String(s) => s.clone(),
        other => {
            let s = other.to_string();
            if s.chars().count() > 80 {
                let truncated: String = s.chars().take(79).collect();
                format!("{truncated}…")
            } else {
                s
            }
        }
    }
}
