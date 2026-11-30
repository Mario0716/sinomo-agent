use super::*;
use sinomo_runtime::api::vault::{
    Item, ItemEdit, ItemRef, OperatorCommand, OperatorReply, Recipient, SecretValue, UseGrant,
};
use std::collections::{BTreeMap, BTreeSet};
use zeroize::Zeroizing;

#[derive(Default)]
pub(super) struct CredentialForm {
    passphrase: Zeroizing<String>,
    backup_path: String,
    identity_path: String,
    recovery_recipient: String,
    approved_node: String,
    username: Zeroizing<String>,
    field: String,
    lifetime: String,
    pub(super) revealed: Option<SecretValue>,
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
    DeviceUnlock,
    EnableDevice,
    DisableDevice,
    GenerateRecovery,
    Backup,
    Restore,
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
    Login,
    Fields,
    Note,
    Reveal,
    Hide,
    Recent,
    SetField,
    ReplaceLogin,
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
            Action::SetField => OperatorCommand::Edit {
                reference: reference()?,
                change: ItemEdit::SetField {
                    name: self.field.clone(),
                    value: SecretValue::new(std::mem::take(&mut *self.value)),
                },
            },
            Action::ReplaceLogin => OperatorCommand::Edit {
                reference: reference()?,
                change: ItemEdit::ReplaceLogin(sinomo_runtime::api::vault::records::LoginValue {
                    username: SecretValue::new(std::mem::take(&mut *self.username)),
                    password: SecretValue::new(std::mem::take(&mut *self.value)),
                }),
            },
            Action::Hide => return Err("The private view is closed.".into()),
            Action::Reveal => OperatorCommand::Reveal {
                reference: reference()?,
            },
            Action::Recent => OperatorCommand::Recent {
                reference: reference()?,
            },
            Action::Login | Action::Fields | Action::Note => {
                use sinomo_runtime::api::vault::records::{RecordKind, LoginValue, PrivateFields};
                if self.label.trim().is_empty() || self.value.is_empty() {
                    return Err("Enter an item label and a private value.".into());
                }
                let entered = SecretValue::new(std::mem::take(&mut *self.value));
                let (record, value) = match action {
                    Action::Login => (
                        RecordKind::Login {
                            endpoint: self.endpoint.clone(),
                        },
                        SecretValue::new(
                            serde_json::to_string(&LoginValue {
                                username: SecretValue::new(std::mem::take(&mut *self.username)),
                                password: entered,
                            })
                            .map_err(|_| "Invalid login")?,
                        ),
                    ),
                    Action::Fields => {
                        if !sinomo_runtime::api::vault::records::valid_field(&self.field) {
                            return Err("Enter a valid field name.".into());
                        }
                        let fields: PrivateFields = [(self.field.clone(), entered)].into();
                        (
                            RecordKind::Fields,
                            SecretValue::new(
                                serde_json::to_string(&fields).map_err(|_| "Invalid field")?,
                            ),
                        )
                    }
                    _ => (RecordKind::Note, entered),
                };
                OperatorCommand::Create {
                    item: Item {
                        record: Some(record),
                        module_owner: None,
                        renewal: None,
                        label: self.label.clone(),
                        value,
                        grants: Default::default(),
                    },
                    recipients: Default::default(),
                }
            }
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
                        record: None,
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
                    lifetime: sinomo_runtime::api::vault::records::GrantLifetime::from_choice(
                        self.lifetime.trim(),
                    )
                    .ok_or("Choose once, session or ongoing access.")?,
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

pub(super) enum Management {
    Command(OperatorCommand),
    DeviceUnlock,
    EnableDevice,
    DisableDevice,
    GenerateRecovery(std::path::PathBuf),
    Backup {
        path: std::path::PathBuf,
        recipient: String,
        refs: Vec<ItemRef>,
    },
    Restore {
        path: std::path::PathBuf,
        identity: std::path::PathBuf,
        node: sinomo_runtime::core::Id,
    },
}
impl Management {
    pub(super) fn execute(
        self,
        data: &sinomo_runtime::local::SinomoDataDir,
        passphrase: SecretValue,
    ) -> Result<OperatorReply, String> {
        use sinomo_client::vault::{self, platform, recovery};
        match self {
            Self::Command(c) => vault::manage(data, passphrase, c),
            Self::DeviceUnlock => platform::unlock(data),
            Self::EnableDevice => platform::configure(data, passphrase, None, false),
            Self::DisableDevice => platform::disable(data, passphrase),
            Self::GenerateRecovery(path) => Ok(OperatorReply {
                recovery_recipient: Some(recovery::create_recovery_identity(data, &path)?),
                ..Default::default()
            }),
            Self::Backup {
                path,
                recipient,
                refs,
            } => recovery::backup(data, passphrase, &path, recipient, refs),
            Self::Restore {
                path,
                identity,
                node,
            } => recovery::restore(
                data,
                passphrase,
                &path,
                recovery::read_identity(data, &identity)?,
                node,
            ),
        }
    }
}
fn management(form: &mut CredentialForm, action: Action) -> Result<Management, String> {
    Ok(match action {
        Action::DeviceUnlock => Management::DeviceUnlock,
        Action::EnableDevice => Management::EnableDevice,
        Action::DisableDevice => Management::DisableDevice,
        Action::GenerateRecovery => Management::GenerateRecovery(form.identity_path.trim().into()),
        Action::Backup => Management::Backup {
            path: form.backup_path.trim().into(),
            recipient: form.recovery_recipient.trim().into(),
            refs: if form.reference.trim().is_empty() {
                vec![]
            } else {
                vec![ItemRef::parse(form.reference.trim()).ok_or("Invalid selected item")?]
            },
        },
        Action::Restore => Management::Restore {
            path: form.backup_path.trim().into(),
            identity: form.identity_path.trim().into(),
            node: sinomo_runtime::core::Id::new(form.approved_node.trim())
                .map_err(|_| "Enter the exact node ID to authorize this transfer.")?,
        },
        _ => Management::Command(form.action(action)?),
    })
}
fn submit(shared: &Shared, action: Action) {
    let operation = {
        let mut settings = shared.settings_mut();
        let form = &mut settings.credentials;
        form.revealed = None;
        if matches!(action, Action::Hide) {
            form.reset = form.reset.wrapping_add(1);
            return;
        }
        if form.passphrase.is_empty()
            && !matches!(action, Action::DeviceUnlock | Action::GenerateRecovery)
        {
            form.feedback = "Enter the local vault passphrase.".into();
            return;
        }
        let command = match management(form, action) {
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
    if let Some(key) = reply.recovery_recipient {
        return format!("Recovery recipient  {key}");
    }
    if !reply.restored.is_empty() {
        return reply
            .restored
            .into_iter()
            .map(|(old, new)| format!("{} → {}", old.encode(), new.encode()))
            .collect::<Vec<_>>()
            .join("\n");
    }

    if !reply.recent.is_empty() || !reply.missing_audit_nodes.is_empty() {
        let mut rows:Vec<_>=reply.recent.into_iter().map(|e|format!("{}  {}  {} on {}  {}",e.time,e.operation,e.workload,e.executor,e.outcome)).collect();
        rows.extend(reply.missing_audit_nodes.into_iter().map(|node|format!("Audit unavailable on {node}")));
        return rows.join("\n");
    }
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
                            "{} on {} can use {} at {} ({})",
                            g.workload,
                            g.source_node,
                            g.operation,
                            g.destination,
                            match g.lifetime {
                                sinomo_runtime::api::vault::records::GrantLifetime::Once(_) =>
                                    "one use",
                                sinomo_runtime::api::vault::records::GrantLifetime::Session =>
                                    "this session",
                                _ => "ongoing",
                            }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                format!(
                    "{}{}\n{}\nApproved nodes  {}\n{}",
                    i.label,
                    i.module_workload.as_ref().map(|w|format!("\nModule owner  {w}\nDeleting this item withdraws its module credential.")).unwrap_or_default(),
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
    let Ok(private) = sinomo_client::vault::private_entry(&shared.settings().data_dir) else {
        return widgets::Boxed::new(Label::new(
            "Open Credentials on a node without administrator-equivalent agent access.",
        ));
    };
    let protected = std::sync::Arc::new(private);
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
            .with_child(buttons(&[
                ("Enable device unlock", Action::EnableDevice),
                ("Unlock with device", Action::DeviceUnlock),
                ("Disable device unlock", Action::DisableDevice),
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
                "vault-username",
                "Login username",
                |f, v| f.username = Zeroizing::new(v),
                true,
            ))
            .with_child(entry(
                "vault-field",
                "Private field name",
                |f, v| f.field = v,
                false,
            ))
            .with_child(buttons(&[
                ("Save login", Action::Login),
                ("Save private field", Action::Fields),
                ("Save note", Action::Note),
            ]))
            .with_child(buttons(&[
                ("Update named field", Action::SetField),
                ("Replace login", Action::ReplaceLogin),
            ]))
            .with_child(buttons(&[
                ("Reveal record", Action::Reveal),
                ("Hide", Action::Hide),
                ("Recent use", Action::Recent),
            ]))
            .with_child(RebuildOnChange::key_from(resets.clone(), {
                let shared = shared.clone();
                move |_| {
                    let _lease = &protected;
                    let state = shared.settings();
                    WidgetPod::new(Label::new(
                        state
                            .credentials
                            .revealed
                            .as_ref()
                            .map_or("", SecretValue::expose_secret)
                            .to_owned(),
                    ))
                }
            }))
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
            .with_child(entry(
                "vault-lifetime",
                "Access duration (once, session, ongoing)",
                |f, v| f.lifetime = v,
                false,
            ))
            .with_child(buttons(&[
                ("Grant use", Action::Grant),
                ("Revoke use", Action::Revoke),
            ]))
            .with_child(entry(
                "vault-backup-path",
                "Encrypted backup path",
                |f, v| f.backup_path = v,
                false,
            ))
            .with_child(entry(
                "vault-recovery-file",
                "Separate recovery identity path",
                |f, v| f.identity_path = v,
                false,
            ))
            .with_child(entry(
                "vault-recovery-recipient",
                "Public recovery recipient",
                |f, v| f.recovery_recipient = v,
                false,
            ))
            .with_child(buttons(&[
                ("Create recovery key", Action::GenerateRecovery),
                ("Export encrypted backup", Action::Backup),
            ]))
            .with_child(entry(
                "vault-restore-node",
                "Destination node ID",
                |f, v| f.approved_node = v,
                false,
            ))
            .with_child(Label::new(
                "Restoring retires the archived source references and clears their grants.",
            ))
            .with_child(buttons(&[(
                "Approve restore on this node",
                Action::Restore,
            )]))
            .with_child(Label::new(feedback.get()).text_from(feedback)),
    )
}
