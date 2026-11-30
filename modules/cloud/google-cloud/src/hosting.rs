//! Firebase Hosting operations shared by manual and delegated callers.
use crate::{
    google::{Error, Google, OAuthClient, Result, require},
    grants::{Credential, field},
};
use reqwest::{Method, RequestBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashSet, path::Path};

#[derive(Clone, Deserialize, Serialize, PartialEq)]
pub(crate) struct Site {
    pub project: String,
    pub site: String,
    pub identity: String,
    pub owner: String,
}
fn valid_id(s: &str) -> bool {
    let bytes = s.as_bytes();
    (1..=30).contains(&s.len())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        && bytes.first() != Some(&b'-')
        && bytes.last() != Some(&b'-')
}
impl Site {
    pub fn key(v: &Value) -> Result<String> {
        let p = project(v)?;
        let s = field(v, "site")?;
        require(valid_id(s), "Invalid Firebase Hosting site ID.")?;
        Ok(format!("{p}/{s}"))
    }
    pub fn from_input(owner: &str, v: &Value) -> Result<Self> {
        Self::key(v)?;
        let id = field(v, "identity")?;
        require(
            id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "Refresh the site identity before authorizing.",
        )?;
        Ok(Self {
            owner: owner.into(),
            identity: id.into(),
            project: field(v, "project")?.into(),
            site: field(v, "site")?.into(),
        })
    }
}
fn project(v: &Value) -> Result<&str> {
    let s = field(v, "project")?;
    require(
        s.len() <= 30 && s.bytes().all(|b| b.is_ascii_digit()),
        "Expected a Firebase project number.",
    )?;
    Ok(s)
}
pub(crate) fn expected(v: &Value) -> Result<&Value> {
    v.get("expectedRelease")
        .filter(|v| v.is_null() || v.as_str().is_some_and(|s| s.len() <= 512))
        .ok_or("Inspect the current release first.".into())
}
pub(crate) fn version_of(site: &str, name: &str) -> bool {
    name.strip_prefix(&format!("sites/{site}/versions/"))
        .is_some_and(|id| {
            !id.is_empty()
                && id.len() <= 256
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}
enum Auth<'a> {
    Manual(&'a str),
    Grant(&'a Path, &'a mut Credential),
}
pub(crate) struct Hosting<'a> {
    pub google: &'a Google,
    auth: Auth<'a>,
    refreshed: bool,
}
impl<'a> Hosting<'a> {
    pub fn manual(google: &'a Google, token: &'a str) -> Self {
        Self {
            google,
            auth: Auth::Manual(token),
            refreshed: false,
        }
    }
    pub fn delegated(google: &'a Google, dir: &'a Path, credential: &'a mut Credential) -> Self {
        Self {
            google,
            auth: Auth::Grant(dir, credential),
            refreshed: false,
        }
    }
    pub(crate) async fn call(
        &mut self,
        method: Method,
        url: &str,
        body: impl Fn(RequestBuilder) -> RequestBuilder,
    ) -> Result<Value> {
        Google::json(self.send(method, url, body).await?).await
    }
    pub(crate) async fn send(
        &mut self,
        method: Method,
        url: &str,
        body: impl Fn(RequestBuilder) -> RequestBuilder,
    ) -> Result<reqwest::Response> {
        loop {
            let token = match &mut self.auth {
                Auth::Manual(t) => t.to_string(),
                Auth::Grant(dir, c) => c.access(dir, self.google).await?,
            };
            let result =
                Google::send(body(self.google.request(method.clone(), url, &token)?)).await;
            if matches!(result, Err(Error::Http(401)))
                && let Auth::Grant(_, c) = &mut self.auth
            {
                c.access = None;
                if method == Method::GET && !self.refreshed {
                    self.refreshed = true;
                    continue;
                }
            }
            return result;
        }
    }
    pub(crate) async fn get(&mut self, url: &str) -> Result<Value> {
        self.call(Method::GET, url, |r| r).await
    }
    pub(crate) async fn post(&mut self, url: &str, body: &Value) -> Result<Value> {
        self.call(Method::POST, url, |r| r.json(body)).await
    }
    fn site_url(&self, p: &str, s: &str) -> String {
        format!("{}/projects/{p}/sites/{s}", self.google.hosting)
    }
    async fn site(&mut self, p: &str, s: &str) -> Result<Value> {
        let row = self.get(&self.site_url(p, s)).await?;
        require(
            row["name"] == format!("projects/{p}/sites/{s}")
                && row["labels"]["sinomo-publisher"] == "sites-v1",
            "Site ownership changed or is unconfirmed. Review it in Cloud Resources.",
        )?;
        Ok(row)
    }
    pub(crate) async fn owned(&mut self, target: &Site) -> Result<Value> {
        let row = self.site(&target.project, &target.site).await?;
        require(
            row["labels"]["sinomo-owner"] == target.owner
                && row["labels"]["sinomo-resource"] == target.identity,
            "Site ownership changed or is unconfirmed. Review it in Cloud Resources.",
        )?;
        Ok(row)
    }
    pub(crate) async fn latest(&mut self, site: &str) -> Result<Value> {
        match self
            .get(&format!(
                "{}/sites/{site}/channels/live",
                self.google.hosting
            ))
            .await
        {
            Ok(mut v) => Ok(v["release"].take()),
            Err(Error::Http(404)) => Ok(Value::Null),
            Err(e) => Err(e),
        }
    }
    pub(crate) async fn check_release(&mut self, site: &str, expected: &Value) -> Result<Value> {
        let r = self.latest(site).await?;
        require(
            &r["name"] == expected,
            "The live release changed. Refresh and review it again.",
        )?;
        Ok(r)
    }
    pub(crate) async fn previous(&mut self, site: &str) -> Result<Value> {
        let base = format!(
            "{}/sites/{site}/channels/live/releases",
            self.google.hosting
        );
        let mut cursor = String::new();
        let mut seen = HashSet::new();
        loop {
            let p = self.page(&base, &cursor).await?;
            for row in p["releases"].as_array().into_iter().flatten() {
                if row["type"] != "SITE_DISABLE"
                    && row["version"]["name"]
                        .as_str()
                        .is_some_and(|s| version_of(site, s))
                {
                    return Ok(row.clone());
                }
            }
            let Some(next) = p["nextPageToken"].as_str().filter(|s| !s.is_empty()) else {
                return Ok(Value::Null);
            };
            require(seen.insert(next.to_owned()), "Invalid Firebase pagination.")?;
            cursor = next.into();
        }
    }
    async fn page(&mut self, base: &str, cursor: &str) -> Result<Value> {
        require(cursor.len() <= 4096, "Invalid page token.")?;
        let mut url =
            url::Url::parse(base).map_err(|_| Error::from("Invalid Firebase endpoint."))?;
        url.query_pairs_mut().append_pair("pageSize", "20");
        if !cursor.is_empty() {
            url.query_pairs_mut().append_pair("pageToken", cursor);
        }
        self.get(url.as_str()).await
    }
    async fn list(&mut self, owner: &str, op: &str, v: &Value) -> Result<Value> {
        let projects = op == "projects";
        let prefix = if projects {
            None
        } else {
            Some(format!("projects/{}/sites/", project(v)?))
        };
        let base = match &prefix {
            Some(prefix) => format!("{}/{}", self.google.hosting, prefix.trim_end_matches('/')),
            None => self.google.projects.clone(),
        };
        let page = self.page(&base, v["cursor"].as_str().unwrap_or("")).await?;
        let mut rows = vec![];
        for row in page[if projects { "results" } else { "sites" }]
            .as_array()
            .into_iter()
            .flatten()
        {
            if projects {
                rows.push(json!({"projectNumber":row["projectNumber"],"displayName":row["displayName"],"projectId":row["projectId"]}));
            } else if row["name"]
                .as_str()
                .and_then(|s| prefix.as_ref().and_then(|prefix| s.strip_prefix(prefix)))
                .is_some_and(valid_id)
                && row["labels"]["sinomo-publisher"] == "sites-v1"
                && (row["labels"]["sinomo-owner"]
                    .as_str()
                    .unwrap_or("")
                    .is_empty()
                    || row["labels"]["sinomo-owner"] == owner)
            {
                let labels = &row["labels"];
                rows.push(json!({"name":row["name"],"type":row["type"],"labels":{"sinomo-owner":labels["sinomo-owner"],"sinomo-resource":labels["sinomo-resource"]}}));
            }
        }
        Ok(json!({"rows":rows,"next":page["nextPageToken"]}))
    }
    pub(crate) async fn release(
        &mut self,
        site: &str,
        version: Option<&str>,
        message: &str,
    ) -> Result<Value> {
        let mut url = url::Url::parse(&format!("{}/sites/{site}/releases", self.google.hosting))
            .map_err(|_| Error::from("Invalid Firebase endpoint."))?;
        let body = if let Some(version) = version {
            url.query_pairs_mut().append_pair("versionName", version);
            json!({"message":message})
        } else {
            json!({"message":message,"type":"SITE_DISABLE"})
        };
        if let Err(e) = self.post(url.as_str(), &body).await
            && !e.uncertain()
        {
            return Err(e);
        }
        let r = self.latest(site).await.map_err(|_| {
            Error::from("Release outcome is unconfirmed. Inspect the site before retrying.")
        })?;
        require(
            match version {
                Some(v) => r["version"]["name"] == v && r["type"] != "SITE_DISABLE",
                None => r["type"] == "SITE_DISABLE",
            },
            "Release outcome is unconfirmed. Inspect the site before retrying.",
        )?;
        Ok(r)
    }
    pub(crate) async fn change(
        &mut self,
        op: &str,
        target: &Site,
        v: &Value,
        expected: &Value,
    ) -> Result<Value> {
        if op == "delete" {
            require(
                v["confirmSite"] == target.site,
                "Deletion requires the exact site ID in confirmSite.",
            )?;
        }
        let site = self.owned(target).await?;
        let r = self.check_release(&target.site, expected).await?;
        match op {
            "offline" if r.is_null() || r["type"] == "SITE_DISABLE" => Ok(r),
            "offline" => {
                self.release(&target.site, None, "Taken down in Sinomo")
                    .await
            }
            "restore" => {
                require(
                    r["type"] == "SITE_DISABLE",
                    "Refresh to check the site status before restoring.",
                )?;
                let p = self.previous(&target.site).await?;
                let version = p["version"]["name"]
                    .as_str()
                    .ok_or("No previous live version is available to restore.")?;
                require(
                    v["version"] == version,
                    "The available version changed. Review it again.",
                )?;
                self.release(
                    &target.site,
                    Some(version),
                    p["message"].as_str().unwrap_or("Restored from Sinomo"),
                )
                .await
            }
            "delete" => {
                require(
                    site["type"] == "USER_SITE",
                    "Only additional Firebase Hosting sites can be deleted.",
                )?;
                let url = self.site_url(&target.project, &target.site);
                if let Err(e) = self.call(Method::DELETE, &url, |r| r).await
                    && !e.uncertain()
                    && !matches!(e, Error::Http(404))
                {
                    return Err(e);
                }
                require(
                    matches!(self.get(&url).await, Err(Error::Http(404))),
                    "Deletion is unconfirmed. Refresh before retrying.",
                )?;
                Ok(Value::Null)
            }
            _ => Err("Unknown Hosting action.".into()),
        }
    }
}

pub(crate) async fn manual(
    google: &Google,
    owner: &str,
    v: &Value,
    attachment: Option<&Path>,
) -> Result<Value> {
    let op = field(v, "operation")?;
    require(
        attachment.is_some() == (op == "publish"),
        "Unexpected or missing publication attachment.",
    )?;
    if op == "signIn" {
        let client: OAuthClient = serde_json::from_value(v["client"].clone())
            .map_err(|_| Error::from("Invalid desktop OAuth client."))?;
        let redirect = crate::google::redirect_uri(field(v, "redirect")?)?;
        let code = field(v, "code")?;
        let verifier = field(v, "verifier")?;
        require(
            code.len() <= 4096
                && (43..=128).contains(&verifier.len())
                && verifier
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')),
            "Invalid authorization code or PKCE verifier.",
        )?;
        let t = google
            .token(
                &client,
                vec![
                    ("grant_type", "authorization_code"),
                    ("code", code),
                    ("code_verifier", verifier),
                    ("redirect_uri", redirect.as_str()),
                ],
            )
            .await?;
        return Ok(json!({"access_token":t.access_token}));
    }
    if op != "projects" {
        require(
            v["owner"] == owner,
            "The Sinomo owner changed. Reopen the document and review the site again.",
        )?;
    }
    let mut api = Hosting::manual(google, field(v, "token")?);
    if matches!(op, "projects" | "sites") {
        return api.list(owner, op, v).await;
    }
    Site::key(v)?;
    let p = project(v)?;
    let s = field(v, "site")?;
    if op == "create" || op == "adopt" {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes)
            .map_err(|_| Error::from("Cannot generate resource identity."))?;
        let identity = format!("{:032x}", u128::from_be_bytes(bytes));
        let labels =
            json!({"sinomo-owner":owner,"sinomo-publisher":"sites-v1","sinomo-resource":identity});
        let url = api.site_url(p, s);
        if op == "adopt" {
            let mut existing = api.site(p, s).await?;
            require(
                existing["labels"]["sinomo-owner"]
                    .as_str()
                    .unwrap_or("")
                    .is_empty(),
                "Only an unclaimed Sinomo publication can be adopted.",
            )?;
            api.check_release(s, expected(v)?).await?;
            for (k, val) in labels.as_object().unwrap() {
                existing["labels"][k] = val.clone();
            }
            api.call(Method::PATCH, &format!("{url}?updateMask=labels"), |r| {
                r.json(&json!({"labels":existing["labels"]}))
            })
            .await?;
        } else {
            api.post(
                &format!("{}/projects/{p}/sites?siteId={s}", google.hosting),
                &json!({"labels":labels}),
            )
            .await?;
        }
        return api
            .owned(&Site {
                owner: owner.into(),
                project: p.into(),
                site: s.into(),
                identity,
            })
            .await;
    }
    if op == "latest" {
        let row = api.site(p, s).await?;
        let label = row["labels"]["sinomo-owner"].as_str().unwrap_or("");
        require(
            label.is_empty() || label == owner,
            "Site ownership changed.",
        )?;
        return api.latest(s).await;
    }
    let target = Site::from_input(owner, v)?;
    match op {
        "previous" => {
            api.owned(&target).await?;
            let row = api.previous(s).await?;
            require(
                !row.is_null(),
                "No previous live version is available to restore.",
            )?;
            Ok(row)
        }
        "publish" => {
            api.publish(&target, v, attachment.ok_or("Missing reviewed draft.")?)
                .await
        }
        "offline" | "restore" | "delete" => api.change(op, &target, v, expected(v)?).await,
        _ => Err("Unknown manual Hosting operation.".into()),
    }
}
