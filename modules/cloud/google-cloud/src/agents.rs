//! Node-local credential owner. Operator controls and agent routes have separate
//! dispatch paths; no agent payload chooses a directory, endpoint or credential.
use crate::{MODULE, WORKSPACE_DOCUMENT_CONTROL};
use crate::{google::Google, grants, hosting};
use serde_json::{Value, json};
use sinomo_module_api::NativeModuleStagedBody;
use sinomo_module_api::{NativeModuleObjectRpcRoute, host::InvocationHost};
use sinomo_runtime::{
    cluster::read_cluster_state_without_kv,
    core::Id,
    local::SinomoDataDir,
    network::{
        ClusterPaths, NetworkError, cached_daemon_signing_public_key, local_object_rpc_node_id,
    },
};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

pub(super) const AGENT_OPERATIONS: &[&str] = &["list", "inspect", "offline", "restore", "delete"];
pub(super) fn operation(action: &str) -> String {
    format!("cloud.hosting.{action}")
}
pub(super) fn route(action: &str) -> NativeModuleObjectRpcRoute {
    let mut route = NativeModuleObjectRpcRoute::new(
        format!("/module/google-cloud/hosting/{action}"),
        "google-cloud",
        operation(action),
        "local-or-cluster-member",
    )
    .with_concurrency_limit(4)
    .with_timeout_ms(45000);
    let mut fields = serde_json::Map::new();
    if action != "list" {
        fields.insert(
            "project".into(),
            json!({"type":"string","description":"Firebase project number from grant list"}),
        );
        fields.insert(
            "site".into(),
            json!({"type":"string","description":"Granted Hosting site ID"}),
        );
        fields.insert(
            "identity".into(),
            json!({"type":"string","description":"Resource identity from the grant"}),
        );
    }
    if matches!(action, "offline" | "restore" | "delete") {
        fields.insert(
            "expectedRelease".into(),
            json!({"type":["string","null"],"description":"Live release from inspect"}),
        );
    }
    if action == "restore" {
        fields.insert(
            "version".into(),
            json!({"type":"string","description":"Restorable version from inspect"}),
        );
    }
    if action == "delete" {
        fields.insert(
            "confirmSite".into(),
            json!({"type":"string","description":"Exact Hosting site ID for permanent deletion"}),
        );
    }
    let required = fields.keys().cloned().collect::<Vec<_>>();
    route.request_schema = Some(
        json!({"type":"object","properties":fields,"required":required,"additionalProperties":false}),
    );
    route
}

pub(super) fn execute(
    root: Option<&str>,
    op: &str,
    input: Value,
    attachment: Option<&NativeModuleStagedBody>,
    host: Option<&InvocationHost>,
) -> Result<Value, String> {
    let root = Path::new(root.ok_or("missing trusted module data directory")?);
    let data = SinomoDataDir::new(root);
    let (owner, node_id) = match read_cluster_state_without_kv(&ClusterPaths::new(&data)) {
        Ok(state) => (format!("cluster-{}", state.cluster_id), state.local_node_id),
        Err(NetworkError::ClusterOrphan) => {
            let key = cached_daemon_signing_public_key(&data)
                .map_err(|_| "Cannot determine the standalone daemon identity")?;
            let id = local_object_rpc_node_id(&key);
            (format!("node-{id}"), id)
        }
        Err(_) => return Err("Cannot determine current cluster ownership".into()),
    };
    let dir = data.module_runtime_dir().join(
        Id::from_legacy_named(MODULE)
            .map_err(|e| e.to_string())?
            .as_str(),
    );
    let action = if op == WORKSPACE_DOCUMENT_CONTROL {
        "control"
    } else {
        AGENT_OPERATIONS
            .iter()
            .copied()
            .find(|s| operation(s) == op)
            .ok_or("unknown agent operation")?
    };
    if serde_json::to_vec(&input).map_err(|e| e.to_string())?.len() > 16 * 1024 {
        return Err("agent request too large".into());
    }
    let manual = action == "control" && input["action"] == "hosting";
    if attachment.is_some_and(|a| {
        !manual
            || input["operation"] != "publish"
            || a.length > sinomo_module_api::app::MAX_DOCUMENT_UPLOAD_BYTES as u64
    }) {
        return Err("Unexpected publication attachment".into());
    }
    let path = attachment.map(|a| std::path::PathBuf::from(&a.path));
    let is_status = action == "list" || (action == "control" && input["action"] == "status");
    let cancelled = || host.is_some_and(|h| unsafe { h.cancelled() });
    if cancelled() {
        return Err("Operation cancelled.".into());
    }
    // A module can be called on a host Tokio worker. Own and drain all HTTP,
    // runtime and TLS state on our worker before the invocation lease ends.
    let stop = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&stop);
    let (send, requests) = std::sync::mpsc::sync_channel(1);
    let vault = crate::google_client::Client(send);
    let worker = thread::Builder::new()
        .name("google-cloud".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| "Cannot start Google Cloud runtime.")?;
            runtime.block_on(async {
                let budget = Duration::from_secs(if path.is_some() { 300 } else { 30 });
                let until = tokio::time::Instant::now() + budget;
                let cancel = async {
                    while !signal.load(Ordering::Acquire) && tokio::time::Instant::now() < until {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                };
                dispatch(
                    &Google::new(),
                    Some(&vault),
                    &dir,
                    &owner,
                    action,
                    &input,
                    path.as_deref(),
                    cancel,
                )
                .await
            })
        })
        .map_err(|_| "Cannot start Google Cloud worker.")?;
    while !worker.is_finished() {
        if cancelled() {
            stop.store(true, Ordering::Release);
        }
        if let Ok(request) = requests.recv_timeout(Duration::from_millis(10)) {
            crate::google_client::service(host, request);
        }
    }
    let mut result = worker.join().map_err(|_| "Google Cloud worker failed.")??;
    if is_status {
        result["nodeId"] = json!(node_id);
    }
    Ok(result)
}

pub(crate) async fn dispatch(
    google: &Google,
    vault: Option<&crate::google_client::Client>,
    dir: &Path,
    owner: &str,
    action: &str,
    input: &Value,
    attachment: Option<&Path>,
    cancel: impl std::future::Future<Output = ()>,
) -> Result<Value, String> {
    if action == "control" && input["action"] == "hosting" {
        let result = tokio::select! {
            biased;
            _ = cancel => Err(crate::google::Error::from("Operation interrupted. Inspect the site before retrying a change.")),
            result = hosting::manual(google,owner,input,attachment) => result,
        };
        return Ok(match result {
            Ok(value) => json!({"value": value}),
            Err(error) => {
                let status = match error {
                    crate::google::Error::Http(code) => Some(code),
                    _ => None,
                };
                json!({"error":error.to_string(), "status":status})
            }
        });
    }
    grants::run(dir, owner, action, input, vault, cancel)
        .await
        .map_err(|e| e.to_string())
}
