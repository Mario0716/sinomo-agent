//! Public account locations are discovery hints. Each installation owns its
//! CLI profile and its authorization to admit a run for a particular member.
use crate::{
    AGY_PROVIDER_ID, LM_PROVIDER_CONFIG_KV_KEY, LM_STUDIO_PROVIDER_ID, OLLAMA_PROVIDER_ID,
    ProviderAccountConfig, SinomoDataDir,
};
use serde::{Deserialize, Serialize};
use sinomo_runtime::{
    api::{
        DaemonApiClient, DaemonPaths,
        lm::{NodeProviderAccount, ProviderLoginLocation},
    },
    core::storage::durable_file::{
        DurableAtomicFileOptions, remove_file_if_exists_and_sync_parent,
        write_file_create_new_atomic,
    },
    core::{ClusterMemberRecord, Id},
    kv::{self, KvCompare, KvEntry, KvTxn, KvTxnRequest},
    network::{ClusterPaths, ObjectRpcRequest},
    node::{cluster_member_key, load_main_node_identity},
};
use std::{collections::BTreeMap, fs, path::PathBuf};

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
struct LocalBinding {
    cluster: Id,
    node: Id,
    member_key: String,
    account_id: Id,
    provider: String,
    account: String,
    endpoint: Option<String>,
    #[serde(default)]
    profile: Option<String>,
    login_generation: Option<String>,
    allow_from: BTreeMap<Id, String>,
}

use sinomo_runtime::api::app::chat::ProviderPlacement;
use std::{cell::RefCell, marker::PhantomData, rc::Rc};

// The host selects the placement, never the prompt or request metadata. The
// agent's model carries this selection into its background turn worker.
thread_local! { static PLACEMENT: RefCell<Option<ProviderPlacement>> = const { RefCell::new(None) }; }
pub struct PlacementScope(Option<ProviderPlacement>, PhantomData<Rc<()>>);
impl PlacementScope {
    pub fn enter(placement: Option<&ProviderPlacement>) -> Self {
        Self(PLACEMENT.replace(placement.cloned()), PhantomData)
    }
    pub fn current() -> Option<ProviderPlacement> {
        PLACEMENT.with_borrow(Clone::clone)
    }
}
impl Drop for PlacementScope {
    fn drop(&mut self) {
        PLACEMENT.replace(self.0.take());
    }
}

pub fn verify_placement(
    data: &SinomoDataDir,
    account: &ProviderAccountConfig,
    placement: &ProviderPlacement,
    model: &str,
) -> Result<(), String> {
    let (_, node, key) = local_member(data)?;
    let req = &placement.request;
    let shared = account
        .node_account
        .as_ref()
        .filter(|s| s.id == req.account_id)
        .ok_or("Shared account was replaced or removed.")?;
    if account.credential_ref.is_some()
        || account.api_key.is_some()
        || req.provider != account.provider
        || req.account != account.account
        || crate::effective_model_name(&req.provider, &req.model)
            != crate::effective_model_name(&req.provider, model)
        || !shared.nodes.get(&node).is_some_and(|l| {
            l.binding == placement.binding && l.member_key == key && key == placement.host_key
        })
    {
        return Err("The provider, account, model or execution node changed.".into());
    }
    authorize(data, account, &placement.origin, &placement.origin_key)
}

fn local_path(data: &SinomoDataDir, binding: &Id) -> PathBuf {
    data.providers_dir()
        .join("node-bindings")
        .join(binding.as_str())
}

fn entries(data: &SinomoDataDir, keys: &[String]) -> Result<Vec<Option<KvEntry>>, String> {
    let daemon =
        DaemonApiClient::connect_for_paths(&DaemonPaths::new(data)).map_err(|e| e.to_string())?;
    let body = kv::cluster_kv_authoritative_entries_rpc_payload(keys).map_err(|e| e.to_string())?;
    let reply = daemon
        .call_request(&ObjectRpcRequest::from_encoded_body(
            body.route,
            body.category,
            body.body,
        ))
        .map_err(|e| e.to_string())?;
    let read = kv::decode_cluster_kv_authoritative_entries_rpc_body(&reply.body, keys)
        .map_err(|e| e.to_string())?;
    if read.value.len() != keys.len()
        || read
            .value
            .iter()
            .zip(keys)
            .any(|(r, k)| r.as_ref().is_some_and(|row| &row.key != k))
    {
        return Err("Incomplete provider authority response.".into());
    }
    Ok(read.value)
}

pub fn local_member(data: &SinomoDataDir) -> Result<(Id, Id, String), String> {
    let state = sinomo_runtime::cluster::read_cluster_state_without_kv(&ClusterPaths::new(data))
        .map_err(|e| e.to_string())?;
    let identity = load_main_node_identity(&data.root()).map_err(|e| e.to_string())?;
    Ok((state.cluster_id, state.local_node_id, identity.public_key))
}

fn fence(row: &KvEntry) -> KvCompare {
    KvCompare::ModifyRevisionEquals {
        key: row.key.clone(),
        revision: row.modify_revision,
    }
}

fn commit(data: &SinomoDataDir, txn: KvTxn) -> Result<(), String> {
    let daemon =
        DaemonApiClient::connect_for_paths(&DaemonPaths::new(data)).map_err(|e| e.to_string())?;
    let body =
        kv::cluster_kv_txn_rpc_payload(&KvTxnRequest::generated(txn)).map_err(|e| e.to_string())?;
    let reply = daemon
        .call_request(&ObjectRpcRequest::from_encoded_body(
            body.route,
            body.category,
            body.body,
        ))
        .map_err(|e| {
            format!("Account update outcome is unknown. Check providers locations. {e}")
        })?;
    let commit = kv::decode_cluster_kv_txn_rpc_body(&reply.body).map_err(|e| e.to_string())?;
    if commit.txn_response.is_some_and(|r| r.succeeded) {
        Ok(())
    } else {
        Err("The account or membership changed. Review its locations and retry.".into())
    }
}

pub fn account(
    data: &SinomoDataDir,
    provider: &str,
    name: &str,
) -> Result<ProviderAccountConfig, String> {
    let (config, _) = crate::vault::provider_configuration(data).map_err(|e| e.to_string())?;
    config
        .accounts
        .into_iter()
        .find(|row| {
            crate::normalize_model_provider(&row.provider).as_deref() == Some(provider)
                && crate::normalize_provider_account_name(Some(&row.account)) == name
        })
        .ok_or_else(|| format!("No configured {provider}/{name} account."))
}

fn generation(data: &SinomoDataDir, name: &str) -> Result<String, String> {
    let profile =
        crate::agy::AgyProvider::new(data, crate::PROVIDER_DEFAULT_MODEL, Some(name)).profile;
    let value = fs::read_to_string(profile.join("signed-in"))
        .map_err(|_| "Sign in to this Antigravity profile on this node first.")?;
    if value.len() != 32 || !value.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err("Sign in again to link this legacy Antigravity profile.".into());
    }
    Ok(value)
}

fn reported_email(data: &SinomoDataDir, name: &str) -> Option<String> {
    // This command reads only the official CLI's status-line email. It does
    // not inspect tokens, session caches or configuration files.
    let result = crate::agy::AgyProvider::new(data, crate::PROVIDER_DEFAULT_MODEL, Some(name))
        .command("identity")
        .ok()?
        .output()
        .ok()?;
    if !result.status.success() {
        return None;
    }
    let email = std::str::from_utf8(&result.stdout)
        .ok()?
        .trim()
        .to_ascii_lowercase();
    if email.len() > 320
        || !email.contains('@')
        || email.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    Some(email)
}

fn identity_hint(email: &str, id: &Id) -> String {
    let hint = ring::digest::digest(
        &ring::digest::SHA256,
        format!("sinomo.agy.account.v1/{id}/{email}").as_bytes(),
    );
    hint.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// A reported identity can suggest an existing account even when the local
/// profile has a different label. Only the operator confirms the association.
pub fn suggested_agy_account<'a>(
    data: &SinomoDataDir,
    config: &'a crate::ModelConfig,
    profile: &str,
) -> Option<&'a ProviderAccountConfig> {
    let shared = || {
        config
            .accounts
            .iter()
            .filter(|a| a.provider == AGY_PROVIDER_ID && a.node_account.is_some())
    };
    shared().next()?;
    if let Some(email) = reported_email(data, profile)
        && let Some(account) = shared().find(|a| {
            a.node_account
                .as_ref()
                .is_some_and(|s| s.identity_hint.as_ref() == Some(&identity_hint(&email, &s.id)))
        })
    {
        return Some(account);
    }
    shared().find(|a| a.account == profile)
}

pub fn manages(provider: &str) -> bool {
    matches!(
        provider,
        AGY_PROVIDER_ID | OLLAMA_PROVIDER_ID | LM_STUDIO_PROVIDER_ID
    )
}

pub fn link(
    data: &SinomoDataDir,
    provider: &str,
    name: &str,
    confirmed_id: Option<&Id>,
    allowed: &[Id],
) -> Result<NodeProviderAccount, String> {
    change(data, provider, name, confirmed_id, Some(allowed))
}
pub fn unlink(
    data: &SinomoDataDir,
    provider: &str,
    name: &str,
) -> Result<NodeProviderAccount, String> {
    change(data, provider, name, None, None)
}

fn change(
    data: &SinomoDataDir,
    provider: &str,
    name: &str,
    confirmed_id: Option<&Id>,
    allowed: Option<&[Id]>,
) -> Result<NodeProviderAccount, String> {
    if name.is_empty() || name.len() > 256 || name.chars().any(char::is_control) {
        return Err("Invalid shared account name.".into());
    }
    if !manages(provider) {
        return Err("Unsupported node-local provider.".into());
    }
    let (cluster, node, key) = local_member(data)?;
    let mut members = vec![node.clone()];
    members.extend_from_slice(allowed.unwrap_or_default());
    members.sort();
    members.dedup();
    let mut keys = vec![
        LM_PROVIDER_CONFIG_KV_KEY.to_owned(),
        kv::VAULT_WRITER_FLOOR_KEY.to_owned(),
    ];
    keys.extend(members.iter().map(cluster_member_key));
    let rows = entries(data, &keys)?;
    let compares = keys
        .iter()
        .zip(&rows)
        .map(|(key, row)| {
            row.as_ref()
                .map(fence)
                .unwrap_or_else(|| KvCompare::Missing { key: key.clone() })
        })
        .collect::<Vec<_>>();
    let mut permissions = BTreeMap::new();
    for (member, row) in members.iter().zip(&rows[2..]) {
        let m: ClusterMemberRecord = row
            .as_ref()
            .ok_or("Member is unavailable.")?
            .decode()
            .map_err(|_| "Invalid membership record.")?;
        if !m.state.is_authorized()
            || m.cluster_id != cluster
            || m.node_id != *member
            || (m.node_id == node && m.node_public_key != key)
        {
            return Err("Member identity is not authorized.".into());
        }
        permissions.insert(m.node_id, m.node_public_key);
    }
    let mut doc = if let Some(row) = &rows[0] {
        row.decode::<serde_json::Value>()
            .map_err(|_| "Invalid clustered provider configuration.")?
    } else {
        let (config, _) = crate::vault::provider_configuration(data).map_err(|e| e.to_string())?;
        serde_json::json!({"key":"lm.providers","value":config})
    };
    if doc.get("key").is_none() && doc.get("accounts").is_some() {
        // A retained raw ModelConfig predates the ConfigDocument envelope.
        doc = serde_json::json!({"value":doc});
    }
    let body = doc
        .get_mut("value")
        .and_then(|v| v.as_object_mut())
        .ok_or("Invalid provider configuration document.")?;
    let accounts = body
        .entry("accounts")
        .or_insert_with(|| serde_json::json!([]))
        .as_array_mut()
        .ok_or("Invalid accounts.")?;
    if accounts.iter().any(|r| !r["api_key"].is_null()) {
        return Err(
            "Complete provider credential cutover before publishing account locations.".into(),
        );
    }
    let mut matches = accounts.iter().enumerate().filter(|(_, r)| {
        r["provider"]
            .as_str()
            .and_then(crate::normalize_model_provider)
            .as_deref()
            == Some(provider)
            && if let Some(id) = confirmed_id.filter(|_| provider == AGY_PROVIDER_ID) {
                r["node_account"]["id"].as_str() == Some(id.as_str())
            } else {
                crate::normalize_provider_account_name(r["account"].as_str()) == name
            }
    });
    let first = matches.next().map(|(i, _)| i);
    if matches.next().is_some() {
        return Err("Ambiguous provider account.".into());
    }
    let index = match first {
        Some(i) => i,
        None if allowed.is_some() && confirmed_id.is_none() => {
            accounts.push(serde_json::json!({"provider":provider,"account":name,"enabled":true}));
            accounts.len() - 1
        }
        None => return Err("Shared provider account was removed.".into()),
    };
    let account: ProviderAccountConfig =
        serde_json::from_value(accounts[index].clone()).map_err(|_| "Invalid account.")?;
    let mut shared = account
        .node_account
        .clone()
        .unwrap_or_else(|| NodeProviderAccount {
            id: Id::generate(),
            nodes: BTreeMap::new(),
            identity_hint: None,
        });
    if confirmed_id.is_some_and(|id| *id != shared.id) {
        return Err("Shared account identity changed.".into());
    }
    let old_binding = shared.nodes.get(&node).map(|l| l.binding.clone());
    if allowed.is_some() {
        if !account.enabled {
            return Err("Enable this provider account before linking it.".into());
        }
        if account.node_account.is_some() && confirmed_id != Some(&shared.id) {
            return Err(format!(
                "Confirm the shared account with --account-id {}.",
                shared.id
            ));
        }
        if account.credential_ref.is_some() || account.api_key.is_some() {
            return Err("A node-local login cannot use a vault credential.".into());
        }
        if let Some(url) = &account.api_base_url {
            let url = reqwest::Url::parse(url).map_err(|_| "Invalid local runtime endpoint.")?;
            if !matches!(url.scheme(), "http" | "https")
                || !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
                || !url.host_str().is_some_and(|h| {
                    h == "localhost"
                        || h.trim_matches(['[', ']'])
                            .parse::<std::net::IpAddr>()
                            .is_ok_and(|ip| ip.is_loopback())
                })
            {
                return Err("Use a loopback URL for a node-local runtime.".into());
            }
        }
        let mut login_generation = None;
        let mut observed = false;
        if provider == AGY_PROVIDER_ID {
            let cli = crate::agy::AgyProvider::new(data, crate::PROVIDER_DEFAULT_MODEL, Some(name));
            let status = cli
                .command("link-generation")
                .map_err(|e| e.to_string())?
                .status()
                .map_err(|e| e.to_string())?;
            if !status.success() {
                return Err("This node needs a successful local Antigravity sign-in.".into());
            }
            let before = generation(data, name)?;
            if let Some(email) = reported_email(data, name) {
                let hint = identity_hint(&email, &shared.id);
                for row in accounts
                    .iter()
                    .filter(|row| row["provider"] == AGY_PROVIDER_ID)
                {
                    if let Some(other) = row["node_account"]["id"]
                        .as_str()
                        .and_then(|s| Id::new(s).ok())
                        && other != shared.id
                        && row["node_account"]["identity_hint"].as_str()
                            == Some(identity_hint(&email, &other).as_str())
                    {
                        return Err(format!(
                            "This login matches shared account {}. Confirm it with --account-id {other}.",
                            row["account"]
                        ));
                    }
                }
                if shared
                    .identity_hint
                    .as_ref()
                    .is_some_and(|current| current != &hint)
                {
                    return Err(
                        "The CLI reports a different account. Choose a different shared account."
                            .into(),
                    );
                }
                shared.identity_hint = Some(hint);
                observed = true;
            }
            if generation(data, name)? != before {
                return Err("Sign-in changed while linking. Retry.".into());
            }
            login_generation = Some(before);
        }
        let binding = Id::generate();
        let receipt = LocalBinding {
            cluster,
            node: node.clone(),
            member_key: key.clone(),
            account_id: shared.id.clone(),
            provider: provider.into(),
            account: account.account.clone(),
            profile: (provider == AGY_PROVIDER_ID && name != account.account)
                .then(|| name.to_owned()),
            endpoint: account.api_base_url.clone(),
            login_generation,
            allow_from: permissions,
        };
        if let Some(previous) = shared.nodes.get(&node)
            && previous.identity_observed == observed
            && previous.member_key == key
            && fs::read(local_path(data, &previous.binding))
                .ok()
                .and_then(|b| serde_json::from_slice::<LocalBinding>(&b).ok())
                .as_ref()
                == Some(&receipt)
        {
            return Ok(shared);
        }
        let path = local_path(data, &binding);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            let directory = path.parent().ok_or("Missing binding directory.")?;
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(directory)
                .map_err(|e| e.to_string())?;
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
                .map_err(|e| e.to_string())?;
        }
        write_file_create_new_atomic(
            &path,
            &serde_json::to_vec(&receipt).map_err(|e| e.to_string())?,
            DurableAtomicFileOptions::new("provider-binding", "link"),
        )
        .map_err(|e| e.to_string())?;
        shared.nodes.insert(
            node,
            ProviderLoginLocation {
                binding,
                member_key: key,
                identity_observed: observed,
            },
        );
    } else {
        if account.node_account.is_none() {
            return Err("Account is not node-bound.".into());
        }
        shared.nodes.remove(&node);
    }
    accounts[index]["node_account"] = serde_json::to_value(&shared).map_err(|e| e.to_string())?;
    let definition = crate::model_config_definition().map_err(|e| e.to_string())?;
    let put = sinomo_runtime::config::cluster_config_put_op(&definition, doc["value"].take())
        .map_err(|e| e.to_string())?;
    commit(
        data,
        KvTxn {
            compares,
            success: vec![put],
            failure: vec![],
        },
    )?;
    if let Some(old) = old_binding {
        remove_file_if_exists_and_sync_parent(&local_path(data, &old)).map_err(|e| {
            format!("The shared account was updated, but local binding cleanup failed: {e}")
        })?;
    }
    Ok(shared)
}

pub fn authorize(
    data: &SinomoDataDir,
    account: &ProviderAccountConfig,
    origin: &Id,
    origin_key: &str,
) -> Result<(), String> {
    let shared = account
        .node_account
        .as_ref()
        .ok_or("Account is not node-bound.")?;
    let (cluster, node, key) = local_member(data)?;
    let location = shared
        .nodes
        .get(&node)
        .filter(|l| l.member_key == key)
        .ok_or("Account is not linked on this node.")?;
    let ids = [&node, origin];
    let rows = entries(
        data,
        &ids.iter()
            .map(|id| cluster_member_key(id))
            .collect::<Vec<_>>(),
    )?;
    for ((id, expected), row) in [(node.clone(), key.as_str()), (origin.clone(), origin_key)]
        .into_iter()
        .zip(rows)
    {
        let member: ClusterMemberRecord = row
            .ok_or("Member authorization was withdrawn.")?
            .decode()
            .map_err(|_| "Invalid membership record.")?;
        if !member.state.is_authorized()
            || member.node_id != id
            || member.node_public_key != expected
            || member.cluster_id != cluster
        {
            return Err("Cluster member identity has changed.".into());
        }
    }
    let bytes = fs::read(local_path(data, &location.binding))
        .map_err(|_| "Local account binding is unavailable.")?;
    let binding: LocalBinding =
        serde_json::from_slice(&bytes).map_err(|_| "Invalid local binding.")?;
    if !account.enabled
        || binding.account_id != shared.id
        || binding.node != node
        || binding.cluster != cluster
        || binding.member_key != key
        || binding.account != account.account
        || binding.provider != account.provider
        || binding.endpoint != account.api_base_url
        || binding.allow_from.get(origin).map(String::as_str) != Some(origin_key)
    {
        return Err("This account binding does not authorize this request.".into());
    }
    if account.provider == AGY_PROVIDER_ID
        && binding.login_generation.as_deref()
            != Some(
                generation(data, binding.profile.as_deref().unwrap_or(&account.account))?.as_str(),
            )
    {
        return Err("Antigravity sign-in changed. Link this login again.".into());
    }
    Ok(())
}

/// Check the actual model catalog before placing an agent. The default model
/// from a configuration document is not evidence that it is loaded on a node.
pub fn check_model(account: &ProviderAccountConfig, model: &str) -> Result<(), String> {
    let models = local_catalog(account)?;
    let model = crate::effective_model_name(&account.provider, model);
    if !models.contains(&model) {
        return Err(format!("Model {model} is unavailable on this node."));
    }
    Ok(())
}

fn local_catalog(account: &ProviderAccountConfig) -> Result<Vec<String>, String> {
    use crate::local_responses::{
        LocalResponsesConfig, LocalResponsesProvider, LocalResponsesRuntime,
    };
    let runtime = match account.provider.as_str() {
        OLLAMA_PROVIDER_ID => LocalResponsesRuntime::Ollama,
        LM_STUDIO_PROVIDER_ID => LocalResponsesRuntime::LmStudio,
        AGY_PROVIDER_ID => {
            return Err("Antigravity logins are reserved for delegated CLI tasks.".into());
        }
        _ => return Err("Unsupported node-bound model provider.".into()),
    };
    let mut config = LocalResponsesConfig::new(runtime);
    if let Some(base) = &account.api_base_url {
        config.api_base_url = base.clone();
    }
    LocalResponsesProvider::for_linked_account(config)
        .and_then(|p| p.list_models())
        .map_err(|_| "The local runtime model catalog is unavailable.".into())
}

/// Local diagnostics check only a holder's own profile or model service.
pub fn inspect_local(
    data: &SinomoDataDir,
    selected: &ProviderAccountConfig,
) -> Result<Vec<String>, String> {
    let current = account(data, &selected.provider, &selected.account)?;
    if current.node_account.as_ref().map(|s| &s.id) != selected.node_account.as_ref().map(|s| &s.id)
    {
        return Err("Shared provider account changed.".into());
    }
    let (_, node, key) = local_member(data)?;
    authorize(data, &current, &node, &key)?;
    if current.provider == AGY_PROVIDER_ID {
        return Ok(Vec::new());
    }
    local_catalog(&current)
}
