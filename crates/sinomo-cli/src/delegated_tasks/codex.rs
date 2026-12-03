//! Run one ephemeral Codex turn. Dynamic tools use the originating session's grant.
use super::*;
use native_cli::codex::Server;
use serde_json::json;
use sinomo_runtime::api::app::usage::LanguageModelUsage;
use std::path::Path;

pub(super) fn task(
    data: &SinomoDataDir,
    profile: &native_cli::Profile,
    workspace: &Path,
    task: &str,
    tools: &[Tool],
    job: &Job,
) -> Result<Reply, String> {
    let mut command = profile.command(workspace)?;
    let mut server = Server::start(&mut command)?;
    let mut last_check = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(600);
    let mut check = || {
        job.live(data)?;
        if Instant::now() >= deadline {
            return Err("Delegated task timed out.".into());
        }
        if last_check.elapsed() >= Duration::from_secs(3) {
            authorized(
                data,
                &job.owner,
                job.selection.as_ref().ok_or("Missing task grant.")?,
            )?;
            last_check = Instant::now();
        }
        Ok(())
    };
    let startup = Instant::now() + Duration::from_secs(30);
    server.initialize(startup, &mut check)?;
    let identity = server.account_identity(startup, &mut check)?;
    node_accounts::verify_delegate_identity(
        data,
        job.selection.as_ref().ok_or("Missing task grant.")?,
        || identity,
    )?;
    let functions = tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "inputSchema": tool.schema,
            })
        })
        .collect::<Vec<_>>();
    let dynamic_tools = if functions.is_empty() {
        vec![]
    } else {
        vec![
            json!({"type":"namespace", "name":"sinomo", "description":"Tools approved by the calling Sinomo session.", "tools":functions}),
        ]
    };
    let started = server.request("thread/start", json!({
        "environments": [],
        "ephemeral": true,
        "approvalPolicy": "never",
        "sandbox": "read-only",
        "dynamicTools": dynamic_tools,
        "developerInstructions": "Complete the assigned task. Use the supplied Sinomo tools for all workspace operations."
    }), startup, &mut check)?;
    let thread = started["thread"]["id"]
        .as_str()
        .ok_or("Missing Codex thread.")?;
    let inventory = server.request(
        "mcpServerStatus/list",
        json!({"threadId":thread,"limit":1}),
        startup,
        &mut check,
    )?;
    if inventory["data"] != json!([]) || !inventory["nextCursor"].is_null() {
        return Err("Codex loaded additional MCP servers in the delegated profile.".into());
    }
    // Older app servers can ignore unknown fields. Require the returned environment
    // selection before sending the prompt, since a read-only host can still read files.
    if started["modelProvider"] != "openai"
        || started["thread"]["environments"] != json!([])
        || started["approvalPolicy"] != "never"
        || started["sandbox"]["type"] != "readOnly"
    {
        return Err("Codex did not confirm the delegated task permissions. Update the Codex CLI on this node.".into());
    }
    let turn = server.request(
        "turn/start",
        json!({"threadId":thread,"environments":[],
            "input":[{"type":"text","text":task,"text_elements":[]}]
        }),
        startup,
        &mut check,
    )?;
    let turn = turn["turn"]["id"].as_str().ok_or("Missing Codex turn.")?;
    let mut answer = None;
    let mut usage = None;
    let mut sequence = 0;
    loop {
        let message = server.next(deadline, &mut check)?;
        let p = &message["params"];
        if let Some(id) = message.get("id") {
            if message["method"] != "item/tool/call"
                || p["threadId"] != thread
                || p["turnId"] != turn
            {
                return Err("Codex requested an unapproved operation.".into());
            }
            let name = p["tool"].as_str().unwrap_or("");
            let (result, error) =
                if p["namespace"] == "sinomo" && tools.iter().any(|t| t.name == name) {
                    job.call_tool(&mut sequence, name, p["arguments"].clone(), &mut check)?
                } else {
                    (json!("Tool is outside this task's grant."), true)
                };
            server.send(json!({"id":id,"result":{"success":!error,"contentItems":[{"type":"inputText","text":result.to_string()}]}}))?;
        } else if p["threadId"] == thread {
            match message["method"].as_str() {
                Some("item/completed")
                    if p["turnId"] == turn
                        && p["item"]["type"] == "agentMessage"
                        && (p["item"]["phase"].is_null()
                            || p["item"]["phase"] == "final_answer") =>
                {
                    answer = p["item"]["text"].as_str().map(str::to_owned);
                }
                Some("thread/tokenUsage/updated") if p["turnId"] == turn => {
                    let u = &p["tokenUsage"]["total"];
                    let units = LanguageModelUsage {
                        input_tokens: u["inputTokens"].as_u64(),
                        output_tokens: u["outputTokens"].as_u64(),
                        cache_read_input_tokens: u["cachedInputTokens"].as_u64(),
                        cache_write_input_tokens: u["cacheWriteInputTokens"].as_u64(),
                        reasoning_tokens: u["reasoningOutputTokens"].as_u64(),
                        ..Default::default()
                    };
                    usage = units.reported().then_some(units);
                }
                Some("turn/completed") if p["turn"]["id"] == turn => {
                    if p["turn"]["status"] != "completed" {
                        return Err("Codex did not complete the task.".into());
                    }
                    return Ok(Reply::Finished {
                        text: answer
                            .filter(|s| !s.trim().is_empty())
                            .ok_or("Codex completed without an answer.")?,
                        usage,
                    });
                }
                _ => {}
            }
        }
    }
}
