//! Host-bound model invocation. Only a mounted model component can dispatch a
//! credential-bearing operation. Request metadata never supplies caller identity.
use crate::{
    DeepSeekConfig, DeepSeekProvider, LanguageModelError, LanguageModelProvider,
    LanguageModelProviderInfo, LanguageModelRequest, LanguageModelResponse, ProviderAccountConfig,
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
static HOSTS: OnceLock<Mutex<BTreeMap<PathBuf, Weak<ModelVaultDispatcher>>>> = OnceLock::new();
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

pub struct ModelVaultHost {
    path: PathBuf,
    dispatcher: Arc<ModelVaultDispatcher>,
}
impl ModelVaultHost {
    pub fn bind(
        data: &SinomoDataDir,
        dispatcher: Arc<ModelVaultDispatcher>,
    ) -> Result<Self, String> {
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

pub(crate) struct VaultProvider {
    data: SinomoDataDir,
    reference: ItemRef,
    config: DeepSeekConfig,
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
        if provider != DeepSeekProvider::PROVIDER_ID {
            return Err(fail("unsupported vault provider operation"));
        }
        let reference =
            ItemRef::parse(encoded).ok_or_else(|| fail("invalid credential reference"))?;
        let mut config = DeepSeekConfig {
            default_model: model.into(),
            options: crate::provider_options_for_model(Some(account), model),
            ..Default::default()
        };
        if let Some(url) = &account.api_base_url {
            config.api_base_url = url.clone();
        }
        Ok(Self {
            data: data.clone(),
            reference,
            config,
        })
    }
}
impl LanguageModelProvider for VaultProvider {
    fn info(&self) -> LanguageModelProviderInfo {
        DeepSeekProvider::default().info()
    }

    fn complete(
        &self,
        request: &LanguageModelRequest,
    ) -> Result<LanguageModelResponse, LanguageModelError> {
        let model = crate::selected_model(&self.config.default_model, request);
        let fail = |detail: String| LanguageModelError::ProviderInvocationFailed {
            provider: DeepSeekProvider::PROVIDER_ID.into(),
            model: model.clone(),
            detail,
        };
        let host = HOSTS
            .get()
            .and_then(|hosts| hosts.lock().ok()?.get(&self.data.root())?.upgrade())
            .ok_or_else(|| fail("protected model host is unavailable".into()))?;
        let payload = crate::deepseek::vault_payload(&self.config, request, &model)?;
        let endpoint = crate::deepseek::deepseek_completion_endpoint(&self.config.api_base_url);
        let reply = host(UseRequest {
            reference: self.reference.clone(),
            agent: SESSION.with_borrow(Clone::clone),
            action: VaultAction::DeepSeekChat { endpoint, payload },
        })
        .map_err(fail)?;
        Ok(crate::deepseek::vault_response(
            &self.config,
            &reply,
            &model,
        ))
    }
}
