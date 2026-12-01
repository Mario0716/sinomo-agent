//! Item selection owns the detail and review. Secret-bearing widgets exist only on
//! the protected settings surface and are discarded when that surface closes.
use super::*;
mod grants;
mod management;
use grants::{grant_panel, review_panel};
use management::{create, edit_panel, settings};
use library::{display_id, duration_name, operation_name, workload_name, DurationChoice};
use sinomo_runtime::api::vault::{LibraryKind, records::GrantLifetime};

fn column() -> FieldGroup {
    FieldGroup::new().gap(10.0).fill_width(true)
}
fn heading(shared: &Shared, title: &str) -> impl Widget + use<> {
    let color = shared.clone();
    let s = shared.clone();
    Label::new(title.to_owned())
        .color_when(move || palette(&color).text)
        .text_style_when(move || {
            let mut style = body_text_style(&s, TextSize::Lg);
            style.weight = FontWeight::SEMIBOLD;
            style
        })
}
fn btn(
    shared: &Shared,
    r: &ThemeReader,
    label: &str,
    run: impl Fn(&Shared) + 'static,
) -> sui::Button {
    let s = shared.clone();
    sui::Button::new(label.to_owned())
        .appearance(sui::ButtonAppearance::Tonal)
        .tone(SemanticTone::Neutral)
        .theme_when(clone_reader(r))
        .on_press(move || run(&s))
}
fn action(s: &Shared, r: &ThemeReader, label: &str, a: Action) -> sui::Button {
    let button = btn(s, r, label, move |s| submit(s, a));
    match a {
        Action::List
        | Action::ConfirmGrant
        | Action::Login
        | Action::Fields
        | Action::Note
        | Action::Create => button
            .appearance(sui::ButtonAppearance::Filled)
            .tone(SemanticTone::Accent),
        Action::Delete | Action::Remove => button.tone(SemanticTone::Danger),
        _ => button,
    }
}
fn bar(buttons: Vec<sui::Button>) -> Flex {
    buttons
        .into_iter()
        .fold(Flex::horizontal().wrap(FlexWrap::Wrap).gap(7.0), |b, v| {
            b.with_item(v, FlexItem::new().no_shrink())
        })
}
fn change(s: &Shared, edit: impl FnOnce(&mut CredentialForm)) {
    let mut settings = s.settings_mut();
    let f = &mut settings.credentials;
    f.feedback.clear();
    f.revealed = None;
    f.passphrase.clear();
    f.pending = None;
    edit(f);
    f.touch();
}
fn text(
    s: &Shared,
    r: &ThemeReader,
    name: &str,
    label: &str,
    value: &str,
    set: fn(&mut CredentialForm, String),
) -> impl Widget + use<> {
    let s = s.clone();
    inline_row(
        label,
        TextInput::new(name)
            .value(value.to_owned())
            .theme_when(clone_reader(r))
            .on_change(move |v| set(&mut s.settings_mut().credentials, v)),
    )
    .theme_when(clone_reader(r))
}
fn password(
    s: &Shared,
    r: &ThemeReader,
    name: &str,
    label: &str,
    read: fn(&CredentialForm) -> &str,
    set: fn(&mut CredentialForm, String),
) -> impl Widget + use<> {
    let s = s.clone();
    let current = read(&s.settings().credentials).to_owned();
    inline_row(
        label,
        PasswordInput::new(name)
            .value(current)
            .theme_when(clone_reader(r))
            .on_change(move |v| set(&mut s.settings_mut().credentials, v)),
    )
    .theme_when(clone_reader(r))
}
fn pass(s: &Shared, r: &ThemeReader) -> impl Widget + use<> {
    password(
        s,
        r,
        "vault-passphrase",
        "Local vault passphrase",
        |f| &f.passphrase,
        |f, v| f.passphrase = Zeroizing::new(v),
    )
}
fn picker(
    s: &Shared,
    r: &ThemeReader,
    name: &str,
    label: &str,
    options: Vec<String>,
    selected: Option<usize>,
    set: impl Fn(&mut CredentialForm, usize) + 'static,
) -> FormRow {
    let s = s.clone();
    inline_row(
        label,
        Select::new(name)
            .options(options)
            .selected(selected)
            .theme_when(clone_reader(r))
            .on_change(move |i, _| change(&s, |f| set(f, i))),
    )
    .theme_when(clone_reader(r))
}

pub(in crate::ui::settings) fn section(shared: &Shared, r: &ThemeReader) -> impl Widget + use<> {
    let key = settings_projection(shared, "credential page", |k| {
        (
            k.selected == Some(SettingsSection::Credentials),
            k.credential_reset,
        )
    });
    let s = shared.clone();
    let r = r.clone();
    RebuildOnChange::key_from(key, move |(active, _)| {
        if !active {
            return WidgetPod::new(Label::new(""));
        }
        if s.settings().credentials.private_entry.is_none() {
            return WidgetPod::new(
                column()
                    .with_child(primary_label(
                        &s,
                        "Open Credentials on a device with remote management disabled.",
                    ))
                    .with_child(btn(&s, &r, "Retry private entry", |s| {
                        s.settings_mut().open(SettingsSection::Credentials)
                    })),
            );
        }
        WidgetPod::new(page(&s, &r))
    })
}

fn page(s: &Shared, r: &ThemeReader) -> impl Widget + use<> {
    let state = s.settings();
    let f = &state.credentials;
    let mut body = column();
    if !f.feedback.is_empty() {
        body = body.with_child(primary_label(s, f.feedback.clone()));
    }
    if f.pending.is_some() {
        return body.with_child(btn(s, r, "Close private view", |s| {
            change(s, CredentialForm::close)
        }));
    }
    if f.page == Page::Settings {
        return body.with_child(settings(s, r, f));
    }
    let Some(lib) = &f.library else {
        return body
            .with_child(heading(s, "Local credential library"))
            .with_child(primary_label(
                s,
                "Authenticate to browse items held on this device.",
            ))
            .with_child(pass(s, r))
            .with_child(bar(vec![
                action(s, r, "Open library", Action::List),
                btn(s, r, "Vault settings", |s| {
                    change(s, |f| f.navigate(Page::Settings, None, Detail::Access))
                }),
            ]));
    };
    if f.page == Page::Create {
        return body.with_child(create(s, r, f));
    }
    body = body
        .with_child(heading(
            s,
            &format!("Held on {}", lib.node_name(&lib.local)),
        ))
        .with_child(muted_label_with_token(
            s,
            if lib.unlocked {
                "Local execution was unlocked at refresh."
            } else {
                "Local execution was locked at refresh."
            },
            TextSize::Sm,
        ))
        .with_child(bar(vec![
            btn(s, r, "New credential", |s| {
                change(s, |f| f.navigate(Page::Create, None, Detail::Edit))
            }),
            btn(s, r, "Vault settings", |s| {
                change(s, |f| f.navigate(Page::Settings, None, Detail::Access))
            }),
            btn(s, r, "Close library", |s| change(s, CredentialForm::close)),
        ]));
    let wide = Surface::panel(
        FixedPaneSplit::horizontal(
            Surface::new(
                SurfaceRole::Sidebar,
                WidgetPadding::new(sui::Insets::all(12.0), catalog(s, r)),
            )
            .theme_when(clone_reader(r)),
            Separator::vertical().theme_when(clone_reader(r)),
            WidgetPadding::new(sui::Insets::all(14.0), detail(s, r, f, lib)).fill_child(),
        )
        .fixed_first(235.)
        .divider_extent(1.)
        .fallback_flexible_extent(450.),
    )
    .border(sui::SurfaceBorder::All)
    .corner_radius(8.0)
    .theme_when(clone_reader(r));
    let narrow = if f.selected.is_some() {
        widgets::Boxed::new(
            column()
                .with_child(btn(s, r, "Back to credentials", |s| {
                    change(s, |f| f.navigate(Page::Library, None, Detail::Access))
                }))
                .with_child(detail(s, r, f, lib)),
        )
    } else {
        widgets::Boxed::new(catalog(s, r))
    };
    body.with_child(ConstraintView::new(narrow).when(ConstraintQuery::new().min_width(680.), wide))
}
fn catalog(s: &Shared, r: &ThemeReader) -> impl Widget + use<> {
    let query = s.settings().credentials.search.clone();
    let editor = s.clone();
    let filter = TextInput::new("vault-search")
        .value(query)
        .placeholder("Search credentials…")
        .theme_when(clone_reader(r))
        .on_change(move |v| {
            let mut state = editor.settings_mut();
            let f = &mut state.credentials;
            f.search = v;
            f.filter_version = f.filter_version.wrapping_add(1);
        });
    let key = settings_projection(s, "credential search", |k| k.credential_filter);
    let s = s.clone();
    let r = r.clone();
    column()
        .with_child(filter)
        .with_child(RebuildOnChange::key_from(key, move |_| {
            let st = s.settings();
            let f = &st.credentials;
            let Some(lib) = &f.library else {
                return WidgetPod::new(primary_label(&s, ""));
            };
            let search = f.search.trim().to_lowercase();
            let matches: Vec<_> = lib
                .items
                .iter()
                .filter(|i| lib.matches(i, &search))
                .collect();
            if matches.is_empty() {
                return WidgetPod::new(primary_label(
                    &s,
                    if lib.items.is_empty() {
                        "No credentials held on this device."
                    } else {
                        "No matching credentials."
                    },
                ));
            }
            let rows = matches
                .iter()
                .map(|i| {
                    ListItem::new(i.label.clone())
                        .detail(lib.kind(i))
                        .semantic_name(format!("{} · {}", i.label, lib.kind(i)))
                })
                .collect::<Vec<_>>();
            let selected = matches
                .iter()
                .position(|i| Some(&i.reference) == f.selected.as_ref());
            let ids = matches
                .into_iter()
                .map(|i| i.reference.clone())
                .collect::<Vec<_>>();
            let s = s.clone();
            WidgetPod::new(
                ListView::new("Local credentials")
                    .items(rows)
                    .scrolls(false)
                    .row_height(56.)
                    .selected(selected)
                    .theme_when(clone_reader(&r))
                    .on_change(move |i, _| {
                        if let Some(id) = ids.get(i) {
                            change(&s, |f| {
                                f.navigate(Page::Library, Some(id.clone()), Detail::Access)
                            });
                        }
                    }),
            )
        }))
}
fn detail(s: &Shared, r: &ThemeReader, f: &CredentialForm, lib: &Library) -> impl Widget + use<> {
    let Some(item) = f.item() else {
        return column().with_child(primary_label(
            s,
            "Select a credential to review its access and replicas.",
        ));
    };
    let mut body = column()
        .with_child(heading(s, &item.label))
        .with_child(muted_label_with_token(s, lib.kind(item), TextSize::Sm));
    if let Some(account) = lib.accounts.get(&item.reference.encode()) {
        body = body.with_child(primary_label(s, account.title.clone()));
    }
    if let Some(owner) = &item.module_workload {
        let module = owner
            .strip_prefix("component/module-vault/")
            .and_then(|v| v.split_once('/'))
            .map_or(owner.as_str(), |(module, _)| module);
        body = body.with_child(primary_label(s, format!("Owned by {module}")));
        for panel in s.borrow().modules.panels.iter().filter(|p| {
            !p.follows_chat
                && p.entry
                    .as_ref()
                    .is_some_and(|e| module_ids_match(module, &e.module_id.to_string()))
        }) {
            let key = panel.key.clone();
            body = body.with_child(bar(vec![btn(
                s,
                r,
                &format!("Open {}", panel.title),
                move |s| {
                    let active = s
                        .borrow()
                        .modules
                        .panels
                        .iter()
                        .find(|p| p.key == key && p.entry.is_some())
                        .map(|p| p.panel);
                    if let Some(id) = active {
                        s.settings_mut().leave_credentials();
                        crate::ui::dock::show_panel(s, crate::ui::dock::DrawerPanel::Module(id));
                    }
                },
            )]));
        }
    }
    if let Some(review) = &f.review {
        return body.with_child(review_panel(s, r, lib, item, review));
    }
    if let Some(d) = &f.draft {
        return body.with_child(grant_panel(s, r, lib, item, d));
    }
    let tabs = [
        (Detail::Access, "Access"),
        (Detail::Replicas, "Replicas"),
        (Detail::Activity, "Activity"),
        (Detail::Edit, "Manage"),
    ];
    let shared = s.clone();
    body = body.with_child(
        sui::TabBar::new("Credential detail")
            .tabs(tabs.iter().map(|t| t.1))
            .selected(tabs.iter().position(|t| t.0 == f.detail))
            .theme_when(clone_reader(r))
            .on_change(move |i, _| {
                if let Some((tab, _)) = tabs.get(i) {
                    change(&shared, |f| {
                        f.navigate(Page::Library, f.selected.clone(), *tab)
                    });
                }
            }),
    );
    match f.detail {
        Detail::Access => {
            body = body.with_child(heading(s, "Who can use it"));
            if matches!(item.kind, LibraryKind::Note) {
                return body.with_child(primary_label(s, "Private notes have no agent actions."));
            }
            if matches!(item.kind, LibraryKind::Module) {
                body = body.with_child(primary_label(
                    s,
                    "The owning module manages its actions and permissions.",
                ));
            }
            if item.grants.is_empty() {
                body = body.with_child(primary_label(s, "No use grants."));
            }
            for g in &item.grants {
                let expired = matches!(&g.lifetime,GrantLifetime::Once(id) if item.unavailable_once.contains(id));
                body = body
                    .with_child(Separator::horizontal().theme_when(clone_reader(r)))
                    .with_child(primary_label(
                        s,
                        format!(
                            "{} · {}",
                            workload_name(&g.workload),
                            lib.node_name(&g.source_node)
                        ),
                    ))
                    .with_child(primary_label(
                        s,
                        format!(
                            "{} · {}{}",
                            operation_name(&g.operation),
                            duration_name(&g.lifetime),
                            if expired { " · Unavailable" } else { "" }
                        ),
                    ))
                    .with_child(muted_label_with_token(s, &g.destination, TextSize::Sm));
                if item.owned_here {
                    let review = Review {
                        reference: item.reference.clone(),
                        revision: item.revision,
                        grant: g.clone(),
                        subject: workload_name(&g.workload),
                        actor: None,
                        revoke: true,
                    };
                    body = body.with_child(bar(vec![btn(s, r, "Review revocation", move |s| {
                        change(s, |f| f.review = Some(review.clone()))
                    })]));
                }
            }
            let scopes = lib.scopes(item);
            if item.owned_here && !scopes.is_empty() {
                body = body.with_child(bar(vec![
                    btn(s, r, "Grant use", move |s| {
                        change(s, |f| {
                            f.draft = Some(Draft {
                                scope: (scopes.len() == 1).then(|| scopes[0].clone()),
                                node: f.library.as_ref().and_then(|l| {
                                    (l.nodes.len() == 1).then(|| l.nodes[0].node.clone())
                                }),
                                ..Default::default()
                            })
                        })
                    })
                    .appearance(sui::ButtonAppearance::Filled)
                    .tone(SemanticTone::Accent),
                ]));
            } else if !item.owned_here {
                body = body.with_child(primary_label(
                    s,
                    "Open this item on its owner node to change grants.",
                ));
            } else if !matches!(item.kind, LibraryKind::Module) {
                body = body.with_child(primary_label(
                    s,
                    if lib.provider_warning {
                        "Provider bindings unavailable. Refresh the library to try again."
                    } else {
                        "Link a provider account in Providers to choose provider actions."
                    },
                ));
            }
        }
        Detail::Replicas => {
            body = body.with_child(heading(s, "Approved copies"));
            for n in &item.holders {
                let status = f
                    .replicas
                    .as_ref()
                    .and_then(|m| m.get(n))
                    .map(|v| match v {
                        ReplicaState::Current(_) => "Current",
                        ReplicaState::Pending => "Pending sync",
                        ReplicaState::Locked => "Locked",
                        ReplicaState::Unavailable => "Unavailable",
                    })
                    .unwrap_or("Status not checked");
                body =
                    body.with_child(primary_label(s, format!("{} · {status}", lib.node_name(n))));
            }
            body = body.with_child(pass(s, r)).with_child(action(
                s,
                r,
                "Check replica status",
                Action::Status,
            ));
            if item.owned_here {
                let others = item
                    .holders
                    .iter()
                    .filter(|n| *n != &lib.local)
                    .cloned()
                    .collect::<Vec<_>>();
                if !others.is_empty() {
                    let chosen = others.iter().position(|n| n.as_str() == f.recipient);
                    body = body
                        .with_child(picker(
                            s,
                            r,
                            "vault-remove-node",
                            "Replica",
                            others.iter().map(|n| lib.node_name(n)).collect(),
                            chosen,
                            move |f, i| {
                                if let Some(n) = others.get(i) {
                                    f.recipient = n.to_string()
                                }
                            },
                        ))
                        .with_child(
                            action(s, r, "Remove selected replica", Action::Remove)
                                .enabled(chosen.is_some()),
                        );
                }
                let choices = lib
                    .nodes
                    .iter()
                    .filter(|n| !item.holders.contains(&n.node))
                    .collect::<Vec<_>>();
                if !choices.is_empty() {
                    let candidate_ids = choices.iter().map(|n| n.node.clone()).collect::<Vec<_>>();
                    body = body
                        .with_child(picker(
                            s,
                            r,
                            "vault-candidate",
                            "Candidate node",
                            choices
                                .iter()
                                .map(|n| display_id(&n.name, &n.node))
                                .collect(),
                            candidate_ids
                                .iter()
                                .position(|n| Some(n) == f.candidate.as_ref()),
                            move |f, i| {
                                f.candidate = candidate_ids.get(i).cloned();
                                f.checked = None;
                                f.recipient.clear();
                            },
                        ))
                        .with_child(
                            action(s, r, "Check enrollment", Action::CheckEnrollment)
                                .enabled(f.candidate.is_some()),
                        );
                }
                if let Some((target, key)) = &f.checked {
                    body = body
                        .with_child(primary_label(
                            s,
                            format!(
                                "Approve an encrypted copy on {}?\nRecipient key   {}",
                                lib.node_name(target),
                                key.wrapping_key
                            ),
                        ))
                        .with_child(action(s, r, "Approve replica", Action::Approve));
                } else {
                    body = body
                        .with_child(text(
                            s,
                            r,
                            "vault-recipient",
                            "Or use signed enrollment details",
                            &f.recipient,
                            |f, v| f.recipient = v,
                        ))
                        .with_child(action(s, r, "Approve signed recipient", Action::Approve));
                }
            }
        }
        Detail::Activity => {
            body = body.with_child(heading(s, "Recent activity"));
            if let Some((events, missing)) = &f.activity {
                if events.is_empty() {
                    body = body.with_child(primary_label(s, "No receipts returned."));
                }
                for e in events {
                    let when = time::OffsetDateTime::from_unix_timestamp(e.time)
                        .ok()
                        .and_then(|t| {
                            t.format(&time::format_description::well_known::Rfc3339)
                                .ok()
                        })
                        .unwrap_or_else(|| e.time.to_string());
                    body = body
                        .with_child(primary_label(
                            s,
                            format!(
                                "{} · {} · {when}",
                                operation_name(&e.operation),
                                if e.outcome == "unknown" {
                                    "Outcome unknown"
                                } else {
                                    &e.outcome
                                }
                            ),
                        ))
                        .with_child(muted_label_with_token(
                            s,
                            &format!(
                                "{} · From {} · Executed on {}",
                                e.workload,
                                lib.node_name(&e.origin),
                                lib.node_name(&e.executor)
                            ),
                            TextSize::Sm,
                        ));
                }
                for node in missing {
                    body = body.with_child(primary_label(
                        s,
                        format!("History unavailable on {}", lib.node_name(node)),
                    ));
                }
            }
            if item.owned_here {
                body = body.with_child(pass(s, r)).with_child(action(
                    s,
                    r,
                    "Load recent activity",
                    Action::Recent,
                ));
            } else {
                body = body.with_child(primary_label(
                    s,
                    "Review private audit history on the item owner.",
                ));
            }
        }
        Detail::Edit => return body.with_child(edit_panel(s, r, f, item)),
    }
    body
}
