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

pub(super) struct Panel {
    kind: TaskDelegate,
    profile: String,
    expected: Option<Id>,
    id: Id,
    target: Option<Id>,
    target_label: String,
    linked_nodes: Vec<Id>,
    status: Option<Reply>,
    active: bool,
    pending: Option<mpsc::Receiver<Result<Reply, String>>>,
    polling: bool,
    draft: Zeroizing<String>,
    error: Option<String>,
    allow_from: Vec<Id>,
}

pub(super) fn open(
    shared: &Shared,
    kind: TaskDelegate,
    profile: String,
    account: Option<sinomo_runtime::api::lm::NodeProviderAccount>,
) {
    let mut st = shared.settings_mut();
    st.native_login = Some(Panel {
        kind,
        profile,
        expected: account.as_ref().map(|a| a.id.clone()),
        id: Id::generate(),
        target: None,
        target_label: "This device".into(),
        linked_nodes: account
            .map(|a| a.nodes.into_keys().collect())
            .unwrap_or_default(),
        status: None,
        active: false,
        pending: None,
        polling: false,
        draft: Zeroizing::default(),
        error: None,
        allow_from: vec![],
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
fn close(shared: &Shared) {
    let mut st = shared.settings_mut();
    if let Some(p) = st.native_login.take()
        && p.active
    {
        let data = st.data_dir.clone();
        thread::spawn(move || {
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
            p.active = false;
            p.status = Some(Reply::SavedLocal);
            st.provider_refresh_needed = true;
            st.native_login_epoch = st.native_login_epoch.wrapping_add(1);
            return true;
        }
        Ok(Reply::Failed(e)) | Err(e) => p.error = Some(e),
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
        } else if !p.active {
            let mut nodes = vec![(None, "This device".to_string())];
            nodes.extend(
                st.module_snapshot
                    .nodes
                    .iter()
                    .filter(|n| !n.local)
                    .filter_map(|n| Some((Some(Id::new(&n.node_id).ok()?), module_node_option(n)))),
            );
            let chosen = nodes.iter().position(|(n, _)| n == &p.target).unwrap_or(0);
            let options = nodes
                .iter()
                .map(|(_, label)| label.clone())
                .collect::<Vec<_>>();
            let state = s.clone();
            body = body.with_child(inline_row(
                "Execution node",
                Select::new("native-login-node")
                    .options(options)
                    .selected(chosen)
                    .on_change(move |i, _| {
                        if let Some((node, label)) = nodes.get(i) {
                            let mut st = state.settings_mut();
                            if let Some(p) = st.native_login.as_mut() {
                                p.target = node.clone();
                                p.target_label = label.clone();
                                p.error = None;
                            }
                            st.native_login_epoch = st.native_login_epoch.wrapping_add(1);
                        }
                    }),
            ));
            for (label, existing) in [
                ("Sign in with the official CLI", false),
                ("Link an existing Sinomo CLI login", true),
            ] {
                let state = s.clone();
                body = body.with_child(sui::Button::new(label).on_press(move || {
                    let mut st = state.settings_mut();
                    let Some(p) = st.native_login.as_mut() else {
                        return;
                    };
                    p.active = true;
                    p.status = Some(Reply::Login {
                        output: "Checking CLI login…".into(),
                        next_input: 0,
                    });
                    let action = if existing {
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
                    st.native_login_epoch = st.native_login_epoch.wrapping_add(1);
                    drop(st);
                    issue(&state, action, false);
                }));
            }
            let local = st.cluster_node_id.as_ref().and_then(|id| Id::new(id).ok());
            if p.expected.is_some()
                && p.target
                    .as_ref()
                    .or(local.as_ref())
                    .is_some_and(|id| p.linked_nodes.contains(id))
            {
                let state = s.clone();
                body = body.with_child(sui::Button::new("Unlink this node").on_press(move || {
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
                }));
            }
        } else {
            body = body.with_child(muted_label(
                &s,
                format!("Execution node · {}", p.target_label),
            ));
        }
        if let Some(Reply::Login { output, .. }) = &p.status {
            body = body.with_child(primary_label(&s, output.clone()));
            if let Some(start) = output.find("https://") {
                let url = output[start..]
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                let state = s.clone();
                body = body.with_child(sui::Link::new("Open provider sign-in", url).on_open(
                    move |url| {
                        if open_external_url(url).is_err() {
                            let mut st = state.settings_mut();
                            if let Some(p) = &mut st.native_login {
                                p.error = Some("Could not open the sign-in page.".into());
                            }
                            st.native_login_epoch = st.native_login_epoch.wrapping_add(1);
                        }
                    },
                ));
            }
            if p.kind == TaskDelegate::Codex {
                body = body.with_child(muted_label(&s, "Enter the device code on the provider’s sign-in page. This window updates when you finish."));
            } else {
                let state = s.clone();
                body = body.with_child(
                    PasswordInput::new("native-provider-code")
                        .placeholder("Authorization response from the provider")
                        .value(p.draft.to_string())
                        .on_change(move |v| {
                            if let Some(p) = &mut state.settings_mut().native_login {
                                p.draft = Zeroizing::new(v);
                            }
                        }),
                );
                let state = s.clone();
                body =
                    body.with_child(sui::Button::new("Send to CLI").on_press(move || send(&state)));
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
            body = body.with_child(primary_label(
                &s,
                format!(
                    "Link this login to shared account {account}{}",
                    account_id
                        .as_ref()
                        .map(|id| format!(" ({id})"))
                        .unwrap_or_default()
                ),
            ));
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
            body = body.with_child(sui::Button::new("Link account").on_press(move || {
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
            }));
        }
        if let Some(error) = &p.error {
            body = body.with_child(primary_label(&s, error.clone()));
            if p.active {
                let state = s.clone();
                let id = p.id.clone();
                body =
                    body.with_child(sui::Button::new("Check sign-in status").on_press(move || {
                        issue(&state, Action::LoginStatus { id: id.clone() }, false)
                    }));
            }
        }
        let state = s.clone();
        WidgetPod::new(
            body.with_child(
                sui::Button::new("Close")
                    .theme_when(clone_reader(&r))
                    .on_press(move || close(&state)),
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
            button("Choose provider").click()?;
            window
                .get_by_role(sui::SemanticsRole::RadioButton)
                .with_name(provider_display_name(kind.id()))
                .click()?;
            button("Set up CLI login").click()?;
            button("Sign in with the official CLI")
                .expect()
                .to_be_visible()?;
            assert!(shared.settings().provider_editor.is_none());
            let (tx, rx) = mpsc::channel();
            {
                let mut st = shared.settings_mut();
                let panel = st.native_login.as_mut().unwrap();
                panel.active = true;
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
            shared.settings_mut().native_login.as_mut().unwrap().active = false;
            button("Close").click()?;
        }
        Ok(())
    }
}
