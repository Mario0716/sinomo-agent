use super::*;
use sinomo_runtime::api::vault::{
    Item, ItemEdit, ItemRef, OperatorCommand, OperatorReply, Recipient, SecretValue, UseGrant,
};
use std::collections::{BTreeMap, BTreeSet};
use zeroize::Zeroizing;

#[derive(Default)]
pub(super) struct CredentialForm {
    passphrase: Zeroizing<String>,
    value: Zeroizing<String>,
    label: String,
    reference: String,
    recipient: String,
    workload: String,
    endpoint: String,
    operation: String,
    pub(super) feedback: String,
    pub(super) reset: u64,
}

#[derive(Copy, Clone)]
enum Action {
    Enroll,
    List,
    Status,
    Lock,
    Unlock,
    Create,
    Rotate,
    Delete,
    Approve,
    Remove,
    Grant,
    Revoke,
    Rename,
}

impl CredentialForm {
    fn action(&mut self, action: Action) -> Result<OperatorCommand, String> {
        let reference = || {
            ItemRef::parse(self.reference.trim())
                .ok_or_else(|| "Choose a valid vault reference.".to_string())
        };
        let target = || {
            serde_json::from_str::<(sinomo_runtime::core::Id, Recipient)>(self.recipient.trim())
                .map_err(|_| {
                    "Paste the public recipient details from the enrolled node.".to_string()
                })
        };
        Ok(match action {
            Action::Enroll => OperatorCommand::Enroll,
            Action::Lock => OperatorCommand::Lock,
            Action::Unlock => OperatorCommand::Unlock,
            Action::List => OperatorCommand::List,
            Action::Status => OperatorCommand::PlacementStatus {
                reference: reference()?,
            },
            Action::Create => {
                if self.label.trim().is_empty() || self.value.is_empty() {
                    return Err("Enter an item label and a private value.".into());
                }
                OperatorCommand::Create {
                    item: Item {
                        module_owner: None,
                        renewal: None,
                        label: self.label.clone(),
                        value: SecretValue::new(std::mem::take(&mut *self.value)),
                        grants: BTreeSet::new(),
                    },
                    recipients: BTreeMap::new(),
                }
            }
            Action::Delete => OperatorCommand::Delete {
                reference: reference()?,
            },
            Action::Grant | Action::Revoke => {
                let (source_node, recipient) = target()?;
                if self.workload.is_empty() || self.endpoint.is_empty() {
                    return Err("Enter a workload and its approved HTTPS endpoint.".into());
                }
                let grant = UseGrant {
                    source_node,
                    source_member_key: recipient.member_key,
                    workload: self.workload.clone(),
                    operation: if self.operation.is_empty() {
                        "provider.deepseek.chat".into()
                    } else {
                        self.operation.clone()
                    },
                    destination: self.endpoint.clone(),
                };
                if matches!(action, Action::Grant) {
                    OperatorCommand::Grant {
                        reference: reference()?,
                        grant,
                    }
                } else {
                    OperatorCommand::Edit {
                        reference: reference()?,
                        change: ItemEdit::Revoke(grant),
                    }
                }
            }
            _ => {
                let reference = reference()?;
                let change = match action {
                    Action::Approve => {
                        let (node, recipient) = target()?;
                        ItemEdit::Approve { node, recipient }
                    }
                    Action::Remove => ItemEdit::Remove { node: target()?.0 },
                    Action::Rename if !self.label.trim().is_empty() => {
                        ItemEdit::Rename(self.label.clone())
                    }
                    Action::Rotate if !self.value.is_empty() => {
                        ItemEdit::Rotate(SecretValue::new(std::mem::take(&mut *self.value)))
                    }
                    _ => return Err("Enter the new label or value.".into()),
                };
                OperatorCommand::Edit { reference, change }
            }
        })
    }
}

fn submit(shared: &Shared, action: Action) {
    let operation = {
        let mut settings = shared.settings_mut();
        let form = &mut settings.credentials;
        if form.passphrase.is_empty() {
            form.feedback = "Enter the local vault passphrase.".into();
            return;
        }
        let command = match form.action(action) {
            Ok(c) => c,
            Err(e) => {
                form.feedback = e;
                return;
            }
        };
        let passphrase = SecretValue::new(std::mem::take(&mut *form.passphrase));
        form.reset = form.reset.wrapping_add(1);
        form.feedback.clear();
        SettingsOperation::Vault {
            passphrase,
            command,
        }
    };
    queue_settings_operation(shared, SettingsOperationScope::Vault, operation);
}

pub(super) fn feedback(reply: OperatorReply) -> String {
    if !reply.replicas.is_empty() {
        return reply
            .replicas
            .into_iter()
            .map(|(node, state)| {
                format!(
                    "{}  {}",
                    node,
                    match state {
                        sinomo_runtime::api::vault::ReplicaState::Current(_) => "Current",
                        sinomo_runtime::api::vault::ReplicaState::Pending => "Pending sync",
                        sinomo_runtime::api::vault::ReplicaState::Locked => "Locked",
                        sinomo_runtime::api::vault::ReplicaState::Unavailable => "Unavailable",
                    }
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    if let Some(reference) = reply.reference {
        return format!("Vault reference  {}", reference.encode());
    }
    if !reply.items.is_empty() {
        return reply
            .items
            .into_iter()
            .map(|i| {
                let recipients = i
                    .holders
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                let grants = i
                    .grants
                    .iter()
                    .map(|g| {
                        format!(
                            "{} on {} can use {} at {}",
                            g.workload, g.source_node, g.operation, g.destination
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                format!(
                    "{}\n{}\nApproved nodes  {}\n{}",
                    i.label,
                    i.reference.encode(),
                    recipients,
                    grants
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");
    }
    if let (Some(node), Some(recipient)) = (reply.node, reply.recipient) {
        return serde_json::to_string(&(node, recipient)).unwrap_or_default();
    }
    "Done".into()
}

pub(super) fn section(shared: &Shared, reader: &ThemeReader) -> impl Widget + use<> {
    if !sinomo_client::vault::private_entry_available(&shared.settings().data_dir) {
        return widgets::Boxed::new(Label::new(
            "Open Credentials on a node without administrator-equivalent agent access.",
        ));
    }
    let resets = settings_projection(shared, "credential entry cleared", |s| s.credential_reset);
    let entry = |name: &str, label: &str, write: fn(&mut CredentialForm, String), secret: bool| {
        let s = shared.clone();
        let field = if secret {
            let s2 = s.clone();
            let theme = reader.clone();
            let name = name.to_owned();
            widgets::Boxed::new(RebuildOnChange::key_from(resets.clone(), move |_| {
                let s = s2.clone();
                WidgetPod::new(
                    PasswordInput::new(&name)
                        .theme_when(clone_reader(&theme))
                        .on_change(move |v| write(&mut s.settings_mut().credentials, v)),
                )
            }))
        } else {
            widgets::Boxed::new(
                TextInput::new(name)
                    .theme_when(clone_reader(reader))
                    .on_change(move |v| write(&mut s.settings_mut().credentials, v)),
            )
        };
        inline_row(label, field).theme_when(clone_reader(reader))
    };
    let buttons = |list: &[(&str, Action)]| {
        let mut row = Stack::horizontal().gap(6.0);
        for &(label, action) in list {
            let s = shared.clone();
            row = row.with_child(
                sui::Button::new(label)
                    .theme_when(clone_reader(reader))
                    .on_press(move || submit(&s, action)),
            );
        }
        row
    };
    let feedback = settings_projection(shared, "credential management status", |s| {
        s.credential_feedback.clone()
    });
    widgets::Boxed::new(
        FieldGroup::new()
            .gap(10.0)
            .fill_width(true)
            .with_child(entry(
                "vault-passphrase",
                "Vault passphrase",
                |f, v| f.passphrase = Zeroizing::new(v),
                true,
            ))
            .with_child(buttons(&[
                ("Enroll this node", Action::Enroll),
                ("Unlock", Action::Unlock),
                ("Lock", Action::Lock),
                ("List items", Action::List),
            ]))
            .with_child(entry(
                "vault-label",
                "Item label",
                |f, v| f.label = v,
                false,
            ))
            .with_child(entry(
                "vault-value",
                "Private value",
                |f, v| f.value = Zeroizing::new(v),
                true,
            ))
            .with_child(entry(
                "vault-reference",
                "Vault reference",
                |f, v| f.reference = v,
                false,
            ))
            .with_child(buttons(&[
                ("Create", Action::Create),
                ("Rename", Action::Rename),
                ("Replace value", Action::Rotate),
                ("Delete item", Action::Delete),
            ]))
            .with_child(entry(
                "vault-recipient",
                "Public recipient details",
                |f, v| f.recipient = v,
                false,
            ))
            .with_child(buttons(&[
                ("Replica status", Action::Status),
                ("Approve replica", Action::Approve),
                ("Remove replica", Action::Remove),
            ]))
            .with_child(entry(
                "vault-workload",
                "Agent session or component",
                |f, v| f.workload = v,
                false,
            ))
            .with_child(entry(
                "vault-operation",
                "Operation (default: provider.deepseek.chat)",
                |f, v| f.operation = v,
                false,
            ))
            .with_child(entry(
                "vault-destination",
                "Approved HTTPS endpoint",
                |f, v| f.endpoint = v,
                false,
            ))
            .with_child(buttons(&[
                ("Grant use", Action::Grant),
                ("Revoke use", Action::Revoke),
            ]))
            .with_child(Label::new(feedback.get()).text_from(feedback)),
    )
}
