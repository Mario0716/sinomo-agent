//! Host-bound model invocation. Only a mounted model component can dispatch a
//! credential-bearing operation. Request metadata never supplies caller identity.
pub mod files;
use crate::{
    DeepSeekConfig, LanguageModelError, LanguageModelProvider, LanguageModelProviderInfo,
    LanguageModelRequest, LanguageModelResponse, ProviderAccountConfig,
};
use sinomo_runtime::{
    api::vault::{ItemRef, UseRequest, VaultAction},
    core::Id,
    local::SinomoDataDir,
};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    marker::PhantomData,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Mutex, OnceLock, Weak},
};

pub type ModelVaultDispatcher =
    dyn Fn(UseRequest) -> Result<serde_json::Value, String> + Send + Sync;
static HOSTS: OnceLock<Mutex<BTreeMap<PathBuf, Weak<Dispatchers>>>> = OnceLock::new();
thread_local! { static SESSION: RefCell<Option<Id>> = const { RefCell::new(None) }; }

pub struct ModelVaultSession(Option<Id>, PhantomData<Rc<()>>);
impl ModelVaultSession {
    pub fn enter(session: &Id) -> Self {
        Self(SESSION.replace(Some(session.clone())), PhantomData)
    }
}
impl Drop for ModelVaultSession {
    fn drop(&mut self) {
        SESSION.replace(self.0.take());
    }
}

use sinomo_runtime::api::vault::records::{AgentActions, RecordBinding};
pub type MenuDispatcher = dyn Fn(AgentActions) -> Result<Vec<RecordBinding>, String> + Send + Sync;
struct Dispatchers {
    use_item: Arc<ModelVaultDispatcher>,
    catalog: Option<Arc<MenuDispatcher>>,
}
pub struct ModelVaultHost {
    path: PathBuf,
    dispatcher: Arc<Dispatchers>,
}
impl ModelVaultHost {
    pub fn bind(
        data: &SinomoDataDir,
        dispatcher: Arc<ModelVaultDispatcher>,
    ) -> Result<Self, String> {
        Self::bind_with_catalog(data, dispatcher, None)
    }
    pub fn bind_with_catalog(
        data: &SinomoDataDir,
        use_item: Arc<ModelVaultDispatcher>,
        catalog: Option<Arc<MenuDispatcher>>,
    ) -> Result<Self, String> {
        let dispatcher = Arc::new(Dispatchers { use_item, catalog });
        let path = data.root();
        let mut hosts = HOSTS
            .get_or_init(Default::default)
            .lock()
            .map_err(|_| "model vault host lock failed")?;
        if hosts.get(&path).and_then(Weak::upgrade).is_some() {
            return Err("model vault host already bound".into());
        }
        hosts.insert(path.clone(), Arc::downgrade(&dispatcher));
        Ok(Self { path, dispatcher })
    }
}
impl Drop for ModelVaultHost {
    fn drop(&mut self) {
        if let Some(hosts) = HOSTS.get()
            && let Ok(mut hosts) = hosts.lock()
            && hosts
                .get(&self.path)
                .is_some_and(|current| current.ptr_eq(&Arc::downgrade(&self.dispatcher)))
        {
            hosts.remove(&self.path);
        }
    }
}

use crate::{LanguageModelProviderOptions, VendorApi, VendorApiConfig, VendorApiProvider};
use sinomo_runtime::api::vault::ApiKeyProvider;

pub const QWEN_SINGAPORE_BASE: &str = "https://dashscope-intl.aliyuncs.com/compatible-mode/v1";

pub fn api_key_provider_base(provider: ApiKeyProvider) -> String {
    match provider {
        ApiKeyProvider::Deepseek => DeepSeekConfig::default().api_base_url,
        ApiKeyProvider::Openai => crate::OpenAiConfig::default().api_base_url,
        ApiKeyProvider::Anthropic => crate::AnthropicConfig::default().api_base_url,
        ApiKeyProvider::Nvidia => crate::NvidiaConfig::default().api_base_url,
        ApiKeyProvider::Gemini => crate::GeminiConfig::default().api_base_url,
        ApiKeyProvider::Grok => VendorApiConfig::new(VendorApi::Grok).api_base_url,
        ApiKeyProvider::OpenRouter => "https://openrouter.ai/api/v1".into(),
        ApiKeyProvider::Qwen => QWEN_SINGAPORE_BASE.into(),
        ApiKeyProvider::Zai => "https://api.z.ai/api/paas/v4".into(),
        ApiKeyProvider::Kimi => VendorApiConfig::new(VendorApi::Kimi).api_base_url,
    }
}

pub fn completion_endpoint(provider: ApiKeyProvider, base: &str, model: &str) -> String {
    match provider {
        ApiKeyProvider::Deepseek => crate::deepseek_completion_endpoint(base),
        ApiKeyProvider::Openai | ApiKeyProvider::Grok => {
            crate::catalog::endpoint(base, "responses")
        }
        ApiKeyProvider::Anthropic => crate::catalog::endpoint(base, "v1/messages"),
        ApiKeyProvider::Nvidia => crate::nvidia::nvidia_chat_completions_url(base),
        ApiKeyProvider::Kimi
        | ApiKeyProvider::OpenRouter
        | ApiKeyProvider::Qwen
        | ApiKeyProvider::Zai => crate::catalog::endpoint(
            base.trim_end_matches('/')
                .trim_end_matches("/chat/completions"),
            "chat/completions",
        ),
        ApiKeyProvider::Gemini => format!(
            "{}/{}:generateContent",
            base.trim_end_matches('/'),
            crate::gemini::gemini_model_path(model)
        ),
    }
}

pub fn catalog_endpoint(provider: ApiKeyProvider, base: &str) -> String {
    match provider {
        ApiKeyProvider::Anthropic => crate::catalog::endpoint(base, "v1/models"),
        ApiKeyProvider::Deepseek => crate::deepseek::catalog_endpoint(base),
        ApiKeyProvider::Nvidia => format!(
            "{}models",
            crate::nvidia::nvidia_chat_completions_url(base).trim_end_matches("chat/completions")
        ),
        ApiKeyProvider::Qwen => crate::catalog::endpoint(
            base.trim_end_matches('/')
                .trim_end_matches("/chat/completions")
                .trim_end_matches("/compatible-mode/v1"),
            "api/v1/models",
        ),
        ApiKeyProvider::Grok
        | ApiKeyProvider::Kimi
        | ApiKeyProvider::OpenRouter
        | ApiKeyProvider::Zai => crate::catalog::endpoint(
            base.trim_end_matches('/')
                .trim_end_matches("/chat/completions")
                .trim_end_matches("/responses"),
            "models",
        ),
        _ => crate::catalog::endpoint(base, "models"),
    }
}
pub fn account_grants(
    provider: ApiKeyProvider,
    base: &str,
    model: &str,
    node: &Id,
    member_key: &str,
) -> std::collections::BTreeSet<sinomo_runtime::api::vault::UseGrant> {
    sinomo_runtime::api::vault::provider_use_grants(
        node,
        member_key,
        api_key_grant_scopes(provider, base, model),
    )
}

pub fn api_key_grant_scopes(
    provider: ApiKeyProvider,
    base: &str,
    model: &str,
) -> Vec<(String, String)> {
    use sinomo_runtime::api::vault::{HostedOperation, VoiceProvider};
    let mut scopes = vec![
        (
            provider.chat_operation(),
            completion_endpoint(provider, base, model),
        ),
        (
            provider.models_operation(),
            catalog_endpoint(provider, base),
        ),
    ];
    if provider == ApiKeyProvider::Openai {
        for kind in [
            HostedOperation::Image,
            HostedOperation::ImageEdit,
            HostedOperation::Search,
        ] {
            scopes.push((kind.operation(), openai_hosted_endpoint(base, kind)));
        }
    }
    if provider == ApiKeyProvider::Openai {
        for endpoint in voice::default_endpoints(VoiceProvider::OpenAi, Some(base)) {
            scopes.push(("provider.openai.voice", endpoint));
        }
    }
    scopes
        .into_iter()
        .map(|(op, url)| (op.to_owned(), url))
        .collect()
}

pub(crate) fn list_models(
    data: &SinomoDataDir,
    provider: &str,
    account: &ProviderAccountConfig,
    encoded: &str,
) -> Result<Vec<String>, LanguageModelError> {
    let error = |detail: String| LanguageModelError::ProviderInvocationFailed {
        provider: provider.into(),
        model: crate::PROVIDER_DEFAULT_MODEL.into(),
        detail,
    };
    let reference =
        ItemRef::parse(encoded).ok_or_else(|| error("invalid vault reference".into()))?;
    if let Some(p) = RenewalProtocol::from_provider(provider) {
        return oauth_call(
            data,
            account,
            p,
            OAuthOperation::Models,
            account
                .default_model
                .as_deref()
                .unwrap_or(crate::PROVIDER_DEFAULT_MODEL),
            serde_json::Value::Null,
        );
    }
    let provider = ApiKeyProvider::from_id(provider)
        .ok_or_else(|| error("unsupported vault catalog operation".into()))?;
    let base = account
        .api_base_url
        .clone()
        .unwrap_or_else(|| api_key_provider_base(provider));
    let endpoint = catalog_endpoint(provider, &base);
    let protocol = match provider {
        ApiKeyProvider::Gemini => crate::catalog::CatalogProtocol::Gemini,
        ApiKeyProvider::Anthropic => crate::catalog::CatalogProtocol::Anthropic,
        _ => crate::catalog::CatalogProtocol::OpenAi,
    };
    let mut models = crate::catalog::collect_models(protocol, provider.id(), |cursor| {
        dispatch(
            data,
            reference.clone(),
            VaultAction::ProviderModels {
                provider,
                endpoint: endpoint.clone(),
                cursor: cursor.map(str::to_owned),
            },
        )
        .map_err(&error)
    })?;
    if let Some(model) = &account.default_model {
        models.push(model.clone());
        models.sort();
        models.dedup();
    }
    Ok(models)
}

fn openrouter_routes(
    account: &LanguageModelProviderOptions,
    effective: &LanguageModelProviderOptions,
) -> Result<Option<Vec<String>>, String> {
    let allowed = account.openrouter_only()?;
    let selected = effective.openrouter_only()?;
    if let (Some(account), Some(model)) = (&allowed, &selected) {
        let permitted = |route: &String| {
            account
                .iter()
                .any(|a| a == route || route.split_once('/').is_some_and(|(base, _)| base == a))
        };
        if !model.iter().all(permitted) {
            return Err("Model routing must stay within this OpenRouter account’s allowed upstream providers.".into());
        }
    }
    Ok(selected.or(allowed))
}

pub(crate) struct VaultProvider {
    data: SinomoDataDir,
    reference: ItemRef,
    provider: ApiKeyProvider,
    base: String,
    model: String,
    options: LanguageModelProviderOptions,
    allowed_upstreams: Option<Vec<String>>,
    info: LanguageModelProviderInfo,
}

impl VaultProvider {
    pub(crate) fn new(
        data: &SinomoDataDir,
        provider: &str,
        model: &str,
        account: &ProviderAccountConfig,
        encoded: &str,
    ) -> Result<Self, LanguageModelError> {
        let fail = |detail: &str| LanguageModelError::ProviderInvocationFailed {
            provider: provider.into(),
            model: model.into(),
            detail: detail.into(),
        };
        let reference =
            ItemRef::parse(encoded).ok_or_else(|| fail("invalid credential reference"))?;
        let provider = ApiKeyProvider::from_id(provider)
            .ok_or_else(|| fail("unsupported vault provider operation"))?;
        let base = account
            .api_base_url
            .clone()
            .unwrap_or_else(|| api_key_provider_base(provider));
        let mut model_name = model.to_owned();
        let info = match provider {
            ApiKeyProvider::OpenRouter | ApiKeyProvider::Qwen | ApiKeyProvider::Zai => {
                let selected = if model.trim().is_empty() || model == crate::PROVIDER_DEFAULT_MODEL
                {
                    account
                        .default_model
                        .as_deref()
                        .filter(|m| !m.trim().is_empty())
                        .unwrap_or(crate::PROVIDER_DEFAULT_MODEL)
                } else {
                    model
                };
                model_name = crate::effective_model_name(provider.id(), selected);
                LanguageModelProviderInfo {
                    provider: provider.id().into(),
                    default_model: model_name.clone(),
                    invocation: crate::LanguageModelInvocation::Http,
                    host_access: crate::LanguageModelHostAccess::NetworkOnly,
                    capabilities: Default::default(),
                    supports_json_object: true,
                    supports_tool_permissions: false,
                }
            }
            _ => crate::configured_protocol_provider(data, provider.id(), model, None)?.info(),
        };
        let options = crate::provider_options_for_model(Some(account), &model_name);
        let allowed_upstreams = if provider == ApiKeyProvider::OpenRouter {
            openrouter_routes(&account.options, &options).map_err(|e| fail(&e))?
        } else {
            None
        };
        Ok(Self {
            data: data.clone(),
            reference,
            provider,
            base,
            model: model_name,
            options,
            allowed_upstreams,
            info,
        })
    }
    fn deepseek(&self) -> DeepSeekConfig {
        DeepSeekConfig {
            api_base_url: self.base.clone(),
            default_model: self.model.clone(),
            options: self.options.clone(),
            api_key: None,
            credentials_path: None,
        }
    }
    fn vendor(&self, api: VendorApi) -> VendorApiProvider {
        VendorApiProvider::new(VendorApiConfig {
            api,
            api_base_url: self.base.clone(),
            default_model: self.model.clone(),
            options: self.options.clone(),
            api_key: None,
            credentials_path: None,
        })
    }
    fn payload(
        &self,
        request: &LanguageModelRequest,
        model: &str,
    ) -> Result<serde_json::Value, LanguageModelError> {
        Ok(match self.provider {
            ApiKeyProvider::Deepseek => {
                crate::deepseek::vault_payload(&self.deepseek(), request, model)?
            }
            ApiKeyProvider::Openai => {
                crate::openai::openai_responses_payload(request, model, &self.options)
            }
            ApiKeyProvider::Anthropic => {
                let p = crate::anthropic::anthropic_messages_payload(request, model, &self.options);
                crate::anthropic::validate_anthropic_payload(&p, self.provider.id(), model)?;
                p
            }
            ApiKeyProvider::Nvidia => {
                crate::chat_completions::payload(request, model, self.provider.id())
            }
            ApiKeyProvider::Gemini => {
                crate::gemini::gemini_payload_with_options(request, model, &self.options)?
            }
            ApiKeyProvider::OpenRouter | ApiKeyProvider::Qwen | ApiKeyProvider::Zai => {
                let mut payload =
                    crate::vendor_api::vault_chat_payload(request, model, self.provider.id());
                if self.provider == ApiKeyProvider::OpenRouter
                    && (!request.tools.is_empty()
                        || request.response_format
                            == crate::LanguageModelResponseFormat::JsonObject)
                {
                    payload["provider"]["require_parameters"] = serde_json::json!(true);
                }
                if let Some(allowed) = &self.allowed_upstreams {
                    payload["provider"]["only"] = serde_json::json!(allowed);
                }
                payload
            }
            ApiKeyProvider::Grok => self.vendor(VendorApi::Grok).vault_payload(request, model)?,
            ApiKeyProvider::Kimi => self.vendor(VendorApi::Kimi).vault_payload(request, model)?,
        })
    }
}
pub(crate) fn dispatch(
    data: &SinomoDataDir,
    reference: ItemRef,
    action: VaultAction,
) -> Result<serde_json::Value, String> {
    let host = HOSTS
        .get()
        .and_then(|hosts| hosts.lock().ok()?.get(&data.root())?.upgrade());
    let agent = SESSION.with_borrow(Clone::clone);
    if let Some(host) = host {
        return (host.use_item)(UseRequest {
            participant: None,
            reference,
            agent,
            action,
        });
    }
    if agent.is_some() {
        return Err("Run this agent session on a node with a trusted model host.".into());
    }
    sinomo_client::vault::use_foreground(data, reference, action)
}
impl LanguageModelProvider for VaultProvider {
    fn info(&self) -> LanguageModelProviderInfo {
        self.info.clone()
    }
    fn complete(
        &self,
        request: &LanguageModelRequest,
    ) -> Result<LanguageModelResponse, LanguageModelError> {
        let model = crate::selected_model(&self.model, request);
        let endpoint = completion_endpoint(self.provider, &self.base, &model);
        let payload = self.payload(request, &model)?;
        let action = if self.provider == ApiKeyProvider::Deepseek {
            VaultAction::DeepSeekChat { endpoint, payload }
        } else {
            VaultAction::ProviderChat {
                provider: self.provider,
                endpoint,
                payload,
            }
        };
        let reply = dispatch(&self.data, self.reference.clone(), action).map_err(|detail| {
            LanguageModelError::ProviderInvocationFailed {
                provider: self.provider.id().into(),
                model: model.clone(),
                detail,
            }
        })?;
        Ok(match self.provider {
            ApiKeyProvider::Deepseek => {
                crate::deepseek::vault_response(&self.deepseek(), &reply, &model)
            }
            ApiKeyProvider::Openai => {
                crate::openai::response_from_value(&reply, self.provider.id(), &model)
            }
            ApiKeyProvider::Anthropic => {
                crate::anthropic::messages_response(&reply, self.provider.id(), &model)
            }
            ApiKeyProvider::Nvidia => {
                crate::chat_completions::response(&reply, self.provider.id(), &model)
            }
            ApiKeyProvider::Gemini => crate::gemini::vault_response(&reply, &model)?,
            ApiKeyProvider::OpenRouter | ApiKeyProvider::Qwen | ApiKeyProvider::Zai => {
                crate::vendor_api::decode_chat_response(
                    request,
                    &model,
                    self.provider.id(),
                    &reply,
                )?
            }
            ApiKeyProvider::Grok => self
                .vendor(VendorApi::Grok)
                .decode_response(request, &model, &reply)?,
            ApiKeyProvider::Kimi => self
                .vendor(VendorApi::Kimi)
                .decode_response(request, &model, &reply)?,
        })
    }
}

#[cfg(feature = "vault-executor")]
mod executor;
#[cfg(feature = "vault-executor")]
pub(crate) use executor::execute_credential_effect;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LanguageModelMessage, LanguageModelResponseFormat, LanguageModelRole};
    use serde_json::json;
    #[test]
    fn regional_catalog_and_gateway_routing_are_scoped_to_the_account() {
        let mut target = sinomo_runtime::api::vault::provider::ProviderAccountTarget::for_config(
            &crate::ModelConfig::default(),
            "qwen",
            "work",
        );
        target.base =
            Some("https://workspace.cn-beijing.maas.aliyuncs.com/compatible-mode/v1/".into());
        let scopes = provider_connection_scopes(&target).unwrap();
        assert_eq!(scopes, [
            ("provider.qwen.chat".into(),"https://workspace.cn-beijing.maas.aliyuncs.com/compatible-mode/v1/chat/completions".into()),
            ("provider.qwen.models".into(),"https://workspace.cn-beijing.maas.aliyuncs.com/api/v1/models".into()),
        ]);
        target.base = Some("https://example.test/?region=cn".into());
        assert!(provider_connection_scopes(&target).is_err());
        let mut options = LanguageModelProviderOptions::default();
        assert!(openrouter_routes(&options, &options).unwrap().is_none());
        let mut account = LanguageModelProviderOptions::default();
        account
            .vendor_options
            .insert("provider.only".into(), json!(["google-vertex"]).to_string());
        options.vendor_options.insert(
            "provider.only".into(),
            json!(["google-vertex/us-east5"]).to_string(),
        );
        assert_eq!(
            openrouter_routes(&account, &options).unwrap().unwrap(),
            ["google-vertex/us-east5"]
        );
        options
            .vendor_options
            .insert("provider.only".into(), json!(["anthropic"]).to_string());
        assert!(openrouter_routes(&account, &options).is_err());
        for invalid in ["[]", "not-json", r#"[""]"#, r#"["anthropic,openai"]"#] {
            options
                .vendor_options
                .insert("provider.only".into(), invalid.into());
            assert!(openrouter_routes(&account, &options).is_err());
        }
    }

    #[test]
    fn vaulted_api_providers_keep_their_wire_protocols_and_never_fall_back() {
        let tmp = sinomo_testdir::TestDir::new("vault-api-provider-protocols");
        let data = SinomoDataDir::new(&tmp);
        let key = ItemRef {
            item: Id::generate(),
            owner_key: [7; 32],
        };
        let reference = key.encode();
        let session = Id::generate();
        let expected = session.clone();
        let host=ModelVaultHost::bind(&data,Arc::new(move|call|{
            assert_eq!(call.reference,key);
            assert_eq!(call.agent.as_ref(),Some(&expected));
            let (provider,endpoint,payload)=match call.action {
                VaultAction::Record{..}|VaultAction::DescribeRecord|VaultAction::Firebase{..}|VaultAction::Voice{..}|VaultAction::OAuth{..}|VaultAction::OpenAiHosted{..}=>return Err("unexpected hosted request".into()),
                VaultAction::ProviderChat{provider,endpoint,payload}=>(provider,endpoint,payload),
                VaultAction::DeepSeekChat{endpoint,payload}=>(ApiKeyProvider::Deepseek,endpoint,payload),
                VaultAction::ProviderModels{provider,cursor,..}=>{
                    assert!(cursor.is_none());
                    return Ok(if provider==ApiKeyProvider::Gemini {json!({"models":[{"name":"models/test-model","supportedGenerationMethods":["generateContent"]}]})}
                        else{json!({"data":[{"id":"test-model"}]})});
                }
            };
            assert!(endpoint.starts_with("https://"));
            assert_ne!(payload["stream"],true);
            if matches!(provider,ApiKeyProvider::OpenRouter|ApiKeyProvider::Qwen|ApiKeyProvider::Zai) {
                let name=payload["tools"][0]["function"]["name"].as_str().unwrap();
                assert!(name.starts_with("sinomo_"));
                assert_eq!(payload["tool_choice"]["function"]["name"],name);
                if provider==ApiKeyProvider::OpenRouter {
                    assert_eq!(payload["provider"]["only"],json!(["anthropic","google-vertex/us-east5"]));
                    assert_eq!(payload["provider"]["require_parameters"],true);
                    assert_eq!(endpoint,"https://openrouter.ai/api/v1/chat/completions");
                }
                if provider==ApiKeyProvider::Zai {assert_eq!(endpoint,"https://api.z.ai/api/paas/v4/chat/completions");}
                return Ok(json!({"choices":[{"message":{"role":"assistant","content":"done","tool_calls":[{"type":"function","id":"call-1","function":{"name":name,"arguments":"{}"}}]}}],"usage":{"prompt_tokens":4,"completion_tokens":2}}));
            }
            Ok(match provider {
                ApiKeyProvider::Openai|ApiKeyProvider::Grok=>{
                    assert!(endpoint.ends_with("/responses"));assert!(payload.get("input").is_some());
                    json!({"output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}]})
                }
                ApiKeyProvider::Deepseek|ApiKeyProvider::Anthropic=>{
                    assert!(endpoint.ends_with("/v1/messages"));assert!(payload["messages"].is_array());
                    json!({"content":[{"type":"text","text":"done"}]})
                }
                ApiKeyProvider::Gemini=>{
                    assert!(endpoint.ends_with(":generateContent"));assert!(payload["contents"].is_array());
                    json!({"candidates":[{"content":{"parts":[{"text":"done"}]},"finishReason":"STOP"}]})
                }
                ApiKeyProvider::Nvidia|ApiKeyProvider::Kimi|ApiKeyProvider::Qwen|ApiKeyProvider::OpenRouter|ApiKeyProvider::Zai=>{
                    assert!(endpoint.ends_with("/chat/completions"));assert!(payload["messages"].is_array());
                    json!({"choices":[{"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}]})
                }
            })
        })).unwrap();
        let _session = ModelVaultSession::enter(&session);
        for provider in [
            ApiKeyProvider::Openai,
            ApiKeyProvider::Anthropic,
            ApiKeyProvider::Deepseek,
            ApiKeyProvider::Gemini,
            ApiKeyProvider::Nvidia,
            ApiKeyProvider::Grok,
            ApiKeyProvider::Kimi,
            ApiKeyProvider::OpenRouter,
            ApiKeyProvider::Qwen,
            ApiKeyProvider::Zai,
        ] {
            let id = provider.id();
            let model = crate::effective_model_name(id, crate::PROVIDER_DEFAULT_MODEL);
            let mut account = ProviderAccountConfig {
                login_identity: None,
                node_account: None,
                provider: id.into(),
                account: "work".into(),
                default_model: None,
                api_base_url: None,
                credential_ref: Some(reference.clone()),
                api_key: None,
                enabled: true,
                options: Default::default(),
                model_options: vec![],
            };
            if provider == ApiKeyProvider::OpenRouter {
                account.options.vendor_options.insert(
                    "provider.only".into(),
                    json!(["anthropic", "google-vertex/us-east5"]).to_string(),
                );
            }
            if id == crate::OPENROUTER_PROVIDER_ID {
                let mut custom = account.clone();
                custom.default_model = Some("acme/selected-model".into());
                let adapter = VaultProvider::new(
                    &data,
                    id,
                    crate::PROVIDER_DEFAULT_MODEL,
                    &custom,
                    &reference,
                )
                .unwrap();
                assert_eq!(adapter.info().default_model, "acme/selected-model");
            }
            let provider =
                crate::configured_model_provider(&data, id, &model, Some(&account)).unwrap();
            let mut request = LanguageModelRequest {
                provider: id.into(),
                model: model.clone(),
                messages: vec![LanguageModelMessage {
                    role: LanguageModelRole::User,
                    content: "hello".into(),
                }],
                items: vec![],
                tools: vec![],
                tool_choice: None,
                parallel_tool_calls: None,
                temperature: None,
                max_output_tokens: Some(100),
                response_format: LanguageModelResponseFormat::Text,
                metadata: json!({}),
            };
            let native = matches!(
                id,
                crate::QWEN_PROVIDER_ID | crate::OPENROUTER_PROVIDER_ID | crate::ZAI_PROVIDER_ID
            );
            if native {
                request.tools.push(serde_json::from_value(json!({"name":"workspace/read","description":"Read file","input_schema":{"type":"object"}})).unwrap());
                request.tool_choice = Some(crate::LanguageModelToolChoice::Tool {
                    name: "workspace/read".into(),
                });
            }
            let reply = provider.complete(&request).unwrap();
            assert_eq!(reply.content, "done", "{id}");
            if native {
                assert_eq!(reply.tool_calls[0].name, "workspace/read");
                assert_eq!(reply.usage.unwrap().output_tokens, Some(2));
            }
            assert!(
                crate::provider_available_model_ids_for_account_in_data_dir(
                    &data,
                    id,
                    Some(&account)
                )
                .unwrap()
                .iter()
                .any(|m| m == "test-model")
            );
        }
        drop(host);
        assert!(
            dispatch(
                &data,
                ItemRef::parse(&reference).unwrap(),
                VaultAction::ProviderModels {
                    provider: ApiKeyProvider::Openai,
                    endpoint: "https://fixture.test/v1/models".into(),
                    cursor: None
                }
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod migration_tests {
    use super::*;
    use serde_json::json;
    use sinomo_runtime::config::ConfigWriteTarget;
    #[test]
    fn named_codex_model_discovery_uses_the_selected_vault_binding() {
        let tmp = sinomo_testdir::TestDir::new("named-codex-model-discovery");
        let data = SinomoDataDir::new(&tmp);
        let reference = ItemRef {
            item: Id::generate(),
            owner_key: [7; 32],
        };
        let other = ItemRef {
            item: Id::generate(),
            owner_key: [5; 32],
        };
        let doc = json!({"accounts":[
            {"provider":"codex","account":"work","credential_ref":reference.encode()},
            {"provider":"codex","account":"default","credential_ref":other.encode()}
        ]});
        crate::model_config_store()
            .unwrap()
            .set(
                &data,
                None,
                crate::LM_PROVIDER_CONFIG_KEY,
                doc,
                ConfigWriteTarget::Local,
            )
            .unwrap();
        let _host = ModelVaultHost::bind(
            &data,
            Arc::new(move |call| {
                assert_eq!(call.reference, reference);
                assert!(matches!(
                    call.action,
                    VaultAction::OAuth {
                        provider: RenewalProtocol::Codex,
                        kind: OAuthOperation::Models,
                        ..
                    }
                ));
                Ok(json!(["account-only-model"]))
            }),
        )
        .unwrap();
        assert_eq!(
            crate::provider_model_ids_for_named_account(&data, "codex", Some("work")).unwrap(),
            ["account-only-model"]
        );
        assert!(
            crate::provider_model_ids_for_named_account(&data, "codex", Some("removed")).is_err()
        );
    }

    #[test]
    fn reading_retained_settings_preserves_the_source_and_new_writes_reject_plaintext() {
        let tmp = sinomo_testdir::TestDir::new("vault-retained-settings");
        let data = SinomoDataDir::new(&tmp);
        let retained = json!({"accounts":[{"provider":"openai","account":"work","api_key":"test-only-legacy-key"}]});
        let path = data.root().join("config/models.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let bytes = serde_json::to_vec(&retained).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let store = crate::model_config_store().unwrap();
        let model: crate::ModelConfig = store
            .get_typed(&data, None, crate::LM_PROVIDER_CONFIG_KEY)
            .unwrap();
        assert_eq!(model.accounts[0].account, "work");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let current_path = crate::model_config_definition().unwrap().local_path(&data);
        assert!(!current_path.exists());
        let error = store
            .set(
                &data,
                None,
                crate::LM_PROVIDER_CONFIG_KEY,
                retained,
                ConfigWriteTarget::Local,
            )
            .unwrap_err();
        assert!(!error.to_string().contains("test-only-legacy-key"));
        assert!(crate::model_config_cluster_kv_txn(&model).is_err());
        assert!(crate::save_model_config(&current_path, &model).is_err());
        assert!(!current_path.exists());
    }
    #[test]
    fn file_import_does_not_copy_credentials_or_choose_between_sources() {
        let tmp = sinomo_testdir::TestDir::new("vault-explicit-source");
        let data = SinomoDataDir::new(&tmp);
        let old = data.legacy_provider_credentials_file("openai");
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        let bytes = br#"{"api_key":"synthetic-old-key"}"#;
        std::fs::write(&old, bytes).unwrap();
        assert!(crate::retained_api_key_for_import(&data, ApiKeyProvider::Openai, false).is_err());
        let secret =
            crate::retained_api_key_for_import(&data, ApiKeyProvider::Openai, true).unwrap();
        assert_eq!(secret.expose_secret(), "synthetic-old-key");
        assert!(!data.provider_credentials_file("openai").exists());
        assert_eq!(std::fs::read(&old).unwrap(), bytes);
    }
}

#[cfg(feature = "vault-executor")]
mod oauth;
#[cfg(feature = "vault-executor")]
pub use oauth::refresh_credential;
#[cfg(feature = "vault-executor")]
#[derive(Clone)]
pub(crate) struct BoundCredential(std::sync::Arc<sinomo_runtime::api::vault::SecretValue>);
#[cfg(feature = "vault-executor")]
impl std::fmt::Debug for BoundCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BoundCredential")
    }
}
#[cfg(feature = "vault-executor")]
impl BoundCredential {
    pub(crate) fn new(secret: &str) -> Self {
        Self(std::sync::Arc::new(
            sinomo_runtime::api::vault::SecretValue::new(secret.into()),
        ))
    }
    pub(crate) fn get<T: serde::de::DeserializeOwned>(&self) -> Result<T, LanguageModelError> {
        serde_json::from_str(self.0.expose_secret()).map_err(|_| {
            LanguageModelError::AuthenticationRequired {
                provider: "vault".into(),
                detail: "Reconnect the selected provider account.".into(),
            }
        })
    }
}

use sinomo_runtime::api::vault::{RenewalProtocol, OAuthOperation, CredentialEffectError};

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OAuthInput {
    base: String,
    model: String,
    options: LanguageModelProviderOptions,
    arguments: serde_json::Value,
}

pub fn oauth_base(p: RenewalProtocol) -> Result<String, CredentialEffectError> {
    match p {
        RenewalProtocol::Claude => Ok(crate::ClaudeConfig::default().api_base_url),
        RenewalProtocol::Codex => Ok(crate::CODEX_CHATGPT_API_BASE_URL.into()),
        RenewalProtocol::GitHubCopilot => Ok(crate::GitHubCopilotConfig::default().api_base_url),
        RenewalProtocol::GoogleCloud => Err(CredentialEffectError::Invalid),
    }
}
pub fn oauth_endpoint(
    p: RenewalProtocol,
    kind: OAuthOperation,
    base: &str,
    model: &str,
) -> Result<String, CredentialEffectError> {
    let base = base.trim_end_matches('/');
    Ok(match (p, kind) {
        (RenewalProtocol::Claude, OAuthOperation::Chat) => {
            crate::catalog::endpoint(base, "v1/messages")
        }
        (RenewalProtocol::Claude, OAuthOperation::Models) => {
            crate::catalog::endpoint(base, "v1/models")
        }
        (RenewalProtocol::Codex, OAuthOperation::Chat) => format!("{base}/responses"),
        (RenewalProtocol::Codex, OAuthOperation::Search) => {
            format!("{base}/{}", crate::codex::CODEX_SEARCH_PATH)
        }
        (RenewalProtocol::Codex, OAuthOperation::Image) => format!("{base}/images/generations"),
        (RenewalProtocol::Codex, OAuthOperation::ImageEdit) => format!("{base}/images/edits"),
        (RenewalProtocol::Codex | RenewalProtocol::GitHubCopilot, OAuthOperation::Models) => {
            format!("{base}/models")
        }
        (RenewalProtocol::Claude, OAuthOperation::Usage) => {
            "https://api.anthropic.com/api/oauth/usage".into()
        }
        (RenewalProtocol::Codex, OAuthOperation::Usage) => {
            format!("{}/wham/usage", base.strip_suffix("/codex").unwrap_or(base))
        }
        (RenewalProtocol::GitHubCopilot, OAuthOperation::Chat) => format!(
            "{base}/{}",
            if crate::github_copilot::copilot_model_uses_responses_api(model) {
                "responses"
            } else {
                "chat/completions"
            }
        ),
        (RenewalProtocol::GitHubCopilot, OAuthOperation::Usage) => {
            "https://api.github.com/copilot_internal/user".into()
        }
        _ => return Err(CredentialEffectError::Invalid),
    })
}
pub fn oauth_action(
    account: &ProviderAccountConfig,
    p: RenewalProtocol,
    kind: OAuthOperation,
    model: &str,
    args: serde_json::Value,
) -> Result<VaultAction, LanguageModelError> {
    let fail = |detail: String| LanguageModelError::ProviderInvocationFailed {
        provider: p.provider().into(),
        model: model.into(),
        detail,
    };
    let base = account
        .api_base_url
        .clone()
        .map(Ok)
        .unwrap_or_else(|| oauth_base(p))
        .map_err(|_| fail("unsupported provider".into()))?;
    let endpoint = oauth_endpoint(p, kind, &base, model)
        .map_err(|_| fail("unsupported provider operation".into()))?;
    let input = serde_json::to_value(OAuthInput {
        base,
        model: model.into(),
        options: crate::provider_options_for_model(Some(account), model),
        arguments: args,
    })
    .map_err(|_| fail("invalid provider request".into()))?;
    Ok(VaultAction::OAuth {
        provider: p,
        kind,
        endpoint,
        input,
    })
}
pub(crate) fn oauth_call<T: serde::de::DeserializeOwned>(
    data: &SinomoDataDir,
    account: &ProviderAccountConfig,
    p: RenewalProtocol,
    kind: OAuthOperation,
    model: &str,
    args: serde_json::Value,
) -> Result<T, LanguageModelError> {
    let fail = |detail: String| LanguageModelError::ProviderInvocationFailed {
        provider: p.provider().into(),
        model: model.into(),
        detail,
    };
    let reference = account
        .credential_ref
        .as_deref()
        .and_then(ItemRef::parse)
        .ok_or_else(|| fail("invalid vault reference".into()))?;
    let result = dispatch(
        data,
        reference,
        oauth_action(account, p, kind, model, args)?,
    )
    .map_err(fail)?;
    serde_json::from_value(result).map_err(|_| fail("invalid protected provider reply".into()))
}
pub(crate) struct VaultOAuthProvider {
    data: SinomoDataDir,
    account: ProviderAccountConfig,
    provider: RenewalProtocol,
    model: String,
    info: LanguageModelProviderInfo,
}
impl VaultOAuthProvider {
    pub(crate) fn new(
        data: &SinomoDataDir,
        account: &ProviderAccountConfig,
        provider: RenewalProtocol,
        model: &str,
    ) -> Result<Self, LanguageModelError> {
        Ok(Self {
            data: data.clone(),
            account: account.clone(),
            provider,
            model: model.into(),
            info: crate::configured_protocol_provider(data, provider.provider(), model, None)?
                .info(),
        })
    }
}
impl LanguageModelProvider for VaultOAuthProvider {
    fn info(&self) -> LanguageModelProviderInfo {
        self.info.clone()
    }
    fn available_models(&self) -> Result<Vec<String>, LanguageModelError> {
        oauth_call(
            &self.data,
            &self.account,
            self.provider,
            OAuthOperation::Models,
            &self.model,
            serde_json::Value::Null,
        )
    }
    fn complete(
        &self,
        request: &LanguageModelRequest,
    ) -> Result<LanguageModelResponse, LanguageModelError> {
        let model = crate::selected_model(&self.model, request);
        oauth_call(
            &self.data,
            &self.account,
            self.provider,
            OAuthOperation::Chat,
            &model,
            serde_json::to_value(request).map_err(|e| {
                LanguageModelError::RequestSerialization {
                    detail: e.to_string(),
                }
            })?,
        )
    }
}

/// Device-code credentials are delivered only to the trusted local operator flow.
pub fn acquire_device_credential(
    provider: RenewalProtocol,
    on_prompt: impl FnOnce(String, String),
) -> Result<sinomo_runtime::api::vault::SecretValue, String> {
    use sinomo_runtime::api::vault::SecretValue;
    use std::time::{Duration, Instant};
    let failure =
        |_: LanguageModelError| "Provider authorization failed. Reconnect the account.".to_string();
    match provider {
        RenewalProtocol::Codex => {
            let client =
                crate::OpenAiResponsesCodexClient::new(crate::OpenAiResponsesCodexConfig {
                    credentials_path: None,
                    ..Default::default()
                });
            let device = client.device_login_start().map_err(failure)?;
            on_prompt(device.verification_uri.clone(), device.user_code.clone());
            let deadline = Instant::now() + Duration::from_secs(device.expires_in);
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_secs(device.interval.max(5)));
                if let Some(token) = client
                    .poll_device_credential(&device)
                    .map_err(failure)?
                    .tokens
                {
                    return Ok(SecretValue::new(
                        serde_json::to_string(&token)
                            .map_err(|_| "Invalid authorization response")?,
                    ));
                }
            }
        }
        RenewalProtocol::GitHubCopilot => {
            let client = crate::GitHubCopilotProvider::new(crate::GitHubCopilotConfig {
                token_store_path: None,
                ..Default::default()
            });
            let device = client.device_login_start().map_err(failure)?;
            on_prompt(device.verification_uri.clone(), device.user_code.clone());
            let deadline = Instant::now()
                + Duration::from_secs(if device.expires_in == 0 {
                    900
                } else {
                    device.expires_in
                });
            let mut interval = Duration::from_secs(device.interval.max(5));
            while Instant::now() < deadline {
                std::thread::sleep(interval);
                let result = client
                    .poll_device_credential(&device.device_code)
                    .map_err(failure)?;
                if let Some(token) = result.access_token {
                    let (id, login) = client.signed_in_user(&token)?;
                    return Ok(SecretValue::new(serde_json::json!({
                        "github_token": token, "source": "device-login", "created_at_unix": crate::unix_timestamp(),
                        "github_user_id": id, "github_login": login
                    }).to_string()));
                }
                match result.error.as_deref() {
                    None | Some("authorization_pending") => (),
                    Some("slow_down") => {
                        interval += Duration::from_secs(result.interval.unwrap_or(5))
                    }
                    _ => return Err("The provider denied or expired authorization.".into()),
                }
            }
        }
        _ => return Err("Provider does not use device authorization.".into()),
    }
    Err("Device authorization expired.".into())
}

pub fn oauth_grants(provider: RenewalProtocol, base: &str, model: &str) -> Vec<(String, String)> {
    let mut scopes: Vec<_> = [
        OAuthOperation::Chat,
        OAuthOperation::Models,
        OAuthOperation::Usage,
        OAuthOperation::Image,
        OAuthOperation::ImageEdit,
        OAuthOperation::Search,
    ]
    .into_iter()
    .filter_map(|kind| {
        oauth_endpoint(provider, kind, base, model)
            .ok()
            .map(|url| (provider.operation(kind).to_owned(), url))
    })
    .collect();
    if provider == RenewalProtocol::Codex {
        for endpoint in
            voice::default_endpoints(sinomo_runtime::api::vault::VoiceProvider::Codex, None)
        {
            scopes.push(("provider.codex.voice".into(), endpoint));
        }
    }
    scopes
}

/// Resolve account binding and cutover from the same confirmed control-plane revision.
/// When authority is unavailable, a caller must not fall back to an ambient token.
pub fn provider_configuration(
    data: &SinomoDataDir,
) -> Result<(crate::ModelConfig, bool), LanguageModelError> {
    use sinomo_runtime::{
        api,
        network::{ClusterPaths, ObjectRpcRequest},
        kv,
    };
    let fail = || LanguageModelError::ConfigStore {
        path: "lm.providers".into(),
        detail: "Authoritative credential binding unavailable.".into(),
    };
    if !ClusterPaths::new(data)
        .state
        .try_exists()
        .map_err(|_| fail())?
    {
        return crate::model_config_store()?
            .get_typed(data, None, crate::LM_PROVIDER_CONFIG_KEY)
            .map(|config| (config, false))
            .map_err(|_| fail());
    }
    let daemon = api::DaemonApiClient::connect_for_paths(&api::DaemonPaths::new(data))
        .map_err(|_| fail())?;
    let keys = vec![
        crate::LM_PROVIDER_CONFIG_KV_KEY.into(),
        kv::VAULT_WRITER_FLOOR_KEY.into(),
    ];
    let body = kv::cluster_kv_authoritative_entries_rpc_payload(&keys).map_err(|_| fail())?;
    let req = ObjectRpcRequest::from_encoded_body(body.route, body.category, body.body);
    let reply = api::send_daemon_rpc(daemon.address(), &req, std::time::Duration::from_secs(10))
        .map_err(|_| fail())?;
    reply.error_detail().map_err(|_| fail())?;
    let read = kv::decode_cluster_kv_authoritative_entries_rpc_body(&reply.body, &keys)
        .map_err(|_| fail())?;
    let floor = match &read.value[1] {
        None => false,
        Some(e)
            if e.decode::<kv::RaftWriterProtocol>().ok()
                == Some(kv::RaftWriterProtocol::VaultV1) =>
        {
            true
        }
        _ => return Err(fail()),
    };
    let config = match &read.value[0] {
        Some(entry) => crate::decode_model_config_entry(entry)?,
        None if floor => crate::ModelConfig::default(),
        None => crate::model_config_store()?
            .get_typed(data, None, crate::LM_PROVIDER_CONFIG_KEY)
            .map_err(|_| fail())?,
    };
    Ok((config, floor))
}
pub struct VaultHostedModel {
    data: SinomoDataDir,
    account: ProviderAccountConfig,
    reference: ItemRef,
    codex: bool,
}
impl VaultHostedModel {
    pub fn for_config(data: &SinomoDataDir, config: &crate::ModelConfig) -> Option<Self> {
        let preferred = config.default_provider.as_deref();
        let order = if preferred == Some("codex") {
            ["codex", "openai"]
        } else {
            ["openai", "codex"]
        };
        for p in order {
            let eligible = |a: &&ProviderAccountConfig| {
                a.enabled && a.provider == p && a.credential_ref.is_some()
            };
            let mut accounts = config.accounts.iter().filter(eligible);
            let selected = if preferred == Some(p) {
                accounts
                    .clone()
                    .find(|a| Some(&a.account) == config.default_account.as_ref())
            } else {
                None
            };
            let Some(account) = selected.or_else(|| accounts.next()) else {
                continue;
            };
            return Some(Self {
                data: data.clone(),
                reference: ItemRef::parse(account.credential_ref.as_deref()?)?,
                account: account.clone(),
                codex: p == "codex",
            });
        }
        None
    }
    pub fn provider_id(&self) -> &'static str {
        if self.codex { "codex" } else { "openai" }
    }
    fn hosted<T: serde::Serialize, R: serde::de::DeserializeOwned>(
        &self,
        kind: sinomo_runtime::api::vault::HostedOperation,
        value: &T,
    ) -> Result<R, String> {
        let args = serde_json::to_value(value).map_err(|_| "Invalid hosted request")?;
        if self.codex {
            let op = match kind {
                sinomo_runtime::api::vault::HostedOperation::Image => OAuthOperation::Image,
                sinomo_runtime::api::vault::HostedOperation::ImageEdit => OAuthOperation::ImageEdit,
                sinomo_runtime::api::vault::HostedOperation::Search => OAuthOperation::Search,
            };
            return oauth_call(
                &self.data,
                &self.account,
                RenewalProtocol::Codex,
                op,
                crate::PROVIDER_DEFAULT_MODEL,
                args,
            )
            .map_err(|e| e.to_string());
        }
        let base = self
            .account
            .api_base_url
            .clone()
            .unwrap_or_else(|| crate::OpenAiConfig::default().api_base_url);
        let reply = dispatch(
            &self.data,
            self.reference.clone(),
            VaultAction::OpenAiHosted {
                kind,
                endpoint: openai_hosted_endpoint(&base, kind),
                arguments: args,
            },
        )?;
        serde_json::from_value(reply).map_err(|_| "Invalid hosted reply".into())
    }
    pub fn search(
        &self,
        request: &crate::OpenAiWebSearchRequest,
    ) -> Result<crate::OpenAiWebSearchResponse, String> {
        self.hosted(sinomo_runtime::api::vault::HostedOperation::Search, request)
    }
    pub fn image(
        &self,
        request: &crate::OpenAiImageRequest,
    ) -> Result<crate::OpenAiImageResponse, String> {
        self.hosted(
            if request.referenced_images.is_empty() {
                sinomo_runtime::api::vault::HostedOperation::Image
            } else {
                sinomo_runtime::api::vault::HostedOperation::ImageEdit
            },
            request,
        )
    }
}
fn openai_hosted_endpoint(base: &str, kind: sinomo_runtime::api::vault::HostedOperation) -> String {
    use sinomo_runtime::api::vault::HostedOperation::*;
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        match kind {
            Image => "images/generations",
            ImageEdit => "images/edits",
            Search => "responses",
        }
    )
}

pub mod voice;
#[cfg(feature = "vault-executor")]
pub use voice::new_effect_host;

pub(crate) fn effective_binding(
    data: &SinomoDataDir,
    provider: &str,
    requested: Option<&ProviderAccountConfig>,
) -> Result<Option<ProviderAccountConfig>, LanguageModelError> {
    if let Some(account) = requested
        && account.credential_ref.is_some()
        && !sinomo_runtime::network::ClusterPaths::new(data)
            .state
            .try_exists()
            .map_err(|_| LanguageModelError::ConfigStore {
                path: "lm.providers".into(),
                detail: "Cannot verify cluster membership.".into(),
            })?
    {
        return Ok(Some(account.clone()));
    }
    if crate::node_accounts::manages(provider) {
        let (config, _) = provider_configuration(data)?;
        let name = crate::normalize_provider_account_name(
            requested.map(|a| a.account.as_str()).or_else(|| {
                (config.default_provider.as_deref() == Some(provider))
                    .then_some(config.default_account.as_deref())
                    .flatten()
            }),
        );
        let current = config
            .accounts
            .iter()
            .find(|a| a.provider == provider && a.account == name && a.node_account.is_some());
        if let Some(a) = current.filter(|a| a.enabled) {
            return Ok(Some(a.clone()));
        }
        if current.is_some()
            || requested.is_some_and(|a| a.node_account.is_some())
            || crate::node_accounts::PlacementScope::current().is_some()
        {
            return Err(LanguageModelError::AuthenticationRequired {
                provider: provider.into(),
                detail: "The selected shared account is disabled or unavailable.".into(),
            });
        }
        return Ok(None);
    }
    if ApiKeyProvider::from_id(provider).is_none()
        && RenewalProtocol::from_provider(provider).is_none()
    {
        return Ok(None);
    }
    let (config, cutover) = provider_configuration(data)?;
    let name = requested.map(|a| a.account.as_str()).or_else(|| {
        (config.default_provider.as_deref() == Some(provider))
            .then_some(config.default_account.as_deref())
            .flatten()
    });
    if let Some(a) = crate::provider_account_config(&config, provider, name)
        && a.credential_ref.is_some()
    {
        return Ok(Some(a.clone()));
    }
    if cutover || requested.is_some_and(|a| a.credential_ref.is_some()) {
        return Err(LanguageModelError::AuthenticationRequired {
            provider: provider.into(),
            detail: "Select or connect a vault account on this cluster.".into(),
        });
    }
    Ok(None)
}

#[cfg(test)]
mod effect_grant_tests {
    use super::*;
    #[test]
    fn hosted_operations_are_bound_to_distinct_provider_paths() {
        let base = "https://fixture.test/codex";
        assert_eq!(
            oauth_endpoint(RenewalProtocol::Codex, OAuthOperation::Image, base, "").unwrap(),
            format!("{base}/images/generations")
        );
        assert_eq!(
            oauth_endpoint(RenewalProtocol::Codex, OAuthOperation::ImageEdit, base, "").unwrap(),
            format!("{base}/images/edits")
        );
        assert_eq!(
            oauth_endpoint(RenewalProtocol::Codex, OAuthOperation::Search, base, "").unwrap(),
            format!("{base}/alpha/search")
        );
        assert!(oauth_endpoint(RenewalProtocol::Claude, OAuthOperation::Image, base, "").is_err());
    }
}

pub fn record_host_available(data: &SinomoDataDir) -> bool {
    HOSTS
        .get()
        .and_then(|all| all.lock().ok()?.get(&data.root())?.upgrade())
        .is_some_and(|host| host.catalog.is_some())
}

pub fn approved_record_actions(data: &SinomoDataDir, actor: AgentActions) -> Vec<RecordBinding> {
    let host = HOSTS
        .get()
        .and_then(|all| all.lock().ok()?.get(&data.root())?.upgrade());
    host.and_then(|host| host.catalog.as_ref()?.as_ref()(actor).ok())
        .unwrap_or_default()
}
pub fn use_record(
    data: &SinomoDataDir,
    actor: AgentActions,
    binding: RecordBinding,
    invoice: Option<String>,
) -> Result<serde_json::Value, String> {
    use_record_with_receipt(data, actor, binding, invoice, Id::generate())
}

pub fn use_record_with_receipt(
    data: &SinomoDataDir,
    actor: AgentActions,
    binding: RecordBinding,
    invoice: Option<String>,
    invocation: Id,
) -> Result<serde_json::Value, String> {
    let host = HOSTS
        .get()
        .and_then(|all| all.lock().ok()?.get(&data.root())?.upgrade())
        .ok_or("Protected agent host is unavailable")?;
    let action = VaultAction::Record {
        binding: binding.clone(),
        invocation: invocation.clone(),
        invoice,
    };
    let reply = (host.use_item)(UseRequest {
        participant: actor.participant,
        agent: Some(actor.session),
        reference: binding.reference,
        action,
    })?;
    if reply.get("receipt").and_then(|id| id.as_str()) != Some(invocation.as_str()) {
        return Ok(serde_json::json!({"receipt":invocation,"outcome":"unknown"}));
    }
    if reply.get("outcome").and_then(|v| v.as_str()) == Some("failed") {
        return Err(reply
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("Credential operation failed.")
            .to_owned());
    }
    Ok(reply)
}

/// Exact actions and destinations reviewed when connecting an account in Providers.
pub fn provider_connection_scopes(
    target: &sinomo_runtime::api::vault::provider::ProviderAccountTarget,
) -> Result<Vec<(String, String)>, String> {
    let model = crate::effective_model_name(
        &target.provider,
        target
            .model
            .as_deref()
            .unwrap_or(crate::PROVIDER_DEFAULT_MODEL),
    );
    if target.provider == crate::OPENROUTER_PROVIDER_ID {
        sinomo_runtime::api::lm::openrouter_upstreams(&target.openrouter_upstreams)?;
    }
    if target.provider == crate::QWEN_PROVIDER_ID {
        let base = target.base.as_deref().unwrap_or(QWEN_SINGAPORE_BASE);
        let url = reqwest::Url::parse(base)
            .map_err(|_| "Enter your regional Model Studio HTTPS base URL.")?;
        if url.scheme() != "https"
            || url.username() != ""
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path().trim_end_matches('/') != "/compatible-mode/v1"
        {
            return Err(
                "Use your regional Model Studio HTTPS URL ending in /compatible-mode/v1.".into(),
            );
        }
    }
    let scopes = if let Some(p) = ApiKeyProvider::from_id(&target.provider) {
        let base = target
            .base
            .clone()
            .unwrap_or_else(|| api_key_provider_base(p));
        api_key_grant_scopes(p, &base, &model)
    } else if let Some(p) = RenewalProtocol::from_provider(&target.provider) {
        let base = target
            .base
            .clone()
            .map(Ok)
            .unwrap_or_else(|| oauth_base(p))
            .map_err(|_| "Unsupported subscription.")?;
        oauth_grants(p, &base, &model)
    } else {
        return Err("This provider uses its own connection flow.".into());
    };
    if scopes.is_empty() {
        return Err("No supported provider actions.".into());
    }
    Ok(scopes)
}
