//! Invocation owner for the application shell's module slots: workspace
//! panels and documents, app commands, and status items. Providers are
//! resolved from the compiled UI catalog. Document controls can use the
//! invocation-bound module vault when the host grants custody to the loaded image.
use std::path::{Path, PathBuf};
use std::time::Duration;

use sinomo_core::network::ObjectRpcRequest;
use sinomo_core::service::{
    Service, ServiceContext, ServiceDisposition, ServiceError, ServiceFuture,
    ServiceRegistryBuilder, ServiceRoute,
};
use sinomo_module_api::app::*;
use sinomo_module_api::panels::validate_response;
use sinomo_module_api::{ServiceRequirement, UiContributionPayload, decode_sobj};

use crate::{
    ActiveNativeComponent, ActiveNativeComponentResponse, UiExtensionCatalogRequest,
    ui_extension_catalog_for_host,
};

const MAX_PANEL_STATE_BYTES: usize = 64 * 1024;

/// One slot's provider contract.
struct Slot {
    point: &'static str,
    schema: &'static str,
    interface: &'static str,
    operation: &'static str,
}

const PANEL_SLOT: Slot = Slot {
    point: WORKSPACE_PANELS,
    schema: WORKSPACE_PANEL_SCHEMA,
    interface: WORKSPACE_PANEL_INTERFACE,
    operation: WORKSPACE_PANEL_RENDER,
};

const DOCUMENT_SLOT: Slot = Slot {
    point: WORKSPACE_PANELS,
    schema: WORKSPACE_DOCUMENT_SCHEMA,
    interface: WORKSPACE_DOCUMENT_INTERFACE,
    operation: WORKSPACE_DOCUMENT_GET,
};

const COMMAND_SLOT: Slot = Slot {
    point: APP_COMMANDS,
    schema: APP_COMMAND_SCHEMA,
    interface: APP_COMMAND_INTERFACE,
    operation: APP_COMMAND_RUN,
};

const STATUS_SLOT: Slot = Slot {
    point: STATUS_ITEMS,
    schema: STATUS_ITEM_SCHEMA,
    interface: STATUS_ITEM_INTERFACE,
    operation: STATUS_ITEM_READ,
};

/// Find the active contribution in the compiled catalog and bind its
/// provider, refusing a stale catalog or a provider that no longer declares
/// the contribution.
fn resolve<Definition: serde::de::DeserializeOwned>(
    data_dir_root: &Path,
    slot: &Slot,
    module_id: &str,
    contribution_id: &str,
    expected_generation: Option<u64>,
    service_id: impl Fn(&Definition) -> Result<&str, String>,
) -> Result<ActiveNativeComponent, String> {
    let module_id = crate::parse_native_dylib_module_id(module_id).map_err(|e| e.to_string())?;
    let catalog = ui_extension_catalog_for_host(
        data_dir_root,
        &UiExtensionCatalogRequest {
            extension_point_id: Some(slot.point.into()),
        },
    )?;
    if expected_generation.is_some_and(|generation| generation != catalog.registry_generation) {
        return Err("module catalog changed; refresh and try again".into());
    }
    let entry = catalog
        .entries
        .iter()
        .find(|entry| {
            entry.module_id == module_id.as_str()
                && entry.contribution.contribution_id == contribution_id
        })
        .ok_or("contribution is not active in the compiled catalog")?;
    let UiContributionPayload::Declarative {
        schema_id,
        payload_sobj,
    } = &entry.contribution.payload
    else {
        return Err("contribution is not declarative".into());
    };
    if schema_id != slot.schema {
        return Err("unsupported contribution schema".into());
    }
    let definition: Definition = decode_sobj(payload_sobj).map_err(|e| e.to_string())?;
    let requirement = ServiceRequirement::new(slot.interface, "1.0.0")
        .from_service(service_id(&definition)?)
        .with_operation(slot.operation);
    let provider = unsafe { ActiveNativeComponent::resolve_shared(data_dir_root, &requirement) }
        .map_err(|e| e.to_string())?;
    if crate::parse_native_dylib_module_id(&provider.descriptor().module_id)
        .map_err(|e| e.to_string())?
        != module_id
    {
        return Err("provider identity changed".into());
    }
    if provider.descriptor().module_version != entry.module_version
        || !provider
            .descriptor()
            .surfaces
            .ui_contributions
            .contains(&entry.contribution)
    {
        return Err("contribution changed; refresh the catalog".into());
    }
    Ok(provider)
}

fn value<Response>(response: ActiveNativeComponentResponse<Response>) -> Result<Response, String> {
    match response {
        ActiveNativeComponentResponse::Value(value) => Ok(value),
        ActiveNativeComponentResponse::Error(error) => Err(error.detail),
    }
}

pub fn render_workspace_panel(
    data_dir_root: &Path,
    request: WorkspacePanelRequest,
) -> Result<WorkspacePanelResponse, String> {
    request
        .render
        .viewport
        .validate()
        .map_err(|e| e.to_string())?;
    if serde_json::to_vec(&request.render.state)
        .map_err(|e| e.to_string())?
        .len()
        > MAX_PANEL_STATE_BYTES
    {
        return Err("panel state exceeds limit".into());
    }
    let provider = resolve(
        data_dir_root,
        &PANEL_SLOT,
        &request.module_id,
        &request.contribution_id,
        request.expected_generation,
        |definition: &WorkspacePanelDefinition| {
            definition.validate()?;
            Ok(&definition.service_id)
        },
    )?;
    let response = value(
        provider
            .invoke_sobj(WORKSPACE_PANEL_RENDER, &request.render, None)
            .map_err(|e| e.to_string())?,
    )?;
    validate_response(&response)?;
    Ok(response)
}

pub fn workspace_document(
    root: &Path,
    request: WorkspaceDocumentRequest,
) -> Result<WorkspaceDocument, String> {
    let provider = resolve(
        root,
        &DOCUMENT_SLOT,
        &request.module_id,
        &request.contribution_id,
        Some(request.expected_generation),
        |definition: &WorkspacePanelDefinition| {
            definition.validate()?;
            Ok(&definition.service_id)
        },
    )?;
    let document: WorkspaceDocument = value(
        provider
            .invoke_sobj(WORKSPACE_DOCUMENT_GET, &request.contribution_id, None)
            .map_err(|e| e.to_string())?,
    )?;
    document.validate()?;
    Ok(document)
}

pub fn control_workspace_document(
    root: &Path,
    request: WorkspaceDocumentControlRequest,
) -> Result<serde_json::Value, String> {
    document_control(root, request, None, None)
}

fn document_control(
    root: &Path,
    request: WorkspaceDocumentControlRequest,
    body: Option<sinomo_module_api::NativeModuleStagedBody>,
    preparer: Option<&dyn crate::NativeModuleRequestPreparer>,
) -> Result<serde_json::Value, String> {
    if serde_json::to_vec(&request.input)
        .map_err(|e| e.to_string())?
        .len()
        > MAX_DOCUMENT_CONTROL_BYTES
    {
        return Err("panel control input exceeds its limit".into());
    }
    let slot = Slot {
        operation: WORKSPACE_DOCUMENT_CONTROL,
        ..DOCUMENT_SLOT
    };
    let doc = &request.document;
    let provider = resolve(
        root,
        &slot,
        &doc.module_id,
        &doc.contribution_id,
        Some(doc.expected_generation),
        |definition: &WorkspacePanelDefinition| {
            definition.validate()?;
            Ok(&definition.service_id)
        },
    )?;
    let result: serde_json::Value = value(
        provider
            .invoke_with_root(
                WORKSPACE_DOCUMENT_CONTROL,
                &request,
                None,
                Some(root),
                body,
                preparer,
            )
            .map_err(|e| e.to_string())?,
    )?;
    if serde_json::to_vec(&result)
        .map_err(|e| e.to_string())?
        .len()
        > MAX_DOCUMENT_CONTROL_RESPONSE_BYTES
    {
        return Err("panel control response exceeds its limit".into());
    }
    Ok(result)
}

const MAX_DOCUMENT_CONTROL_RESPONSE_BYTES: usize = 64 * 1024;

pub fn run_app_command(
    data_dir_root: &Path,
    request: AppCommandRequest,
) -> Result<AppCommandResponse, String> {
    let provider = resolve(
        data_dir_root,
        &COMMAND_SLOT,
        &request.module_id,
        &request.contribution_id,
        request.expected_generation,
        |definition: &AppCommandDefinition| {
            definition.validate()?;
            Ok(&definition.service_id)
        },
    )?;
    let response: AppCommandResponse = value(
        provider
            .invoke_sobj(
                APP_COMMAND_RUN,
                &AppCommandInvocation {
                    contribution_id: request.contribution_id,
                    context: request.context,
                },
                None,
            )
            .map_err(|e| e.to_string())?,
    )?;
    response.validate()?;
    Ok(response)
}

pub fn read_status_item(
    data_dir_root: &Path,
    request: StatusItemRequest,
) -> Result<StatusItemResponse, String> {
    let provider = resolve(
        data_dir_root,
        &STATUS_SLOT,
        &request.module_id,
        &request.contribution_id,
        request.expected_generation,
        |definition: &StatusItemDefinition| {
            definition.validate()?;
            Ok(&definition.service_id)
        },
    )?;
    let response: StatusItemResponse = value(
        provider
            .invoke_sobj(
                STATUS_ITEM_READ,
                &StatusItemInvocation {
                    contribution_id: request.contribution_id,
                },
                None,
            )
            .map_err(|e| e.to_string())?,
    )?;
    response.validate()?;
    Ok(response)
}

pub struct HostedAppSurfaceService {
    preparer: Option<std::sync::Arc<dyn crate::NativeModuleRequestPreparer>>,
    data_dir_root: PathBuf,
}

impl HostedAppSurfaceService {
    pub fn new(data_dir_root: PathBuf) -> Self {
        Self {
            data_dir_root,
            preparer: None,
        }
    }
}

pub fn app_surface_routes() -> Vec<ServiceRoute> {
    [
        (
            WORKSPACE_PANEL_ROUTE,
            "render a module workspace panel",
            "sinomo_module_api::app::WorkspacePanelRequest",
            "sinomo_module_api::panels::PanelRenderResponse",
        ),
        (
            WORKSPACE_DOCUMENT_ROUTE,
            "read a module workspace document",
            "sinomo_module_api::app::WorkspaceDocumentRequest",
            "sinomo_module_api::app::WorkspaceDocument",
        ),
        (
            WORKSPACE_DOCUMENT_CONTROL_ROUTE,
            "invoke the active document's declared control",
            "sinomo_module_api::app::WorkspaceDocumentControlRequest",
            "serde_json::Value",
        ),
        (
            WORKSPACE_DOCUMENT_UPLOAD_ROUTE,
            "send a bounded document control attachment",
            "sinomo_module_api::app::WorkspaceDocumentControlRequest",
            "serde_json::Value",
        ),
        (
            APP_COMMAND_ROUTE,
            "run a module app command",
            "sinomo_module_api::app::AppCommandRequest",
            "sinomo_module_api::app::AppCommandResponse",
        ),
        (
            STATUS_ITEM_ROUTE,
            "read a module status item",
            "sinomo_module_api::app::StatusItemRequest",
            "sinomo_module_api::app::StatusItemResponse",
        ),
    ]
    .into_iter()
    .map(|(route, purpose, request, response)| {
        let descriptor =
            ServiceRoute::describe(route, "module.app-surface", purpose, request, response)
                .with_auth_scope("local-command")
                .with_concurrency_limit(4)
                .with_timeout(Duration::from_secs(
                    if route == WORKSPACE_DOCUMENT_CONTROL_ROUTE {
                        45
                    } else {
                        5
                    },
                ));
        if route == WORKSPACE_DOCUMENT_UPLOAD_ROUTE {
            descriptor
                .with_request_body_mode(sinomo_core::service::ServiceBodyMode::Required)
                .with_timeout(Duration::from_secs(310))
        } else {
            descriptor
        }
    })
    .collect()
}

impl Service for HostedAppSurfaceService {
    fn name(&self) -> &'static str {
        "module.app-surface"
    }

    fn routes(&self) -> &'static [&'static str] {
        &[
            WORKSPACE_PANEL_ROUTE,
            WORKSPACE_DOCUMENT_ROUTE,
            WORKSPACE_DOCUMENT_CONTROL_ROUTE,
            WORKSPACE_DOCUMENT_UPLOAD_ROUTE,
            APP_COMMAND_ROUTE,
            STATUS_ITEM_ROUTE,
        ]
    }

    fn route_categories(&self) -> Vec<ServiceRoute> {
        app_surface_routes()
    }

    fn handle(&self, mut ctx: ServiceContext, request: ObjectRpcRequest) -> ServiceFuture<'_> {
        let root = self.data_dir_root.clone();
        let preparer = self.preparer.clone();
        Box::pin(async move {
            match request.route.as_str() {
                WORKSPACE_PANEL_ROUTE => {
                    let payload = ctx.decode_request_body(&request).await?;
                    let result =
                        tokio::task::spawn_blocking(move || render_workspace_panel(&root, payload))
                            .await
                            .map_err(|e| ServiceError::Service(e.to_string()))?
                            .map_err(ServiceError::Service)?;
                    ctx.respond_value(WORKSPACE_PANEL_ROUTE, result)?;
                }
                WORKSPACE_DOCUMENT_ROUTE => {
                    let payload = ctx.decode_request_body(&request).await?;
                    let document =
                        tokio::task::spawn_blocking(move || workspace_document(&root, payload))
                            .await
                            .map_err(|e| ServiceError::Service(e.to_string()))?
                            .map_err(ServiceError::Service)?;
                    ctx.respond_value(WORKSPACE_DOCUMENT_ROUTE, document)?;
                }
                WORKSPACE_DOCUMENT_CONTROL_ROUTE => {
                    let payload = ctx.decode_request_body(&request).await?;
                    let result = tokio::task::spawn_blocking(move || {
                        document_control(&root, payload, None, preparer.as_deref())
                    })
                    .await
                    .map_err(|e| ServiceError::Service(e.to_string()))?
                    .map_err(ServiceError::Service)?;
                    ctx.respond_value(WORKSPACE_DOCUMENT_CONTROL_ROUTE, result)?;
                }
                WORKSPACE_DOCUMENT_UPLOAD_ROUTE => {
                    use sinomo_core::service::ServiceBodyMode;
                    let payload = ctx
                        .decode_request_body_bounded(&request, MAX_DOCUMENT_CONTROL_BYTES + 4096)
                        .await?;
                    let body = ctx.take_request_body();
                    if body
                        .total_bytes()
                        .is_some_and(|n| n > MAX_DOCUMENT_UPLOAD_BYTES as u64)
                    {
                        return Err(ServiceError::Service("Document upload is too large".into()));
                    }
                    let staging = crate::NativeModuleSessionStaging::create(
                        &root,
                        ServiceBodyMode::Required,
                        ServiceBodyMode::None,
                    )?;
                    let body = crate::native_staging::stage_native_module_request_body_bounded(
                        body,
                        staging.request_body_path().expect("required attachment"),
                        &crate::NativeModuleOperationCancellationToken::new(),
                        MAX_DOCUMENT_UPLOAD_BYTES as u64,
                    )
                    .await?;
                    let result = tokio::task::spawn_blocking(move || {
                        let _staging = staging;
                        document_control(&root, payload, Some(body), preparer.as_deref())
                    })
                    .await
                    .map_err(|e| ServiceError::Service(e.to_string()))?
                    .map_err(ServiceError::Service)?;
                    ctx.respond_value(WORKSPACE_DOCUMENT_UPLOAD_ROUTE, result)?;
                }
                APP_COMMAND_ROUTE => {
                    let payload = ctx.decode_request_body(&request).await?;
                    let result =
                        tokio::task::spawn_blocking(move || run_app_command(&root, payload))
                            .await
                            .map_err(|e| ServiceError::Service(e.to_string()))?
                            .map_err(ServiceError::Service)?;
                    ctx.respond_value(APP_COMMAND_ROUTE, result)?;
                }
                STATUS_ITEM_ROUTE => {
                    let payload = ctx.decode_request_body(&request).await?;
                    let result =
                        tokio::task::spawn_blocking(move || read_status_item(&root, payload))
                            .await
                            .map_err(|e| ServiceError::Service(e.to_string()))?
                            .map_err(ServiceError::Service)?;
                    ctx.respond_value(STATUS_ITEM_ROUTE, result)?;
                }
                _ => return Err(ServiceError::UnknownRoute(request.route)),
            }
            Ok(ServiceDisposition::Continue)
        })
    }
}

pub(crate) fn register_app_surface_with_vault(
    builder: ServiceRegistryBuilder,
    data_dir_root: PathBuf,
    preparer: std::sync::Arc<dyn crate::NativeModuleRequestPreparer>,
) -> ServiceRegistryBuilder {
    builder.register(HostedAppSurfaceService {
        data_dir_root,
        preparer: Some(preparer),
    })
}

pub fn register_app_surface_service(
    builder: ServiceRegistryBuilder,
    data_dir_root: PathBuf,
) -> ServiceRegistryBuilder {
    builder.register(HostedAppSurfaceService::new(data_dir_root))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_surface_routes_are_local_and_bounded() {
        let routes = app_surface_routes();
        assert_eq!(routes.len(), 6);
        for route in routes {
            assert_eq!(route.auth_scope.as_deref(), Some("local-command"));
            assert_eq!(route.concurrency_limit, Some(4));
            assert_eq!(
                route.timeout_ms,
                Some(if route.route == WORKSPACE_DOCUMENT_UPLOAD_ROUTE {
                    310000
                } else if route.route == WORKSPACE_DOCUMENT_CONTROL_ROUTE {
                    45000
                } else {
                    5000
                })
            );
        }
    }
}
