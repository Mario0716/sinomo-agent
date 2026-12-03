//! Bounded stdio transport for the official Codex app-server.
use super::CliChild;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const MAX_FRAME: usize = 512 * 1024;

pub struct Server {
    _child: CliChild,
    input: mpsc::SyncSender<Value>,
    events: mpsc::Receiver<Result<Value, String>>,
    next_id: u64,
}

impl Server {
    pub fn start(cmd: &mut Command) -> Result<Self, String> {
        // Bootstrap this profile without inherited integrations or native executors.
        cmd.args([
            "app-server",
            "--stdio",
            "-c",
            "mcp_servers={}",
            "-c",
            "model_provider=\"openai\"",
            "-c",
            "web_search=\"disabled\"",
            "-c",
            "tools.experimental_request_user_input.enabled=false",
            "-c",
            "tools.update_plan.enabled=false",
        ]);
        for feature in [
            "apps",
            "plugins",
            "hooks",
            "shell_tool",
            "unified_exec",
            "view_image",
            "multi_agent",
            "multi_agent_v2",
            "browser_use",
            "computer_use",
            "image_generation",
            "code_mode",
            "memories",
            "tool_suggest",
            "goals",
        ] {
            cmd.args(["--disable", feature]);
        }
        cmd.stderr(Stdio::null());
        let mut child = CliChild::spawn(cmd)?;
        let mut writer = child.0.stdin.take().ok_or("Codex input is unavailable.")?;
        let mut reader = BufReader::new(
            child
                .0
                .stdout
                .take()
                .ok_or("Codex output is unavailable.")?,
        );
        let (input, rx) = mpsc::sync_channel::<Value>(8);
        thread::spawn(move || {
            for message in rx {
                if writeln!(writer, "{message}")
                    .and_then(|_| writer.flush())
                    .is_err()
                {
                    break;
                }
            }
        });
        let (tx, events) = mpsc::sync_channel(16);
        thread::spawn(move || {
            let mut line = Vec::new();
            loop {
                line.clear();
                let result = match (&mut reader)
                    .take(MAX_FRAME as u64 + 1)
                    .read_until(b'\n', &mut line)
                {
                    Ok(0) | Err(_) => break,
                    Ok(n) if n > MAX_FRAME => Err("Codex event exceeds the limit.".into()),
                    Ok(_) => {
                        serde_json::from_slice(&line).map_err(|_| "Invalid Codex event.".to_owned())
                    }
                };
                let failed = result.is_err();
                if tx.send(result).is_err() || failed {
                    break;
                }
            }
        });
        Ok(Self {
            _child: child,
            input,
            events,
            next_id: 0,
        })
    }
    pub fn send(&self, message: Value) -> Result<(), String> {
        self.input
            .try_send(message)
            .map_err(|_| "Codex is not receiving requests.".into())
    }
    fn begin(&mut self, method: &str, params: Value) -> Result<u64, String> {
        self.next_id += 1;
        self.send(json!({"id":self.next_id,"method":method,"params":params}))?;
        Ok(self.next_id)
    }
    pub fn next(
        &self,
        deadline: Instant,
        check: &mut impl FnMut() -> Result<(), String>,
    ) -> Result<Value, String> {
        loop {
            check()?;
            if Instant::now() >= deadline {
                return Err("Codex did not respond in time.".into());
            }
            match self.events.recv_timeout(Duration::from_millis(100)) {
                Ok(v) => return v,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("Codex closed the connection.".into());
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
    pub fn request(
        &mut self,
        method: &str,
        params: Value,
        deadline: Instant,
        check: &mut impl FnMut() -> Result<(), String>,
    ) -> Result<Value, String> {
        let id = self.begin(method, params)?;
        loop {
            let mut event = self.next(deadline, check)?;
            if event.get("id").is_none() {
                continue;
            }
            if event.get("method").is_some() || event["id"] != id || event.get("result").is_none() {
                return Err(format!("Codex could not complete {method}."));
            }
            return Ok(event["result"].take());
        }
    }
    /// The same email can belong to several ChatGPT workspaces. Keep the
    /// workspace part of the private matching input to the shared account digest.
    pub fn account_identity(
        &mut self,
        deadline: Instant,
        check: &mut impl FnMut() -> Result<(), String>,
    ) -> Result<Option<String>, String> {
        let account = self.request(
            "account/read",
            json!({"refreshToken":false}),
            deadline,
            check,
        )?;
        if account["account"]["type"] != "chatgpt" {
            return Err("Sign in to the selected Codex CLI profile in Settings.".into());
        }
        let email = account["account"]["email"]
            .as_str()
            .and_then(super::normalize_email);
        let workspace = account["workspaceRouting"]["chatgptAccountId"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control));
        Ok(email
            .zip(workspace)
            .map(|(email, workspace)| json!([email, workspace]).to_string()))
    }
    pub fn initialize(
        &mut self,
        deadline: Instant,
        check: &mut impl FnMut() -> Result<(), String>,
    ) -> Result<(), String> {
        self.request("initialize", json!({"clientInfo":{"name":"sinomo","version":env!("CARGO_PKG_VERSION")},"capabilities":{"experimentalApi":true}}), deadline, check)?;
        self.send(json!({"method":"initialized"}))
    }
}
