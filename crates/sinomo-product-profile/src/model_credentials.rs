use sinomo_runtime::{
    api::vault::{MODEL_HOST, UseRequest},
    module::{ComponentDescriptor, ComponentError, ServiceRequirement, StaticComponentFactory},
};
use std::{sync::Arc, time::Duration};

pub(crate) fn factory() -> Result<StaticComponentFactory, ComponentError> {
    let requirement = ServiceRequirement::new("sinomo.vault", "1.0.0")
        .with_caller_capability("use")
        .with_caller_capability("actions")
        .with_operation("use")
        .with_operation("actions");
    let descriptor = ComponentDescriptor::new(MODEL_HOST, env!("CARGO_PKG_VERSION"))
        .require(requirement.clone());
    StaticComponentFactory::new(descriptor, move |context, scope| {
        let Some(runtime) = context.runtime().cloned() else {
            return Ok(());
        };
        let client = context.service_client(scope.descriptor())?;
        let requirement = requirement.clone();
        let catalog_client = client.clone();
        let catalog_requirement = requirement.clone();
        let catalog_runtime = runtime.clone();
        let catalog = Arc::new(
            move |actor: sinomo_runtime::api::vault::records::AgentActions| {
                let work = catalog_client.call_local_on_provider(
                    "sinomo-vault",
                    &catalog_requirement,
                    "actions",
                    "agent-record-actions",
                    None,
                    &actor,
                    Duration::from_secs(8),
                    512 * 1024,
                );
                match tokio::runtime::Handle::try_current() {
                    Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                        tokio::task::block_in_place(|| catalog_runtime.block_on(work))
                    }
                    Ok(_) => Err("Record discovery requires a model worker".into()),
                    Err(_) => catalog_runtime.block_on(work),
                }
            },
        );
        let dispatcher = Arc::new(move |request: UseRequest| {
            let client = client.clone();
            let requirement = requirement.clone();
            let receipt = match &request.action {
                sinomo_runtime::api::vault::VaultAction::Record { invocation, .. } => {
                    Some(invocation.clone())
                }
                _ => None,
            };
            let operation_id = receipt
                .clone()
                .unwrap_or_else(sinomo_runtime::core::Id::generate);
            let work = async move {
                client
                    .call_local_on_provider(
                        "sinomo-vault",
                        &requirement,
                        "use",
                        operation_id.as_str(),
                        None,
                        &request,
                        Duration::from_secs(95),
                        8 * 1024 * 1024 + 65536,
                    )
                    .await
            };
            let result = match tokio::runtime::Handle::try_current() {
                Ok(handle)
                    if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread =>
                {
                    tokio::task::block_in_place(|| runtime.block_on(work))
                }
                Ok(_) => Err("blocking model invocation requires a model worker".into()),
                Err(_) => runtime.block_on(work),
            };
            match (result, receipt) {
                (Err(_), Some(receipt)) => {
                    Ok(serde_json::json!({"outcome":"unknown","receipt":receipt}))
                }
                (other, _) => other,
            }
        });
        let host = sinomo_lm::vault::ModelVaultHost::bind_with_catalog(
            context.data_dir(),
            dispatcher,
            Some(catalog),
        )
        .map_err(|e| ComponentError::component(MODEL_HOST, e))?;
        scope.defer(move || drop(host));
        Ok(())
    })
}

struct Effects(Arc<dyn sinomo_runtime::api::vault::CredentialEffects>);
pub(crate) fn effect_host() -> Arc<dyn sinomo_runtime::api::vault::CredentialEffects> {
    Arc::new(Effects(sinomo_lm::vault::new_effect_host()))
}
impl sinomo_runtime::api::vault::CredentialEffects for Effects {
    fn record_status<'a>(
        &'a self,
        endpoint: &'a str,
        receipt: &'a sinomo_runtime::core::Id,
        guard: &'a sinomo_runtime::api::vault::CredentialGuard<'a>,
    ) -> sinomo_runtime::api::vault::ReceiptStatusFuture<'a> {
        Box::pin(crate::delegated_credentials::record_status(
            endpoint, receipt, guard,
        ))
    }
    fn redeem_firebase<'a>(
        &'a self,
        proof: &'a sinomo_runtime::api::vault::FirebaseProof,
        code: &'a str,
        client_secret: Option<&'a str>,
    ) -> sinomo_runtime::api::vault::CredentialRefreshFuture<'a> {
        Box::pin(sinomo_firebase_hosting::redeem_firebase(
            proof,
            code,
            client_secret,
        ))
    }
    fn execute<'a>(
        &'a self,
        id: &'a sinomo_runtime::api::vault::EffectIdentity,
        action: &'a sinomo_runtime::api::vault::VaultAction,
        value: &'a sinomo_runtime::api::vault::SecretValue,
    ) -> sinomo_runtime::api::vault::CredentialEffectFuture<'a> {
        if matches!(
            action,
            sinomo_runtime::api::vault::VaultAction::Firebase { .. }
        ) {
            Box::pin(async { Err(sinomo_runtime::api::vault::CredentialEffectError::Invalid) })
        } else {
            self.0.execute(id, action, value)
        }
    }
    fn execute_checked<'a>(
        &'a self,
        id: &'a sinomo_runtime::api::vault::EffectIdentity,
        action: &'a sinomo_runtime::api::vault::VaultAction,
        value: &'a sinomo_runtime::api::vault::SecretValue,
        guard: &'a sinomo_runtime::api::vault::CredentialGuard<'a>,
    ) -> sinomo_runtime::api::vault::CredentialEffectFuture<'a> {
        if matches!(
            action,
            sinomo_runtime::api::vault::VaultAction::Record { .. }
        ) {
            return Box::pin(crate::delegated_credentials::execute(action, value, guard));
        }
        if matches!(
            action,
            sinomo_runtime::api::vault::VaultAction::Firebase { .. }
        ) {
            Box::pin(sinomo_firebase_hosting::protected_site(action, value, guard))
        } else {
            self.0.execute_checked(id, action, value, guard)
        }
    }
    fn invalidate(&self, item: Option<&sinomo_runtime::api::vault::ItemRef>, keep: Option<u64>) {
        self.0.invalidate(item, keep)
    }
}
