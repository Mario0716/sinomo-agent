use crate::{
    AGY_PROVIDER_ID, LanguageModelError, LanguageModelHostAccess, LanguageModelInvocation,
    LanguageModelProvider, LanguageModelProviderInfo, LanguageModelRequest,
    LanguageModelRequestItem, LanguageModelResponse, LanguageModelResponseFormat,
    LanguageModelStreamEvent, LanguageModelUsage, PROVIDER_DEFAULT_MODEL, SinomoDataDir,
    current_request_cancelled, render_plain_prompt, selected_model,
};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{RecvTimeoutError, sync_channel};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(50);
const TURN_TIMEOUT: Duration = Duration::from_secs(300);

pub(super) struct AgyProvider {
    model: String,
    pub(super) profile: std::path::PathBuf,
    account: String,
    #[cfg(test)]
    shell_fixture: Option<std::path::PathBuf>,
}

impl AgyProvider {
    pub(super) fn new(data: &SinomoDataDir, model: &str, name: Option<&str>) -> Self {
        let account = crate::normalize_provider_account_name(name);
        let digest = ring::digest::digest(&ring::digest::SHA256, account.as_bytes());
        let key: String = digest
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self {
            profile: data
                .provider_dir(AGY_PROVIDER_ID)
                .join("accounts")
                .join(key),
            model: model.into(),
            account,
            #[cfg(test)]
            shell_fixture: None,
        }
    }

    pub(super) fn command(&self, operation: &str) -> Result<Command, LanguageModelError> {
        #[cfg(test)]
        if let Some(script) = &self.shell_fixture {
            let mut command = Command::new("sh");
            command.arg(script);
            return Ok(command);
        }
        if !cfg!(target_os = "linux") {
            return Err(failure(
                &self.model,
                "the isolated Antigravity launcher requires a Linux execution node",
            ));
        }
        if operation != "login" && !self.profile.join("signed-in").is_file() {
            return Err(LanguageModelError::AuthenticationRequired {
                provider: AGY_PROVIDER_ID.into(),
                detail: format!(
                    "Sign in on the execution node with sinomo providers auth agy --account {:?}",
                    self.account
                ),
            });
        }
        let program = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .filter(|d| d.is_absolute())
            .map(|d| d.join("agy"))
            .find(|p| p.is_file())
            .ok_or_else(|| failure(&self.model, "agy is not installed on this execution node"))?;
        let mut command = Command::new("/usr/bin/python3");
        command
            .env_clear()
            .args(["-I", "-B", "-c", include_str!("agy/sandbox.py")])
            .arg(std::path::absolute(&self.profile).map_err(|e| failure(&self.model, e))?)
            .arg(program)
            .arg(operation);
        if let Some(term) = std::env::var_os("TERM") {
            command.env("TERM", term);
        }
        Ok(command)
    }
}

pub fn agy_account_signed_in(data: &SinomoDataDir, name: &str) -> bool {
    AgyProvider::new(data, PROVIDER_DEFAULT_MODEL, Some(name))
        .profile
        .join("signed-in")
        .is_file()
}

/// The user completes Google's interactive login in a private, per-account home.
pub fn authenticate_agy_account(
    data: &SinomoDataDir,
    name: &str,
) -> Result<(), LanguageModelError> {
    let provider = AgyProvider::new(data, PROVIDER_DEFAULT_MODEL, Some(name));
    let status = provider
        .command("login")?
        .args(["acp", "--login"])
        .status()
        .map_err(|e| failure(PROVIDER_DEFAULT_MODEL, e))?;
    if !status.success() {
        return Err(failure(
            PROVIDER_DEFAULT_MODEL,
            format!("isolated agy login exited with {status}"),
        ));
    }
    Ok(())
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
                        format!(
                            "isolated agy {status}: {}",
                            String::from_utf8_lossy(&detail).trim()
                        ),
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
            host_access: LanguageModelHostAccess::Bounded,
            capabilities: Default::default(),
            supports_json_object: true,
            supports_tool_permissions: false,
        }
    }

    fn available_models(&self) -> Result<Vec<String>, LanguageModelError> {
        let mut models = Vec::new();
        run(
            &self.model,
            self.command("models")?.arg("models").stdin(Stdio::null()),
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
        let mut command = self.command("turn")?;
        command.stdin(Stdio::piped()).args([
            "--agent",
            "sinomo-model",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--disable-slash-commands",
            "--settings",
            r#"{"toolPermission":"strict","allowNonWorkspaceAccess":false,"permissions":{"deny":["command(*)","unsandboxed(*)","read_file(*)","write_file(*)","read_url(*)","execute_url(*)","mcp(*)"]}}"#,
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
                    if v["init"]["permission_mode"] != "strict"
                        || v["init"]["agent"] != "sinomo-model"
                    {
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
                    if step["step_type"] == "tool" && step["tool_name"] != "manage_task" {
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
    fn missing_account_fails_before_launching_any_process() {
        let root = tempfile::tempdir().unwrap();
        let data = SinomoDataDir::new(root.path());
        let first = AgyProvider::new(&data, "model", Some("../work"));
        let second = AgyProvider::new(&data, "model", Some("work"));
        assert_ne!(first.profile, second.profile);
        assert!(first.profile.starts_with(data.provider_dir("agy")));
        assert!(first.available_models().is_err());
        assert_eq!(first.info().host_access, LanguageModelHostAccess::Bounded);
    }

    #[cfg(unix)]
    fn fixture(script: &str) -> (tempfile::TempDir, AgyProvider) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("agy");
        std::fs::write(&path, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
        (
            root,
            AgyProvider {
                profile: path.clone(),
                account: "test".into(),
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
echo '{"event":"init","init":{"agent":"sinomo-model","permission_mode":"strict"}}'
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
                r#"echo '{{"event":"init","init":{{"agent":"sinomo-model","permission_mode":"{mode}"}}}}'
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
echo '{"event":"init","init":{"agent":"sinomo-model","permission_mode":"strict"}}'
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
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires bubblewrap, socat, Python 3, glibc, cc and user namespaces"]
    fn configured_turn_reopens_the_selected_isolated_profile() {
        // A separate test process can change PATH without racing other tests.
        let child_root = std::env::var_os("SINOMO_AGY_TEST_CHILD");
        let Some(root) = child_root else {
            let root = tempfile::tempdir().unwrap();
            let source = root.path().join("fixture.c");
            std::fs::write(&source, r#"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
int main(int argc, char **argv) {
    const char *profile = "/home/agent/.authenticated-fixture";
    if (getenv("SINOMO_AGY_TEST_CHILD") || strcmp(getenv("HOME"), "/home/agent")) return 10;
    if (argc == 3 && !strcmp(argv[1], "acp") && !strcmp(argv[2], "--login")) {
        FILE *file = fopen(profile, "w");
        if (!file) return 11;
        return fclose(file);
    }
    if (access(profile, F_OK)) return 12;
    if (argc == 2 && !strcmp(argv[1], "models")) { puts("test-model\tFixture"); return 0; }
    puts("{\"event\":\"init\",\"init\":{\"agent\":\"sinomo-model\",\"permission_mode\":\"strict\"}}");
    fflush(stdout);
    char input[4096];
    if (!fgets(input, sizeof(input), stdin) || !strstr(input, "Reply with OK")) return 13;
    puts("{\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"response\":\"OK\"}}");
    return 0;
}
"#).unwrap();
            assert!(
                Command::new("cc")
                    .arg(&source)
                    .arg("-o")
                    .arg(root.path().join("agy"))
                    .status()
                    .unwrap()
                    .success()
            );
            let result = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "agy::tests::configured_turn_reopens_the_selected_isolated_profile",
                    "--nocapture",
                ])
                .env("SINOMO_AGY_TEST_CHILD", root.path())
                .env("PATH", root.path())
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        };
        let data = SinomoDataDir::new(std::path::PathBuf::from(root).join("sinomo"));
        authenticate_agy_account(&data, "work").unwrap();
        assert!(agy_account_signed_in(&data, "work"));
        assert!(!agy_account_signed_in(&data, "personal"));
        let account = crate::ProviderAccountConfig {
            node_account: None,
            provider: AGY_PROVIDER_ID.into(),
            account: "work".into(),
            default_model: None,
            credential_ref: None,
            api_key: None,
            api_base_url: None,
            enabled: true,
            options: Default::default(),
            model_options: vec![],
        };
        assert_eq!(
            crate::provider_available_model_ids_for_account_in_data_dir(
                &data,
                AGY_PROVIDER_ID,
                Some(&account)
            )
            .unwrap(),
            ["test-model"]
        );
        let response = crate::complete_configured_model_request_with_account(
            &data,
            AGY_PROVIDER_ID,
            "test-model",
            Some(&account),
            None,
            &request(),
        )
        .unwrap();
        assert_eq!(response.content, "OK");
    }
}
