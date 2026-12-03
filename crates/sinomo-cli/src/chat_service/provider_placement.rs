//! Select the host once, before attaching a new provider-constrained chat.
//! Probes check the runtime and its sandbox before assigning any work. An
//! ambiguous reservation must be reconciled using
//! the same nonce; no prompt has been sent during placement.
use super::*;
use sinomo_lm::node_accounts;
use sinomo_runtime::api::app::chat::{
    ProviderCandidateRequest, ProviderPlacement, ProviderSessionLocation, ProviderSessionRequest,
};

pub(super) fn checked_account(
    data: &sinomo_runtime::local::SinomoDataDir,
    placement: &ProviderPlacement,
) -> Result<sinomo_lm::ProviderAccountConfig, String> {
    let req = &placement.request;
    let account = node_accounts::account(data, &req.provider, &req.account)?;
    node_accounts::verify_placement(data, &account, placement, &req.model)?;
    Ok(account)
}

impl HostedChatService {
    pub(super) fn provider_candidate(
        &self,
        env: &HostEnvironment,
        caller: &NodeId,
        caller_key: &str,
        q: ProviderCandidateRequest,
    ) -> Result<bool, String> {
        let (cluster, node, key) = node_accounts::local_member(&env.data_dir)?;
        let placement = ProviderPlacement {
            request: q.request,
            origin: caller.clone(),
            origin_key: caller_key.into(),
            binding: q.binding,
            host_key: key,
        };
        let req = &placement.request;
        if req.model.is_empty() || req.account.len() > 256 || req.model.len() > 512 {
            return Err("Invalid provider placement.".into());
        }
        let account = checked_account(&env.data_dir, &placement)?;
        if let Some(agent) = &req.agent {
            let definition =
                crate::resolve_agent_definition_for_cli(agent).map_err(|e| e.to_string())?;
            crate::validate_agent_local_placement(&definition, &node).map_err(|e| e.to_string())?;
            if !definition.supports_interactive_chat() {
                return Err("Agent does not support hosted chat sessions.".into());
            }
        }
        node_accounts::check_model(&account, &req.model)?;
        if !self.host_readiness.is_ready() {
            return Err("The agent host is still starting.".into());
        }
        // Hosted sandbox construction uses this same process-owned SIFS mount.
        // A failed mount disqualifies this node before the owner is committed.
        let _mount =
            crate::ensure_simple_sandbox_sifs_mount(&env.data_dir).map_err(|e| e.to_string())?;
        if q.reserve {
            let session = req.session_id(&cluster, caller);
            env.cluster
                .ownership
                .reserve_provider(session.as_str(), &placement)?;
            // Install the event fan-out before a remote subscriber can follow
            // the new owner, even if its first command has not arrived yet.
            drop(self.observe_route(session.as_str())?);
        }
        Ok(true)
    }

    pub(super) fn authorize_send(
        &self,
        chat_id: &str,
        req: &ProviderSessionRequest,
        new_session: bool,
    ) -> Result<(), String> {
        let env = self.environment()?;
        let (cluster, origin, key) = node_accounts::local_member(&env.data_dir)?;
        let owner = env.cluster.ownership.placement(chat_id)?;
        if let Some((_, p)) = owner {
            if p.origin != origin
                || p.origin_key != key
                || p.request.provider != req.provider
                || p.request.account_id != req.account_id
                || p.request.account != req.account
                || p.request.model != req.model
                || (req.agent.is_some() && p.request.agent != req.agent)
            {
                return Err(
                    "The selected provider or agent differs from this session’s placement.".into(),
                );
            }
        } else if new_session && req.session_id(&cluster, &origin).as_str() == chat_id {
            self.place_provider_session(req.clone())?;
        } else {
            return Err("Start a new chat to use a shared provider account.".into());
        }
        Ok(())
    }

    pub(super) fn place_provider_session(
        &self,
        req: ProviderSessionRequest,
    ) -> Result<ProviderSessionLocation, String> {
        let env = self.environment()?;
        let (cluster, origin, key) = node_accounts::local_member(&env.data_dir)?;
        let session = req.session_id(&cluster, &origin);
        if req.provider == sinomo_lm::AGY_PROVIDER_ID {
            return Err("Antigravity logins are for delegated Antigravity tasks. Choose an inference provider for a Sinomo agent.".into());
        }
        let account = node_accounts::account(&env.data_dir, &req.provider, &req.account)?;
        let shared = account
            .node_account
            .as_ref()
            .filter(|s| s.id == req.account_id)
            .ok_or("Shared account changed or has no registered execution nodes.")?;
        let previous = env.cluster.ownership.placement(session.as_str())?;
        if let Some((_, p)) = &previous
            && (p.request != req || p.origin != origin || p.origin_key != key)
        {
            return Err("This session nonce is already bound to another request.".into());
        }
        let mut candidates = shared.nodes.iter().collect::<Vec<_>>();
        candidates.sort_by_key(|(id, _)| *id != &origin);
        let mut errors = Vec::new();
        for (target, login) in candidates {
            if previous.as_ref().is_some_and(|(n, p)| {
                n != target || p.binding != login.binding || p.host_key != login.member_key
            }) {
                continue;
            }
            let check = |reserve| {
                let query = ProviderCandidateRequest {
                    request: req.clone(),
                    binding: login.binding.clone(),
                    reserve,
                };
                if target == &origin {
                    self.provider_candidate(&env, &origin, &key, query)
                } else {
                    env.cluster.peers.provider_candidate(target, query)
                }
            };
            match check(false) {
                Ok(true) => (),
                Ok(false) => continue,
                Err(e) => {
                    errors.push(format!("{target}: {e}"));
                    continue;
                }
            }
            // Once a modifying request has been attempted, preserve its identity.
            if !check(true).map_err(|e| {
                format!("Could not confirm reservation for {session} on {target}: {e}")
            })? {
                return Err("Provider eligibility changed during reservation.".into());
            }
            return Ok(ProviderSessionLocation {
                session,
                node: target.clone(),
            });
        }
        Err(format!(
            "No eligible node for {}/{} ({}). {}",
            req.provider,
            req.account,
            req.model,
            errors.join("; ")
        ))
    }
}

pub(super) fn validate_command(
    p: &ProviderPlacement,
    command: &wire::ChatSessionCommand,
) -> Result<(), String> {
    use wire::ChatSessionCommand::*;
    match command {
        SendWithProvider { .. } => {
            Err("Provider selection must be handled by the initiating daemon.".into())
        }
        SetModel {
            provider,
            model,
            account,
        } if provider != &p.request.provider
            || model != &p.request.model
            || account != &p.request.account =>
        {
            Err("Start a new session to change this placement’s provider, account or model.".into())
        }
        SetAgent { key, .. } if p.request.agent.as_ref() != Some(key) => {
            Err("Start a new session to change the placed agent.".into())
        }
        SetWorkspace {
            workspace_root: Some(_),
            ..
        }
        | UpdateWorkspaces {
            change: wire::ChatWorkspaceChange::AddFolder { .. },
            ..
        } => Err("A host-local folder cannot be transferred to a placed session.".into()),
        SetToolRuntime { .. } | SetToolRuntimeNode { .. } => {
            Err("The destination owns the placed session’s sandbox.".into())
        }
        Send { attachments, .. }
            if attachments
                .iter()
                .any(|a| matches!(a.source, wire::ChatAttachmentSource::LocalPath(_))) =>
        {
            Err("Use a SIFS attachment when sending to a placed session.".into())
        }
        _ => Ok(()),
    }
}
