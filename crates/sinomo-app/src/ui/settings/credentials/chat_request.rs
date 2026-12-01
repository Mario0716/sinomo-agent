//! Resolve model-proposed scopes on the operator's private surface.
use super::*;
use library::{DurationChoice, Scope};
use sinomo_runtime::api::{
    app::chat::ChatHistoryChannel,
    vault::{LibraryKind, records::GrantLifetime},
};

impl SettingsState {
    pub(crate) fn open_chat_grant_review(&mut self, request: ChatGrantRequest) {
        self.pending_operations
            .remove(&SettingsOperationScope::Vault);
        self.open(SettingsSection::Credentials);
        let f = &mut self.credentials;
        f.close();
        f.chat_request = Some(request);
        f.feedback = "Open your private library to choose a credential for this request.".into();
    }
}

pub(super) fn request_subject(
    request: &ChatGrantRequest,
    lib: &Library,
    channel: ChatHistoryChannel,
) -> Result<Subject, String> {
    if !request.scope.valid() || channel.id != request.conversation.as_str() {
        return Err("The requested scope or conversation is unavailable.".into());
    }
    if !lib
        .nodes
        .iter()
        .any(|n| n.node == request.node && n.member_key == request.member_key)
    {
        return Err("The requesting node’s membership changed.".into());
    }
    Subject::from_channel(channel)
        .into_iter()
        .find(|s| {
            s.session.as_ref() == Some(&request.session)
                && s.principal == format!("agent/{}", request.participant)
        })
        .ok_or("The requesting participant is no longer active in this conversation.".into())
}

pub(super) fn matches_item(request: &ChatGrantRequest, item: &ItemSummary) -> bool {
    item.owned_here
        && request.scope.valid()
        && match &item.kind {
            LibraryKind::Login { endpoint } => {
                request.scope.operation == "record.invoice.lookup"
                    && endpoint == &request.scope.destination
            }
            LibraryKind::Fields { names } => {
                request.scope.operation == "record.field.submit"
                    && request
                        .scope
                        .field
                        .as_ref()
                        .is_none_or(|field| names.contains(field))
                    && !names.is_empty()
            }
            _ => false,
        }
}

impl CredentialForm {
    pub(super) fn review_chat_choice(&mut self) -> Result<(), String> {
        let req = self.chat_request.as_ref().ok_or("Choose a chat request.")?;
        let lib = self.library.as_ref().ok_or("Open the local library.")?;
        let subject = self
            .chat_subject
            .as_ref()
            .ok_or("Verify the requesting agent.")?;
        let item = self
            .item()
            .filter(|i| matches_item(req, i))
            .ok_or("Choose a matching credential.")?;
        let draft = Draft {
            node: Some(req.node.clone()),
            subject: Some(subject.clone()),
            agents: vec![subject.clone()],
            conversation: Some(req.conversation.to_string()),
            duration: self.chat_duration,
            scope: Some(Scope {
                op: req.scope.operation.clone(),
                dest: if req.scope.operation == "record.field.submit" {
                    req.scope
                        .field
                        .as_ref()
                        .or(self.chat_field.as_ref())
                        .ok_or("Choose the private field to submit.")?
                        .clone()
                } else {
                    req.scope.destination.clone()
                },
            }),
            endpoint: req.scope.destination.clone(),
            ..Default::default()
        };
        let mut review = draft.review(lib, item)?;
        if self.chat_duration == DurationChoice::Once {
            review.grant.lifetime = GrantLifetime::Once(req.call.clone());
        }
        // Reopening the same request must not renew an already spent one-use grant.
        if item.grants.contains(&review.grant) {
            return Err("This grant has already been approved.".into());
        }
        self.review = Some(review);
        Ok(())
    }
}
