//! Private display data. Only the authenticated holder list supplies items.
use super::*;
use sinomo_runtime::api::{
    self,
    vault::{
        ApiKeyProvider, GrantNode, ItemSummary, LibraryKind, RenewalProtocol,
        records::{field_destination, GrantLifetime},
    },
};
use sinomo_runtime::core::Id;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Scope {
    pub op: String,
    pub dest: String,
}
pub(super) struct Account {
    pub title: String,
    pub scopes: Vec<Scope>,
}
pub(in crate::ui::settings) struct Library {
    pub items: Vec<ItemSummary>,
    pub nodes: Vec<GrantNode>,
    pub local: Id,
    pub unlocked: bool,
    pub(super) accounts: BTreeMap<String, Account>,
    pub provider_warning: bool,
}

impl Library {
    pub fn load(data: &SinomoDataDir, pass: SecretValue) -> Result<Self, String> {
        let reply = sinomo_client::vault::manage(data, pass, OperatorCommand::Library)?;
        let local = reply
            .node
            .ok_or("Vault did not identify the local holder.")?;
        let unlocked = reply
            .execution_unlocked
            .ok_or("Vault did not report local lock state.")?;
        let mut library = Self {
            items: reply.items,
            nodes: reply.grant_nodes,
            local,
            unlocked,
            accounts: BTreeMap::new(),
            provider_warning: false,
        };
        library
            .items
            .sort_by_cached_key(|i| (i.label.to_lowercase(), i.reference.encode()));
        if library.items.iter().any(|i| {
            matches!(
                i.kind,
                LibraryKind::Secret | LibraryKind::Subscription { .. }
            )
        }) {
            match sinomo_lm::vault::provider_configuration(data) {
                Ok((config, _)) => library.bind_accounts(config),
                Err(_) => library.provider_warning = true,
            }
        }
        Ok(library)
    }
    pub(super) fn bind_accounts(&mut self, config: sinomo_runtime::api::lm::ModelConfig) {
        for account in config.accounts {
            let Some(key) = account.credential_ref else {
                continue;
            };
            let matching_type = self
                .items
                .iter()
                .find(|i| i.reference.encode() == key)
                .is_some_and(|i| match &i.kind {
                    LibraryKind::Secret => ApiKeyProvider::from_id(&account.provider).is_some(),
                    LibraryKind::Subscription { provider } => &account.provider == provider,
                    _ => false,
                });
            if !matching_type {
                continue;
            }
            let model = sinomo_runtime::api::lm::effective_model_name(
                &account.provider,
                account
                    .default_model
                    .as_deref()
                    .unwrap_or(sinomo_lm::PROVIDER_DEFAULT_MODEL),
            );
            let scopes = if let Some(p) = ApiKeyProvider::from_id(&account.provider) {
                let base = account
                    .api_base_url
                    .unwrap_or_else(|| sinomo_lm::vault::api_key_provider_base(p));
                sinomo_lm::vault::api_key_grant_scopes(p, &base, &model)
                    .into_iter()
                    .map(|(op, dest)| Scope { op, dest })
                    .collect::<Vec<_>>()
            } else if let Some(p) = RenewalProtocol::from_provider(&account.provider) {
                let Some(base) = account
                    .api_base_url
                    .or_else(|| sinomo_lm::vault::oauth_base(p).ok())
                else {
                    continue;
                };
                sinomo_lm::vault::oauth_grants(p, &base, &model)
                    .into_iter()
                    .map(|(op, dest)| Scope { op, dest })
                    .collect()
            } else {
                continue;
            };
            let row = self.accounts.entry(key).or_insert_with(|| Account {
                title: String::new(),
                scopes: vec![],
            });
            if !row.title.is_empty() {
                row.title.push_str(", ");
            }
            row.title.push_str(&format!(
                "{} · {}",
                provider_display_name(&account.provider),
                account.account
            ));
            row.scopes.extend(scopes);
            row.scopes.sort();
            row.scopes.dedup();
        }
    }
    pub fn item(&self, r: &ItemRef) -> Option<&ItemSummary> {
        self.items.iter().find(|i| i.reference == *r)
    }
    pub fn kind(&self, i: &ItemSummary) -> &'static str {
        match &i.kind {
            LibraryKind::Secret if !self.accounts.contains_key(&i.reference.encode()) => "Secret",
            LibraryKind::Secret | LibraryKind::Subscription { .. } => "Provider account",
            LibraryKind::Login { .. } => "Login",
            LibraryKind::Fields { .. } => "Private fields",
            LibraryKind::Note => "Private note",
            LibraryKind::Module => "Module credential",
        }
    }
    pub fn node_name(&self, node: &Id) -> String {
        let Some(n) = self.nodes.iter().find(|n| &n.node == node) else {
            return node.to_string();
        };
        if n.name.trim().is_empty()
            || self
                .nodes
                .iter()
                .any(|other| other.node != n.node && other.name == n.name)
        {
            display_id(&n.name, node)
        } else {
            n.name.clone()
        }
    }
    pub fn matches(&self, item: &ItemSummary, query: &str) -> bool {
        item.label.to_lowercase().contains(query)
            || self.kind(item).to_lowercase().contains(query)
            || self
                .accounts
                .get(&item.reference.encode())
                .is_some_and(|account| account.title.to_lowercase().contains(query))
            || item
                .module_workload
                .as_deref()
                .is_some_and(|owner| owner.to_lowercase().contains(query))
    }
    pub(super) fn scopes(&self, item: &ItemSummary) -> Vec<Scope> {
        match &item.kind {
            LibraryKind::Note | LibraryKind::Module => vec![],
            LibraryKind::Login { endpoint } => vec![Scope {
                op: "record.invoice.lookup".into(),
                dest: endpoint.clone(),
            }],
            LibraryKind::Fields { names } => names
                .iter()
                .map(|field| Scope {
                    op: "record.field.submit".into(),
                    dest: field.clone(),
                })
                .collect(),
            LibraryKind::Secret | LibraryKind::Subscription { .. } => {
                let mut scopes = self
                    .accounts
                    .get(&item.reference.encode())
                    .map(|a| a.scopes.clone())
                    .unwrap_or_default();
                // Unlinked retained accounts may still have approved provider bindings.
                if scopes.is_empty() {
                    scopes.extend(
                        item.grants
                            .iter()
                            .filter(|g| {
                                let provider = g.operation.split('.').nth(1).unwrap_or_default();
                                let same_adapter = match &item.kind {
                                    LibraryKind::Secret => {
                                        ApiKeyProvider::from_id(provider).is_some()
                                    }
                                    LibraryKind::Subscription { provider: bound } => {
                                        bound == provider
                                    }
                                    _ => false,
                                };
                                same_adapter
                                    && supported_provider_scope(&g.operation, &g.destination)
                            })
                            .map(|g| Scope {
                                op: g.operation.clone(),
                                dest: g.destination.clone(),
                            }),
                    );
                }
                scopes.retain(|s| supported_provider_scope(&s.op, &s.dest));
                scopes.sort();
                scopes.dedup();
                scopes
            }
        }
    }
}
fn supported_provider_scope(operation: &str, destination: &str) -> bool {
    use api::vault::{HostedOperation, OAuthOperation};
    let mut parts = operation.split('.');
    let (Some("provider"), Some(provider), Some(action), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let voice = action == "voice" && matches!(provider, "openai" | "codex");
    let endpoint = url::Url::parse(destination);
    if !endpoint.is_ok_and(|url| {
        (url.scheme() == "https" || (voice && url.scheme() == "wss"))
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && (voice || url.query().is_none())
    }) {
        return false;
    }
    voice
        || ApiKeyProvider::from_id(provider).is_some_and(|p| {
            operation == p.chat_operation()
                || operation == p.models_operation()
                || (p == ApiKeyProvider::Openai
                    && [
                        HostedOperation::Image,
                        HostedOperation::ImageEdit,
                        HostedOperation::Search,
                    ]
                    .iter()
                    .any(|k| k.operation() == operation))
        })
        || RenewalProtocol::from_provider(provider).is_some_and(|p| {
            [
                OAuthOperation::Chat,
                OAuthOperation::Models,
                OAuthOperation::Usage,
                OAuthOperation::Image,
                OAuthOperation::ImageEdit,
                OAuthOperation::Search,
            ]
            .iter()
            .any(|&k| p.operation(k) == operation)
        })
}
pub fn display_id(name: &str, id: &Id) -> String {
    if name.trim().is_empty() {
        return id.to_string();
    }
    let raw = id.as_str();
    format!("{} · {}", name, &raw[raw.len().saturating_sub(6)..])
}
pub fn workload_name(id: &str) -> String {
    match id {
        "component/sinomo-model-credentials" => "Model service".into(),
        "component/sinomo-foreground-provider" => "Foreground provider client".into(),
        _ => match id.split_once('/') {
            Some((kind @ ("agent" | "agent-session"), raw)) => Id::new(raw)
                .map(|id| {
                    display_id(
                        if kind == "agent" {
                            "Agent"
                        } else {
                            "Agent session"
                        },
                        &id,
                    )
                })
                .unwrap_or_else(|_| id.into()),
            Some(("component", component)) => component.into(),
            _ => id.into(),
        },
    }
}
pub fn operation_name(op: &str) -> String {
    if op == "record.invoice.lookup" {
        return "Look up an invoice".into();
    }
    if op == "record.field.submit" {
        return "Submit a private field".into();
    }
    if let Some((provider, action)) = op.strip_prefix("provider.").and_then(|s| s.split_once('.')) {
        let label = match action {
            "chat" => "Chat",
            "models" => "List models",
            "usage" => "Read usage",
            "image" => "Generate an image",
            "image-edit" => "Edit an image",
            "search" => "Search",
            "voice" => "Use voice",
            _ => return op.into(),
        };
        return format!("{} · {label}", provider_display_name(provider));
    }
    op.to_owned()
}
pub fn duration_name(l: &GrantLifetime) -> &'static str {
    match l {
        GrantLifetime::Once(_) => "Once",
        GrantLifetime::Session => "This session",
        GrantLifetime::Ongoing => "Ongoing",
    }
}
#[derive(Clone, PartialEq, Eq)]
pub(in crate::ui::settings) struct Subject {
    pub label: String,
    pub principal: String,
    pub session: Option<Id>,
}
impl Subject {
    pub fn services() -> Vec<Self> {
        [
            ("Model service", api::vault::MODEL_HOST),
            ("Foreground provider client", api::vault::FOREGROUND_HOST),
        ]
        .into_iter()
        .map(|(label, host)| Self {
            label: label.into(),
            principal: format!("component/{host}"),
            session: None,
        })
        .collect()
    }
    pub fn from_channel(channel: api::app::chat::ChatHistoryChannel) -> Vec<Self> {
        channel
            .participants
            .into_iter()
            .filter(|p| p.enabled)
            .filter_map(|p| {
                let session = Id::new(p.agent_session_id).ok()?;
                let agent = Id::new(p.participant_id).ok()?;
                Some(Self {
                    label: format!(
                        "{} · {}",
                        channel.title,
                        display_id(&p.agent_name, &session)
                    ),
                    principal: format!("agent/{agent}"),
                    session: Some(session),
                })
            })
            .collect()
    }
    fn workload(&self, duration: &GrantLifetime) -> Result<String, String> {
        match (&self.session, duration) {
            (Some(session), GrantLifetime::Session | GrantLifetime::Once(_)) => {
                Ok(format!("agent-session/{session}"))
            }
            (None, GrantLifetime::Session) => {
                Err("Choose an agent session for session access.".into())
            }
            _ => Ok(self.principal.clone()),
        }
    }
}
#[derive(Default)]
pub(super) struct Draft {
    pub node: Option<Id>,
    pub subject: Option<Subject>,
    pub scope: Option<Scope>,
    pub endpoint: String,
    pub duration: DurationChoice,
    pub conversations: Vec<api::app::chat::ChatHistorySessionSummary>,
    pub conversation: Option<String>,
    pub agents: Vec<Subject>,
}
#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum DurationChoice {
    #[default]
    Once,
    Session,
    Ongoing,
}
#[derive(Clone)]
pub(super) struct Review {
    pub reference: ItemRef,
    pub revision: u64,
    pub grant: UseGrant,
    pub subject: String,
    pub actor: Option<(String, Subject)>,
    pub revoke: bool,
}
impl Draft {
    pub fn review(&self, library: &Library, item: &ItemSummary) -> Result<Review, String> {
        if !item.owned_here {
            return Err("Grant changes require the item owner.".into());
        }
        let scope = self
            .scope
            .as_ref()
            .filter(|s| library.scopes(item).contains(s))
            .ok_or("Choose an available action.")?;
        let node = library
            .nodes
            .iter()
            .find(|n| Some(&n.node) == self.node.as_ref())
            .ok_or("Choose a requesting node.")?;
        let subject = self.subject.as_ref().ok_or("Choose a workload.")?;
        if !Subject::services().contains(subject) && !self.agents.contains(subject) {
            return Err("The selected workload is unavailable.".into());
        }
        let lifetime = match self.duration {
            DurationChoice::Once => GrantLifetime::Once(Id::generate()),
            DurationChoice::Session => GrantLifetime::Session,
            DurationChoice::Ongoing => GrantLifetime::Ongoing,
        };
        let destination = if matches!(item.kind, LibraryKind::Fields { .. }) {
            let url = self.endpoint.trim();
            if url.len() > 2048
                || !url::Url::parse(url).is_ok_and(|v| {
                    v.scheme() == "https"
                        && v.host().is_some()
                        && v.username().is_empty()
                        && v.password().is_none()
                        && v.query().is_none()
                        && v.fragment().is_none()
                })
            {
                return Err(
                    "Enter an HTTPS recipient URL without user information, a query or a fragment."
                        .into(),
                );
            }
            field_destination(url, &scope.dest).ok_or("Invalid field destination.")?
        } else {
            scope.dest.clone()
        };
        let actor = if subject.session.is_some() {
            Some((
                self.conversation.clone().ok_or("Choose a conversation.")?,
                subject.clone(),
            ))
        } else {
            None
        };
        Ok(Review {
            actor,
            reference: item.reference.clone(),
            revision: item.revision,
            subject: subject.label.clone(),
            revoke: false,
            grant: UseGrant {
                workload: subject.workload(&lifetime)?,
                lifetime,
                source_node: node.node.clone(),
                source_member_key: node.member_key.clone(),
                operation: scope.op.clone(),
                destination,
            },
        })
    }
}
