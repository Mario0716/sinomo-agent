//! Only the local daemon forwards native-provider requests to another member.
use sinomo_runtime::{
    api::{DaemonApiClient, DaemonPaths, app::delegation as wire},
    local::SinomoDataDir,
    network::ObjectRpcRequest,
};
pub fn request(
    data: &SinomoDataDir,
    target: Option<sinomo_runtime::core::Id>,
    action: wire::Action,
) -> Result<wire::Reply, String> {
    let client = DaemonApiClient::connect_for_paths(&DaemonPaths::new(data))
        .map_err(|e| e.to_string())?
        .with_timeout(std::time::Duration::from_secs(30));
    let rpc = ObjectRpcRequest::encode_body(
        wire::LOCAL,
        wire::CATEGORY,
        &wire::Request { target, action },
    )
    .map_err(|e| e.to_string())?;
    client
        .call_request(&rpc)
        .and_then(|r| Ok(r.decode_body()?))
        .map_err(|e| e.to_string())
}
