//! Availability is checked from the viewing device using task admission.
use super::*;
use sinomo_runtime::{
    api::{
        app::delegation::{Action, Reply, Selection},
        lm::TaskDelegate,
    },
    core::Id,
};
use std::collections::BTreeMap;

const FRESH: Duration = Duration::from_secs(60);
#[derive(Default)]
pub(super) struct Availability {
    checked: BTreeMap<Id, (Instant, bool)>,
    pending: Option<(Id, mpsc::Receiver<bool>)>,
}
impl Availability {
    pub(super) fn snapshot(&self) -> BTreeMap<Id, bool> {
        self.checked
            .iter()
            .filter(|(_, (at, _))| at.elapsed() < FRESH)
            .map(|(id, (_, ready))| (id.clone(), *ready))
            .collect()
    }
}

// Probe one binding at a time while the list is visible. Bindings change when
// access changes, so a delayed answer cannot mark a replacement login ready.
pub(super) fn pump(shared: &Shared) -> bool {
    if shared.active_tab() != Tab::Settings {
        return false;
    }
    let wake = shared.borrow().waker.clone();
    let mut st = shared.settings_mut_unpublished();
    if st.selected != Some(SettingsSection::Providers)
        || st.provider_add_open
        || st.native_login.is_some()
        || st.provider_editor.is_some()
    {
        return false;
    }
    let mut changed = false;
    if let Some((binding, rx)) = &st.delegate_availability.pending {
        let ready = match rx.try_recv() {
            Ok(ready) => ready,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(_) => false,
        };
        let id = binding.clone();
        st.delegate_availability
            .checked
            .insert(id, (Instant::now(), ready));
        st.delegate_availability.pending = None;
        changed = true;
    }
    // Prefer unchecked bindings, then the oldest observation, so a slow or
    // offline node cannot starve the rest of a large account list.
    let checked = &st.delegate_availability.checked;
    let target = st
        .provider_forms
        .iter()
        .filter(|f| f.enabled)
        .filter_map(|f| {
            Some((
                TaskDelegate::for_provider(&f.provider)?,
                &f.account,
                f.node_account.as_ref()?,
            ))
        })
        .flat_map(|(kind, name, account)| {
            account
                .nodes
                .iter()
                .map(move |(node, link)| (kind, name, &account.id, node, &link.binding))
        })
        .min_by_key(|(_, _, _, _, binding)| checked.get(*binding).map(|(when, _)| *when))
        .filter(|(_, _, _, _, binding)| {
            checked
                .get(*binding)
                .is_none_or(|(when, _)| when.elapsed() >= FRESH)
        })
        .map(|(provider, name, id, node, binding)| {
            (
                node.clone(),
                Selection {
                    provider,
                    account: name.clone(),
                    account_id: id.clone(),
                    binding: binding.clone(),
                },
            )
        });
    if let Some((node, selection)) = target {
        let data = st.data_dir.clone();
        let (tx, rx) = mpsc::channel();
        st.delegate_availability
            .checked
            .retain(|_, (at, _)| at.elapsed() < Duration::from_secs(24 * 60 * 60));
        st.delegate_availability.pending = Some((selection.binding.clone(), rx));
        thread::spawn(move || {
            let ready = matches!(
                sinomo_client::delegation::request(&data, Some(node), Action::Probe(selection)),
                Ok(Reply::Ready)
            );
            let _ = tx.send(ready);
            if let Some(w) = wake {
                w.wake();
            }
        });
        changed = true;
    }
    changed
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct CatalogAccount {
    provider: String,
    account: String,
    credential: Option<String>,
    base: String,
}
impl From<&ProviderForm> for CatalogAccount {
    fn from(form: &ProviderForm) -> Self {
        Self {
            provider: form.provider.clone(),
            account: form.account.clone(),
            credential: form.credential_ref.clone(),
            base: form.api_base_url.clone(),
        }
    }
}

#[derive(Default)]
pub(super) struct ModelDiscovery {
    catalogs: BTreeMap<CatalogAccount, Vec<String>>,
    pending: Option<(CatalogAccount, mpsc::Receiver<Vec<String>>)>,
}

impl ModelDiscovery {
    pub(super) fn models(&self, form: &ProviderForm) -> &[String] {
        self.catalogs
            .get(&CatalogAccount::from(form))
            .map_or(&[], Vec::as_slice)
    }
}

/// Fetch each visible account once per visit. A model edit leaves this worker alone.
pub(super) fn pump_model_discovery(shared: &Shared) -> bool {
    if shared.active_tab() != Tab::Settings {
        return false;
    }
    let wake = shared.borrow().waker.clone();
    let mut st = shared.settings_mut_unpublished();
    if st.selected != Some(SettingsSection::Providers)
        || st.provider_add_open
        || st.provider_editor.is_some()
    {
        return false;
    }
    let mut changed = false;
    if let Some((key, rx)) = &st.model_discovery.pending {
        let models = match rx.try_recv() {
            Ok(models) => models,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(_) => Vec::new(),
        };
        let key = key.clone();
        st.model_discovery.pending = None;
        if !models.is_empty()
            && st
                .provider_forms
                .iter()
                .any(|f| CatalogAccount::from(f) == key)
        {
            st.model_discovery.catalogs.insert(key, models);
            changed = true;
        }
    }
    let target = st
        .provider_forms
        .iter()
        .filter(|f| f.enabled && f.signed_in && TaskDelegate::for_provider(&f.provider).is_none())
        .filter(|f| {
            f.credential_ref.is_none()
                || f.chat_access
                    == Some(sinomo_runtime::api::vault::provider::ChatAccess::Authorized)
        })
        .map(CatalogAccount::from)
        .find(|key| !st.model_discovery.catalogs.contains_key(key));
    if let Some(key) = target {
        let data = st.data_dir.clone();
        let (tx, rx) = mpsc::channel();
        st.model_discovery.catalogs.insert(key.clone(), Vec::new());
        st.model_discovery.pending = Some((key.clone(), rx));
        thread::spawn(move || {
            let models = sinomo_lm::provider_model_ids_for_named_account(
                &data,
                &key.provider,
                Some(&key.account),
            )
            .unwrap_or_default();
            let _ = tx.send(models);
            if let Some(wake) = wake {
                wake.wake();
            }
        });
    }
    changed
}

pub(super) fn label(
    form: &ProviderForm,
    answers: &BTreeMap<Id, bool>,
    names: &BTreeMap<String, String>,
    local: &str,
) -> String {
    if TaskDelegate::for_provider(&form.provider).is_none() {
        return String::new();
    }
    if !form.enabled {
        return "Task delegation disabled".into();
    }
    let Some(account) = &form.node_account else {
        return "Link a node to delegate tasks".into();
    };
    if account.nodes.is_empty() {
        return "No execution node linked".into();
    }
    let names_ready = account
        .nodes
        .iter()
        .filter(|(_, l)| answers.get(&l.binding) == Some(&true))
        .map(|(id, _)| {
            names.get(id.as_str()).cloned().unwrap_or_else(|| {
                if id.as_str() == local {
                    "this device".into()
                } else {
                    format!("node {}", short(id.as_str(), 8))
                }
            })
        })
        .collect::<Vec<_>>();
    if !names_ready.is_empty() {
        format!("Available on {}", names_ready.join(", "))
    } else if account
        .nodes
        .values()
        .any(|l| !answers.contains_key(&l.binding))
    {
        "Checking task availability…".into()
    } else {
        "No linked node can currently accept tasks from this device".into()
    }
}
