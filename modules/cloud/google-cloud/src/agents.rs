//! Node-local credential owner. Operator controls and agent routes have separate
//! dispatch paths; no agent payload chooses a directory, endpoint or credential.
use crate::{MODULE, WORKSPACE_DOCUMENT_CONTROL};
use serde_json::{Value, json};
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
    fs::{self, OpenOptions},
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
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

const WORKER: &str = concat!(
    include_str!("../web/hosting.mjs"),
    "\n",
    include_str!("../agent/grants.mjs"),
    "\n",
    include_str!("../agent/run.mjs")
);

pub(super) fn execute(
    root: Option<&str>,
    op: &str,
    input: Value,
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
    fs::create_dir_all(&dir).map_err(|_| "cannot open module state")?;
    let cancelled = || host.is_some_and(|h| unsafe { h.cancelled() });
    if cancelled() {
        return Err("agent operation cancelled".into());
    }
    let node = find_node().ok_or(
        "Install Node.js 22.13 or later with built-in SQLite in a system program directory on the Google Cloud module node",
    )?;
    let mut args = worker_file("")?.into_file();
    serde_json::to_writer(
        &mut args,
        &json!({"operation":action,"dir":dir,"owner":owner,"payload":input}),
    )
    .map_err(|_| "cannot encode worker request")?;
    args.rewind().map_err(|_| "cannot rewind worker request")?;
    let mut out = worker_file("")?.into_file();
    // Use a file for the fixed worker so Windows command-line length limits do
    // not depend on bundle size. The script contains no credentials or input.
    let mut script = worker_file(".mjs")?;
    script
        .write_all(WORKER.as_bytes())
        .map_err(|_| "cannot stage module worker")?;
    let script = script.into_temp_path();
    let mut command = Command::new(node);
    command
        .env_clear()
        .current_dir(&dir)
        .arg(&script)
        .stdin(args)
        .stderr(Stdio::null())
        .stdout(
            out.try_clone()
                .map_err(|_| "cannot capture worker response")?,
        );
    for var in ["SystemRoot", "WINDIR", "SSL_CERT_FILE", "SSL_CERT_DIR"] {
        if let Some(v) = std::env::var_os(var) {
            command.env(var, v);
        }
    }
    let mut child = command
        .spawn()
        .map_err(|_| "cannot start the module's Node.js worker")?;
    let started = Instant::now();
    loop {
        if cancelled() || started.elapsed() > Duration::from_secs(38) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("agent operation interrupted; inspect the resource before retrying".into());
        }
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => {
                return Err("module worker failed; check Node.js 22.13 or later with built-in SQLite is installed".into());
            }
            Ok(None) => thread::sleep(Duration::from_millis(25)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("cannot monitor the module worker".into());
            }
        }
    }
    out.rewind().map_err(|_| "cannot read worker response")?;
    let mut bytes = Vec::new();
    out.take(65537)
        .read_to_end(&mut bytes)
        .map_err(|_| "cannot read worker response")?;
    if bytes.len() > 65536 {
        return Err("worker response too large".into());
    }
    let mut response: Value =
        serde_json::from_slice(&bytes).map_err(|_| "invalid worker response")?;
    if let Some(detail) = response["error"].as_str() {
        return Err(detail.into());
    }
    let mut result = response
        .get_mut("result")
        .map(Value::take)
        .ok_or("missing worker result")?;
    if action == "list" || (action == "control" && input["action"] == "status") {
        result["nodeId"] = json!(node_id);
    }
    Ok(result)
}
// An unloadable module must not register a thread-local RNG destructor on the
// calling daemon thread. Use kernel randomness directly for exclusive temp files.
fn worker_file(suffix: &str) -> Result<tempfile::NamedTempFile, String> {
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(|_| "cannot allocate a private worker file")?;
    let path = std::env::temp_dir().join(format!(
        "sinomo-cloud-{:032x}{suffix}",
        u128::from_le_bytes(nonce)
    ));
    let mut options = OpenOptions::new();
    options.create_new(true).read(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options
        .open(&path)
        .map_err(|_| "cannot create a private worker file")?;
    Ok(tempfile::NamedTempFile::from_parts(
        file,
        tempfile::TempPath::try_from_path(path).map_err(|_| "invalid worker path")?,
    ))
}

fn find_node() -> Option<PathBuf> {
    #[cfg(windows)]
    let candidates = std::env::var_os("ProgramFiles")
        .into_iter()
        .map(|p| PathBuf::from(p).join("nodejs/node.exe"))
        .collect::<Vec<_>>();
    #[cfg(not(windows))]
    let candidates = [
        "/usr/bin/node",
        "/usr/local/bin/node",
        "/opt/homebrew/bin/node",
    ]
    .map(PathBuf::from);
    candidates
        .into_iter()
        .find(|p| p.is_absolute() && p.is_file())
}
