//! Each user-opened module document gets a read-only loopback origin. The
//! server has no route for publishing, reading a caller-supplied path or
//! executing commands. Its optional input is one approved immutable SIFS file.
use sinomo_client::{
    SifsBrowser,
    api::{DFS_BROWSER_RANGE_LIMIT, DaemonDfsBrowserReadObjectRangeRequest},
};
use std::{
    io::Read,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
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

pub(crate) struct BrowserDocument {
    pub module: String,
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
    pub fn open(
        module: &str,
        html: String,
        connect_origins: &[String],
        config_root: &Path,
        selected: Option<SelectedDraft>,
    ) -> Result<Self, String> {
        let (document, url) = Self::start(module, html, connect_origins, config_root, selected)?;
        super::settings::open_external_url(&url)?;
        Ok(document)
    }

    fn start(
        module: &str,
        html: String,
        connect_origins: &[String],
        config_root: &Path,
        selected: Option<SelectedDraft>,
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
        let handle = Self {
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
                let Ok(req) = server.recv() else { break };
                let path = req.url().split('?').next().unwrap_or("");
                let mut authorities = req.headers().iter().filter(|h| h.field.equiv("Host"));
                let valid_host = authorities.next().is_some_and(|h| h.value.as_str() == host)
                    && authorities.next().is_none();
                let (code, mime, bytes) = if req.method() != &Method::Get || !valid_host {
                    (403, "text/plain", &b"Forbidden"[..])
                } else if path == prefix {
                    (200, "text/html; charset=utf-8", html.as_bytes())
                } else if path == "/" && req.url().starts_with("/?") {
                    (200, "text/html; charset=utf-8", CALLBACK.as_bytes())
                } else {
                    match path.strip_prefix(&prefix) {
                        Some("client") if !config.is_empty() => {
                            (200, "application/json", config.as_slice())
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
