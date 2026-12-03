//! Native sign-in and delegated CLI execution. The parent Sinomo turn admits tool calls.
use super::*;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    process::{ChildStdin, Command, Stdio},
    sync::mpsc,
};

const OUTPUT_LIMIT: usize = 512 * 1024;
use native_cli::CliChild as Process;

fn chunks(mut pipe: impl Read + Send + 'static, tx: mpsc::SyncSender<Vec<u8>>) {
    thread::spawn(move || {
        let mut buf = [0; 4096];
        while let Ok(n) = pipe.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
}

// Device sign-in prompts use ANSI SGR around both the URL and the code.
fn login_text(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut chars = text.chars().peekable();
    let mut output = String::new();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.next_if_eq(&'[').is_some() {
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        } else if !c.is_control() || matches!(c, '\n' | '\t') {
            output.push(c);
        }
    }
    output
}

pub(super) fn login(data: &SinomoDataDir, login: &Login, job: &Job) -> Result<Reply, String> {
    let attempt = native_cli::LoginAttempt::start(data, login.kind, &login.label)?;
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let mut cmd = attempt.profile.login(dir.path())?;
    cmd.stderr(Stdio::piped());
    job.live(data)?;
    let mut child = Process::spawn(&mut cmd)?;
    let (tx, rx) = mpsc::sync_channel(32);
    chunks(child.0.stdout.take().unwrap(), tx.clone());
    chunks(child.0.stderr.take().unwrap(), tx);
    // A stalled vendor that stops reading stdin must still be cancellable.
    let (input_tx, input_rx) = mpsc::sync_channel::<zeroize::Zeroizing<String>>(1);
    let mut writer = child.0.stdin.take().ok_or("Login input is closed.")?;
    thread::spawn(move || {
        for input in input_rx {
            if writeln!(writer, "{}", input.as_str())
                .and_then(|_| writer.flush())
                .is_err()
            {
                break;
            }
        }
    });
    let minutes = if login.kind == TaskDelegate::Codex {
        15
    } else {
        10
    };
    let deadline = Instant::now() + Duration::from_secs(60 * minutes);
    let mut transcript = Vec::new();
    loop {
        job.live(data)?;
        if Instant::now() >= deadline {
            return Err("CLI sign-in expired.".into());
        }
        if let Some(input) = job.state.lock().unwrap().input.take() {
            input_tx
                .try_send(input)
                .map_err(|_| "The CLI is not receiving sign-in responses.")?;
        }
        if let Ok(bytes) = rx.recv_timeout(Duration::from_millis(100)) {
            if transcript.len() + bytes.len() > 32768 {
                return Err("CLI sign-in output exceeded the limit.".into());
            }
            transcript.extend(bytes);
            if let Reply::Login { output, .. } = &mut job.state.lock().unwrap().reply {
                *output = login_text(&transcript);
            }
        }
        if let Some(status) = child.0.try_wait().map_err(|e| e.to_string())? {
            if !status.success() {
                return Err("The provider CLI could not complete sign-in.".into());
            }
            break;
        }
    }
    job.live(data)?;
    drop(child);
    let mut prepared = attempt.prepare()?;
    let reply = confirm(data, login, job, Some(&prepared.id), false)?;
    let mut state = job.state.lock().unwrap();
    if job.cancel.load(Ordering::Acquire) {
        return Err("Sign-in was cancelled.".into());
    }
    if reply == Reply::SavedLocal {
        prepared.activate()?;
    } else {
        state.prepared = Some(prepared);
    }
    Ok(reply)
}
pub(super) fn confirm(
    data: &SinomoDataDir,
    login: &Login,
    job: &Job,
    bound: Option<&str>,
    manage_bound: bool,
) -> Result<Reply, String> {
    let generation = match bound {
        Some(id) => id.to_owned(),
        None => native_cli::generation(data, login.kind, &login.label)?,
    };
    if !sinomo_runtime::network::ClusterPaths::new(data)
        .state
        .try_exists()
        .map_err(|e| e.to_string())?
    {
        crate::providers::register_device_login_provider_account(
            data,
            login.kind.id(),
            &login.label,
        )
        .map_err(|e| e.to_string())?;
        return Ok(Reply::SavedLocal);
    }
    let config = sinomo_lm::vault::provider_configuration(data)
        .map_err(|e| e.to_string())?
        .0;
    let identity = if manage_bound {
        None
    } else {
        let profile =
            native_cli::Profile::open_generation(data, login.kind, &login.label, &generation)?;
        native_cli::profile_identity(&profile)
    };
    let suggested = if let Some(id) = &login.expected {
        Some(
            config
                .accounts
                .iter()
                .find(|a| {
                    a.provider == login.kind.id()
                        && a.node_account.as_ref().is_some_and(|s| &s.id == id)
                })
                .ok_or("Shared account was removed.")?,
        )
    } else {
        node_accounts::suggested_account(&config, login.kind, &login.label, identity.as_deref())
    };
    let review = node_accounts::review_login(
        data,
        login.kind,
        &login.label,
        generation,
        identity,
        manage_bound,
        suggested.and_then(|a| a.node_account.as_ref().map(|s| (a.account.as_str(), &s.id))),
    )?;
    let identity_observed = review.identity_observed();
    let allowed = review.allowed_nodes();
    job.state.lock().unwrap().review = Some(review);
    Ok(Reply::Confirm {
        identity_observed,
        allowed,
        account: suggested
            .map(|a| a.account.clone())
            .unwrap_or_else(|| login.label.clone()),
        account_id: suggested
            .and_then(|a| a.node_account.as_ref())
            .map(|s| s.id.clone()),
    })
}

pub(crate) fn mcp_stdio() -> Result<(), String> {
    let addr: SocketAddr = std::env::var("SINOMO_TASK_MCP")
        .map_err(|_| "This command is launched by a delegated task.")?
        .parse()
        .map_err(|_| "Invalid MCP address.")?;
    if !addr.ip().is_loopback() {
        return Err("Invalid MCP address.".into());
    }
    let ticket = std::env::var("SINOMO_TASK_TICKET").map_err(|_| "Missing task ticket.")?;
    let mut socket =
        TcpStream::connect_timeout(&addr, Duration::from_secs(5)).map_err(|e| e.to_string())?;
    writeln!(socket, "{ticket}").map_err(|e| e.to_string())?;
    let mut writer = socket.try_clone().map_err(|e| e.to_string())?;
    thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut writer);
        let _ = writer.shutdown(std::net::Shutdown::Write);
    });
    let mut input = BufReader::new(socket);
    let mut line = Vec::new();
    let mut out = std::io::stdout().lock();
    loop {
        line.clear();
        let n = (&mut input)
            .take(wire::MAX_BODY as u64 + 1)
            .read_until(b'\n', &mut line)
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(());
        }
        if n > wire::MAX_BODY {
            return Err("MCP frame too large.".into());
        }
        out.write_all(&line)
            .and_then(|_| out.flush())
            .map_err(|e| e.to_string())?;
    }
}

fn serve_mcp(
    listener: TcpListener,
    ticket: &str,
    tools: &[Tool],
    job: &Job,
    stop: &AtomicBool,
) -> Result<(), String> {
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let mut sequence = 0u64;
    while !stop.load(Ordering::Acquire) && !job.cancel.load(Ordering::Acquire) {
        let (mut sock, _) = match listener.accept() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
                continue;
            }
            Err(e) => return Err(e.to_string()),
        };
        sock.set_read_timeout(Some(Duration::from_millis(150)))
            .map_err(|e| e.to_string())?;
        sock.set_write_timeout(Some(Duration::from_secs(3)))
            .map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(sock.try_clone().map_err(|e| e.to_string())?);
        let mut line = Vec::new();
        if (&mut reader)
            .take(128)
            .read_until(b'\n', &mut line)
            .is_err()
            || line.strip_suffix(b"\n") != Some(ticket.as_bytes())
        {
            continue;
        }
        line.clear();
        while !stop.load(Ordering::Acquire) && !job.cancel.load(Ordering::Acquire) {
            match (&mut reader)
                .take((wire::MAX_BODY - line.len()) as u64)
                .read_until(b'\n', &mut line)
            {
                Ok(0) => break,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if line.len() >= wire::MAX_BODY {
                        break;
                    }
                    continue;
                }
                Err(_) => break,
                Ok(_) if !line.ends_with(b"\n") => break,
                _ => {}
            }
            let q: Value = serde_json::from_slice(&line).map_err(|_| "Invalid MCP frame.")?;
            line.clear();
            let Some(id) = q.get("id") else { continue };
            let result = match q["method"].as_str() {
                Some("initialize") => Some(
                    json!({"protocolVersion":q["params"]["protocolVersion"].as_str().unwrap_or("2024-11-05"),"capabilities":{"tools":{}},"serverInfo":{"name":"sinomo","version":"1"}}),
                ),
                Some("ping") => Some(json!({})),
                Some("tools/list") => Some(
                    json!({"tools":tools.iter().map(|t|json!({"name":t.name,"description":t.description,"inputSchema":t.schema})).collect::<Vec<_>>()}),
                ),
                Some("tools/call") => {
                    let name = q["params"]["name"].as_str().unwrap_or("");
                    if !tools.iter().any(|t| t.name == name) {
                        Some(
                            json!({"isError":true,"content":[{"type":"text","text":"Tool is outside this task's grant."}]}),
                        )
                    } else {
                        let response = job.call_tool(
                            &mut sequence,
                            name,
                            q["params"]["arguments"].clone(),
                            &mut || {
                                if stop.load(Ordering::Acquire)
                                    || job.cancel.load(Ordering::Acquire)
                                {
                                    return Err("Task stopped.".into());
                                }
                                Ok(())
                            },
                        );
                        if stop.load(Ordering::Acquire) || job.cancel.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        let (result, error) = response?;
                        Some(
                            json!({"isError":error,"content":[{"type":"text","text":result.to_string()}]}),
                        )
                    }
                }
                _ => None,
            };
            let reply = match result {
                Some(v) => json!({"jsonrpc":"2.0","id":id,"result":v}),
                None => {
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Unsupported method"}})
                }
            };
            if writeln!(sock, "{reply}").is_err() {
                break;
            }
        }
    }
    Ok(())
}

pub(super) fn task(
    data: &SinomoDataDir,
    profile: &native_cli::Profile,
    task: &str,
    tools: Vec<Tool>,
    job: &Job,
) -> Result<Reply, String> {
    let workspace = tempfile::tempdir().map_err(|e| e.to_string())?;
    if profile.kind == TaskDelegate::Codex {
        return super::codex::task(data, profile, workspace.path(), task, &tools, job);
    }
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let addr = listener
        .local_addr()
        .map_err(|e| e.to_string())?
        .to_string();
    let ticket = Id::generate().to_string() + Id::generate().as_str();
    let bridge = json!({"command":std::env::current_exe().map_err(|e|e.to_string())?,"args":["providers","mcp-bridge"],"env":{"SINOMO_TASK_MCP":addr,"SINOMO_TASK_TICKET":ticket}});
    let mut command = profile.command(workspace.path())?;
    let spec = if profile.kind == TaskDelegate::Antigravity {
        let global = profile.root.join("home/.gemini/config/agents");
        std::fs::create_dir_all(&global).map_err(|e| e.to_string())?;
        Some(
            tempfile::Builder::new()
                .prefix("sinomo-delegate-")
                .suffix(".md")
                .tempfile_in(global)
                .map_err(|e| e.to_string())?,
        )
    } else {
        None
    };
    let agent = spec
        .as_ref()
        .and_then(|f| f.path().file_stem()?.to_str())
        .unwrap_or("");
    match profile.kind {
        TaskDelegate::Codex => unreachable!("Codex uses app-server dynamic tools"),
        TaskDelegate::ClaudeCode => {
            let cfg = workspace.path().join("mcp.json");
            std::fs::write(&cfg, json!({"mcpServers":{"sinomo":bridge}}).to_string())
                .map_err(|e| e.to_string())?;
            command
                .args([
                    "-p",
                    "--verbose",
                    "--input-format",
                    "stream-json",
                    "--output-format",
                    "stream-json",
                    "--no-session-persistence",
                    "--strict-mcp-config",
                    "--mcp-config",
                ])
                .arg(cfg)
                .args([
                    "--tools",
                    "",
                    "--allowedTools",
                    "mcp__sinomo__*",
                    "--permission-mode",
                    "dontAsk",
                    "--setting-sources",
                    "",
                    "--settings",
                    r#"{"disableAllHooks":true}"#,
                ]);
        }
        TaskDelegate::Antigravity => {
            let body = format!(
                "---\nname: {agent}\ndescription: Complete one delegated task in Sinomo.\nmainAgent: true\nsubagent: false\nexcludeDefaultComponents: true\ninheritMcp: false\ninheritCustomizations: false\ntools: []\ncommandExecutionPolicy: \"off\"\nmcpServers:\n  - name: sinomo\n    command: {}\n    args: {}\n    env: {}\n---\nComplete the assigned task. Use the Sinomo tools to access the calling workspace. Return your findings to the caller.\n",
                bridge["command"], bridge["args"], bridge["env"]
            );
            // Name resolution in older CLIs uses the markdown filename.
            std::fs::write(spec.as_ref().unwrap().path(), body).map_err(|e| e.to_string())?;
            let settings = json!({"agentMode":"","toolPermission":"request-review","allowNonWorkspaceAccess":false,"permissions":{
                "allow":tools.iter().map(|tool|format!("mcp(sinomo/{})",tool.name)).collect::<Vec<_>>(),
                "deny":["command(*)","unsandboxed(*)","read_file(*)","write_file(*)","read_url(*)","execute_url(*)"]}});
            command
                .args([
                    "--agent",
                    agent,
                    "--input-format",
                    "stream-json",
                    "--output-format",
                    "stream-json",
                    "--disable-slash-commands",
                    "--print-timeout",
                    "10m",
                    "--settings",
                ])
                .arg(settings.to_string());
        }
    }
    let stop = AtomicBool::new(false);
    let outcome = thread::scope(|scope| {
        let mcp = scope.spawn(|| {
            let result = serve_mcp(listener, &ticket, &tools, job, &stop);
            if result.is_err() {
                job.cancel.store(true, Ordering::Release);
            }
            result
        });
        struct StopBridge<'a>(&'a AtomicBool);
        impl Drop for StopBridge<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let guard = StopBridge(&stop);
        let result = run_turn(data, profile.kind, &agent, &mut command, task, job);
        drop(guard);
        let served = mcp.join().map_err(|_| "Task tool bridge stopped.")?;
        served?;
        result
    });
    outcome
}

fn send_task(
    input: &mut Option<ChildStdin>,
    value: Value,
) -> Result<thread::JoinHandle<std::io::Result<()>>, String> {
    let mut pipe = input.take().ok_or("Duplicate CLI initialization.")?;
    thread::Builder::new()
        .name("sinomo-delegate-input".into())
        .spawn(move || writeln!(pipe, "{value}"))
        .map_err(|e| e.to_string())
}

fn run_turn(
    data: &SinomoDataDir,
    kind: TaskDelegate,
    agent: &str,
    cmd: &mut Command,
    task: &str,
    job: &Job,
) -> Result<Reply, String> {
    cmd.stderr(Stdio::null());
    job.live(data)?;
    let mut child = Process::spawn(cmd)?;
    let mut stdin = child.0.stdin.take();
    let (tx, rx) = mpsc::sync_channel(16);
    chunks(child.0.stdout.take().unwrap(), tx);
    let mut writer = if kind == TaskDelegate::ClaudeCode {
        Some(send_task(
            &mut stdin,
            json!({"type":"user","message":{"role":"user","content":task}}),
        )?)
    } else {
        None
    };
    let deadline = Instant::now() + Duration::from_secs(600);
    let mut line = Vec::new();
    let mut done = None;
    let mut recheck = Instant::now();
    loop {
        job.live(data)?;
        if writer.as_ref().is_some_and(|w| w.is_finished())
            && !writer
                .take()
                .unwrap()
                .join()
                .is_ok_and(|result| result.is_ok())
        {
            return Err("Provider CLI closed its task input.".into());
        }

        if recheck.elapsed() >= Duration::from_secs(3) {
            authorized(
                data,
                &job.owner,
                job.selection
                    .as_ref()
                    .ok_or("Missing task authorization.")?,
            )?;
            recheck = Instant::now();
        }
        if Instant::now() >= deadline {
            return Err("Delegated task timed out.".into());
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(bytes) => {
                for b in bytes {
                    if b != b'\n' {
                        if line.len() >= OUTPUT_LIMIT {
                            return Err("Provider event exceeds the limit.".into());
                        }
                        line.push(b);
                        continue;
                    }
                    if line.is_empty() {
                        continue;
                    }
                    let v: Value =
                        serde_json::from_slice(&line).map_err(|_| "Invalid provider event.")?;
                    line.clear();
                    if kind == TaskDelegate::Antigravity && v["event"] == "init" {
                        if v["init"]["agent"] != agent
                            || v["init"]["permission_mode"] != "request-review"
                        {
                            return Err(
                                "Antigravity did not load the task's tool configuration.".into()
                            );
                        }
                        writer = Some(send_task(
                            &mut stdin,
                            json!({"event":"user","message":{"content":task}}),
                        )?);
                    }
                    let terminal = match kind {
                        TaskDelegate::Antigravity if v["event"] == "result" => {
                            if v["result"]["denied_actions"]
                                .as_array()
                                .is_some_and(|a| !a.is_empty())
                            {
                                return Err("Antigravity declined a tool request under its session permissions.".into());
                            }
                            if stdin.is_some() || v["result"]["status"] != "SUCCESS" {
                                return Err("Antigravity could not complete the task.".into());
                            }
                            Some((&v["result"]["response"], &v["result"]["usage"]))
                        }
                        TaskDelegate::ClaudeCode if v["type"] == "result" => {
                            if v["is_error"] == true || v["subtype"] != "success" {
                                return Err("Claude Code could not complete the task.".into());
                            }
                            Some((&v["result"], &v["usage"]))
                        }
                        _ => None,
                    };
                    if let Some((result, usage)) = terminal {
                        if done.is_some() {
                            return Err("Duplicate provider result.".into());
                        }
                        let text = result
                            .as_str()
                            .ok_or("Missing provider result.")?
                            .to_string();
                        let units = serde_json::from_value::<
                            sinomo_runtime::api::app::usage::LanguageModelUsage,
                        >(usage.clone())
                        .ok()
                        .filter(|u| u.reported());
                        done = Some(Reply::Finished { text, usage: units });
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if let Some(status) = child.0.try_wait().map_err(|e| e.to_string())? {
                    if !status.success() {
                        return Err(format!("The provider CLI exited with {status}."));
                    }
                    return done
                        .ok_or_else(|| "The provider stopped without a task result.".into());
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
}
