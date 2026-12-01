use super::{AgentTool, AgentToolDescriptor, AgentToolRegistry, AgentToolRequest, AgentToolResult};
use crate::{AgentToolKind, AgentToolSpec, InteractionSession};
use serde_json::json;
use sinomo_runtime::{
    api::vault::records::{
        AgentActions, RecordBinding, RecordOperation, ChatGrantRequest, RequestedAccess,
        REQUEST_ACCESS_TOOL,
    },
    local::SinomoDataDir,
};

pub fn register_credential_tool(tools: &AgentToolRegistry, data: &SinomoDataDir) {
    tools.register(ProtectedRecordTool(data.clone()));
    tools.register(RequestAccessTool(data.clone()));
}
struct RequestAccessTool(SinomoDataDir);

impl AgentTool for RequestAccessTool {
    fn descriptor(&self) -> AgentToolDescriptor {
        let spec = AgentToolSpec::new(
            AgentToolKind::Credential,
            REQUEST_ACCESS_TOOL,
            "Request access to the Sinomo credential vault for an invoice lookup or a private field submission when no approved binding matches. Give the exact HTTPS endpoint. The user chooses a credential privately. Wait for approval, then call use_saved_credential. Never ask for passwords or field values.",
            false,
        );
        AgentToolDescriptor::new(spec)
            .with_input_schema(json!({
                "type": "object",
                "properties": {
                    "operation": {"type": "string", "enum": ["record.invoice.lookup", "record.field.submit"]},
                    "destination": {"type": "string", "description": "Exact HTTPS endpoint without user information, query or fragment.", "maxLength": 2048},
                    "field": {"type": "string", "description": "Optional field name for field submission. Omit it to let the user choose privately.", "maxLength": 80}
                },
                "required": ["operation", "destination"],
                "additionalProperties": false
            }))
            .with_invocation_modes([crate::AgentToolInvocationMode::TurnBased])
    }

    fn descriptor_for_session(
        &self,
        session: Option<&InteractionSession>,
    ) -> Option<AgentToolDescriptor> {
        let session = session?;
        (session.conversation_id.is_some()
            && session.participant_id.is_some()
            && sinomo_lm::vault::record_host_available(&self.0))
        .then(|| self.descriptor())
    }
    fn execute(&self, r: AgentToolRequest<'_>) -> AgentToolResult {
        if r.cancellation_token.is_cancelled() {
            return AgentToolResult::cancelled("Request cancelled.", json!({}));
        }
        let Some(scope) = serde_json::from_value::<RequestedAccess>(r.call.input.clone())
            .ok()
            .filter(RequestedAccess::valid)
        else {
            return AgentToolResult::failed(
                "Expected a supported action and exact HTTPS endpoint. Only field submission takes a field name.",
                json!({}),
            );
        };
        let (Some(conversation), Some(participant)) =
            (&r.session.conversation_id, &r.session.participant_id)
        else {
            return AgentToolResult::failed(
                "Open a conversation to request credential access.",
                json!({}),
            );
        };
        if !sinomo_lm::vault::record_host_available(&self.0) {
            return AgentToolResult::failed("Credential service unavailable.", json!({}));
        }
        let Ok(state) = sinomo_runtime::cluster::read_cluster_state_without_kv(
            &sinomo_runtime::network::ClusterPaths::new(&self.0),
        ) else {
            return AgentToolResult::failed("Requesting node is unavailable.", json!({}));
        };
        let Some(member) = state.members.iter().find(|m| {
            m.node_id == state.local_node_id
                && m.cluster_id == state.cluster_id
                && m.state.is_authorized()
        }) else {
            return AgentToolResult::failed("Requesting node is no longer a member.", json!({}));
        };
        let request = ChatGrantRequest {
            call: r.call_id.clone(),
            conversation: conversation.clone(),
            participant: participant.clone(),
            session: r.session.session_id.clone(),
            node: member.node_id.clone(),
            member_key: member.node_public_key.clone(),
            scope,
        };
        AgentToolResult::succeeded(
            "Waiting for private credential review.",
            json!({"status":"awaiting_user_review"}),
        )
        .with_evidence(super::AgentToolEvidence {
            metadata: json!({"credential_request":request}),
            ..Default::default()
        })
    }
}

impl super::AgentToolEvidence {
    /// Only the successful request tool's host evidence can create a private review link.
    pub fn credential_request(
        &self,
        tool: &str,
        id: &sinomo_runtime::core::Id,
    ) -> Option<ChatGrantRequest> {
        // Progressive disclosure preserves the actual target's evidence and the host
        // records which executor it dispatched in tool_disclosure.
        let bridged = tool == "tool_call"
            && self.metadata.get("tool_disclosure").is_some_and(|receipt| {
                receipt["operation"] == "call" && receipt["target_tool"] == REQUEST_ACCESS_TOOL
            });
        if tool != REQUEST_ACCESS_TOOL && !bridged {
            return None;
        }
        let request: ChatGrantRequest =
            serde_json::from_value(self.metadata.get("credential_request")?.clone()).ok()?;
        (&request.call == id && request.scope.valid()).then_some(request)
    }
}

struct ProtectedRecordTool(SinomoDataDir);
fn actor(session: &InteractionSession) -> AgentActions {
    AgentActions {
        session: session.session_id.clone(),
        participant: session.participant_id.clone(),
    }
}
impl AgentTool for ProtectedRecordTool {
    fn descriptor(&self) -> AgentToolDescriptor {
        AgentToolDescriptor::new(AgentToolSpec::new(
            AgentToolKind::Credential,
            "use_saved_credential",
            "Use an approved Sinomo vault credential for an invoice lookup or a private field submission. If the outcome is unknown, give the receipt to the user for private review and wait for their decision before submitting again.",
            false,
        ))
    }
    fn descriptor_for_session(
        &self,
        session: Option<&InteractionSession>,
    ) -> Option<AgentToolDescriptor> {
        let allowed = sinomo_lm::vault::approved_record_actions(&self.0, actor(session?));
        if allowed.is_empty() {
            return None;
        }
        let mut bindings = Vec::new();
        let mut descriptions = Vec::new();
        let mut invoice = false;
        let mut submit = false;
        for binding in allowed {
            invoice |= binding.operation == RecordOperation::Invoice;
            submit |= binding.operation == RecordOperation::Submit;
            bindings.push(binding.encode().ok()?);
            descriptions.push(format!(
                "{}. {} at {}",
                bindings.len(),
                binding.operation.name(),
                binding.destination
            ));
        }
        let mut properties = json!({"binding":{"type":"string","enum":bindings,"description":format!("Approved actions in enum order:\n{}",descriptions.join("\n"))}});
        let mut required = vec!["binding"];
        if invoice {
            properties["invoice"] = json!({"type":"string","maxLength":80,"description":"Invoice identifier for an invoice lookup only."});
            if !submit {
                required.push("invoice");
            }
        }
        Some(self.descriptor().with_input_schema(json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})))
    }
    fn execute(&self, r: AgentToolRequest<'_>) -> AgentToolResult {
        if r.cancellation_token.is_cancelled() {
            return AgentToolResult::cancelled("Credential operation cancelled.", json!({}));
        }
        let Some(binding) = r
            .call
            .input
            .get("binding")
            .and_then(|v| v.as_str())
            .and_then(RecordBinding::parse)
        else {
            return AgentToolResult::failed("Invalid credential binding.", json!({}));
        };
        let invoice = r
            .call
            .input
            .get("invoice")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        match sinomo_lm::vault::use_record_with_receipt(
            &self.0,
            actor(r.session),
            binding,
            invoice,
            r.call_id.clone(),
        ) {
            Ok(receipt) if receipt.get("outcome").and_then(|v| v.as_str()) == Some("unknown") => {
                AgentToolResult::blocked(
                    "Outcome unknown. Ask the user to check this receipt in Credentials before submitting again.",
                    json!({"receipt": r.call_id, "outcome": "unknown"}),
                )
            }
            Ok(receipt) if receipt.get("accepted").and_then(|v| v.as_bool()) == Some(false) => {
                AgentToolResult::failed("The recipient declined the submission.", receipt)
            }
            Ok(receipt) => AgentToolResult::succeeded("Credential operation completed.", receipt),
            Err(e) => AgentToolResult::failed(e, json!({"receipt":r.call_id})),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AgentToolCall, InteractionSurface, InteractionSurfaceKind, AgentToolStatus};
    use sinomo_runtime::{
        core::Id,
        api::vault::{ItemRef, VaultAction},
    };
    use std::sync::Arc;
    #[test]
    fn registry_shows_only_this_sessions_bindings_and_executes_with_host_identity() {
        let root = sinomo_testdir::TestDir::new("delegated-agent-registry");
        let data = SinomoDataDir::new(root.path());
        let session = InteractionSession::new(
            Id::generate(),
            Id::generate(),
            InteractionSurface::new("test", InteractionSurfaceKind::CommandLine),
        );
        let other = InteractionSession::new(
            Id::generate(),
            session.node_id.clone(),
            session.surface.clone(),
        );
        let binding = RecordBinding {
            reference: ItemRef {
                item: Id::generate(),
                owner_key: [9; 32],
            },
            destination: "https://billing.example.test/invoice".into(),
            operation: RecordOperation::Invoice,
        };
        let auth = session.session_id.clone();
        let visible = auth.clone();
        let permitted = binding.clone();
        let _host = sinomo_lm::vault::ModelVaultHost::bind_with_catalog(
            &data,
            Arc::new(move |r| {
                if r.agent.as_ref() != Some(&auth) {
                    return Err("Credential denied".into());
                }
                let VaultAction::Record {
                    invoice,
                    invocation,
                    ..
                } = r.action
                else {
                    panic!("unexpected operation")
                };
                match invoice.as_deref() {
                    Some("INV2") => Ok(json!({"status":"paid","receipt":invocation})),
                    Some("INV3") => Ok(json!({"outcome":"unknown","receipt":invocation})),
                    Some("INV4") => Ok(json!({"status":"paid","receipt":Id::generate()})),
                    _ => panic!("unexpected invoice"),
                }
            }),
            Some(Arc::new(move |r| {
                Ok(if r.session == visible {
                    vec![permitted.clone()]
                } else {
                    Vec::new()
                })
            })),
        )
        .unwrap();
        let registry = AgentToolRegistry::new();
        register_credential_tool(&registry, &data);
        assert!(registry.descriptors().is_empty());
        assert!(registry.descriptors_for(Some(&other)).is_empty());
        let available = registry.descriptors_for(Some(&session));
        assert_eq!(available.len(), 1);
        let call = AgentToolCall {
            tool: "use_saved_credential".into(),
            input: json!({"binding":binding.encode().unwrap(),"invoice":"INV2"}),
            summary: "lookup".into(),
            r#async: false,
            call_id: None,
        };
        let response = registry.execute(&session, 0, 0, &call);
        assert_eq!(response.status, AgentToolStatus::Succeeded);
        assert_eq!(
            response.output,
            json!({"status":"paid","receipt":response.call_id})
        );
        for invoice in ["INV3", "INV4"] {
            let mut attempt = call.clone();
            attempt.input["invoice"] = json!(invoice);
            let result = registry.execute(&session, 0, 0, &attempt);
            assert_eq!(result.status, AgentToolStatus::Blocked);
            assert_eq!(
                result.output,
                json!({"outcome":"unknown","receipt":result.call_id})
            );
        }
        assert_eq!(
            registry.execute(&other, 0, 0, &call).status,
            AgentToolStatus::Failed
        );
    }
}

#[cfg(test)]
mod request_tests {
    use super::*;
    use crate::{
        AgentToolCall, AgentToolPlanner, AgentToolStatus, InteractionSurface,
        InteractionSurfaceKind,
    };
    use sinomo_runtime::{
        core::{Id, ClusterBootstrapState, ClusterMemberRecord},
        network::ClusterPaths,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn chat_agent_can_request_a_scoped_review_before_receiving_any_credential() {
        let tmp = sinomo_testdir::TestDir::new("agent-private-review");
        let data = SinomoDataDir::new(tmp.path());
        let cluster = Id::generate();
        let node = Id::generate();
        let now = time::OffsetDateTime::UNIX_EPOCH;
        let member = ClusterMemberRecord::local_voter(
            cluster.clone(),
            node.clone(),
            "requester",
            "public-fixture-key",
            now,
        );
        sinomo_runtime::cluster::write_cluster_state(
            &ClusterPaths::new(&data),
            &ClusterBootstrapState {
                cluster_id: cluster,
                cluster_name: "test".into(),
                local_node_id: node.clone(),
                local_node_display_name: "requester".into(),
                term: 1,
                kv_revision: 1,
                members: vec![member],
                initialized_at: now,
                updated_at: now,
            },
        )
        .unwrap();
        let mut session = InteractionSession::new(
            Id::generate(),
            node.clone(),
            InteractionSurface::new("chat", InteractionSurfaceKind::App),
        );
        session.conversation_id = Some(Id::generate());
        session.participant_id = Some(Id::generate());
        let effects = Arc::new(AtomicUsize::new(0));
        let count = effects.clone();
        let _host = sinomo_lm::vault::ModelVaultHost::bind_with_catalog(
            &data,
            Arc::new(move |_| {
                count.fetch_add(1, Ordering::Relaxed);
                Ok(json!({}))
            }),
            Some(Arc::new(|_| Ok(vec![]))),
        )
        .unwrap();
        let registry = AgentToolRegistry::new();
        register_credential_tool(&registry, &data);
        let plan = AgentToolPlanner::plan(
            registry.descriptors_for(Some(&session)),
            &Default::default(),
            [],
            [],
            true,
            ["core"],
            registry.generation(),
        );
        assert!(
            plan.descriptors_matching(Some("vault"), false)
                .iter()
                .any(|entry| entry.descriptor.spec.name == REQUEST_ACCESS_TOOL)
        );
        let visible = plan.model_visible_descriptors();
        assert!(visible.iter().any(|d| d.spec.name == REQUEST_ACCESS_TOOL));
        assert!(
            !visible
                .iter()
                .any(|d| d.spec.name == "use_saved_credential")
        );
        let mut call = AgentToolCall {
            tool: REQUEST_ACCESS_TOOL.into(),
            summary: "request".into(),
            input: json!({"operation":"record.field.submit","destination":"https://billing.example.test/contact","field":"billing_id"}),
            r#async: false,
            call_id: None,
        };
        let result = registry.execute(&session, 0, 0, &call);
        assert_eq!(result.status, AgentToolStatus::Succeeded);
        assert_eq!(result.output, json!({"status":"awaiting_user_review"}));
        let req = result
            .evidence
            .credential_request(REQUEST_ACCESS_TOOL, &result.call_id)
            .unwrap();
        let mut bridged = result.evidence.clone();
        assert!(
            bridged
                .credential_request("tool_call", &result.call_id)
                .is_none()
        );
        bridged.metadata["tool_disclosure"] =
            json!({"operation":"call","target_tool":REQUEST_ACCESS_TOOL});
        assert_eq!(
            bridged.credential_request("tool_call", &result.call_id),
            Some(req.clone())
        );
        bridged.metadata["tool_disclosure"]["target_tool"] = json!("another_tool");
        assert!(
            bridged
                .credential_request("tool_call", &result.call_id)
                .is_none()
        );
        assert_eq!(req.call, result.call_id);
        assert_eq!(req.node, node);
        assert_eq!(req.member_key, "public-fixture-key");
        assert_eq!(req.session, session.session_id);
        assert_eq!(Some(req.participant), session.participant_id);
        assert_eq!(Some(req.conversation), session.conversation_id);
        call.input["session"] = json!(Id::generate());
        assert_eq!(
            registry.execute(&session, 0, 1, &call).status,
            AgentToolStatus::Failed
        );
        call.input.as_object_mut().unwrap().remove("session");
        call.input["destination"] = json!("https://billing.example.test/?secret=fixture");
        assert_eq!(
            registry.execute(&session, 0, 2, &call).status,
            AgentToolStatus::Failed
        );
        assert_eq!(effects.load(Ordering::Relaxed), 0);
    }
}
