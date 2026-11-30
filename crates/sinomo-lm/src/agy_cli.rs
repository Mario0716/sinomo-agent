use crate::{
    AGY_PROVIDER_ID, LanguageModelError, LanguageModelHostAccess, LanguageModelInvocation,
    LanguageModelProvider, LanguageModelProviderInfo, LanguageModelRequest,
    LanguageModelRequestItem, LanguageModelResponse, LanguageModelResponseFormat,
    LanguageModelStreamEvent, LanguageModelUsage, PROVIDER_DEFAULT_MODEL, SinomoDataDir,
    authorize_configured_provider_host_access, current_request_cancelled, render_plain_prompt,
    selected_model,
};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{RecvTimeoutError, sync_channel};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(50);
const TURN_TIMEOUT: Duration = Duration::from_secs(300);

pub(super) struct AgyProvider {
    #[cfg(test)]
    shell_fixture: Option<std::path::PathBuf>,
    model: String,
}

impl AgyProvider {
    pub(super) fn new(model: &str) -> Self {
        Self {
            #[cfg(test)]
            shell_fixture: None,
            model: model.into(),
        }
    }

    fn command(&self) -> Command {
        #[cfg(test)]
        if let Some(script) = &self.shell_fixture {
            let mut command = Command::new("sh");
            command.arg(script);
            return command;
        }
        Command::new("agy")
    }

    pub(super) fn discover(data_dir: &SinomoDataDir) -> Result<Vec<String>, LanguageModelError> {
        let provider = Self::new(PROVIDER_DEFAULT_MODEL);
        authorize_configured_provider_host_access(data_dir, &provider, PROVIDER_DEFAULT_MODEL)?;
        provider.available_models()
    }
}

fn failure(model: &str, detail: impl ToString) -> LanguageModelError {
    LanguageModelError::ProviderInvocationFailed {
        provider: AGY_PROVIDER_ID.into(),
        model: model.into(),
        detail: detail.to_string(),
    }
}

struct RunningChild(Child);

impl Drop for RunningChild {
    fn drop(&mut self) {
        if self.0.try_wait().is_ok_and(|status| status.is_some()) {
            return;
        }
        #[cfg(unix)]
        {
            // The child leads a private process group. Terminate its workers on cancellation.
            unsafe { libc::kill(-(self.0.id() as i32), libc::SIGKILL) };
        }
        #[cfg(windows)]
        if let Some(root) = std::env::var_os("SystemRoot") {
            // agy may have a language-server child holding the output pipes open.
            let _ = Command::new(std::path::PathBuf::from(root).join("System32/taskkill.exe"))
                .args(["/PID", &self.0.id().to_string(), "/T", "/F"])
                .output();
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// Keep polling the caller's cancellation token even while agy is silent.
// Drain stdout independently and capture stderr separately from protocol records.
fn run(
    model: &str,
    command: &mut Command,
    timeout: Duration,
    mut line: impl FnMut(&str, &mut Option<ChildStdin>) -> Result<(), LanguageModelError>,
) -> Result<(), LanguageModelError> {
    let io_error = |e| failure(model, e);
    let workspace = tempfile::tempdir().map_err(io_error)?;
    let mut stderr = tempfile::tempfile().map_err(io_error)?;
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(command, 0);
    let mut child = RunningChild(
        command
            .current_dir(workspace.path())
            .stdout(Stdio::piped())
            .stderr(stderr.try_clone().map_err(io_error)?)
            .spawn()
            .map_err(|e| LanguageModelError::ProviderSpawnFailed {
                provider: AGY_PROVIDER_ID.into(),
                program: "agy".into(),
                detail: e.to_string(),
            })?,
    );
    let mut stdin = child.0.stdin.take();
    let stdout = child.0.stdout.take().expect("piped agy stdout");
    let (tx, rx) = sync_channel(16);
    std::thread::spawn(move || {
        for result in BufReader::new(stdout).lines() {
            if tx.send(result).is_err() {
                break;
            }
        }
    });
    let start = Instant::now();
    loop {
        if current_request_cancelled() {
            return Err(failure(model, "agy request cancelled"));
        }
        if start.elapsed() >= timeout {
            return Err(failure(model, "agy request timed out"));
        }
        match rx.recv_timeout(POLL) {
            Ok(result) => line(&result.map_err(io_error)?, &mut stdin)?,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                if let Some(status) = child.0.try_wait().map_err(io_error)? {
                    if status.success() {
                        return Ok(());
                    }
                    let len = stderr.metadata().map_err(io_error)?.len();
                    stderr
                        .seek(SeekFrom::Start(len.saturating_sub(2048)))
                        .map_err(io_error)?;
                    let mut detail = Vec::new();
                    stderr.read_to_end(&mut detail).map_err(io_error)?;
                    return Err(failure(
                        model,
                        format!("agy {status}: {}", String::from_utf8_lossy(&detail).trim()),
                    ));
                }
                std::thread::sleep(POLL);
            }
        }
    }
}

fn prompt(request: &LanguageModelRequest, model: &str) -> Result<String, LanguageModelError> {
    // Item-based callers supply the ordered transcript, including completed Sinomo tools.
    if request.items.is_empty() {
        return Ok(render_plain_prompt(request));
    }
    let mut messages: Vec<_> = request
        .messages
        .iter()
        .filter(|m| m.role == crate::LanguageModelRole::System)
        .cloned()
        .collect();
    let mut history = Vec::new();
    for item in &request.items {
        match item {
            LanguageModelRequestItem::Image { .. } => {
                return Err(failure(model, "agy supports text input only"));
            }
            LanguageModelRequestItem::ProviderContinuation { .. } => {}
            item => history.push(item),
        }
    }
    if history.is_empty() {
        return Ok(render_plain_prompt(request));
    }
    messages.push(crate::LanguageModelMessage {
        role: crate::LanguageModelRole::User,
        content: serde_json::to_string(&history).map_err(|e| failure(model, e))?,
    });
    Ok(render_plain_prompt(&LanguageModelRequest {
        messages,
        ..request.clone()
    }))
}

impl LanguageModelProvider for AgyProvider {
    fn info(&self) -> LanguageModelProviderInfo {
        LanguageModelProviderInfo {
            provider: AGY_PROVIDER_ID.into(),
            default_model: self.model.clone(),
            invocation: LanguageModelInvocation::Process,
            host_access: LanguageModelHostAccess::Unrestricted,
            capabilities: Default::default(),
            supports_json_object: true,
            supports_tool_permissions: false,
        }
    }

    fn available_models(&self) -> Result<Vec<String>, LanguageModelError> {
        let mut models = Vec::new();
        run(
            &self.model,
            self.command().arg("models").stdin(Stdio::null()),
            Duration::from_secs(30),
            |line, _| {
                if let Some((slug, _)) = line.split_once('\t')
                    && !slug.is_empty()
                    && slug
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                {
                    models.push(slug.to_string());
                }
                Ok(())
            },
        )?;
        models.sort();
        models.dedup();
        if models.is_empty() {
            return Err(failure(&self.model, "agy returned no model IDs"));
        }
        Ok(models)
    }

    fn complete(
        &self,
        request: &LanguageModelRequest,
    ) -> Result<LanguageModelResponse, LanguageModelError> {
        self.complete_streaming_events(request, &mut |_| {})
    }

    fn complete_streaming_events(
        &self,
        request: &LanguageModelRequest,
        on_event: &mut dyn FnMut(LanguageModelStreamEvent),
    ) -> Result<LanguageModelResponse, LanguageModelError> {
        let model = selected_model(&self.model, request);
        let json_object = request.response_format == LanguageModelResponseFormat::JsonObject;
        let mut prompt = prompt(request, &model)?;
        if json_object {
            // agy's schema mode starts another turn and an open object schema can discard
            // arbitrary fields. Sinomo's contract is one object with caller-defined fields.
            prompt.push_str(
                "\nReturn exactly one JSON object without Markdown or surrounding prose.",
            );
        }
        let input = json!({"event":"user","message":{"content":prompt}}).to_string() + "\n";
        let mut command = self.command();
        command.stdin(Stdio::piped()).args([
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--disable-slash-commands",
            "--settings",
            r#"{"toolPermission":"strict","allowNonWorkspaceAccess":false}"#,
            "--print-timeout",
            "5m",
        ]);
        if model != PROVIDER_DEFAULT_MODEL {
            command.args(["--model", &model]);
        }
        let mut input = Some(input);
        let mut writer = None;
        let mut streamed = String::new();
        let mut response = None;
        run(&model, &mut command, TURN_TIMEOUT, |line, stdin| {
            let v: Value = serde_json::from_str(line).map_err(|e| failure(&model, e))?;
            if response.is_some() {
                return Err(failure(
                    &model,
                    "agy emitted data after its terminal result",
                ));
            }
            match v["event"].as_str() {
                Some("init") => {
                    if v["init"]["permission_mode"] != "strict" {
                        return Err(failure(
                            &model,
                            "agy did not enable strict tool permissions",
                        ));
                    }
                    let payload = input
                        .take()
                        .ok_or_else(|| failure(&model, "duplicate agy init"))?;
                    let mut pipe = stdin
                        .take()
                        .ok_or_else(|| failure(&model, "missing agy stdin"))?;
                    writer = Some(std::thread::spawn(move || {
                        pipe.write_all(payload.as_bytes())
                    }));
                    on_event(LanguageModelStreamEvent::Started {
                        provider: AGY_PROVIDER_ID.into(),
                        model: model.clone(),
                    });
                }
                Some("step_update") => {
                    if input.is_some() {
                        return Err(failure(&model, "agy emitted a step before initialization"));
                    }
                    let step = &v["step_update"];
                    if step["step_type"] == "tool" {
                        return Err(failure(
                            &model,
                            "agy requested a native tool during a Sinomo turn",
                        ));
                    }
                    if !json_object
                        && step["step_type"] == "agent_response"
                        && let Some(delta) = step["text_delta"].as_str()
                    {
                        streamed.push_str(delta);
                        on_event(LanguageModelStreamEvent::TextDelta {
                            delta: delta.into(),
                        });
                    }
                }
                Some("result") => {
                    let result = &v["result"];
                    if result["status"] != "SUCCESS" {
                        return Err(failure(
                            &model,
                            result["error"]
                                .as_str()
                                .unwrap_or("agy did not complete the turn"),
                        ));
                    }
                    let content = result["response"]
                        .as_str()
                        .ok_or_else(|| failure(&model, "missing agy response"))?
                        .to_string();
                    if json_object
                        && !serde_json::from_str::<Value>(&content)
                            .is_ok_and(|value| value.is_object())
                    {
                        return Err(failure(&model, "agy returned an invalid JSON object"));
                    }
                    let counts = &result["usage"];
                    let usage = LanguageModelUsage {
                        input_tokens: counts["input_tokens"].as_u64(),
                        output_tokens: counts["output_tokens"].as_u64(),
                        reasoning_tokens: counts["thinking_tokens"].as_u64(),
                        cache_read_input_tokens: counts["cache_read_tokens"].as_u64(),
                        ..Default::default()
                    };
                    response = Some(LanguageModelResponse {
                        provider: AGY_PROVIDER_ID.into(),
                        model: model.clone(),
                        content,
                        items: Vec::new(),
                        tool_calls: Vec::new(),
                        usage: usage.reported().then_some(usage),
                    });
                }
                _ => {}
            }
            Ok(())
        })?;
        if let Some(writer) = writer {
            writer
                .join()
                .map_err(|_| failure(&model, "agy stdin writer stopped"))?
                .map_err(|error| failure(&model, error))?;
        }
        let response = response
            .filter(|_| input.is_none())
            .ok_or_else(|| failure(&model, "agy exited without completing the request"))?;
        if let Some(delta) = response.content.strip_prefix(&streamed)
            && !delta.is_empty()
        {
            on_event(LanguageModelStreamEvent::TextDelta {
                delta: delta.into(),
            });
        }
        if let Some(usage) = &response.usage {
            on_event(LanguageModelStreamEvent::Usage {
                usage: usage.clone(),
            });
        }
        on_event(LanguageModelStreamEvent::Finished {
            finish_reason: None,
        });
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LanguageModelMessage, LanguageModelRole};

    fn request() -> LanguageModelRequest {
        LanguageModelRequest {
            provider: AGY_PROVIDER_ID.into(),
            model: PROVIDER_DEFAULT_MODEL.into(),
            messages: vec![LanguageModelMessage {
                role: LanguageModelRole::User,
                content: "Reply with OK.".into(),
            }],
            items: vec![],
            tools: vec![],
            tool_choice: None,
            parallel_tool_calls: None,
            temperature: None,
            max_output_tokens: None,
            response_format: LanguageModelResponseFormat::Text,
            metadata: Value::Null,
        }
    }

    #[test]
    fn discovery_requires_node_permission() {
        let root = tempfile::tempdir().unwrap();
        let error = AgyProvider::discover(&SinomoDataDir::new(root.path())).unwrap_err();
        assert!(error.to_string().contains("remote-management"), "{error}");
    }

    #[cfg(unix)]
    fn fixture(script: &str) -> (tempfile::TempDir, AgyProvider) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("agy");
        std::fs::write(&path, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
        (
            root,
            AgyProvider {
                shell_fixture: Some(path),
                model: "fixture-model".into(),
            },
        )
    }

    #[cfg(unix)]
    #[test]
    fn streams_verified_turn_and_usage() {
        let (_root, provider) = fixture(
            r#"
case "$*" in *"--model fixture-model"*) ;; *) exit 1 ;; esac
echo '{"event":"init","init":{"permission_mode":"strict"}}'
read -r prompt
case "$prompt" in *"Reply with OK."*) ;; *) exit 1 ;; esac
echo '{"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"O"}}'
echo '{"event":"result","result":{"status":"SUCCESS","response":"OK","usage":{"output_tokens":2}}}'
"#,
        );
        let mut text = String::new();
        let response = provider
            .complete_streaming_events(&request(), &mut |e| {
                if let LanguageModelStreamEvent::TextDelta { delta } = e {
                    text.push_str(&delta)
                }
            })
            .unwrap();
        assert_eq!(text, "OK");
        assert_eq!(response.content, text);
        assert_eq!(response.usage.unwrap().output_tokens, Some(2));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_permission_fallback_and_incomplete_turn() {
        for (mode, expected) in [
            ("always-proceed", "strict"),
            ("strict", "without completing"),
        ] {
            let (_root, provider) = fixture(&format!(
                r#"echo '{{"event":"init","init":{{"permission_mode":"{mode}"}}}}'
cat >/dev/null"#
            ));
            assert!(
                provider
                    .complete(&request())
                    .unwrap_err()
                    .to_string()
                    .contains(expected)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn parses_model_catalog_and_rejects_native_tool_steps() {
        let (_root, provider) = fixture(
            r#"
if [ "$1" = models ]; then
    printf 'gemini-test-low\tGemini Test (Low)\n'
    exit 0
fi
echo '{"event":"init","init":{"permission_mode":"strict"}}'
read -r prompt
echo '{"event":"step_update","step_update":{"step_type":"tool"}}'
"#,
        );
        assert_eq!(provider.available_models().unwrap(), ["gemini-test-low"]);
        assert!(
            provider
                .complete(&request())
                .unwrap_err()
                .to_string()
                .contains("native tool")
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancels_silent_process() {
        let (_root, provider) = fixture("exec sleep 30");
        let start = Instant::now();
        let cancellation = crate::LanguageModelCancellation::new(move || {
            start.elapsed() > Duration::from_millis(150)
        });
        let error = provider
            .complete_streaming_events_with_cancellation(&request(), &cancellation, &mut |_| {})
            .unwrap_err();
        assert!(error.to_string().contains("cancel"));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    #[ignore = "requires installed, authenticated agy and consumes a model turn"]
    fn live_configured_turn() {
        let root = tempfile::tempdir().unwrap();
        let data = SinomoDataDir::new(root.path());
        crate::LocalNodePermissionStore::new(data.root())
            .mutate(|p| Ok(p.set_permission(crate::LocalNodePermission::RemoteManagement, true)))
            .unwrap();
        let models = crate::provider_available_model_ids_for_account_in_data_dir(
            &data,
            AGY_PROVIDER_ID,
            None,
        )
        .unwrap();
        let model = models
            .iter()
            .find(|m| m.contains("flash") && m.ends_with("-low"))
            .unwrap_or(&models[0]);
        let mut request = request();
        request.messages[0].content = "Return a JSON object with the field ok set to true.".into();
        request.response_format = LanguageModelResponseFormat::JsonObject;
        let response =
            crate::complete_configured_model_request(&data, AGY_PROVIDER_ID, model, None, &request)
                .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&response.content).unwrap()["ok"],
            true
        );
        assert!(response.usage.unwrap().input_tokens.unwrap() > 0);
    }
}
