use super::*;
use serde_json::{Value, json};
use sinomo_agent::{
    AgentTool, AgentToolCall, AgentToolCapability, AgentToolDescriptor, AgentToolKind,
    AgentToolRequest, AgentToolResult, AgentToolSpec, AgentToolStatus,
};

pub(crate) struct DelegateTool(pub SinomoDataDir);
impl AgentTool for DelegateTool {
    fn descriptor(&self) -> AgentToolDescriptor {
        AgentToolDescriptor::new(AgentToolSpec::new(AgentToolKind::DelegateProviderTask,"delegate_provider_task","List linked external agents or delegate a self-contained task to a selected CLI account. The delegate runs its own loop on a linked device. Select any caller workspace tools it needs by name.",false))
        .with_capabilities([AgentToolCapability::Delegate,AgentToolCapability::CallModel])
        .with_input_schema(json!({"type":"object","properties":{"action":{"enum":["list","run"]},"account_id":{"type":"string"},"task":{"type":"string"},"tools":{"type":"array","items":{"type":"string"}}},"required":["action"],"additionalProperties":false}))
    }
    fn execute(&self, r: AgentToolRequest<'_>) -> AgentToolResult {
        match self.run(r) {
            Ok(v) => AgentToolResult::succeeded("Provider delegation completed", v),
            Err(e) => AgentToolResult::failed(e.clone(), json!({"error":e})),
        }
    }
}
impl DelegateTool {
    fn run(&self, r: AgentToolRequest<'_>) -> Result<Value, String> {
        let config = sinomo_lm::vault::provider_configuration(&self.0)
            .map_err(|e| e.to_string())?
            .0;
        let rows = config
            .accounts
            .iter()
            .filter(|a| a.enabled)
            .filter_map(|a| {
                Some((
                    TaskDelegate::for_provider(&a.provider)?,
                    a,
                    a.node_account.as_ref()?,
                ))
            })
            .collect::<Vec<_>>();
        let args = &r.call.input;
        if args["action"] == "list" {
            return Ok(
                json!({"accounts":rows.iter().map(|(kind,a,s)|json!({"provider":kind.id(),"account":a.account,"account_id":s.id,"nodes":s.nodes.keys().collect::<Vec<_>>()})).collect::<Vec<_>>(),"tools":r.progress_sink.delegated_tools().map(|a|a.tools.iter().map(|t|&t.spec.name).collect::<Vec<_>>())}),
            );
        }
        if args["action"] != "run" {
            return Err("Choose list or run.".into());
        }
        let id = args["account_id"]
            .as_str()
            .ok_or("Select a shared account ID.")?;
        let (kind, account, shared) = rows
            .into_iter()
            .find(|(_, _, s)| s.id.as_str() == id)
            .ok_or("Shared delegate account is unavailable.")?;
        let task = args["task"]
            .as_str()
            .filter(|t| !t.trim().is_empty() && t.len() <= 128 * 1024)
            .ok_or("A bounded task is required.")?;
        let access = r.progress_sink.delegated_tools();
        let mut tools = Vec::new();
        if let Some(names) = args.get("tools") {
            for name in names
                .as_array()
                .ok_or("Expected a list of workspace tool names.")?
            {
                let d = access
                    .and_then(|a| a.tools.iter().find(|d| name == &d.spec.name))
                    .ok_or("Requested tool is unavailable to the parent turn.")?;
                if !tools.iter().any(|t: &Tool| t.name == d.spec.name) {
                    tools.push(Tool {
                        name: d.spec.name.clone(),
                        description: d.spec.description.clone(),
                        schema: d.input_schema.clone(),
                    });
                }
            }
        }
        let (cluster, local, _) = node_accounts::local_member(&self.0)?;
        let job_id = Id::derived(
            "sinomo.delegated-task.v1",
            format!("{cluster}/{local}/{}/{}", r.session.session_id, r.call_id),
        );
        let mut nodes = shared.nodes.iter().collect::<Vec<_>>();
        nodes.sort_by_key(|(n, _)| *n != &local);
        let call = |node: &Id, action| {
            sinomo_client::delegation::request(&self.0, Some(node.clone()), action)
        };
        let mut errors = Vec::new();
        let mut chosen = None;
        for (node, location) in nodes {
            let sel = Selection {
                provider: kind,
                account: account.account.clone(),
                account_id: shared.id.clone(),
                binding: location.binding.clone(),
            };
            match call(node, Action::Probe(sel.clone())) {
                Ok(Reply::Ready) => {
                    chosen = Some((node, sel));
                    break;
                }
                Ok(_) => errors.push(format!("{node}: unexpected admission reply")),
                Err(e) => errors.push(format!("{node}: {e}")),
            }
        }
        let (node, selection) = chosen.ok_or_else(|| {
            format!(
                "No authorized execution node for this account. {}",
                errors.join(", ")
            )
        })?;
        // Reserve the destination before crossing the effect boundary. An ambiguous
        // start or interrupted callback cannot be replayed on a second member.
        let receipt = self
            .0
            .providers_dir()
            .join("delegation-submissions")
            .join(job_id.as_str());
        use sinomo_runtime::core::storage::durable_file::{
            DurableAtomicFileOptions, write_file_create_new_atomic,
        };
        write_file_create_new_atomic(
            &receipt,
            node.as_str().as_bytes(),
            DurableAtomicFileOptions::new("delegate", "submit"),
        )
        .map_err(|e| {
            format!("Cannot submit task {job_id} again or record its selected host: {e}")
        })?;
        let mut action = Action::Start {
            id: job_id.clone(),
            selection,
            task: task.into(),
            tools: tools.clone(),
        };
        let mut last = 0;
        loop {
            if r.cancellation_token.is_cancelled() {
                let _ = call(node, Action::Cancel { id: job_id.clone() });
                return Err(format!("Cancellation requested for task {job_id}."));
            }
            let response = call(node, action)
                .map_err(|e| format!("Check task {job_id} on {node} before retrying: {e}"))?;
            action = Action::Poll { id: job_id.clone() };
            match response {
                Reply::Ready | Reply::Running => thread::sleep(Duration::from_millis(300)),
                Reply::Call {
                    sequence,
                    name,
                    arguments,
                } => {
                    if sequence != last + 1 || !tools.iter().any(|t| t.name == name) {
                        let _ = call(node, Action::Cancel { id: job_id.clone() });
                        return Err("Unexpected delegated tool call.".into());
                    }
                    let invoke = &access.ok_or("Missing parent tool capability.")?.invoke;
                    let outcome = invoke(
                        AgentToolCall {
                            call_id: None,
                            tool: name,
                            input: arguments,
                            r#async: false,
                            summary: "Delegated workspace operation".into(),
                        },
                        last as usize,
                    )?;
                    last = sequence;
                    let result = json!({"summary":outcome.summary,"output":outcome.output});
                    let overflow = result.to_string().len() > wire::MAX_BODY / 2;
                    action = Action::ToolResult {
                        id: job_id.clone(),
                        sequence,
                        result: if overflow {
                            json!({"error":"Tool result exceeded the transport limit."})
                        } else {
                            result
                        },
                        error: overflow || outcome.status != AgentToolStatus::Succeeded,
                    };
                }
                Reply::Finished { text, usage } => {
                    return Ok(
                        json!({"task_id":job_id,"node":node,"provider":kind.id(),"account_id":shared.id,"text":text,"usage":usage}),
                    );
                }
                Reply::Failed(e) => return Err(e),
                _ => return Err("Invalid task status.".into()),
            }
        }
    }
}
pub(crate) fn run_cli(
    data: SinomoDataDir,
    kind: TaskDelegate,
    name: &str,
    task: String,
    tools: Vec<String>,
) -> Result<Value, String> {
    let account = node_accounts::account(&data, kind.id(), name)?;
    let id = account
        .node_account
        .ok_or("Link this CLI account before running a delegated task.")?
        .id;
    let (_, node, _) = node_accounts::local_member(&data)?;
    let session = crate::InteractionSession::new(
        Id::generate(),
        node,
        crate::InteractionSurface::new("cli.delegate", crate::InteractionSurfaceKind::CommandLine),
    );
    let call = AgentToolCall {
        call_id: None,
        tool: "delegate_provider_task".into(),
        input: json!({"action":"run","account_id":id,"task":task,"tools":tools}),
        r#async: false,
        summary: "CLI delegation".into(),
    };
    if !tools.is_empty() {
        let definition =
            crate::resolve_agent_definition_for_cli("main-agent").map_err(|e| e.to_string())?;
        let workspace = std::env::current_dir().map_err(|e| e.to_string())?;
        let registry = crate::agent_tool_registry_for_workspace(
            &data,
            &workspace,
            &definition,
            Some(&session.session_id),
            None,
            true,
        )
        .map_err(|e| e.to_string())?;
        let surface = sinomo_agent::AgentToolSurface::for_definition(&definition);
        let plan = sinomo_agent::AgentToolPlanner::plan(
            registry.descriptors_for(Some(&session)),
            &Default::default(),
            [],
            [],
            false,
            definition.tool_surface.visible_toolsets.clone(),
            registry.generation(),
        );
        let context = sinomo_agent::AgentRunContext::default();
        let outcome = sinomo_agent::AgentToolOrchestrator::new(&surface, None, &context)
            .execute(&registry, &session, &plan, 0, 0, &call);
        return if outcome.status == AgentToolStatus::Succeeded {
            Ok(outcome.output)
        } else {
            Err(outcome.summary)
        };
    }
    DelegateTool(data).run(AgentToolRequest {
        call_id: &Id::generate(),
        session: &session,
        step_index: 0,
        call_index: 0,
        call: &call,
        cancellation_token: sinomo_agent::AgentCancellationToken::new(),
        progress_sink: Default::default(),
    })
}
