//! Node-private state. The SQLite transaction serializes revocation, token rotation
//! and Firebase effects across invocations, including during module replacement.
use crate::google_client::Client;
use sinomo_module_api::vault::{ModuleSecretRequest as Request, ModuleSecretReply as Reply};
use super::{
    google::{Error, OAuthClient, Result, require},
    hosting::Site,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs::OpenOptions, path::Path, time::Duration};
use subtle::ConstantTimeEq;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub(crate) fn field<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Message(format!("Missing or invalid {k}.")))
}
pub(crate) fn now_ms() -> i64 {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}
fn stamp() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .expect("UTC timestamp")
}
fn secret() -> Result<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|_| Error::from("Cannot generate authorization nonce."))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Credential {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    client_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    refresh: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<String>,
    #[serde(default)]
    expires: i64,
    #[serde(default)]
    pub needs_reconnect: bool,
}
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Grant {
    #[serde(flatten)]
    target: Site,
    actions: Vec<String>,
    grant_id: String,
    authorized_at: String,
    #[serde(flatten)]
    credential: Credential,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vault_reference: Option<String>,
    #[serde(default)]
    last_operation: Value,
}
impl Grant {
    fn summary(&self) -> Value {
        json!({"needsMigration":self.vault_reference.is_none(),"project":self.target.project,"site":self.target.site,"identity":self.target.identity,"owner":self.target.owner,"actions":self.actions,"grantId":self.grant_id,"authorizedAt":self.authorized_at,"needsReconnect":self.credential.needs_reconnect,"lastOperation":self.last_operation})
    }
}
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Pending {
    key: String,
    #[serde(flatten)]
    target: Site,
    actions: Vec<String>,
    redirect: String,
    client_id: String,
    #[serde(default)]
    proof: Option<String>,
    state: String,
    expires: i64,
}
#[derive(Clone, Serialize, Deserialize, PartialEq)]
struct State {
    schema: u32,
    grants: BTreeMap<String, Grant>,
    pending: Option<Pending>,
}
impl Default for State {
    fn default() -> Self {
        Self {
            schema: 1,
            grants: BTreeMap::new(),
            pending: None,
        }
    }
}

fn db_error(error: rusqlite::Error) -> Error {
    if matches!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    ) {
        "Another agent grant operation is in progress. Retry shortly.".into()
    } else {
        "Cannot read or update the module's private grant store.".into()
    }
}
pub(crate) async fn run(
    dir: &Path,
    owner: &str,
    op: &str,
    input: &Value,
    vault: Option<&Client>,
    cancel: impl std::future::Future<Output = ()>,
) -> Result<Value> {
    std::fs::create_dir_all(dir).map_err(|_| Error::from("Cannot open module state."))?;
    let path = dir.join("agent-grants.sqlite");
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    drop(
        options
            .open(&path)
            .map_err(|_| Error::from("Cannot open the grant store."))?,
    );
    let mut db = Connection::open(&path).map_err(db_error)?;
    db.busy_timeout(Duration::ZERO).map_err(db_error)?;
    db.execute_batch("PRAGMA secure_delete=ON")
        .map_err(db_error)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    tx.execute_batch("CREATE TABLE IF NOT EXISTS grants (id INTEGER PRIMARY KEY CHECK(id=1), state TEXT NOT NULL)").map_err(db_error)?;
    let raw: Option<String> = tx
        .query_row("SELECT state FROM grants WHERE id=1", [], |r| r.get(0))
        .optional()
        .map_err(db_error)?;
    let original: State = match raw {
        Some(raw) => {
            serde_json::from_str(&raw).map_err(|_| Error::from("Invalid agent grant store."))?
        }
        None => State::default(),
    };
    require(original.schema == 1, "Unknown agent grant store format.")?;
    let mut state = original.clone();
    let work = async {
        if op == "control" {
            state.control(dir, owner, input, vault).await
        } else {
            state.agent(owner, op, input, vault).await
        }
    };
    let result = tokio::select! {biased; _=cancel=>Err("Operation interrupted. Inspect the site before retrying a change.".into()), result=work=>result};
    if state != original {
        let encoded =
            serde_json::to_string(&state).map_err(|_| Error::from("Cannot encode grant state."))?;
        tx.execute("INSERT INTO grants(id,state) VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET state=excluded.state",[encoded]).map_err(db_error)?;
    }
    tx.commit().map_err(db_error)?;
    result
}
impl State {
    async fn control(
        &mut self,
        dir: &Path,
        owner: &str,
        v: &Value,
        vault: Option<&Client>,
    ) -> Result<Value> {
        match field(v, "action")? {
            "status" => {
                return Ok(
                    json!({"grants":self.grants.values().map(Grant::summary).collect::<Vec<_>>()}),
                );
            }
            "complete" => {
                return self
                    .complete(
                        dir,
                        owner,
                        v,
                        vault.ok_or("Approve the Google Cloud module in the vault.")?,
                    )
                    .await;
            }
            "begin" | "revoke" | "migrate" => {}
            _ => return Err("Unknown grant control.".into()),
        }
        let key = Site::key(v)?;
        if v["action"] == "migrate" {
            let grant = self.grants.get_mut(&key).ok_or("Unknown site grant.")?;
            require(
                grant.target.owner == owner && v["grantId"] == grant.grant_id,
                "The selected grant changed.",
            )?;
            if grant.vault_reference.is_some() {
                return Ok(grant.summary());
            }
            let vault = vault.ok_or("Approve the Google Cloud module in the vault.")?;
            let client = if dir
                .join("desktop-oauth-client.json")
                .try_exists()
                .map_err(|_| Error::from("Cannot inspect the configured OAuth application."))?
            {
                let client = OAuthClient::configured(dir)?;
                require(
                    grant.credential.client_id == client.client_id,
                    "The configured OAuth application changed.",
                )?;
                Some(client)
            } else {
                None
            };
            require(
                !grant.credential.client_id.is_empty()
                    && !grant.credential.refresh.is_empty()
                    && !grant.credential.needs_reconnect,
                "Reconnect this Google Cloud grant.",
            )?;
            let token = json!({"client_id":grant.credential.client_id,"client_secret":client.and_then(|c|c.client_secret),"access_token":grant.credential.access,"expires_at":grant.credential.expires/1000,"refresh_token":grant.credential.refresh});
            grant.vault_reference =
                Some(vault.store(&grant.grant_id, &grant.target, &grant.actions, token)?);
            grant.credential = Credential::default();
            return Ok(grant.summary());
        }
        if v["action"] == "revoke" {
            if let Some(g) = self.grants.get(&key) {
                require(
                    v["grantId"] == g.grant_id,
                    "The grant changed. Refresh before revoking.",
                )?;
                if g.vault_reference.is_some() {
                    vault
                        .ok_or("The module vault is unavailable.")?
                        .call(Request::Retire {
                            name: g.grant_id.clone(),
                        })?;
                }
                self.grants.remove(&key);
            }
            if self.pending.as_ref().is_some_and(|p| p.key == key) {
                self.pending = None;
            }
            return Ok(json!({"revoked":true}));
        }
        let target = Site::from_input(owner, v)?;
        require(
            v["owner"] == owner,
            "The site's Sinomo owner does not match this node's cluster.",
        )?;
        let mut actions: Vec<String> = serde_json::from_value(v["actions"].clone())
            .map_err(|_| Error::from("Invalid agent permissions."))?;
        require(
            actions.iter().any(|s| s == "inspect")
                && actions
                    .iter()
                    .all(|s| matches!(s.as_str(), "inspect" | "offline" | "restore" | "delete")),
            "Invalid agent permissions.",
        )?;
        let mut seen = std::collections::BTreeSet::new();
        actions.retain(|s| seen.insert(s.clone()));
        let redirect = crate::google::redirect_uri(field(v, "redirect")?)?;
        let client = OAuthClient::configured(dir)?;
        require(
            client.client_id.ends_with(".apps.googleusercontent.com")
                && v["clientId"] == client.client_id,
            "Desktop and module node must use the same configured OAuth application.",
        )?;
        require(
            self.grants.contains_key(&key) || self.grants.len() < 32,
            "This node has reached its site grant limit.",
        )?;
        let verifier = secret()?;
        let state = secret()?;
        let response = json!({"state":state,"challenge":URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),"clientId":client.client_id});
        let expires = now_ms() + 300000;
        let grant_id = URL_SAFE_NO_PAD.encode(Sha256::digest(state.as_bytes()));
        let sealed = vault
            .ok_or("Approve the Google Cloud module in the vault.")?
            .seal_proof(
                &grant_id,
                &target,
                &actions,
                client.client_id.clone(),
                redirect.to_string(),
                verifier,
                expires,
            )?;
        self.pending = Some(Pending {
            key,
            target,
            actions,
            redirect: redirect.into(),
            client_id: client.client_id,
            proof: Some(URL_SAFE_NO_PAD.encode(sealed)),
            state,
            expires,
        });
        Ok(response)
    }
    async fn complete(
        &mut self,
        dir: &Path,
        owner: &str,
        v: &Value,
        vault: &Client,
    ) -> Result<Value> {
        let pending = self
            .pending
            .as_ref()
            .ok_or("Agent authorization expired or was replaced.")?;
        require(
            v["state"]
                .as_str()
                .is_some_and(|s| bool::from(s.as_bytes().ct_eq(pending.state.as_bytes())))
                && pending.expires > now_ms(),
            "Agent authorization expired or was replaced.",
        )?;
        let code = field(v, "code")?;
        require(code.len() <= 4096, "Invalid authorization code.")?;
        require(
            owner == pending.target.owner,
            "The site's Sinomo owner changed.",
        )?;
        let client = OAuthClient::configured(dir)?;
        require(
            client.client_id == pending.client_id,
            "OAuth application changed during authorization.",
        )?;
        let p = self
            .pending
            .take()
            .expect("validated pending authorization");
        let grant_id = URL_SAFE_NO_PAD.encode(Sha256::digest(p.state.as_bytes()));
        let proof = URL_SAFE_NO_PAD
            .decode(p.proof.ok_or("Restart this authorization in the vault.")?)
            .map_err(|_| Error::from("Invalid pending authorization."))?;
        let reference = vault.complete(
            &grant_id,
            &p.target,
            &p.actions,
            proof,
            code.into(),
            client.client_secret,
        )?;
        if let Some(old) = self.grants.get(&p.key)
            && old.vault_reference.is_some()
            && old.grant_id != grant_id
        {
            vault.call(Request::Retire {
                name: old.grant_id.clone(),
            })?;
        }
        let grant = Grant {
            target: p.target,
            actions: p.actions,
            grant_id,
            authorized_at: stamp(),
            credential: Default::default(),
            vault_reference: Some(reference),
            last_operation: Value::Null,
        };
        let result = grant.summary();
        self.grants.insert(p.key, grant);
        Ok(result)
    }
    async fn agent(
        &mut self,
        owner: &str,
        op: &str,
        v: &Value,
        vault: Option<&Client>,
    ) -> Result<Value> {
        if op == "list" {
            return Ok(
                json!({"grants":self.grants.values().filter(|g|g.target.owner==owner).map(Grant::summary).collect::<Vec<_>>()}),
            );
        }
        let key = Site::key(v)?;
        let g = self
            .grants
            .get_mut(&key)
            .filter(|g| g.actions.iter().any(|a| a == op))
            .ok_or("No active grant for this site and operation.")?;
        require(g.target.owner == owner, "The site's Sinomo owner changed.")?;
        require(
            v["identity"] == g.target.identity,
            "Site grant identity mismatch.",
        )?;
        require(
            !g.credential.needs_reconnect,
            "Reconnect the site grant before running agent operations.",
        )?;
        let vault = vault.ok_or("The module vault is unavailable.")?;
        let reference = g
            .vault_reference
            .clone()
            .ok_or("Migrate or reconnect this retained site grant before use.")?;
        let site = serde_json::from_value(
            serde_json::to_value(&g.target).map_err(|_| Error::from("Invalid site."))?,
        )
        .map_err(|_| Error::from("Invalid site."))?;
        let action = serde_json::from_value(op.into())
            .map_err(|_| Error::from("Invalid Hosting action."))?;
        let expected = if op == "inspect" {
            &Value::Null
        } else {
            super::hosting::expected(v)?
        };
        let response = vault.call(Request::UseFirebase {
            reference,
            site,
            action,
            expected_release: expected.as_str().map(str::to_owned),
            version: v["version"].as_str().map(str::to_owned),
            confirm_site: v["confirmSite"].as_str().map(str::to_owned),
        });
        if matches!(response, Err(Error::InvalidGrant)) {
            g.credential.needs_reconnect = true;
        }
        let Reply::Firebase(result) = response? else {
            return Err("Invalid protected Hosting result.".into());
        };
        if op == "inspect" {
            let mut summary = g.summary();
            for field in ["live", "release", "restorableVersion"] {
                summary[field] = result[field].clone();
            }
            return Ok(summary);
        }
        let target = &g.target;
        let receipt = json!({"release":result["release"],"action":op,"project":target.project,"site":target.site,"identity":target.identity,"priorRelease":expected,"completedAt":stamp()});
        if op == "delete" {
            vault.call(Request::Retire {
                name: g.grant_id.clone(),
            })?;
            self.grants.remove(&key);
        } else {
            g.last_operation = receipt.clone();
        }
        Ok(receipt)
    }
}
