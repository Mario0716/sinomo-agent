//! Provider setup accepts private credentials on the protected account form.
use super::*;
use sinomo_runtime::api::vault::{
    self, ItemRef, OperatorCommand, SecretValue,
    provider::{AccountExpectation, ProviderAccountTarget, ProviderCredential},
};
use zeroize::Zeroizing;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    NewKey,
    SignIn,
}
pub(super) struct Editor {
    _private: std::fs::File,
    target: ProviderAccountTarget,
    mode: Mode,
    key: Zeroizing<String>,
    login: Option<sinomo_lm::ClaudePkceLogin>,
    passphrase: Zeroizing<String>,
    requires_passphrase: bool,
    scopes: Vec<(String, String)>,
    error: Option<String>,
}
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
pub(super) struct Request {
    target: ProviderAccountTarget,
    input: Input,
    passphrase: SecretValue,
}
impl Request {
    pub(super) fn execute(self, backend: &Backend) -> SettingsOperationPayload {
        let Self {
            target,
            input,
            passphrase,
        } = self;
        SettingsOperationPayload::Providers((|| {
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
        })())
    }
}
impl SettingsState {
    pub(super) fn provider_credential_error(&mut self, error: String) {
        if let Some(editor) = &mut self.provider_editor {
            editor.error = Some(error);
            self.provider_editor_epoch = self.provider_editor_epoch.wrapping_add(1);
        }
    }
    fn start_provider_editor(&mut self, target: ProviderAccountTarget, mode: Mode) {
        let result: Result<Editor, String> = (|| {
            if !self.selected_settings_node_is_local() {
                return Err("Connect credentials on a trusted cluster member.".into());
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
                requires_passphrase: sinomo_client::vault::requires_passphrase(&self.data_dir)?,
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
fn run(s: &Shared) {
    let request = {
        let mut st = s.settings_mut();
        if st.domain_pending(SettingsOperationDomain::Providers) {
            return;
        }
        let Some(e) = &mut st.provider_editor else {
            return;
        };
        let task = (|| {
            if e.requires_passphrase && e.passphrase.is_empty() {
                return Err("Enter the local vault passphrase.".into());
            }
            let target = e.target.clone();
            let input = match e.mode {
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
            Ok(Request {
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
                    Mode::SignIn => "Connect your subscription",
                },
            ));
        if let Some(error) = &e.error {
            body = body.with_child(primary_label(&s, error.clone()));
        }
        if *pending {
            return WidgetPod::new(body.with_child(muted_label(&s, "Working…")));
        }
        if e.mode == Mode::NewKey || e.login.is_some() {
            if let Some(login) = &e.login {
                let state = s.clone();
                body = body.with_child(
                    sui::Link::new("Open Claude sign-in", login.authorization_url.clone())
                        .theme_when(clone_reader(&r))
                        .on_open(move |url| {
                            if open_external_url(url).is_err() {
                                let mut st = state.settings_mut();
                                if let Some(e) = &mut st.provider_editor {
                                    e.error = Some("Could not open the sign-in page.".into());
                                }
                                st.provider_editor_epoch = st.provider_editor_epoch.wrapping_add(1);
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
        if e.requires_passphrase {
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
        }
        let device = e.mode == Mode::SignIn && e.login.is_none();
        let target = e.target.clone();
        let state = s.clone();
        let confirm = sui::Button::new(if device {
            "Start sign-in"
        } else {
            "Connect credential"
        })
        .appearance(sui::ButtonAppearance::Filled)
        .tone(SemanticTone::Accent)
        .theme_when(clone_reader(&r))
        .on_press(move || {
            if !device {
                return run(&state);
            }
            let waker = state.borrow().waker.clone();
            let mut st = state.settings_mut();
            let Some(e) = &mut st.provider_editor else {
                return;
            };
            if e.requires_passphrase && e.passphrase.is_empty() {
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
    let mut row = Flex::horizontal()
        .wrap(FlexWrap::Wrap)
        .gap(8.0)
        .with_child(button(label).on_press(move || st.settings_mut().edit_credential(index, mode)));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppState;

    #[test]
    fn fresh_provider_setup_accepts_a_key_without_vault_configuration() -> sui::Result<()> {
        let temp = tempfile::tempdir().unwrap();
        let shared = Shared::new(AppState::ready(Backend::local_fallback_for_data_dir(
            SinomoDataDir::new(temp.path()),
        )));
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
            .get_by_text("Enter an API key.")
            .expect()
            .to_be_visible()?;
        button("Cancel").click()?;
        assert_eq!(button("Choose saved credential").count()?, 0);
        assert!(shared.settings().provider_editor.is_none());
        Ok(())
    }
}
