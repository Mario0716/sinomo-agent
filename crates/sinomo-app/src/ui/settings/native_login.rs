//! The operator interacts with the selected node's vendor CLI through the daemon.
//! Keep transient output and authorization codes out of Settings snapshots.
use super::*;
use sinomo_runtime::{
    api::{
        app::delegation::{Action, Reply},
        lm::TaskDelegate,
    },
    core::Id,
};
use zeroize::Zeroizing;

#[cfg(test)]
use std::collections::BTreeMap;

// The official device flow prints the one-time code on the line following its
// instruction. Never offer an arbitrary transcript fragment as a pairing code.
fn codex_code(output: &str) -> Option<&str> {
    let mut lines = output.lines();
    while let Some(line) = lines.next() {
        if line.to_ascii_lowercase().contains("one-time code") {
            let code = lines.next()?.trim();
            if (6..=24).contains(&code.len())
                && code
                    .bytes()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'-')
            {
                return Some(code);
            }
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    SignIn,
    LinkExisting,
    ManageAccess,
}

pub(super) struct Panel {
    kind: TaskDelegate,
    profile: String,
    expected: Option<Id>,
    id: Id,
    target: Option<Id>,
    target_label: String,
    linked_nodes: Vec<Id>,
    status: Option<Reply>,
    operation: Option<Operation>,
    pending: Option<mpsc::Receiver<Result<Reply, String>>>,
    polling: bool,
    draft: Zeroizing<String>,
    error: Option<String>,
    allow_from: Vec<Id>,
    replacing: bool,
}

pub(super) fn open(
    shared: &Shared,
    kind: TaskDelegate,
    profile: String,
    account: Option<sinomo_runtime::api::lm::NodeProviderAccount>,
) {
    let (target, target_label) = {
        let st = shared.settings();
        let local = st.cluster_node_id.as_deref().unwrap_or(&st.node_id);
        let target = account.as_ref().and_then(|a| {
            if a.nodes.keys().any(|id| id.as_str() == local) {
                None
            } else {
                a.nodes.keys().next().cloned()
            }
        });
        let names = provider_device_names(shared, &st);
        let label = target
            .as_ref()
            .map(|id| {
                names
                    .get(id.as_str())
                    .cloned()
                    .unwrap_or_else(|| format!("Node {}", short(id.as_str(), 8)))
            })
            .unwrap_or_else(|| "This device".into());
        (target, label)
    };
    let mut st = shared.settings_mut();
    st.native_login = Some(Panel {
        kind,
        profile,
        expected: account.as_ref().map(|a| a.id.clone()),
        id: Id::generate(),
        target,
        target_label,
        linked_nodes: account
            .map(|a| a.nodes.into_keys().collect())
            .unwrap_or_default(),
        status: None,
        operation: None,
        pending: None,
        polling: false,
        draft: Zeroizing::default(),
        error: None,
        allow_from: vec![],
        replacing: false,
    });
    st.native_login_epoch = st.native_login_epoch.wrapping_add(1);
}
fn issue(shared: &Shared, action: Action, delay: bool) {
    let waker = shared.borrow().waker.clone();
    let mut st = shared.settings_mut();
    let data = st.data_dir.clone();
    let Some(p) = st.native_login.as_mut() else {
        return;
    };
    if p.pending.is_some() {
        return;
    }
    let node = p.target.clone();
    let (tx, rx) = mpsc::channel();
    p.polling = matches!(action, Action::LoginStatus { .. });
    p.pending = Some(rx);
    p.error = None;
    thread::spawn(move || {
        if delay {
            thread::sleep(Duration::from_millis(400));
        }
        let _ = tx.send(sinomo_client::delegation::request(&data, node, action));
        if let Some(w) = waker {
            w.wake();
        }
    });
}
pub(super) fn close(st: &mut SettingsState) {
    if let Some(p) = st.native_login.take()
        && p.operation.is_some()
    {
        let data = st.data_dir.clone();
        thread::spawn(move || {
            if let Some(pending) = p.pending {
                let _ = pending.recv_timeout(Duration::from_secs(30));
            }
            let _ = sinomo_client::delegation::request(
                &data,
                p.target,
                Action::CancelLogin { id: p.id },
            );
        });
    }
    st.native_login_epoch = st.native_login_epoch.wrapping_add(1);
}
pub(super) fn pump(shared: &Shared) -> bool {
    let mut st = shared.settings_mut_unpublished();
    let Some(p) = st.native_login.as_mut() else {
        return false;
    };
    let Some(rx) = p.pending.as_ref() else {
        return false;
    };
    let result = match rx.try_recv() {
        Ok(r) => r,
        Err(mpsc::TryRecvError::Empty) => return false,
        Err(_) => Err("Sign-in connection closed.".into()),
    };
    p.pending = None;
    let old = p.status.clone();
    match result {
        Ok(Reply::Linked { .. } | Reply::Ready) => {
            st.provider_refresh_needed = true;
            st.provider_add_open = false;
            st.native_login = None;
            st.native_login_epoch = st.native_login_epoch.wrapping_add(1);
            return true;
        }
        Ok(Reply::SavedLocal) => {
            p.operation = None;
            p.status = Some(Reply::SavedLocal);
            st.provider_refresh_needed = true;
            st.native_login_epoch = st.native_login_epoch.wrapping_add(1);
            return true;
        }
        Ok(Reply::Failed(e)) => {
            p.error = Some(e);
            p.operation = None;
            p.status = None;
            p.id = Id::generate();
            p.draft = Zeroizing::default();
            p.replacing = false;
        }
        Err(e) => p.error = Some(e),
        Ok(reply) => {
            if let Reply::Confirm { allowed, .. } = &reply {
                p.allow_from = allowed.clone();
            }
            p.status = Some(reply);
        }
    }
    let poll = p.error.is_none() && matches!(p.status, Some(Reply::Login { .. }));
    let changed = p.error.is_some() || p.status != old;
    let id = p.id.clone();
    if changed {
        st.native_login_epoch = st.native_login_epoch.wrapping_add(1);
    }
    drop(st);
    if poll {
        issue(shared, Action::LoginStatus { id }, true);
    }
    changed
}
fn send(shared: &Shared) {
    let mut st = shared.settings_mut();
    let Some(p) = st.native_login.as_mut() else {
        return;
    };
    let Some(Reply::Login { next_input, .. }) = &p.status else {
        return;
    };
    if p.draft.is_empty() || (p.pending.is_some() && !p.polling) {
        return;
    }
    // Polls are observational and may be superseded by a user operation.
    p.pending = None;
    let action = Action::LoginInput {
        id: p.id.clone(),
        sequence: *next_input,
        input: std::mem::take(&mut *p.draft),
    };
    st.native_login_epoch = st.native_login_epoch.wrapping_add(1);
    drop(st);
    issue(shared, action, false);
}
fn begin(shared: &Shared, operation: Operation) {
    let action = {
        let mut st = shared.settings_mut();
        let Some(p) = st.native_login.as_mut() else {
            return;
        };
        if p.pending.is_some() {
            return;
        }
        let action = if operation == Operation::ManageAccess {
            let Some(account_id) = p.expected.clone() else {
                return;
            };
            Action::ManageAccess {
                id: p.id.clone(),
                provider: p.kind,
                account: p.profile.clone(),
                account_id,
            }
        } else if operation == Operation::SignIn && p.replacing {
            let Some(account_id) = p.expected.clone() else {
                return;
            };
            Action::ReplaceLogin {
                id: p.id.clone(),
                provider: p.kind,
                account: p.profile.clone(),
                account_id,
            }
        } else if operation == Operation::LinkExisting {
            Action::UseLogin {
                id: p.id.clone(),
                provider: p.kind,
                profile: p.profile.clone(),
                account_id: p.expected.clone(),
            }
        } else {
            Action::Login {
                id: p.id.clone(),
                provider: p.kind,
                profile: p.profile.clone(),
                account_id: p.expected.clone(),
            }
        };
        p.operation = Some(operation);
        p.status = Some(Reply::Login {
            output: "Checking CLI login…".into(),
            next_input: 0,
        });
        st.native_login_epoch = st.native_login_epoch.wrapping_add(1);
        action
    };
    issue(shared, action, false);
}

pub(super) fn view(shared: &Shared, reader: &ThemeReader) -> impl Widget + use<> {
    let revision = settings_projection(shared, "native provider sign-in", |s| s.native_login_epoch);
    let s = shared.clone();
    let r = reader.clone();
    RebuildOnChange::key_from(revision, move |_| {
        let st = s.settings();
        let Some(p) = st.native_login.as_ref() else {
            return WidgetPod::new(SizedBox::new());
        };
        let title = format!("{} · {}", provider_display_name(p.kind.id()), p.profile);
        let mut body = FieldGroup::new()
            .gap(10.)
            .fill_width(true)
            .max_width(700.)
            .with_child(primary_label(&s, title));
        if p.status == Some(Reply::SavedLocal) {
            body = body.with_child(primary_label(
                &s,
                "Signed in on this device. Create or join a cluster to link this login.",
            ));
        } else if p.operation.is_none() {
            let mut nodes = vec![(None, "This device".to_string())];
            let mut names = provider_device_names(&s, &st);
            for node in &p.linked_nodes {
                names
                    .entry(node.to_string())
                    .or_insert_with(|| format!("Node {}", short(node.as_str(), 8)));
            }
            for node in &st.module_snapshot.nodes {
                names
                    .entry(node.node_id.clone())
                    .or_insert_with(|| format!("Node {}", short(&node.node_id, 8)));
            }
            for (id, name) in names {
                if st.cluster_node_id.as_deref().unwrap_or(&st.node_id) != id
                    && !st
                        .module_snapshot
                        .nodes
                        .iter()
                        .any(|n| n.local && n.node_id == id)
                    && let Ok(id) = Id::new(&id)
                {
                    nodes.push((Some(id), name));
                }
            }
            let chosen = nodes.iter().position(|(n, _)| n == &p.target).unwrap_or(0);
            let options = nodes
                .iter()
                .map(|(_, label)| label.clone())
                .collect::<Vec<_>>();
            let state = s.clone();
            body = body.with_child(
                inline_row(
                    "Execution node",
                    Select::new("native-login-node")
                        .theme_when(clone_reader(&r))
                        .options(options)
                        .selected(chosen)
                        .on_change(move |i, _| {
                            if let Some((node, label)) = nodes.get(i) {
                                let mut st = state.settings_mut();
                                if let Some(p) = st.native_login.as_mut() {
                                    p.replacing = false;
                                    p.target = node.clone();
                                    p.target_label = label.clone();
                                    p.error = None;
                                }
                                st.native_login_epoch = st.native_login_epoch.wrapping_add(1);
                            }
                        }),
                )
                .theme_when(clone_reader(&r)),
            );
            let local = Id::new(st.cluster_node_id.as_deref().unwrap_or(&st.node_id)).ok();
            let linked = p.expected.is_some()
                && p.target
                    .as_ref()
                    .or(local.as_ref())
                    .is_some_and(|id| p.linked_nodes.contains(id));
            if linked && p.replacing {
                body=body.with_child(muted_label(&s, "Your current login can run tasks until you finish signing in and link its replacement."));
            }
            let state = s.clone();
            let manage = linked && !p.replacing;
            let primary = if manage {
                "Manage access"
            } else if linked {
                "Continue to sign-in"
            } else {
                "Sign in with the official CLI"
            };
            body = body.with_child(
                sui::Button::new(primary)
                    .theme_when(clone_reader(&r))
                    .primary_action()
                    .on_press(move || {
                        begin(
                            &state,
                            if manage {
                                Operation::ManageAccess
                            } else {
                                Operation::SignIn
                            },
                        )
                    }),
            );
            if !linked || p.replacing {
                let state = s.clone();
                body = body.with_child(
                    sui::Button::new("Link an existing Sinomo CLI login")
                        .theme_when(clone_reader(&r))
                        .on_press(move || begin(&state, Operation::LinkExisting)),
                );
            }
            if linked {
                let state = s.clone();
                let label = if p.replacing { "Back" } else { "Replace login" };
                body = body.with_child(
                    sui::Button::new(label)
                        .theme_when(clone_reader(&r))
                        .on_press(move || {
                            let mut st = state.settings_mut();
                            if let Some(p) = &mut st.native_login {
                                p.replacing = !p.replacing;
                            }
                            st.native_login_epoch = st.native_login_epoch.wrapping_add(1);
                        }),
                );
            }
            if linked && !p.replacing {
                let state = s.clone();
                body = body.with_child(
                    sui::Button::new("Unlink this node")
                        .theme_when(clone_reader(&r))
                        .on_press(move || {
                            let action = {
                                let st = state.settings();
                                let Some(p) = &st.native_login else { return };
                                Action::Unlink {
                                    provider: p.kind,
                                    account: p.profile.clone(),
                                    account_id: p.expected.clone().unwrap(),
                                }
                            };
                            issue(&state, action, false);
                        }),
                );
            }
        } else {
            body = body.with_child(muted_label(
                &s,
                format!("Execution node · {}", p.target_label),
            ));
        }
        if matches!(p.status, Some(Reply::Login { .. }))
            && p.operation != Some(Operation::SignIn)
            && p.error.is_none()
        {
            let status = if p.operation == Some(Operation::ManageAccess) {
                "Loading device access…"
            } else {
                "Checking the saved login…"
            };
            body = body.with_child(muted_label(&s, status));
        }
        if let Some(Reply::Login { output, .. }) = &p.status
            && p.operation == Some(Operation::SignIn)
        {
            let code = (p.kind == TaskDelegate::Codex)
                .then(|| codex_code(output))
                .flatten();
            if let Some(code) = code {
                body = body
                    .with_child(primary_label(&s, "Device code"))
                    .with_child(device_login_code_control(&s, &r, code.into()));
            } else {
                body = body.with_child(primary_label(&s, output.clone()));
            }
            if let Some(start) = output.find("https://") {
                let url = output[start..]
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                let state = s.clone();
                body = body.with_child(
                    sui::Link::new("Open provider sign-in", url)
                        .theme_when(clone_reader(&r))
                        .on_open(move |url| {
                            if open_external_url(url).is_err() {
                                let mut st = state.settings_mut();
                                if let Some(p) = &mut st.native_login {
                                    p.error = Some("Could not open the sign-in page.".into());
                                }
                                st.native_login_epoch = st.native_login_epoch.wrapping_add(1);
                            }
                        }),
                );
            }
            if p.kind == TaskDelegate::Codex {
                body = body.with_child(muted_label(&s, "Enter the device code on the provider’s sign-in page. This window updates when you finish."));
            } else {
                let state = s.clone();
                body = body.with_child(
                    PasswordInput::new("native-provider-code")
                        .theme_when(clone_reader(&r))
                        .placeholder("Authorization response from the provider")
                        .value(p.draft.to_string())
                        .on_change(move |v| {
                            if let Some(p) = &mut state.settings_mut().native_login {
                                p.draft = Zeroizing::new(v);
                            }
                        }),
                );
                let state = s.clone();
                body = body.with_child(
                    sui::Button::new("Send to CLI")
                        .theme_when(clone_reader(&r))
                        .primary_action()
                        .on_press(move || send(&state)),
                );
            }
        }
        if let Some(Reply::Confirm {
            identity_observed,
            account,
            account_id,
            ..
        }) = &p.status
        {
            if !identity_observed {
                body=body.with_child(muted_label(&s,"The CLI did not report an account identity. Confirm the shared account name before linking."));
            }
            let title = if p.operation == Some(Operation::ManageAccess) {
                format!("Device access to {account}")
            } else {
                format!("Link this login to {account}")
            };
            body = body.with_child(primary_label(&s, title));
            if let Some(id) = account_id {
                body = body.with_child(onboarding_disclosure(
                    &r,
                    "Account details",
                    muted_label(&s, format!("Shared account ID · {id}")),
                ));
            }
            for node in &st.module_snapshot.nodes {
                let Ok(id) = Id::new(&node.node_id) else {
                    continue;
                };
                if p.target.as_ref() == Some(&id) || (p.target.is_none() && node.local) {
                    continue;
                }
                let state = s.clone();
                body = body.with_child(
                    Switch::new(format!("Allow tasks from {}", node.display_name))
                        .theme_when(clone_reader(&r))
                        .checked(p.allow_from.contains(&id))
                        .on_change(move |b| {
                            if let Some(p) = &mut state.settings_mut().native_login {
                                p.allow_from.retain(|n| n != &id);
                                if b {
                                    p.allow_from.push(id.clone());
                                }
                            }
                        }),
                );
            }
            let state = s.clone();
            let id = p.id.clone();
            let account_id = account_id.clone();
            body = body.with_child(
                sui::Button::new(if p.operation == Some(Operation::ManageAccess) {
                    "Save access"
                } else {
                    "Link account"
                })
                .theme_when(clone_reader(&r))
                .primary_action()
                .on_press(move || {
                    let allow_from = state
                        .settings()
                        .native_login
                        .as_ref()
                        .map(|p| p.allow_from.clone())
                        .unwrap_or_default();
                    issue(
                        &state,
                        Action::Link {
                            id: id.clone(),
                            account_id: account_id.clone(),
                            allow_from,
                        },
                        false,
                    );
                }),
            );
        }
        if let Some(error) = &p.error {
            body = body.with_child(primary_label(&s, error.clone()));
            if p.operation.is_some() {
                let state = s.clone();
                let id = p.id.clone();
                body = body.with_child(
                    sui::Button::new("Check sign-in status")
                        .theme_when(clone_reader(&r))
                        .on_press(move || {
                            issue(&state, Action::LoginStatus { id: id.clone() }, false)
                        }),
                );
            }
        }
        let state = s.clone();
        WidgetPod::new(
            body.with_child(
                sui::Button::new(if p.operation == Some(Operation::SignIn) {
                    "Cancel sign-in"
                } else {
                    "Close"
                })
                .theme_when(clone_reader(&r))
                .on_press(move || close(&mut state.settings_mut())),
            ),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppState;
    #[test]
    fn delegate_accounts_open_native_login_without_opening_the_oauth_editor() -> sui::Result<()> {
        let root = tempfile::tempdir().unwrap();
        let shared = Shared::new(AppState::ready(Backend::local_fallback_for_data_dir(
            SinomoDataDir::new(root.path()),
        )));
        shared.set_active_tab(Tab::Settings);
        shared.settings_mut().open_provider_add();
        let reader: ThemeReader = {
            let s = shared.clone();
            Rc::new(move || settings_control_theme(&s, ControlSize::Small))
        };
        let runtime = sui::Application::new()
            .window(
                sui::WindowBuilder::new()
                    .initial_size(Size::new(760., 850.))
                    .root(section_providers(&shared, &reader)),
            )
            .build()?;
        let app = sui_testing::TestApp::from_runtime(runtime)?;
        let window = app.main_window()?;
        window
            .root()
            .dispatch_event(sui::Event::Window(sui::WindowEvent::Resized(Size::new(
                760., 850.,
            ))))?;
        app.run_until_idle()?;
        let button = |name: &str| {
            window
                .get_by_role(sui::SemanticsRole::Button)
                .with_name(name)
        };
        for kind in [
            TaskDelegate::ClaudeCode,
            TaskDelegate::Antigravity,
            TaskDelegate::Codex,
        ] {
            if shared.settings().provider_add_provider_index.is_some() {
                button("Choose provider").click()?;
            }
            window
                .get_by_role(sui::SemanticsRole::RadioButton)
                .with_name(provider_display_name(kind.id()))
                .click()?;
            button("Set up CLI login").click()?;
            button("Sign in with the official CLI")
                .expect()
                .to_be_visible()?;
            assert!(shared.settings().provider_editor.is_none());
            if kind == TaskDelegate::Codex {
                let mut st = shared.settings_mut();
                let panel = st.native_login.as_mut().unwrap();
                panel.operation = Some(Operation::SignIn);
                panel.status=Some(Reply::Login{output:"Open https://example.test/device\n2. Enter this one-time code (expires in 15 minutes)\n   ABCD-1234\n".into(),next_input:0});
                st.native_login_epoch = st.native_login_epoch.wrapping_add(1);
                drop(st);
                app.run_until_idle()?;
                window
                    .get_by_role(sui::SemanticsRole::TextInput)
                    .with_name("provider-device-login-code")
                    .expect()
                    .to_have_value("ABCD-1234")?;
                button("Copy pairing code").expect().to_be_visible()?;
                button("Cancel sign-in").expect().to_be_visible()?;
            }
            let (tx, rx) = mpsc::channel();
            {
                let mut st = shared.settings_mut();
                let panel = st.native_login.as_mut().unwrap();
                panel.operation = Some(Operation::SignIn);
                panel.pending = Some(rx);
            }
            tx.send(Ok(Reply::Confirm {
                identity_observed: false,
                allowed: vec![],
                account: "work".into(),
                account_id: Some(Id::generate()),
            }))
            .unwrap();
            assert!(pump(&shared));
            drop(shared.settings_mut());
            app.run_until_idle()?;
            button("Link account").expect().to_be_visible()?;
            button("Cancel sign-in").click()?;
        }
        let node = Id::generate();
        let binding = Id::generate();
        let account = sinomo_runtime::api::lm::NodeProviderAccount {
            id: Id::generate(),
            identity_hint: None,
            nodes: BTreeMap::from([(
                node.clone(),
                sinomo_runtime::api::lm::ProviderLoginLocation {
                    binding: binding.clone(),
                    member_key: "fixture".into(),
                    identity_observed: true,
                },
            )]),
        };
        shared.settings_mut().module_snapshot.nodes.push(
            crate::backend::modules::ModuleConfigNodeSummary {
                node_id: node.to_string(),
                display_name: "Desk".into(),
                availability: "online".into(),
                local: false,
            },
        );
        open(
            &shared,
            TaskDelegate::Codex,
            "work".into(),
            Some(account.clone()),
        );
        app.run_until_idle()?;
        button("Manage access").expect().to_be_visible()?;
        assert_eq!(button("Sign in with the official CLI").count()?, 0);
        button("Replace login").click()?;
        button("Continue to sign-in").expect().to_be_visible()?;
        button("Back").click()?;
        button("Manage access").expect().to_be_visible()?;

        let config = shared.settings().config.clone();
        add_provider_account(
            config.as_ref(),
            "openai",
            "work",
            &sinomo_runtime::api::vault::ItemRef {
                item: Id::generate(),
                owner_key: [1; 32],
            }
            .encode(),
            "",
            "",
        )
        .unwrap();
        let mut form = crate::backend::config::provider_forms(config.as_ref())
            .pop()
            .unwrap();
        form.provider = TaskDelegate::Codex.id().into();
        form.node_account = Some(account);
        form.enabled = true;
        form.signed_in = true;
        form.chat_default_model = None;
        assert_eq!(
            provider_chat_default_summary(std::slice::from_ref(&form)),
            "No chat provider configured"
        );
        assert_eq!(provider_ready_count(std::slice::from_ref(&form)), 0);
        let names = BTreeMap::from([(node.to_string(), "Desk".into())]);
        assert_eq!(
            provider_availability::label(&form, &BTreeMap::new(), &names, "local"),
            "Checking task availability…"
        );
        assert_eq!(
            provider_availability::label(
                &form,
                &BTreeMap::from([(binding, true)]),
                &names,
                "local"
            ),
            "Available on Desk"
        );
        Ok(())
    }
}
