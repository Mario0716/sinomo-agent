use sinomo_runtime::{
    api::vault::{MODEL_HOST, UseRequest},
    module::{ComponentDescriptor, ComponentError, ServiceRequirement, StaticComponentFactory},
};
use std::{sync::Arc, time::Duration};

pub(crate) fn factory() -> Result<StaticComponentFactory, ComponentError> {
    let requirement = ServiceRequirement::new("sinomo.vault", "1.0.0")
        .with_caller_capability("use")
        .with_operation("use");
    let descriptor = ComponentDescriptor::new(MODEL_HOST, env!("CARGO_PKG_VERSION"))
        .require(requirement.clone());
    StaticComponentFactory::new(descriptor, move |context, scope| {
        let Some(runtime) = context.runtime().cloned() else {
            return Ok(());
        };
        let client = context.service_client(scope.descriptor())?;
        let requirement = requirement.clone();
        let dispatcher = Arc::new(move |request: UseRequest| {
            let client = client.clone();
            let requirement = requirement.clone();
            let work = async move {
                client
                    .call_local_on_provider(
                        "sinomo-vault",
                        &requirement,
                        "use",
                        sinomo_runtime::core::Id::generate().as_str(),
                        None,
                        &request,
                        Duration::from_secs(95),
                        8 * 1024 * 1024 + 65536,
                    )
                    .await
            };
            match tokio::runtime::Handle::try_current() {
                Ok(handle)
                    if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread =>
                {
                    tokio::task::block_in_place(|| runtime.block_on(work))
                }
                Ok(_) => Err("blocking model invocation requires a model worker".into()),
                Err(_) => runtime.block_on(work),
            }
        });
        let host = sinomo_lm::vault::ModelVaultHost::bind(context.data_dir(), dispatcher)
            .map_err(|e| ComponentError::component(MODEL_HOST, e))?;
        scope.defer(move || drop(host));
        Ok(())
    })
}
