//! Each user-opened document has a private loopback origin. Optional controls
//! are bound to its active module contribution. The optional SIFS input is a
//! locally approved immutable file.
use sinomo_client::{
    SifsBrowser,
    api::{DFS_BROWSER_RANGE_LIMIT, DaemonDfsBrowserReadObjectRangeRequest},
};
use std::{
    io::Read,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tiny_http::{Header, Method, Response, Server};

const CALLBACK: &str = include_str!("../../assets/browser-document/oauth-return.html");

pub(crate) struct SelectedDraft {
    pub path: String,
    pub address: String,
    pub runtime: tokio::runtime::Handle,
    pub request: DaemonDfsBrowserReadObjectRangeRequest,
}

impl SelectedDraft {
    fn read(mut self) -> Result<Vec<u8>, String> {
        if self.request.size_bytes > 48 * 1024 * 1024 {
            return Err("The selected draft exceeds 48 MiB.".into());
        }
        let browser = SifsBrowser::open_daemon_on_runtime(&self.address, &self.runtime)?;
        let mut bytes = Vec::new();
        while self.request.offset < self.request.size_bytes {
            self.request.length = (self.request.size_bytes - self.request.offset)
                .min(DFS_BROWSER_RANGE_LIMIT as u64) as u32;
            let chunk = browser.read_object_range(&self.request)?;
            self.request.offset += chunk.len() as u64;
            bytes.extend(chunk);
        }
        Ok(bytes)
    }
}

struct Authorization {
    state: String,
    started: Instant,
    result: Option<serde_json::Value>,
}

#[derive(Default)]
struct PanelLogin(Mutex<Option<Authorization>>);

impl PanelLogin {
    fn begin(&self, state: &str) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(Authorization {
            state: state.into(),
            started: Instant::now(),
            result: None,
        });
    }
    fn complete(&self, query: &str) {
        if query.len() > 8192 {
            return;
        }
        let fields: std::collections::HashMap<_, _> =
            url::form_urlencoded::parse(query.as_bytes()).collect();
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = slot.as_mut()
            && p.started.elapsed() < Duration::from_secs(300)
            && p.result.is_none()
            && fields
                .get("state")
                .is_some_and(|state| state.as_ref() == p.state)
        {
            p.result = Some(
                serde_json::json!({"state":p.state,"code":fields.get("code"),"error":fields.get("error")}),
            );
        }
    }
    fn take(&self, state: &str) -> (u16, Vec<u8>) {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(p) = slot.as_mut() else {
            return (204, vec![]);
        };
        if p.state != state {
            return (204, vec![]);
        }
        if p.started.elapsed() >= Duration::from_secs(300) {
            *slot = None;
            return (410, vec![]);
        }
        if let Some(value) = p.result.take() {
            *slot = None;
            (200, serde_json::to_vec(&value).unwrap())
        } else {
            (204, vec![])
        }
    }
}

#[derive(Clone)]
pub(crate) struct DocumentControl {
    pub data_dir: sinomo_runtime::local::SinomoDataDir,
    pub address: String,
    pub request: sinomo_runtime::module_api::app::WorkspaceDocumentRequest,
}

/// Uploads frame bounded JSON metadata separately from the binary attachment:
/// a four-byte big-endian metadata length, the JSON bytes, then the attachment.
fn read_document_upload(
    mut reader: impl Read,
    length: usize,
) -> Result<(serde_json::Value, Vec<u8>), String> {
    use sinomo_runtime::module_api::app::{MAX_DOCUMENT_CONTROL_BYTES, MAX_DOCUMENT_UPLOAD_BYTES};
    let mut size = [0; 4];
    reader
        .read_exact(&mut size)
        .map_err(|_| "Invalid attachment header")?;
    let header_size = u32::from_be_bytes(size) as usize;
    let payload_size = length
        .checked_sub(4)
        .and_then(|len| len.checked_sub(header_size))
        .ok_or("Invalid attachment length")?;
    if header_size > MAX_DOCUMENT_CONTROL_BYTES
        || payload_size == 0
        || payload_size > MAX_DOCUMENT_UPLOAD_BYTES
    {
        return Err("Invalid document attachment size".into());
    }
    let mut header = vec![0; header_size];
    reader
        .read_exact(&mut header)
        .map_err(|_| "Invalid attachment metadata")?;
    let input = serde_json::from_slice(&header).map_err(|_| "Invalid control request")?;
    let mut payload = vec![0; payload_size];
    reader
        .read_exact(&mut payload)
        .map_err(|_| "Incomplete document attachment")?;
    Ok((input, payload))
}

pub(crate) struct BrowserDocument {
    pub module: String,
    login: Arc<PanelLogin>,
    client_id: Option<String>,
    controls: bool,
    redirect_uri: String,
    server: Arc<Server>,
    closed: Arc<AtomicBool>,
}
impl Drop for BrowserDocument {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        self.server.unblock();
    }
}

impl BrowserDocument {
    /// Only a provisioned desktop client's PKCE request may deliver an OAuth
    /// code through this origin. Always present external navigation to the user.
    pub(super) fn open_from_panel(&self, target: &str) -> Result<(), String> {
        let url = url::Url::parse(target).map_err(|e| e.to_string())?;
        if url.scheme() != "https"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || target.len() > 8192
        {
            return Err("Invalid external link".into());
        }
        let auth = url.origin().ascii_serialization() == "https://accounts.google.com"
            && url.path() == "/o/oauth2/v2/auth";
        let params: std::collections::HashMap<_, _> = url.query_pairs().collect();
        let val = |k: &str| params.get(k).map(|s| s.as_ref()).unwrap_or("");
        if !auth && (url.path() != "/" || url.query().is_some() || url.port().is_some()) {
            return Err("Panel links must point to an HTTPS site root".into());
        }
        if auth {
            if params.len() != url.query_pairs().count()
                || params.keys().any(|k| {
                    !matches!(
                        k.as_ref(),
                        "redirect_uri"
                            | "state"
                            | "code_challenge"
                            | "code_challenge_method"
                            | "response_type"
                            | "client_id"
                            | "scope"
                            | "prompt"
                            | "access_type"
                    )
                })
            {
                return Err("Unexpected desktop sign-in parameters".into());
            }
            let token = |s: &str| {
                s.len() == 43
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            };
            if (!val("access_type").is_empty()
                && (!self.controls
                    || val("access_type") != "offline"
                    || !val("prompt").split_whitespace().any(|p| p == "consent")
                    || val("scope") != "https://www.googleapis.com/auth/firebase"))
                || val("redirect_uri") != self.redirect_uri
                || !token(val("state"))
                || !token(val("code_challenge"))
                || val("code_challenge_method") != "S256"
                || val("response_type") != "code"
                || Some(val("client_id")) != self.client_id.as_deref()
            {
                return Err("Invalid desktop sign-in request".into());
            }
        }
        if rfd::MessageDialog::new()
            .set_title("Open in system browser")
            .set_description(if auth && val("access_type")=="offline" {
                "Authorize renewable Google access for the site and agent permissions selected in Cloud Resources? The grant stays on the module node after the panel closes.".into()
            } else {format!("Open {} in your browser?",url.origin().ascii_serialization())})
            .set_buttons(rfd::MessageButtons::OkCancel)
            .show()
            != rfd::MessageDialogResult::Ok
        {
            if auth {
                self.login.begin(val("state"));
                self.login
                    .complete(&format!("state={}&error=cancelled", val("state")));
            }
            return Ok(());
        }
        if auth {
            self.login.begin(val("state"));
        }
        let result = super::settings::open_external_url(target);
        if auth && result.is_err() {
            self.login
                .complete(&format!("state={}&error=browser_unavailable", val("state")));
        }
        result
    }

    pub fn open(
        module: &str,
        html: String,
        connect_origins: &[String],
        config_root: &Path,
        selected: Option<SelectedDraft>,
        owner: Option<String>,
        control: Option<DocumentControl>,
    ) -> Result<Self, String> {
        let (document, url) = Self::start(
            module,
            html,
            connect_origins,
            config_root,
            selected,
            owner,
            false,
            control,
        )?;
        super::settings::open_external_url(&url)?;
        Ok(document)
    }

    pub(super) fn start(
        module: &str,
        html: String,
        connect_origins: &[String],
        config_root: &Path,
        selected: Option<SelectedDraft>,
        owner: Option<String>,
        embedded: bool,
        control: Option<DocumentControl>,
    ) -> Result<(Self, String), String> {
        if module.is_empty()
            || !module
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
            || matches!(module, "." | "..")
        {
            return Err("Invalid module identifier".into());
        }
        if let Some(file) = &selected {
            let decision = rfd::MessageDialog::new()
                .set_title("Review selected draft")
                .set_description(format!(
                    "Open {} (version {}) in the browser document from {module}?",
                    file.path, file.request.version
                ))
                .set_buttons(rfd::MessageButtons::OkCancel)
                .show();
            if decision != rfd::MessageDialogResult::Ok {
                return Err("Opening the selected draft was cancelled.".into());
            }
        }
        // Administrators can provision public desktop OAuth application metadata
        // on this client. Never return user tokens or arbitrary config fields.
        let config_file = config_root.join(module).join("desktop-oauth-client.json");
        let config = match std::fs::File::open(config_file) {
            Ok(file) => {
                let raw: serde_json::Value = serde_json::from_reader(file.take(16385))
                    .map_err(|_| "Invalid desktop OAuth client configuration")?;
                let installed = &raw["installed"];
                let id = installed["client_id"]
                    .as_str()
                    .ok_or("Expected a desktop OAuth client configuration")?;
                serde_json::to_vec(&serde_json::json!({"client_id":id,"client_secret":installed["client_secret"].as_str()})).unwrap()
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(e.to_string()),
        };
        let mut nonce = [0u8; 24];
        getrandom::fill(&mut nonce).map_err(|e| e.to_string())?;
        let prefix = format!(
            "/{}/",
            nonce.iter().map(|b| format!("{b:02x}")).collect::<String>()
        );
        let server = Arc::new(Server::http("127.0.0.1:0").map_err(|e| e.to_string())?);
        let host = server.server_addr().to_string();
        let url = format!("http://{host}{prefix}");
        let closed = Arc::new(AtomicBool::new(false));
        let login = Arc::new(PanelLogin::default());
        let context = serde_json::to_vec(&serde_json::json!({"owner":owner})).unwrap();
        let client_id = serde_json::from_slice::<serde_json::Value>(&config)
            .ok()
            .and_then(|v| v["client_id"].as_str().map(str::to_owned));
        let handle = Self {
            login: login.clone(),
            client_id,
            controls: control.is_some(),
            redirect_uri: format!("http://{host}/"),
            module: module.to_owned(),
            server: server.clone(),
            closed: closed.clone(),
        };
        let csp = format!(
            "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self' {}; frame-src 'self'; img-src data: blob:; font-src data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
            connect_origins.join(" ")
        );
        let serve = move || {
            let mut input = selected;
            let mut cached = None;
            while !closed.load(Ordering::Acquire) {
                let Ok(mut req) = server.recv() else { break };
                let path = req.url().split('?').next().unwrap_or("");
                let mut authorities = req.headers().iter().filter(|h| h.field.equiv("Host"));
                let valid_host = authorities.next().is_some_and(|h| h.value.as_str() == host)
                    && authorities.next().is_none();
                if valid_host
                    && req.method() == &Method::Post
                    && matches!(path.strip_prefix(&prefix), Some("control" | "upload"))
                {
                    use sinomo_runtime::module_api::app::{
                        MAX_DOCUMENT_CONTROL_BYTES, MAX_DOCUMENT_UPLOAD_BYTES,
                    };
                    let upload = path.strip_prefix(&prefix) == Some("upload");
                    let expected_origin = format!("http://{host}");
                    let mime = if upload {
                        "application/octet-stream"
                    } else {
                        "application/json"
                    };
                    let limit = if upload {
                        4 + MAX_DOCUMENT_CONTROL_BYTES + MAX_DOCUMENT_UPLOAD_BYTES
                    } else {
                        MAX_DOCUMENT_CONTROL_BYTES
                    };
                    let length = req.body_length();
                    let authorized =
                        req.headers().iter().any(|h| {
                            h.field.equiv("Origin") && h.value.as_str() == expected_origin
                        }) && req
                            .headers()
                            .iter()
                            .any(|h| h.field.equiv("Content-Type") && h.value.as_str() == mime)
                            && length.is_some_and(|n| n <= limit);
                    let (code, body) = match (&control, authorized) {
                        (_, false) => (403, serde_json::json!({"error":"Forbidden"})),
                        (None, true) => (
                            404,
                            serde_json::json!({"error":"Panel control unavailable"}),
                        ),
                        (Some(bound), true) => {
                            let input = if upload {
                                read_document_upload(req.as_reader(), length.unwrap_or(0))
                                    .map(|(v, b)| (v, Some(b)))
                            } else {
                                serde_json::from_reader(
                                    req.as_reader().take(MAX_DOCUMENT_CONTROL_BYTES as u64),
                                )
                                .map(|v| (v, None))
                                .map_err(|_| "Invalid control request".to_string())
                            };
                            let result = input.and_then(|(input, attachment)| {
                                crate::backend::ui_extensions::workspace_document_control(
                                    &bound.data_dir,
                                    &bound.address,
                                    bound.request.clone(),
                                    input,
                                    attachment,
                                )
                            });
                            match result {
                                Ok(v) => (200, v),
                                Err(e) => (400, serde_json::json!({"error":e})),
                            }
                        }
                    };
                    let _ = req.respond(
                        Response::from_data(serde_json::to_vec(&body).unwrap())
                            .with_status_code(code)
                            .with_header(
                                Header::from_bytes("Content-Type", "application/json").unwrap(),
                            )
                            .with_header(Header::from_bytes("Cache-Control", "no-store").unwrap()),
                    );
                    continue;
                }
                let result;
                let (code, mime, bytes) = if req.method() != &Method::Get || !valid_host {
                    (403, "text/plain", &b"Forbidden"[..])
                } else if path == prefix {
                    (200, "text/html; charset=utf-8", html.as_bytes())
                } else if path == "/" && req.url().starts_with("/?") {
                    if embedded {
                        login.complete(req.url().trim_start_matches("/?"));
                        (
                            200,
                            "text/plain",
                            &b"Return to the Cloud Resources panel in Sinomo to continue."[..],
                        )
                    } else {
                        (200, "text/html; charset=utf-8", CALLBACK.as_bytes())
                    }
                } else {
                    match path.strip_prefix(&prefix) {
                        Some("client") if !config.is_empty() => {
                            (200, "application/json", config.as_slice())
                        }
                        Some("context") => (200, "application/json", context.as_slice()),
                        Some(path) if embedded && path.starts_with("authorization/") => {
                            let (status, body) = login.take(&path[14..]);
                            result = body;
                            (status, "application/json", result.as_slice())
                        }
                        Some("alive") => (200, "text/plain", &b"ok"[..]),
                        Some("selected") => {
                            if let Some(file) = input.take() {
                                cached = Some(file.read());
                            }
                            match &cached {
                                Some(Ok(bytes)) => (200, "application/json", bytes.as_slice()),
                                Some(Err(error)) => (409, "text/plain", error.as_bytes()),
                                None => (204, "text/plain", &[][..]),
                            }
                        }
                        _ => (404, "text/plain", &b"Not found"[..]),
                    }
                };
                let mut response = Response::from_data(bytes.to_vec()).with_status_code(code);
                for (key, value) in [
                    ("Content-Type", mime),
                    ("Cache-Control", "no-store"),
                    ("Referrer-Policy", "no-referrer"),
                    ("X-Content-Type-Options", "nosniff"),
                    ("X-Frame-Options", "DENY"),
                    ("Content-Security-Policy", csp.as_str()),
                ] {
                    response.add_header(
                        Header::from_bytes(key, value).expect("validated browser headers"),
                    );
                }
                let _ = req.respond(response);
            }
        };
        thread::Builder::new()
            .name("module-browser-document".into())
            .spawn(serve)
            .map_err(|e| e.to_string())?;
        Ok((handle, url))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;

    #[test]
    fn document_upload_bounds_metadata_and_requires_the_complete_attachment() {
        let bytes = b"\0\0\0\x02{}\x00\xff";
        let (input, body) = read_document_upload(&bytes[..], bytes.len()).unwrap();
        assert_eq!(input, serde_json::json!({}));
        assert_eq!(body, [0, 255]);
        assert!(read_document_upload(&bytes[..], bytes.len() + 1).is_err());
        assert!(read_document_upload(&bytes[..], 5).is_err());
        assert!(read_document_upload(&[255u8; 4][..], 8).is_err());
    }

    #[test]
    fn panel_callback_is_bound_to_a_single_pending_sign_in() {
        let login = PanelLogin::default();
        login.begin("old");
        login.begin("new");
        login.complete("state=old&code=foreign");
        assert_eq!(login.take("new").0, 204);
        login.complete("state=new&code=first%2Bcode");
        login.complete("state=new&code=duplicate");
        assert_eq!(login.take("wrong").0, 204);
        let (status, body) = login.take("new");
        assert_eq!(status, 200);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["code"],
            "first+code"
        );
        assert_eq!(login.take("new").0, 204);
    }

    #[test]
    fn embedded_panel_collects_the_system_browser_callback_once() {
        let root = tempfile::tempdir().unwrap();
        let (doc, url) = BrowserDocument::start(
            "module.example",
            "test".into(),
            &[],
            root.path(),
            None,
            Some("cluster-test".into()),
            true,
            None,
        )
        .unwrap();
        let (host, path) = url
            .strip_prefix("http://")
            .unwrap()
            .split_once('/')
            .unwrap();
        let get = |path: &str| {
            let mut stream = TcpStream::connect(host).unwrap();
            write!(
                stream,
                "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let mut reply = String::new();
            stream.read_to_string(&mut reply).unwrap();
            reply
        };
        let post = |origin: &str, path: &str| {
            let mut stream = TcpStream::connect(host).unwrap();
            write!(stream,"POST {path} HTTP/1.1\r\nHost: {host}\r\nOrigin: {origin}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}").unwrap();
            let mut reply = String::new();
            stream.read_to_string(&mut reply).unwrap();
            reply
        };
        let control_path = format!("/{path}control");
        assert!(post("http://foreign.invalid", &control_path).contains("403 Forbidden"));
        assert!(post(&format!("http://{host}"), "/control").contains("403 Forbidden"));
        assert!(post(&format!("http://{host}"), &control_path).contains("404 Not Found"));
        doc.login.begin("fixture-state");
        assert!(get("/?state=wrong&code=other").contains("Return to"));
        assert!(get(&format!("/{path}authorization/fixture-state")).contains("204 No Content"));
        assert!(get("/?state=fixture-state&code=google-code").contains("Return to"));
        assert!(get("/authorization/fixture-state").contains("404 Not Found"));
        assert!(get(&format!("/{path}authorization/fixture-state")).contains("google-code"));
        assert!(get(&format!("/{path}authorization/fixture-state")).contains("204 No Content"));
        assert!(get(&format!("/{path}context")).contains("cluster-test"));
    }
    #[test]
    fn origin_serves_only_the_approved_payload_and_desktop_client_metadata() {
        let root = tempfile::tempdir().unwrap();
        let module = "module.example";
        std::fs::create_dir(root.path().join(module)).unwrap();
        std::fs::write(root.path().join(module).join("desktop-oauth-client.json"),
            r#"{"installed":{"client_id":"example","client_secret":"desktop","refresh_token":"never-return-this"}}"#).unwrap();
        let (_page, url) = BrowserDocument::start(
            module,
            "<title>private</title>".into(),
            &[],
            root.path(),
            None,
            None,
            false,
            None,
        )
        .unwrap();
        let (host, tail) = url
            .strip_prefix("http://")
            .unwrap()
            .split_once('/')
            .unwrap();
        let get = |method: &str, path: &str, authority: &str| {
            let mut stream = TcpStream::connect(host).unwrap();
            write!(
                stream,
                "{method} {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let mut text = String::new();
            stream.read_to_string(&mut text).unwrap();
            text
        };
        assert!(get("GET", &format!("/{tail}"), host).contains("<title>private</title>"));
        let cfg = get("GET", &format!("/{tail}client"), host);
        assert!(cfg.contains("desktop") && !cfg.contains("never-return-this"));
        assert!(get("GET", "/client", host).contains("404 Not Found"));
        assert!(get("GET", &format!("/{tail}"), "foreign.invalid").contains("403 Forbidden"));
        assert!(get("POST", &format!("/{tail}"), host).contains("403 Forbidden"));
        assert!(get("GET", &format!("/{tail}selected"), host).contains("204 No Content"));
    }
}
