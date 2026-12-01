//! Read-only client for the daemon's generation-stamped UI extension catalog.

use std::time::Duration;

use sinomo_client::api::DaemonApiClient;
use sinomo_runtime::module::{
    MODULE_UI_CATALOG_ROUTE, MODULE_UI_RPC_CATEGORY, UiExtensionCatalogRequest,
    UiExtensionCatalogResponse,
};
use sinomo_runtime::network::ObjectRpcRequest;

use crate::backend::Backend;

const UI_EXTENSION_CATALOG_TIMEOUT: Duration = Duration::from_secs(5);

impl Backend {
    pub fn ui_extension_catalog(
        &self,
        extension_point_id: Option<&str>,
    ) -> Result<UiExtensionCatalogResponse, String> {
        let Some(address) = self.connection.daemon_address() else {
            return Ok(UiExtensionCatalogResponse {
                registry_generation: 0,
                entries: Vec::new(),
                warnings: Vec::new(),
            });
        };
        ui_extension_catalog_at_address(address, extension_point_id)
    }
}

pub(crate) fn ui_extension_catalog_at_address(
    address: &str,
    extension_point_id: Option<&str>,
) -> Result<UiExtensionCatalogResponse, String> {
    let request = ObjectRpcRequest::encode_body(
        MODULE_UI_CATALOG_ROUTE,
        MODULE_UI_RPC_CATEGORY,
        &UiExtensionCatalogRequest {
            extension_point_id: extension_point_id.map(str::to_string),
        },
    )
    .map_err(|error| error.to_string())?;
    let response = DaemonApiClient::at_address(address)
        .with_timeout(UI_EXTENSION_CATALOG_TIMEOUT)
        .call_request(&request)
        .map_err(|error| error.to_string())?;
    response.decode_body().map_err(|error| error.to_string())
}

pub(crate) fn session_panel_at_address(
    address: &str,
    request: &sinomo_runtime::module_api::panels::SessionPanelRequest,
) -> Result<sinomo_runtime::module_api::panels::PanelRenderResponse, String> {
    let rpc = ObjectRpcRequest::encode_body(
        sinomo_runtime::module_api::panels::PANEL_ROUTE,
        "session-modules",
        request,
    )
    .map_err(|e| e.to_string())?;
    let response = DaemonApiClient::at_address(address)
        .with_timeout(UI_EXTENSION_CATALOG_TIMEOUT)
        .call_request(&rpc)
        .map_err(|e| e.to_string())?;
    let response = response.decode_body().map_err(|e| e.to_string())?;
    sinomo_runtime::module_api::panels::validate_response(&response)?;
    Ok(response)
}

pub(crate) fn workspace_panel_at_address(
    address: &str,
    request: &sinomo_runtime::module_api::app::WorkspacePanelRequest,
) -> Result<sinomo_runtime::module_api::panels::PanelRenderResponse, String> {
    let response = module_surface_call(
        address,
        sinomo_runtime::module_api::app::WORKSPACE_PANEL_ROUTE,
        request,
    )?;
    sinomo_runtime::module_api::panels::validate_response(&response)?;
    Ok(response)
}

#[cfg(all(
    feature = "desktop",
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]
pub(crate) fn workspace_document_at_address(
    address: &str,
    request: &sinomo_runtime::module_api::app::WorkspaceDocumentRequest,
) -> Result<sinomo_runtime::module_api::app::WorkspaceDocument, String> {
    use sinomo_runtime::module_api::app::*;
    let document: WorkspaceDocument =
        module_surface_call(address, WORKSPACE_DOCUMENT_ROUTE, request)?;
    document.validate()?;
    Ok(document)
}

#[cfg(all(
    feature = "desktop",
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]
pub(crate) fn workspace_document_control(
    data: &sinomo_runtime::local::SinomoDataDir,
    address: &str,
    document: sinomo_runtime::module_api::app::WorkspaceDocumentRequest,
    input: serde_json::Value,
    attachment: Option<Vec<u8>>,
) -> Result<serde_json::Value, String> {
    use sinomo_runtime::{
        module_api::app::*,
        network::{ObjectRpcBodySource, ObjectRpcCall},
    };
    let (route, timeout) = if attachment.is_some() {
        (WORKSPACE_DOCUMENT_UPLOAD_ROUTE, 310)
    } else {
        (WORKSPACE_DOCUMENT_CONTROL_ROUTE, 45)
    };
    let request = ObjectRpcRequest::encode_body(
        route,
        "module.app-surface",
        &WorkspaceDocumentControlRequest { document, input },
    )
    .map_err(|e| e.to_string())?;
    let call = match attachment {
        Some(bytes) => ObjectRpcCall::new(request, ObjectRpcBodySource::bytes(bytes)),
        None => ObjectRpcCall::value(request),
    };
    sinomo_runtime::api::transport::send_daemon_call_value_on_runtime(
        data.clone(),
        address,
        None,
        call,
        Duration::from_secs(timeout),
        None,
    )
    .map_err(|e| e.to_string())
}

pub(crate) fn app_command_at_address(
    address: &str,
    request: &sinomo_runtime::module_api::app::AppCommandRequest,
) -> Result<sinomo_runtime::module_api::app::AppCommandResponse, String> {
    let response: sinomo_runtime::module_api::app::AppCommandResponse = module_surface_call(
        address,
        sinomo_runtime::module_api::app::APP_COMMAND_ROUTE,
        request,
    )?;
    response.validate()?;
    Ok(response)
}

pub(crate) fn status_item_at_address(
    address: &str,
    request: &sinomo_runtime::module_api::app::StatusItemRequest,
) -> Result<sinomo_runtime::module_api::app::StatusItemResponse, String> {
    let response: sinomo_runtime::module_api::app::StatusItemResponse = module_surface_call(
        address,
        sinomo_runtime::module_api::app::STATUS_ITEM_ROUTE,
        request,
    )?;
    response.validate()?;
    Ok(response)
}

fn module_surface_call<Request: serde::Serialize, Response: serde::de::DeserializeOwned>(
    address: &str,
    route: &str,
    request: &Request,
) -> Result<Response, String> {
    let rpc = ObjectRpcRequest::encode_body(route, "module.app-surface", request)
        .map_err(|e| e.to_string())?;
    let response = DaemonApiClient::at_address(address)
        .with_timeout(UI_EXTENSION_CATALOG_TIMEOUT)
        .call_request(&rpc)
        .map_err(|e| e.to_string())?;
    response.decode_body().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemonless_backend_has_an_empty_ui_catalog() {
        let response = Backend::local_fallback()
            .ui_extension_catalog(Some(
                sinomo_runtime::module_api::FILE_PREVIEW_EXTENSION_POINT_ID,
            ))
            .expect("daemonless catalog");
        assert_eq!(response.registry_generation, 0);
        assert!(response.entries.is_empty());
    }
}
