use super::*;

fn value(s: &Shared, r: &ThemeReader, label: &str) -> impl Widget + use<> {
    password(
        s,
        r,
        "vault-value",
        label,
        |f| &f.value,
        |f, v| f.value = Zeroizing::new(v),
    )
}
fn username(s: &Shared, r: &ThemeReader) -> impl Widget + use<> {
    password(
        s,
        r,
        "vault-username",
        "Username",
        |f| &f.username,
        |f, v| f.username = Zeroizing::new(v),
    )
}
pub(super) fn create(s: &Shared, r: &ThemeReader, f: &CredentialForm) -> impl Widget + use<> {
    let kinds = [
        (NewKind::Login, "Login"),
        (NewKind::Fields, "Private fields"),
        (NewKind::Note, "Private note"),
        (NewKind::Secret, "Secret"),
    ];
    let mut body = column()
        .gap(12.0)
        .with_child(picker(
            s,
            r,
            "vault-kind",
            "Type",
            kinds.iter().map(|v| v.1.into()).collect(),
            kinds.iter().position(|v| v.0 == f.new_kind),
            move |f, i| {
                if let Some(k) = kinds.get(i) {
                    f.new_kind = k.0;
                    f.value.clear();
                    f.username.clear();
                    f.endpoint.clear();
                    f.field.clear();
                }
            },
        ))
        .with_child(text(s, r, "vault-label", "Name", &f.label, |f, v| {
            f.label = v
        }));
    let save = match f.new_kind {
        NewKind::Login => {
            body = body
                .with_child(text(
                    s,
                    r,
                    "vault-destination",
                    "Billing HTTPS endpoint",
                    &f.endpoint,
                    |f, v| f.endpoint = v,
                ))
                .with_child(username(s, r))
                .with_child(value(s, r, "Password"));
            Action::Login
        }
        NewKind::Fields => {
            body = body
                .with_child(text(s, r, "vault-field", "Field name", &f.field, |f, v| {
                    f.field = v
                }))
                .with_child(value(s, r, "Private value"));
            Action::Fields
        }
        NewKind::Note => {
            body = body.with_child(value(s, r, "Private note"));
            Action::Note
        }
        NewKind::Secret => {
            body = body.with_child(value(s, r, "Private value"));
            Action::Create
        }
    };
    let form = body
        .with_child(Separator::horizontal().theme_when(clone_reader(r)))
        .with_child(pass(s, r))
        .with_child(bar(vec![
            btn(s, r, "Cancel", |s| {
                change(s, |f| f.navigate(Page::Library, None, Detail::Access))
            })
            .appearance(sui::ButtonAppearance::Ghost),
            action(s, r, "Save credential", save),
        ]));
    column()
        .gap(14.0)
        .max_width(640.0)
        .with_child(heading(s, "New credential"))
        .with_child(section_panel(r, form))
        .with_child(bar(vec![
            btn(s, r, "Add a provider account in Providers", |s| {
                s.settings_mut().open_provider_add()
            })
            .icon(IconGlyph::Link)
            .appearance(sui::ButtonAppearance::Ghost),
        ]))
}
pub(super) fn edit_panel(
    s: &Shared,
    r: &ThemeReader,
    f: &CredentialForm,
    item: &ItemSummary,
) -> impl Widget + use<> {
    let mut body = column().with_child(copyable_text_row(
        r,
        "vault-item-reference",
        "Vault reference",
        item.reference.encode(),
    ));
    if !item.owned_here {
        body = body.with_child(primary_label(
            s,
            "Manage this credential on its owner node.",
        ));
        if f.library
            .as_ref()
            .is_some_and(|l| item.reveal_nodes.contains(&l.local))
        {
            body = body
                .with_child(pass(s, r))
                .with_child(reveal_controls(s, r, f, item));
        }
        return body;
    }
    if !item.publication_pending {
        body = body.with_child(btn(s, r, "Back up this item…", |s| {
            change(s, |f| {
                f.navigate(Page::Settings, f.selected.clone(), Detail::Edit)
            })
        }));
    }
    if item.publication_pending {
        return body
            .with_child(muted_label(
                s,
                "Publication is pending. Resume it or check with the cluster to cancel it.",
            ))
            .with_child(pass(s, r))
            .with_child(bar(vec![
                action(s, r, "Resume publication", Action::PreviewPublication),
                action(
                    s,
                    r,
                    "Cancel pending publication",
                    Action::CancelPublication,
                ),
            ]));
    }
    if f.library.as_ref().is_some_and(|l| l.local_only) {
        body = body
            .with_child(text(
                s,
                r,
                "vault-publish-holders",
                "Additional holder node IDs (optional)",
                &f.additional_holders,
                |f, v| f.additional_holders = v,
            ))
            .with_child(action(
                s,
                r,
                "Review cluster publication",
                Action::PreviewPublication,
            ));
    }
    body = body.with_child(pass(s, r));
    if f.confirm_delete {
        if let Some(account) = f
            .library
            .as_ref()
            .and_then(|l| l.accounts.get(&item.reference.encode()))
        {
            body = body.with_child(primary_label(
                s,
                format!(
                    "Reauthentication will be required for {}. All provider settings will be kept.",
                    account.title
                ),
            ));
        }
        return body
            .with_child(primary_label(
                s,
                if f.library.as_ref().is_some_and(|l| l.local_only) {
                    "Delete this local item?"
                } else {
                    "Delete this item and revoke its grants across the cluster?"
                },
            ))
            .with_child(bar(vec![
                btn(s, r, "Cancel", |s| change(s, |f| f.confirm_delete = false)),
                action(s, r, "Confirm deletion", Action::Delete),
            ]));
    }
    body = body
        .with_child(text(s, r, "vault-label", "New name", &f.label, |f, v| {
            f.label = v
        }))
        .with_child(action(s, r, "Rename", Action::Rename));
    match item.kind {
        LibraryKind::Login { .. } => {
            body = body
                .with_child(username(s, r))
                .with_child(value(s, r, "New password"))
                .with_child(action(s, r, "Replace login", Action::ReplaceLogin))
        }
        LibraryKind::Fields { .. } => {
            body = body
                .with_child(text(s, r, "vault-field", "Field name", &f.field, |f, v| {
                    f.field = v
                }))
                .with_child(value(s, r, "Private value"))
                .with_child(action(s, r, "Save field", Action::SetField))
        }
        LibraryKind::Module => {
            body = body.with_child(primary_label(
                s,
                "Deleting this credential withdraws access from its owning module.",
            ))
        }
        LibraryKind::Subscription { .. } => {
            body = body.with_child(primary_label(s, "Reconnect this account in Providers."))
        }
        _ => {
            body = body
                .with_child(value(s, r, "Replacement value"))
                .with_child(action(s, r, "Replace value", Action::Rotate))
        }
    }
    body = body.with_child(reveal_controls(s, r, f, item));
    body.with_child(btn(s, r, "Delete item…", |s| {
        change(s, |f| f.confirm_delete = true)
    }))
}
pub(super) fn settings(s: &Shared, r: &ThemeReader, f: &CredentialForm) -> impl Widget + use<> {
    let local = f.local_library_open();
    let device = column()
        .with_child(heading(s, "Device access"))
        .with_child(pass(s, r))
        .with_child(bar(vec![
            action(
                s,
                r,
                "Refresh library",
                if local {
                    Action::LocalLibrary
                } else {
                    Action::List
                },
            ),
            action(s, r, "Withdrawal directory", Action::Withdrawals),
            action(s, r, "Enroll this device", Action::Enroll),
            action(s, r, "Unlock execution", Action::Unlock),
            action(s, r, "Lock this device", Action::Lock),
        ]))
        .with_child(Separator::horizontal().theme_when(clone_reader(r)))
        .with_child(bar(vec![
            action(s, r, "Enable device unlock", Action::EnableDevice),
            action(s, r, "Unlock with device", Action::DeviceUnlock),
            action(s, r, "Disable device unlock", Action::DisableDevice),
        ]));
    let mut recovery = column()
        .gap(12.0)
        .with_child(heading(
            s,
            if local { "Local recovery" } else { "Recovery" },
        ))
        .with_child(text(
            s,
            r,
            "vault-backup-path",
            "Encrypted archive",
            &f.backup_path,
            |f, v| f.backup_path = v,
        ))
        .with_child(text(
            s,
            r,
            "vault-recovery-file",
            "Recovery identity file",
            &f.identity_path,
            |f, v| f.identity_path = v,
        ))
        .with_child(text(
            s,
            r,
            "vault-recovery-recipient",
            "Public recovery recipient",
            &f.recovery_recipient,
            |f, v| f.recovery_recipient = v,
        ));
    if let Some(lib) = f.library.as_ref().filter(|l| l.local_only) {
        let mut label_counts = BTreeMap::new();
        for item in &lib.items {
            *label_counts.entry(item.label.as_str()).or_insert(0usize) += 1;
        }
        for item in lib.items.iter().filter(|item| !item.publication_pending) {
            let label = if label_counts[item.label.as_str()] > 1 {
                display_id(&item.label, &item.reference.item)
            } else {
                item.label.clone()
            };
            let state = s.clone();
            let reference = item.reference.clone();
            recovery = recovery.with_child(
                Checkbox::new(label)
                    .checked(f.local_backup_selection.contains(&reference))
                    .theme_when(clone_reader(r))
                    .on_change(move |checked| {
                        change(&state, |f| {
                            f.local_backup_selection.retain(|r| r != &reference);
                            if checked {
                                f.local_backup_selection.push(reference.clone());
                            }
                        })
                    }),
            );
        }
    }
    recovery = recovery
        .with_child(bar(vec![
            action(s, r, "Create recovery key", Action::GenerateRecovery),
            action(
                s,
                r,
                if local {
                    "Back up selected local items"
                } else if f.selected.is_some() {
                    "Back up selected item"
                } else {
                    "Back up all owned items"
                },
                Action::Backup,
            )
            .enabled(!local || !f.local_backup_selection.is_empty()),
        ]))
        .with_child(Separator::horizontal().theme_when(clone_reader(r)));
    if !local {
        recovery = recovery.with_child(text(
            s,
            r,
            "vault-restore-node",
            "Approved destination node ID",
            &f.approved_node,
            |f, v| f.approved_node = v,
        ));
    }
    recovery = recovery.with_child(bar(vec![action(
        s,
        r,
        "Preview restore",
        Action::PreviewRestore,
    )]));
    column()
        .gap(14.0)
        .max_width(680.0)
        .with_child(bar(vec![
            btn(s, r, "Back to library", |s| {
                change(s, |f| f.navigate(Page::Library, None, Detail::Access))
            })
            .icon(IconGlyph::ChevronLeft)
            .appearance(sui::ButtonAppearance::Ghost),
        ]))
        .with_child(heading(s, "Vault settings"))
        .with_child(section_panel(r, device))
        .with_child(section_panel(r, recovery))
}

pub(super) fn restore_review(
    s: &Shared,
    r: &ThemeReader,
    preview: &sinomo_runtime::api::vault::RestorePreview,
    local: bool,
) -> impl Widget + use<> {
    let pending = preview
        .items
        .iter()
        .filter(|row| !row.already_restored)
        .count();
    let mut details = column()
        .gap(12.)
        .with_child(heading(s, "Restore preview"))
        .with_child(field(
            s,
            if local {
                "Destination local vault"
            } else {
                "Destination node"
            },
            primary_label(s, preview.node.to_string()),
        ));
    if pending > 0 {
        let impact = if local {
            let noun = if pending == 1 { "item" } else { "items" };
            format!(
                "Copy {pending} {noun} into this local library with no grants. The source keeps its original records."
            )
        } else {
            let noun = if pending == 1 {
                "source reference will be retired"
            } else {
                "source references will be retired"
            };
            format!(
                "{pending} {noun}. New replacements will be held on this node and require fresh use grants."
            )
        };
        details = details.with_child(primary_label(s, impact));
    } else {
        details = details.with_child(primary_label(
            s,
            "All credentials in this archive have already been restored on this node.",
        ));
    }
    for row in &preview.items {
        let source = if local {
            "Archived reference"
        } else if row.already_restored {
            "Previously retired reference"
        } else {
            "Reference to retire"
        };
        let mut item = column()
            .gap(6.)
            .with_child(emphasis(s, &row.label, TextSize::Base));
        if row.already_restored {
            item = item.with_child(muted_label(s, "Already restored"));
        }
        item = item
            .with_child(field(s, source, primary_label(s, row.source.encode())))
            .with_child(field(
                s,
                if local {
                    "Local copy reference"
                } else {
                    "Replacement reference"
                },
                primary_label(s, row.replacement.encode()),
            ));
        details = details.with_child(inset(r, item));
    }
    let back = btn(s, r, if pending == 0 { "Done" } else { "Cancel" }, |s| {
        change(s, |f| {
            f.navigate(Page::Settings, f.selected.clone(), Detail::Edit)
        })
    });
    if pending > 0 {
        details = details.with_child(pass(s, r)).with_child(bar(vec![
            back,
            action(s, r, "Approve restore", Action::Restore),
        ]));
    } else {
        details = details.with_child(bar(vec![back]));
    }
    column()
        .max_width(680.)
        .with_child(section_panel(r, details))
}

fn reveal_controls(
    s: &Shared,
    r: &ThemeReader,
    f: &CredentialForm,
    item: &ItemSummary,
) -> impl Widget + use<> {
    let mut panel = column().gap(6.0);
    if matches!(
        item.kind,
        LibraryKind::Module | LibraryKind::Subscription { .. }
    ) {
        return panel;
    }
    if let Some(value) = &f.revealed
        && let Some(deadline) = f.reveal_until
    {
        return panel
            .with_child(PrivateValue {
                label: primary_label(s, value.expose_secret().to_owned()),
                state: s.clone(),
                deadline,
            })
            .with_child(action(s, r, "Hide value", Action::Hide));
    }
    let names: Vec<&str> = match &item.kind {
        LibraryKind::Fields { names } => names.iter().map(String::as_str).collect(),
        LibraryKind::Login { .. } => vec!["username", "password"],
        _ => vec![],
    };
    if names.is_empty() {
        return panel.with_child(action(s, r, "Reveal value", Action::Reveal));
    }
    for name in names {
        let field = name.to_owned();
        panel = panel.with_child(btn(s, r, &format!("Reveal {name}"), move |s| {
            s.settings_mut().credentials.reveal_field = Some(field.clone());
            submit(s, Action::Reveal);
        }));
    }
    panel
}

// A visible value has no selection, clipboard action or plaintext accessibility node.
struct PrivateValue {
    label: Label,
    state: Shared,
    deadline: std::time::Instant,
}
impl Widget for PrivateValue {
    fn measure(&mut self, ctx: &mut MeasureCtx, c: Constraints) -> Size {
        self.label.measure(ctx, c)
    }
    fn arrange(&mut self, ctx: &mut ArrangeCtx, b: Rect) {
        self.label.arrange(ctx, b)
    }
    fn paint(&self, ctx: &mut PaintCtx) {
        if std::time::Instant::now() < self.deadline
            && self.state.settings().credentials.reveal_until == Some(self.deadline)
        {
            self.label.paint(ctx)
        }
    }
    fn semantics(&self, ctx: &mut SemanticsCtx) {
        let mut node = sui::SemanticsNode::new(ctx.widget_id(), SemanticsRole::Text, ctx.bounds());
        node.name = Some("Private value visible".into());
        ctx.push(node);
    }
}
