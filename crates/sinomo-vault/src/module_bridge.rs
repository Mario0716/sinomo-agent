//! Private invocation transport. The native loader supplies the image digest;
//! the caller cannot select its own module or attach a host callback to a daemon RPC.
use crate::{Error, Result, service::VaultService, store::modules::Permit};
use sinomo_core::{
    Id,
    local::SinomoDataDir,
    network::{NetworkError, ObjectRpcRequest},
};
use sinomo_module::{
    NativeDylibModuleLoaderState, NativeDylibModuleRouteTarget, NativeModuleHostCallbacks,
    NativeModuleOperationCancellationToken, NativeModuleRequestPreparer,
};
use sinomo_module_api::{
    NativeModuleDescriptor, decode_sobj, encode_sobj, host::HostServiceRequest, vault as wire,
};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex, Weak},
};
type Callbacks = BTreeMap<String, Arc<dyn NativeModuleHostCallbacks>>;

#[derive(Default)]
pub struct ModuleVaultHost(Mutex<Weak<Host>>);
pub(crate) struct Host {
    pub service: VaultService,
    runtime: tokio::runtime::Handle,
}
impl ModuleVaultHost {
    pub(crate) fn activate(
        &self,
        service: VaultService,
        runtime: tokio::runtime::Handle,
    ) -> Arc<Host> {
        let active = Arc::new(Host { service, runtime });
        if let Ok(mut slot) = self.0.lock() {
            *slot = Arc::downgrade(&active);
        }
        active
    }
}
impl NativeModuleRequestPreparer for ModuleVaultHost {
    fn id(&self) -> &'static str {
        "sinomo.module-vault"
    }
    fn prepare(
        &self,
        _: &Path,
        _: &NativeDylibModuleRouteTarget,
        _: &mut ObjectRpcRequest,
    ) -> std::result::Result<(), NetworkError> {
        Ok(())
    }
    fn host_services_for_artifact(
        &self,
        data: &Path,
        descriptor: &NativeModuleDescriptor,
        image: &NativeDylibModuleLoaderState,
        cancellation: &NativeModuleOperationCancellationToken,
    ) -> std::result::Result<Callbacks, NetworkError> {
        if !descriptor.component.requirements.iter().any(|r| {
            r.interface_id == wire::INTERFACE
                && r.interface_version == wire::VERSION
                && r.operations.iter().any(|op| op == wire::ACCESS)
        }) {
            return Ok(BTreeMap::new());
        }
        let active = self
            .0
            .lock()
            .ok()
            .and_then(|w| w.upgrade())
            .filter(|a| a.service.data.root() == data);
        let Some(active) = active else {
            return Ok(BTreeMap::new());
        };
        let callback = BoundInvocation {
            host: Arc::downgrade(&active),
            data: SinomoDataDir::new(data),
            module: descriptor.module_id.clone(),
            id: image.module_id.clone(),
            digest: image.content_hash.clone(),
            activated: image.activated_at.clone(),
            cancel: cancellation.clone(),
        };
        Ok([(
            wire::INTERFACE.to_owned(),
            Arc::new(callback) as Arc<dyn NativeModuleHostCallbacks>,
        )]
        .into())
    }
}

pub(crate) struct BoundInvocation {
    host: Weak<Host>,
    data: SinomoDataDir,
    module: String,
    id: Id,
    digest: String,
    activated: String,
    cancel: NativeModuleOperationCancellationToken,
}
impl BoundInvocation {
    pub(crate) fn authorize(&self, service: &VaultService) -> Result<Permit> {
        if self.cancel.is_cancelled() {
            return Err(Error::Denied);
        }
        let current =
            sinomo_module::read_native_dylib_module_loader_state(&self.data.root(), &self.id)
                .map_err(|_| Error::Denied)?
                .ok_or(Error::Denied)?;
        if current.content_hash != self.digest || current.activated_at != self.activated {
            return Err(Error::Denied);
        }
        let live = service.live.lock().map_err(|_| Error::Storage)?;
        live.store.check_host()?;
        let permit = live.store.module_permit(&self.module)?;
        if permit.module != self.module || permit.artifact != self.digest {
            return Err(Error::Denied);
        }
        Ok(permit)
    }
}
impl NativeModuleHostCallbacks for BoundInvocation {
    fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled() || self.host.strong_count() == 0
    }
    fn host_service(&self, call: &HostServiceRequest) -> std::result::Result<Vec<u8>, String> {
        if call.interface_id != wire::INTERFACE
            || call.interface_version != wire::VERSION
            || call.operation != wire::ACCESS
            || call.payload_sobj.len() > 2 * 1024 * 1024
        {
            return Err("Invalid module vault call.".into());
        }
        let host = self
            .host
            .upgrade()
            .ok_or("Module vault service unloaded.")?;
        let permit = self.authorize(&host.service).map_err(|e| e.to_string())?;
        let request =
            decode_sobj(&call.payload_sobj).map_err(|_| "Invalid module vault request.")?;
        let reply = match host
            .runtime
            .block_on(host.service.module_secret(self, permit, request))
        {
            Ok(reply) => reply,
            Err(Error::Reauthenticate) => wire::ModuleSecretReply::Reconnect,
            Err(Error::Invalid | Error::Denied) => wire::ModuleSecretReply::ReviewSite,
            Err(_) => wire::ModuleSecretReply::Unavailable,
        };
        encode_sobj(&reply).map_err(|_| "Invalid module vault reply.".into())
    }
}

#[cfg(test)]
#[path = "module_tests.rs"]
mod tests;
