//! Node-private state. The SQLite transaction serializes revocation, token rotation
//! and Firebase effects across invocations, including during module replacement.
use super::{
    google::{Error, Google, OAuthClient, Result, require},
    hosting::{Hosting, Site},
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
    client_id: String,
    refresh: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<String>,
    #[serde(default)]
    expires: i64,
    #[serde(default)]
    pub needs_reconnect: bool,
}
impl Credential {
    pub async fn access(&mut self, dir: &Path, google: &Google) -> Result<String> {
        require(
            !self.needs_reconnect,
            "Reconnect the site grant before running agent operations.",
        )?;
        if let Some(access) = &self.access
            && self.expires > now_ms() + 60000
        {
            return Ok(access.clone());
        }
        let client = OAuthClient::configured(dir)?;
        require(
            self.client_id == client.client_id,
            "The OAuth application changed. Reconnect this site grant.",
        )?;
        match google
            .token(
                &client,
                vec![
                    ("grant_type", "refresh_token"),
                    ("refresh_token", &self.refresh),
                ],
            )
            .await
        {
            Ok(tokens) => {
                if let Some(refresh) = tokens.refresh_token.filter(|s| !s.is_empty()) {
                    self.refresh = refresh;
                }
                self.expires = now_ms().saturating_add(
                    i64::try_from(tokens.expires_in)
                        .unwrap_or(i64::MAX)
                        .saturating_mul(1000),
                );
                self.access = Some(tokens.access_token.clone());
                Ok(tokens.access_token)
            }
            Err(e) => {
                if matches!(e, Error::InvalidGrant) {
                    self.needs_reconnect = true;
                    self.access = None;
                }
                Err(e)
            }
        }
    }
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
    #[serde(default)]
    last_operation: Value,
}
impl Grant {
    fn summary(&self) -> Value {
        json!({"project":self.target.project,"site":self.target.site,"identity":self.target.identity,"owner":self.target.owner,"actions":self.actions,"grantId":self.grant_id,"authorizedAt":self.authorized_at,"needsReconnect":self.credential.needs_reconnect,"lastOperation":self.last_operation})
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
    verifier: String,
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
    google: &Google,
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
            state.control(dir, owner, input, google).await
        } else {
            state.agent(dir, owner, op, input, google).await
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
        google: &Google,
    ) -> Result<Value> {
        match field(v, "action")? {
            "status" => {
                return Ok(
                    json!({"grants":self.grants.values().map(Grant::summary).collect::<Vec<_>>()}),
                );
            }
            "complete" => return self.complete(dir, owner, v, google).await,
            "begin" | "revoke" => {}
            _ => return Err("Unknown grant control.".into()),
        }
        let key = Site::key(v)?;
        if v["action"] == "revoke" {
            if let Some(g) = self.grants.get(&key) {
                require(
                    v["grantId"] == g.grant_id,
                    "The grant changed. Refresh before revoking.",
                )?;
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
        self.pending = Some(Pending {
            key,
            target,
            actions,
            redirect: redirect.into(),
            client_id: client.client_id,
            verifier,
            state,
            expires: now_ms() + 300000,
        });
        Ok(response)
    }
    async fn complete(
        &mut self,
        dir: &Path,
        owner: &str,
        v: &Value,
        google: &Google,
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
        let tokens = google
            .token(
                &client,
                vec![
                    ("grant_type", "authorization_code"),
                    ("code", code),
                    ("code_verifier", &p.verifier),
                    ("redirect_uri", &p.redirect),
                ],
            )
            .await?;
        let refresh = tokens
            .refresh_token
            .filter(|s| !s.is_empty())
            .ok_or("Google did not issue offline access. Authorize again.")?;
        let mut api = Hosting::manual(google, &tokens.access_token);
        let site = api.owned(&p.target).await?;
        require(
            !p.actions.iter().any(|s| s == "delete") || site["type"] == "USER_SITE",
            "The default Hosting site cannot be deleted.",
        )?;
        let grant = Grant {
            target: p.target,
            actions: p.actions,
            grant_id: secret()?,
            authorized_at: stamp(),
            credential: Credential {
                client_id: p.client_id,
                refresh,
                ..Default::default()
            },
            last_operation: Value::Null,
        };
        let result = grant.summary();
        self.grants.insert(p.key, grant);
        Ok(result)
    }
    async fn agent(
        &mut self,
        dir: &Path,
        owner: &str,
        op: &str,
        v: &Value,
        google: &Google,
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
        let target = &g.target;
        let mut api = Hosting::delegated(google, dir, &mut g.credential);
        if op == "inspect" {
            api.owned(target).await?;
            let release = api.latest(&target.site).await?;
            let previous =
                if release["type"] == "SITE_DISABLE" && g.actions.iter().any(|a| a == "restore") {
                    api.previous(&target.site).await?
                } else {
                    Value::Null
                };
            let mut result = g.summary();
            result["live"] = json!(!release.is_null() && release["type"] != "SITE_DISABLE");
            result["release"] = release["name"].clone();
            result["restorableVersion"] = previous["version"]["name"].clone();
            return Ok(result);
        }
        let expected = super::hosting::expected(v)?;
        let result = api.change(op, target, v, expected).await?;
        let receipt = json!({"release":result["name"],"action":op,"project":target.project,"site":target.site,"identity":target.identity,"priorRelease":expected,"completedAt":stamp()});
        if op == "delete" {
            self.grants.remove(&key);
        } else {
            g.last_operation = receipt.clone();
        }
        Ok(receipt)
    }
}
