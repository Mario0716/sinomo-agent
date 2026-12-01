//! Account setup stays in Providers. Private values and library labels live only
//! for this visit to the protected connection form.
use super::*;
use sinomo_runtime::api::vault::{
    self, ItemRef, OperatorCommand, SecretValue,
    provider::{AccountExpectation, ProviderAccountTarget, ProviderCredential},
};
use zeroize::Zeroizing;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    NewKey,
    Saved,
    SignIn,
}
struct Choice {
    reference: ItemRef,
    revision: u64,
    label: String,
}
pub(super) struct Editor {
    _private: std::fs::File,
    target: ProviderAccountTarget,
    mode: Mode,
    key: Zeroizing<String>,
    login: Option<sinomo_lm::ClaudePkceLogin>,
    passphrase: Zeroizing<String>,
    choices: Option<Vec<Choice>>,
    selection: Option<usize>,
    scopes: Vec<(String, String)>,
    error: Option<String>,
}
pub(super) struct Choices(Vec<Choice>);
fn claude() -> sinomo_lm::ClaudeProvider {
    sinomo_lm::ClaudeProvider::new(sinomo_lm::ClaudeConfig {
        credentials_path: None,
        ..Default::default()
    })
}
pub(super) enum Input {
    Credential(ProviderCredential),
    Authorization {
        login: sinomo_lm::ClaudePkceLogin,
        code: SecretValue,
    },
}
pub(super) enum Request {
    List {
        target: ProviderAccountTarget,
        passphrase: SecretValue,
    },
    Connect {
        target: ProviderAccountTarget,
        input: Input,
        passphrase: SecretValue,
    },
}
impl Request {
    pub(super) fn execute(self, backend: &Backend) -> SettingsOperationPayload {
        match self {
            Self::List { target, passphrase } => {
                SettingsOperationPayload::ProviderChoices((|| {
                    let scopes = sinomo_lm::vault::provider_connection_scopes(&target)?;
                    let reply = sinomo_client::vault::manage(
                        &backend.data_dir,
                        passphrase,
                        OperatorCommand::Library,
                    )?;
                    let node = reply.node.ok_or("Local holder unavailable.")?;
                    let recipient = reply.recipient.ok_or("Local enrollment unavailable.")?;
                    let grants = vault::provider_use_grants(&node, &recipient.member_key, scopes);
                    let config = sinomo_lm::vault::provider_configuration(&backend.data_dir)
                        .map_err(|_| "Could not verify current provider bindings.")?
                        .0;
                    let prefix = format!("provider.{}.", target.provider);
                    let mut choices = Vec::new();
                    for i in reply.items {
                        if !vault::provider::compatible(&target.provider, &i.kind)
                            || i.grants.iter().any(|g| {
                                g.operation.starts_with("provider.")
                                    && !g.operation.starts_with(&prefix)
                            })
                        {
                            continue;
                        }
                        let encoded = i.reference.encode();
                        if config.accounts.iter().any(|a| {
                            a.credential_ref.as_ref() == Some(&encoded)
                                && sinomo_runtime::api::lm::normalize_model_provider(&a.provider)
                                    .as_deref()
                                    != Some(&target.provider)
                        }) {
                            continue;
                        }
                        if !i.owned_here && !grants.iter().all(|g| i.grants.contains(g)) {
                            continue;
                        }
                        choices.push(Choice {
                            reference: i.reference,
                            revision: i.revision,
                            label: i.label,
                        });
                    }
                    choices.sort_by_cached_key(|c| (c.label.to_lowercase(), c.reference.encode()));
                    Ok(Choices(choices))
                })())
            }
            Self::Connect {
                target,
                input,
                passphrase,
            } => SettingsOperationPayload::Providers((|| {
                let scopes = sinomo_lm::vault::provider_connection_scopes(&target)?;
                let new = matches!(target.expected, AccountExpectation::New);
                let (provider, account) = (target.provider.clone(), target.account.clone());
                let credential = match input {
                    Input::Credential(credential) => credential,
                    Input::Authorization { login, code } => {
                        let _private = sinomo_client::vault::private_entry(&backend.data_dir)?;
                        sinomo_client::vault::manage(
                            &backend.data_dir,
                            SecretValue::new(passphrase.expose_secret().into()),
                            OperatorCommand::Identity,
                        )?;
                        let tokens = claude()
                            .exchange_pkce_login(&login, code.expose_secret())
                            .map_err(|_| "Provider authorization failed. Start sign-in again.")?;
                        ProviderCredential::New(SecretValue::new(
                            serde_json::to_string(&tokens)
                                .map_err(|_| "Invalid provider authorization.")?,
                        ))
                    }
                };
                sinomo_client::vault::manage(
                    &backend.data_dir,
                    passphrase,
                    OperatorCommand::ConnectProvider {
                        target,
                        scopes,
                        credential,
                    },
                )?;
                let refresh_error = |e: String| {
                    format!("Credential connected. Refresh Providers to reload the account. {e}")
                };
                mark_provider_health_stale(backend.config.as_ref(), &provider, &account)
                    .map_err(&refresh_error)?;
                let effect = if new {
                    ProviderOperationEffect::Added {
                        provider,
                        account,
                        uses_device_login: false,
                    }
                } else {
                    ProviderOperationEffect::Updated {
                        provider,
                        account,
                        message: "Provider credential connected".into(),
                        saved_draft: None,
                        invalidates_health: true,
                    }
                };
                provider_operation_success(backend, effect).map_err(refresh_error)
            })()),
        }
    }
}
impl SettingsState {
    fn start_provider_editor(&mut self, target: ProviderAccountTarget, mode: Mode) {
        let result: Result<Editor, String> = (|| {
            if !self.selected_settings_node_is_local() {
                return Err("Connect credentials from the enrolled local device.".into());
            }
            if matches!(target.expected, AccountExpectation::New)
                && self
                    .provider_forms
                    .iter()
                    .any(|f| f.provider == target.provider && f.account == target.account)
            {
                return Err("An account with that name already exists.".into());
            }
            let private = sinomo_client::vault::private_entry(&self.data_dir)?;
            let scopes = sinomo_lm::vault::provider_connection_scopes(&target)?;
            let login = if mode == Mode::SignIn && target.provider == "claude" {
                Some(
                    claude()
                        .begin_pkce_login()
                        .map_err(|_| "Could not start Claude sign-in.")?,
                )
            } else {
                None
            };
            Ok(Editor {
                _private: private,
                target,
                mode,
                login,
                key: Default::default(),
                passphrase: Default::default(),
                choices: None,
                selection: None,
                scopes,
                error: None,
            })
        })();
        match result {
            Ok(editor) => {
                self.provider_editor = Some(editor);
                self.provider_add_error = None;
                self.provider_action_error = None;
            }
            Err(e) => {
                self.provider_add_error = Some(e.clone());
                self.provider_action_error = Some(e);
            }
        }
        self.provider_editor_epoch = self.provider_editor_epoch.wrapping_add(1);
    }
    pub(crate) fn provider_editor_active(&self) -> bool {
        self.provider_editor.is_some()
    }
    pub(crate) fn close_provider_editor(&mut self) {
        self.provider_editor = None;
        self.pending_operations
            .remove(&SettingsOperationScope::ProviderCredentials);
        self.provider_editor_epoch = self.provider_editor_epoch.wrapping_add(1);
    }
    pub(super) fn pick_for_new_account(&mut self, mode: Mode) {
        let target = ProviderAccountTarget {
            provider: self.provider_add_provider().into(),
            account: sinomo_runtime::api::lm::normalize_provider_account_name(Some(
                &self.provider_add_account,
            )),
            base: trimmed(&self.provider_add_base_url),
            model: trimmed(&self.provider_add_model),
            expected: AccountExpectation::New,
        };
        self.start_provider_editor(target, mode);
    }
    pub(super) fn edit_credential(&mut self, index: usize, mode: Mode) {
        let Some(f) = self.provider_forms.get(index) else {
            return;
        };
        let target = ProviderAccountTarget {
            provider: f.provider.clone(),
            account: f.account.clone(),
            base: trimmed(&f.api_base_url),
            model: trimmed(&f.default_model),
            expected: AccountExpectation::Existing {
                reference: f.credential_ref.clone(),
            },
        };
        self.start_provider_editor(target, mode);
    }
    pub(super) fn install_choices(&mut self, reply: Result<Choices, String>) {
        if let Some(e) = &mut self.provider_editor {
            match reply {
                Ok(Choices(rows)) => {
                    e.error = None;
                    e.selection = None;
                    e.choices = Some(rows);
                }
                Err(error) => e.error = Some(error),
            }
            self.provider_editor_epoch = self.provider_editor_epoch.wrapping_add(1);
        }
    }
    pub(super) fn open_used_account(&mut self, provider: &str, account: &str) {
        self.open(SettingsSection::Providers);
        self.close_provider_add();
        let key = provider_account_key(provider, account);
        self.provider_detail_expanded = vec![key];
    }
    pub(super) fn manage_linked_item(&mut self, index: usize) {
        let Some(r) = self
            .provider_forms
            .get(index)
            .and_then(|f| f.credential_ref.as_deref())
            .and_then(ItemRef::parse)
        else {
            return;
        };
        self.open(SettingsSection::Credentials);
        self.credentials.request_item(r);
    }
}
fn trimmed(value: &str) -> Option<String> {
    let s = value.trim();
    (!s.is_empty()).then(|| s.to_owned())
}
fn run(s: &Shared, load: bool) {
    let request = {
        let mut st = s.settings_mut();
        if st.domain_pending(SettingsOperationDomain::Providers) {
            return;
        }
        let Some(e) = &mut st.provider_editor else {
            return;
        };
        let task = (|| {
            if e.passphrase.is_empty() {
                return Err("Enter the local vault passphrase.".into());
            }
            let target = e.target.clone();
            if load {
                return Ok(Request::List {
                    target,
                    passphrase: SecretValue::new(e.passphrase.to_string()),
                });
            }
            let input = match e.mode {
                Mode::Saved => {
                    let c = e
                        .selection
                        .and_then(|i| e.choices.as_ref()?.get(i))
                        .ok_or("Choose a saved credential.")?;
                    Input::Credential(ProviderCredential::Saved {
                        reference: c.reference.clone(),
                        revision: c.revision,
                    })
                }
                Mode::NewKey => {
                    if e.key.trim().is_empty() {
                        return Err("Enter an API key.".into());
                    }
                    Input::Credential(ProviderCredential::New(SecretValue::new(std::mem::take(
                        &mut *e.key,
                    ))))
                }
                Mode::SignIn => {
                    if e.key.trim().is_empty() {
                        return Err("Enter the authorization code from Claude.".into());
                    }
                    Input::Authorization {
                        login: e.login.clone().ok_or("Start sign-in again.")?,
                        code: SecretValue::new(std::mem::take(&mut *e.key)),
                    }
                }
            };
            Ok(Request::Connect {
                target,
                input,
                passphrase: SecretValue::new(std::mem::take(&mut *e.passphrase)),
            })
        })();
        e.error = task.as_ref().err().cloned();
        st.provider_editor_epoch = st.provider_editor_epoch.wrapping_add(1);
        match task {
            Ok(q) => q,
            Err(_) => return,
        }
    };
    queue_settings_operation(
        s,
        SettingsOperationScope::ProviderCredentials,
        SettingsOperation::ProviderCredentials(request),
    );
}
pub(super) fn view(s: &Shared, r: &ThemeReader) -> impl Widget + use<> {
    let enabled = settings_projection(s, "provider credential form", |snapshot| {
        (
            snapshot.provider_editor_epoch,
            snapshot.providers.pending,
            snapshot.provider_editor_open,
        )
    });
    let s = s.clone();
    let r = r.clone();
    RebuildOnChange::key_from(enabled, move |(_, pending, open)| {
        let settings = s.settings();
        let Some(e) = settings.provider_editor.as_ref().filter(|_| *open) else {
            return WidgetPod::new(Label::new(""));
        };
        let name = provider_display_name(&e.target.provider);
        let mut body = FieldGroup::new()
            .gap(10.0)
            .fill_width(true)
            .max_width(650.0)
            .with_child(section_label(
                &s,
                format!("{} · {}", name, e.target.account),
            ))
            .with_child(primary_label(
                &s,
                match e.mode {
                    Mode::NewKey => "Connect a new API key",
                    Mode::Saved => "Choose a saved credential",
                    Mode::SignIn => "Connect your subscription",
                },
            ));
        if let Some(error) = &e.error {
            body = body.with_child(primary_label(&s, error.clone()));
        }
        if *pending {
            return WidgetPod::new(body.with_child(muted_label(&s, "Working…")));
        }
        if e.mode == Mode::Saved {
            if let Some(rows) = &e.choices {
                if rows.is_empty() {
                    body = body.with_child(muted_label(
                        &s,
                        "No compatible credentials are available on this device.",
                    ));
                } else {
                    let s = s.clone();
                    let options = rows
                        .iter()
                        .map(|c| credentials::display_id(&c.label, &c.reference.item))
                        .collect::<Vec<_>>();
                    body = body.with_child(
                        Select::new("Saved provider credential")
                            .placeholder("Choose a credential…")
                            .options(options)
                            .selected(e.selection)
                            .theme_when(clone_reader(&r))
                            .on_change(move |i, _| {
                                let mut st = s.settings_mut();
                                if let Some(e) = &mut st.provider_editor {
                                    e.selection = Some(i);
                                    e.error = None;
                                }
                            }),
                    );
                }
            }
        } else if e.mode == Mode::NewKey || e.login.is_some() {
            if let Some(login) = &e.login {
                let state = s.clone();
                body = body.with_child(
                    sui::Link::new("Open Claude sign-in", login.authorization_url.clone())
                        .theme_when(clone_reader(&r))
                        .on_open(move |url| {
                            if open_external_url(url).is_err() {
                                state.settings_mut().install_choices(Err(
                                    "Could not open the sign-in page.".into(),
                                ));
                            }
                        }),
                );
            }
            let state = s.clone();
            body = body.with_child(
                PasswordInput::new("provider-private-key")
                    .placeholder(if e.login.is_some() {
                        "Authorization code with state"
                    } else {
                        "API key"
                    })
                    .value(e.key.to_string())
                    .theme_when(clone_reader(&r))
                    .on_change(move |v| {
                        if let Some(e) = &mut state.settings_mut().provider_editor {
                            e.key = Zeroizing::new(v)
                        }
                    }),
            );
        }
        let load = e.mode == Mode::Saved && e.choices.is_none();
        if !load {
            body = body.with_child(primary_label(
                &s,
                "Allow the model service and foreground provider client to use this credential from this device",
            ));
            for (op, url) in &e.scopes {
                body = body.with_child(muted_label(
                    &s,
                    format!("{} · {url}", credentials::operation_name(op)),
                ));
            }
        }
        let state = s.clone();
        body = body.with_child(
            PasswordInput::new("provider-credential-passphrase")
                .value(e.passphrase.to_string())
                .placeholder("Local vault passphrase")
                .theme_when(clone_reader(&r))
                .on_change(move |v| {
                    if let Some(e) = &mut state.settings_mut().provider_editor {
                        e.passphrase = Zeroizing::new(v)
                    }
                }),
        );
        let device = e.mode == Mode::SignIn && e.login.is_none();
        let target = e.target.clone();
        let state = s.clone();
        let confirm = sui::Button::new(if load {
            "Load saved credentials"
        } else if device {
            "Start sign-in"
        } else {
            "Connect credential"
        })
        .appearance(sui::ButtonAppearance::Filled)
        .tone(SemanticTone::Accent)
        .theme_when(clone_reader(&r))
        .on_press(move || {
            if !device {
                return run(&state, load);
            }
            let waker = state.borrow().waker.clone();
            let mut st = state.settings_mut();
            let Some(e) = &mut st.provider_editor else {
                return;
            };
            if e.passphrase.is_empty() {
                e.error = Some("Enter the local vault passphrase.".into());
                st.provider_editor_epoch = st.provider_editor_epoch.wrapping_add(1);
                return;
            }
            let pass = SecretValue::new(std::mem::take(&mut *e.passphrase));
            st.close_provider_editor();
            st.begin_device_login(target.clone(), pass, waker);
        });
        let state = s.clone();
        WidgetPod::new(
            body.with_child(
                Flex::horizontal()
                    .wrap(FlexWrap::Wrap)
                    .gap(8.0)
                    .with_child(
                        sui::Button::new("Cancel")
                            .theme_when(clone_reader(&r))
                            .on_press(move || state.settings_mut().close_provider_editor()),
                    )
                    .with_child(confirm),
            ),
        )
    })
}
fn section_label(s: &Shared, title: String) -> Label {
    let theme = s.clone();
    primary_label(s, title).text_style_when(move || {
        let mut style = body_text_style(&theme, TextSize::Lg);
        style.weight = FontWeight::SEMIBOLD;
        style
    })
}
pub(super) fn buttons(s: &Shared, r: &ThemeReader, index: usize, form: &ProviderForm) -> Flex {
    let st = s.clone();
    let mode = if form.uses_device_login || form.provider == "claude" {
        Mode::SignIn
    } else {
        Mode::NewKey
    };
    let label = if form.uses_device_login || form.provider == "claude" {
        "Sign in or reconnect"
    } else {
        "Enter a new API key"
    };
    let button = |text: &str| sui::Button::new(text.to_owned()).theme_when(clone_reader(r));
    let picker = s.clone();
    let mut row = Flex::horizontal()
        .wrap(FlexWrap::Wrap)
        .gap(8.0)
        .with_child(button(label).on_press(move || st.settings_mut().edit_credential(index, mode)))
        .with_child(
            button("Choose saved credential")
                .on_press(move || picker.settings_mut().edit_credential(index, Mode::Saved)),
        );
    if form.credential_ref.is_some()
        && form.binding_status != Some(vault::provider::BindingStatus::Missing)
    {
        let link = s.clone();
        row = row.with_child(
            button("Manage in Credentials")
                .on_press(move || link.settings_mut().manage_linked_item(index)),
        );
    }
    row
}

pub(super) fn new_saved_button(s: &Shared, r: &ThemeReader) -> sui::Button {
    let s = s.clone();
    sui::Button::new("Choose saved credential")
        .theme_when(clone_reader(r))
        .on_press(move || s.settings_mut().pick_for_new_account(Mode::Saved))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppState;

    #[test]
    fn picker_hides_private_choices_until_opened_and_discards_them_on_exit() -> sui::Result<()> {
        let shared = Shared::new(AppState::ready(Backend::local_fallback()));
        shared.borrow_mut().active_tab = Tab::Settings;
        shared.settings_mut().open_provider_add();
        let reader: ThemeReader = {
            let s = shared.clone();
            Rc::new(move || settings_control_theme(&s, ControlSize::Small))
        };
        let runtime = sui::Application::new()
            .window(
                sui::WindowBuilder::new()
                    .initial_size(Size::new(950., 900.))
                    .root(section_providers(&shared, &reader)),
            )
            .build()?;
        let app = sui_testing::TestApp::from_runtime(runtime)?;
        let window = app.main_window()?;
        let button = |name: &str| {
            window
                .get_by_role(sui::SemanticsRole::Button)
                .with_name(name)
        };
        button("Enter API key and add").click()?;
        window
            .get_by_role(sui::SemanticsRole::TextInput)
            .with_name("provider-private-key")
            .expect()
            .to_be_visible()?;
        button("Connect credential").click()?;
        window
            .get_by_text("Enter the local vault passphrase.")
            .expect()
            .to_be_visible()?;
        button("Cancel").click()?;
        button("Choose saved credential").click()?;
        button("Load saved credentials").expect().to_be_visible()?;
        let reference = ItemRef {
            item: sinomo_runtime::core::Id::generate(),
            owner_key: [3; 32],
        };
        shared
            .settings_mut()
            .install_choices(Ok(Choices(vec![Choice {
                label: "Private finance key".into(),
                reference: reference.clone(),
                revision: 4,
            }])));
        app.run_until_idle()?;
        let input = window
            .get_by_role(sui::SemanticsRole::ComboBox)
            .with_name("Saved provider credential");
        input.click()?;
        input.press("End")?;
        assert_eq!(
            shared
                .settings()
                .provider_editor
                .as_ref()
                .unwrap()
                .selection,
            Some(0)
        );
        assert!(!format!("{:?}", settings_structure_key(&shared)).contains("Private finance key"));
        button("Cancel").click()?;
        assert!(shared.settings().provider_editor.is_none());
        Ok(())
    }
}
