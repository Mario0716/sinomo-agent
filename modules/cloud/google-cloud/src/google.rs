//! Fixed Google REST endpoints. Server responses are data, never request destinations.
use reqwest::{Client, Method, RequestBuilder, StatusCode};
use serde::Deserialize;
use serde_json::Value;
use std::{fmt, path::Path, time::Duration};

pub(crate) const FIREBASE_SCOPE: &str = "https://www.googleapis.com/auth/firebase";

#[derive(Debug)]
pub(crate) enum Error {
    Message(String),
    Http(u16),
    InvalidGrant,
    Transport,
}
impl From<&str> for Error {
    fn from(s: &str) -> Self {
        Self::Message(s.into())
    }
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Message(s) => f.write_str(s),
            Self::Http(code) => write!(f, "Google returned HTTP {code}."),
            Self::InvalidGrant => {
                f.write_str("Google authorization expired or was revoked. Reconnect to Google.")
            }
            Self::Transport => {
                f.write_str("Google connection failed. Inspect the site before retrying a change.")
            }
        }
    }
}
pub(crate) type Result<T> = std::result::Result<T, Error>;
pub(crate) fn require(ok: bool, detail: &'static str) -> Result<()> {
    if ok { Ok(()) } else { Err(detail.into()) }
}
impl Error {
    pub fn uncertain(&self) -> bool {
        matches!(self, Self::Transport | Self::Http(500..=599))
    }
}
#[derive(Deserialize)]
pub(crate) struct OAuthClient {
    pub client_id: String,
    #[serde(default)]
    pub client_secret: Option<String>,
}
pub(crate) fn redirect_uri(raw: &str) -> Result<url::Url> {
    let url =
        url::Url::parse(raw).map_err(|_| Error::from("Expected a local desktop redirect."))?;
    require(
        url.scheme() == "http"
            && url.host_str() == Some("127.0.0.1")
            && url.port().is_some()
            && url.as_str() == format!("{}/", url.origin().ascii_serialization()),
        "Expected a local desktop redirect.",
    )?;
    Ok(url)
}
impl OAuthClient {
    pub fn configured(dir: &Path) -> Result<Self> {
        #[derive(Deserialize)]
        struct Config {
            installed: OAuthClient,
        }
        let file = std::fs::File::open(dir.join("desktop-oauth-client.json"))
            .map_err(|_| Error::from("Configure the desktop OAuth client on the module node."))?;
        let cfg: Config = serde_json::from_reader(std::io::Read::take(file, 64 * 1024))
            .map_err(|_| Error::from("Invalid desktop OAuth client configuration."))?;
        Ok(cfg.installed)
    }
}
#[derive(Deserialize)]
pub(crate) struct Tokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_in: u64,
    scope: Option<String>,
}
pub(crate) struct Google {
    client: std::cell::OnceCell<Client>,
    pub hosting: String,
    pub upload: String,
    pub projects: String,
    oauth: String,
}
impl Google {
    pub fn new() -> Self {
        Self {
            client: Default::default(),
            hosting: "https://firebasehosting.googleapis.com/v1beta1".into(),
            upload: "https://upload-firebasehosting.googleapis.com/upload".into(),
            projects: "https://firebase.googleapis.com/v1beta1/projects".into(),
            oauth: "https://oauth2.googleapis.com/token".into(),
        }
    }
    fn client(&self) -> Result<&Client> {
        if let Some(client) = self.client.get() {
            return Ok(client);
        }
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| Error::from("Cannot initialize the Google HTTPS client."))?;
        Ok(self.client.get_or_init(|| client))
    }
    #[cfg(test)]
    pub(crate) fn fixture(base: &str) -> Self {
        let mut google = Self::new();
        google.hosting = format!("{base}/v1beta1");
        google.projects = format!("{base}/projects");
        google.oauth = format!("{base}/token");
        google.upload = format!("{base}/upload");
        google
    }
    pub fn request(&self, method: Method, url: &str, token: &str) -> Result<RequestBuilder> {
        Ok(self.client()?.request(method, url).bearer_auth(token))
    }
    pub async fn send(request: RequestBuilder) -> Result<reqwest::Response> {
        let response = request.send().await.map_err(|_| Error::Transport)?;
        if !response.status().is_success() {
            return Err(Error::Http(response.status().as_u16()));
        }
        Ok(response)
    }
    pub async fn json(response: reqwest::Response) -> Result<Value> {
        let bytes = Self::read(response).await?;
        if bytes.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&bytes).map_err(|_| Error::Transport)
    }
    async fn read(mut response: reqwest::Response) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Error::Transport)? {
            require(
                bytes.len() + chunk.len() <= 8 * 1024 * 1024,
                "Google response is too large.",
            )?;
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
    pub async fn token<'a>(
        &self,
        client: &'a OAuthClient,
        mut fields: Vec<(&'a str, &'a str)>,
    ) -> Result<Tokens> {
        require(
            client.client_id.ends_with(".apps.googleusercontent.com"),
            "Invalid desktop OAuth client ID.",
        )?;
        fields.push(("client_id", &client.client_id));
        if let Some(secret) = client.client_secret.as_deref() {
            fields.push(("client_secret", secret));
        }
        let response = self
            .client()?
            .post(&self.oauth)
            .form(&fields)
            .send()
            .await
            .map_err(|_| Error::Transport)?;
        let status = response.status();
        let bytes = Self::read(response).await?;
        if !status.is_success() {
            if status == StatusCode::BAD_REQUEST
                && serde_json::from_slice::<Value>(&bytes)
                    .ok()
                    .is_some_and(|v| v["error"] == "invalid_grant")
            {
                return Err(Error::InvalidGrant);
            }
            return Err(Error::Http(status.as_u16()));
        }
        let tokens: Tokens = serde_json::from_slice(&bytes)
            .map_err(|_| Error::from("Invalid Google token response."))?;
        require(
            !tokens.access_token.is_empty(),
            "Google did not issue an access token.",
        )?;
        require(
            tokens
                .scope
                .as_ref()
                .is_none_or(|s| s.split_whitespace().any(|v| v == FIREBASE_SCOPE)),
            "Google did not authorize Firebase access.",
        )?;
        Ok(tokens)
    }
}
