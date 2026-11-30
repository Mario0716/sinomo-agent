use super::{AgentTool, AgentToolDescriptor, AgentToolRegistry, AgentToolRequest, AgentToolResult};
use crate::{AgentToolKind, AgentToolSpec, InteractionSession};
use serde_json::json;
use sinomo_runtime::{
    api::vault::records::{AgentActions, RecordBinding, RecordOperation},
    local::SinomoDataDir,
};

pub fn register_credential_tool(tools: &AgentToolRegistry, data: &SinomoDataDir) {
    tools.register(ProtectedRecordTool(data.clone()));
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
            "Perform an approved invoice lookup or private field submission.",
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
        let mut choices = Vec::new();
        for binding in allowed {
            let mut props = json!({"binding":{"type":"string","const":binding.encode().ok()?,"description":binding.destination}});
            let mut required = vec!["binding"];
            if binding.operation == RecordOperation::Invoice {
                props["invoice"] = json!({"type":"string","maxLength":80});
                required.push("invoice");
            }
            choices.push(json!({"type":"object","properties":props,"required":required,"additionalProperties":false}));
        }
        Some(
            self.descriptor()
                .with_input_schema(json!({"type":"object","oneOf":choices})),
        )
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
        match sinomo_lm::vault::use_record(&self.0, actor(r.session), binding, invoice) {
            Ok(receipt) => AgentToolResult::succeeded("Credential operation completed.", receipt),
            Err(e) => AgentToolResult::failed(e, json!({})),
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
                let VaultAction::Record { invoice, .. } = r.action else {
                    panic!("unexpected operation")
                };
                assert_eq!(invoice.as_deref(), Some("INV2"));
                Ok(json!({"status":"paid"}))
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
        assert_eq!(response.output, json!({"status":"paid"}));
        assert_eq!(
            registry.execute(&other, 0, 0, &call).status,
            AgentToolStatus::Failed
        );
    }
}
