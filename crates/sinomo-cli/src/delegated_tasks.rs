//! The execution node owns the CLI and login state. Agent tool effects are
//! executed by the originating session with the same plan as the parent turn.
mod codex;
mod process;
mod tool;
pub(crate) use process::mcp_stdio;
pub(crate) use tool::{DelegateTool, run_cli};

use sinomo_lm::{TaskDelegate, native_cli, node_accounts};
use sinomo_runtime::{
    api::app::delegation::{self as wire, Action, Reply, Selection, Tool},
    core::Id,
    local::SinomoDataDir,
    module::ComponentObjectRpcTransport,
    network::{
        ClusterObjectRpcOptions, DestinationProcessAffinity, ObjectRpcCall, ObjectRpcRequest,
        RoutedSessionProtection,
    },
    node::{LocalNodePermission, LocalNodePermissionStore},
    service::{
        Service, ServiceContext, ServiceDisposition, ServiceError, ServiceFuture, ServiceRoute,
    },
};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, PartialEq)]
struct Owner {
    node: Id,
    key: String,
    remote: bool,
}

#[derive(Clone)]
struct Login {
    kind: TaskDelegate,
    label: String,
    expected: Option<Id>,
}

struct State {
    reply: Reply,
    input: Option<zeroize::Zeroizing<String>>,
    tool_result: Option<(u64, serde_json::Value, bool)>,
    review: Option<node_accounts::LoginReview>,
    prepared: Option<native_cli::PreparedLogin>,
    last_result: u64,
    last_seen: Instant,
}
struct Job {
    owner: Owner,
    login: Option<Login>,
    selection: Option<Selection>,
    cancel: AtomicBool,
    state: Mutex<State>,
}
impl Job {
    fn new(owner: Owner, login: Option<Login>, selection: Option<Selection>, reply: Reply) -> Self {
        Self {
            owner,
            login,
            selection,
            cancel: false.into(),
            state: Mutex::new(State {
                reply,
                input: None,
                tool_result: None,
                review: None,
                prepared: None,
                last_result: 0,
                last_seen: Instant::now(),
            }),
        }
    }
    fn reply(&self) -> Reply {
        self.state.lock().unwrap().reply.clone()
    }
    fn set(&self, r: Reply) {
        self.state.lock().unwrap().reply = r;
    }
    fn call_tool(
        &self,
        sequence: &mut u64,
        name: &str,
        arguments: serde_json::Value,
        check: &mut impl FnMut() -> Result<(), String>,
    ) -> Result<(serde_json::Value, bool), String> {
        check()?;
        if *sequence >= 128 {
            return Err("Delegate exhausted its tool call limit.".into());
        }
        *sequence += 1;
        self.set(Reply::Call {
            sequence: *sequence,
            name: name.into(),
            arguments,
        });
        loop {
            check()?;
            if let Some((n, result, error)) = self.state.lock().unwrap().tool_result.take() {
                if n != *sequence {
                    return Err("Tool response mismatch.".into());
                }
                return Ok((result, error));
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
    fn live(&self, data: &SinomoDataDir) -> Result<(), String> {
        if self.cancel.load(Ordering::Acquire) {
            return Err("Cancelled.".into());
        }
        if {
            let state = self.state.lock().unwrap();
            self.login.is_none()
                && state.last_seen.elapsed() > Duration::from_secs(90)
                && !matches!(state.reply, Reply::Call { .. })
        } {
            return Err("The initiating device disconnected.".into());
        }
        if self.login.is_some() {
            check_management(data, &self.owner)?;
        }
        Ok(())
    }
}
#[derive(Default)]
struct Jobs {
    closing: bool,
    entries: BTreeMap<Id, Arc<Job>>,
    // Status checks briefly use the same vendor home as a task. Serialize
    // admission so a check cannot make a free execution slot appear busy.
    admissions: BTreeMap<std::path::PathBuf, std::sync::Weak<Mutex<()>>>,
    workers: Vec<thread::JoinHandle<()>>,
}
#[derive(Clone)]
pub(crate) struct NativeService {
    jobs: Arc<Mutex<Jobs>>,
    transport: Option<Arc<dyn ComponentObjectRpcTransport>>,
}
impl NativeService {
    pub fn new(transport: Option<Arc<dyn ComponentObjectRpcTransport>>) -> Self {
        Self {
            jobs: Default::default(),
            transport,
        }
    }
    pub async fn drain(&self, deadline: tokio::time::Instant) -> Result<(), String> {
        loop {
            {
                let mut jobs = self.jobs.lock().unwrap();
                jobs.closing = true;
                for job in jobs.entries.values() {
                    job.cancel.store(true, Ordering::Release);
                }
                jobs.workers.retain(|w| !w.is_finished());
                if jobs.workers.is_empty() {
                    return Ok(());
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err("Provider CLI processes are still shutting down.".into());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    fn start(
        &self,
        id: Id,
        job: Job,
        run: impl FnOnce(&Job) -> Result<Reply, String> + Send + 'static,
    ) -> Result<Reply, String> {
        let mut registry = self.jobs.lock().unwrap();
        if registry.closing {
            return Err("Provider service is shutting down.".into());
        }
        registry.workers.retain(|w| !w.is_finished());
        registry
            .entries
            .retain(|_, j| j.state.lock().unwrap().last_seen.elapsed() < Duration::from_secs(900));
        if registry.entries.contains_key(&id) {
            return Err("This operation was already started. Check its status.".into());
        }
        if registry.workers.len() >= 32 || registry.entries.len() >= 512 {
            return Err("Too many provider operations are active.".into());
        }
        let job = Arc::new(job);
        let worker = job.clone();
        let handle = thread::Builder::new()
            .name("sinomo-delegation".into())
            .spawn(move || {
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&worker)))
                        .unwrap_or_else(|_| Err("Provider process worker stopped.".into()));
                worker.set(result.unwrap_or_else(Reply::Failed));
            })
            .map_err(|e| e.to_string())?;
        let reply = job.reply();
        registry.workers.push(handle);
        registry.entries.insert(id, job);
        Ok(reply)
    }
    fn job(&self, id: &Id, owner: &Owner, login: bool) -> Result<Arc<Job>, String> {
        let registry = self.jobs.lock().unwrap();
        let job = registry
            .entries
            .get(id)
            .filter(|j| j.owner == *owner && j.login.is_some() == login)
            .ok_or("This operation is unavailable on this device.")?;
        job.state.lock().unwrap().last_seen = Instant::now();
        Ok(job.clone())
    }
    fn admission(&self, data: &SinomoDataDir, kind: TaskDelegate, label: &str) -> Arc<Mutex<()>> {
        let path = native_cli::profile_dir(data, kind, label);
        let mut jobs = self.jobs.lock().unwrap();
        jobs.admissions.retain(|_, gate| gate.strong_count() > 0);
        if let Some(gate) = jobs
            .admissions
            .get(&path)
            .and_then(std::sync::Weak::upgrade)
        {
            return gate;
        }
        let gate = Arc::new(Mutex::new(()));
        jobs.admissions.insert(path, Arc::downgrade(&gate));
        gate
    }
    fn handle_action(
        &self,
        data: SinomoDataDir,
        owner: Owner,
        action: Action,
    ) -> Result<Reply, String> {
        if action.operator() {
            check_management(&data, &owner)?;
        }
        match action {
            action @ (Action::Login { .. }
            | Action::UseLogin { .. }
            | Action::ManageAccess { .. }
            | Action::ReplaceLogin { .. }) => {
                let replacing = matches!(action, Action::ReplaceLogin { .. });
                let manage_bound = matches!(action, Action::ManageAccess { .. });
                let resume = manage_bound || matches!(action, Action::UseLogin { .. });
                let (id, provider, mut profile, account_id) = match action {
                    Action::Login {
                        id,
                        provider,
                        profile,
                        account_id,
                    }
                    | Action::UseLogin {
                        id,
                        provider,
                        profile,
                        account_id,
                    } => (id, provider, profile, account_id),
                    Action::ManageAccess {
                        id,
                        provider,
                        account,
                        account_id,
                    }
                    | Action::ReplaceLogin {
                        id,
                        provider,
                        account,
                        account_id,
                    } => (id, provider, account, Some(account_id)),
                    _ => unreachable!(),
                };
                let mut bound_generation = None;
                if let Some(expected) = &account_id
                    && let Some((private, generation)) =
                        node_accounts::holder_profile(&data, provider, &profile, expected)?
                {
                    profile = private;
                    bound_generation = generation;
                }
                if (manage_bound || replacing) && bound_generation.is_none() {
                    return Err("This node no longer has a linked login.".into());
                }
                let login = Login {
                    kind: provider,
                    label: profile,
                    expected: account_id,
                };
                self.start(
                    id,
                    Job::new(
                        owner,
                        Some(login.clone()),
                        None,
                        Reply::Login {
                            output: String::new(),
                            next_input: 0,
                        },
                    ),
                    move |job| {
                        if resume {
                            process::confirm(
                                &data,
                                &login,
                                job,
                                if manage_bound {
                                    bound_generation.as_deref()
                                } else {
                                    None
                                },
                                manage_bound,
                            )
                        } else {
                            process::login(&data, &login, job)
                        }
                    },
                )
            }
            Action::LoginStatus { id } => Ok(self.job(&id, &owner, true)?.reply()),
            Action::LoginInput {
                id,
                sequence,
                input,
            } => {
                if input.len() > 4096 || input.chars().any(char::is_control) {
                    return Err("Enter a single authorization response.".into());
                }
                let job = self.job(&id, &owner, true)?;
                let mut st = job.state.lock().unwrap();
                if job
                    .login
                    .as_ref()
                    .is_some_and(|l| l.kind == TaskDelegate::Codex)
                {
                    return Err(
                        "Enter the Codex device code on the provider’s sign-in page.".into(),
                    );
                }
                let input_pending = st.input.is_some();
                let Reply::Login { next_input, .. } = &mut st.reply else {
                    return Ok(st.reply.clone());
                };
                if sequence == *next_input {
                    if input_pending {
                        return Err("The CLI is still receiving the previous response.".into());
                    }
                    *next_input += 1;
                    st.input = Some(zeroize::Zeroizing::new(input));
                } else if sequence > *next_input {
                    return Err("Sign-in response is out of order.".into());
                }
                Ok(st.reply.clone())
            }
            Action::Link {
                id,
                account_id,
                allow_from,
            } => {
                let job = self.job(&id, &owner, true)?;
                let login = job.login.as_ref().unwrap();
                let mut st = job.state.lock().unwrap();
                if matches!(st.reply, Reply::Linked { .. }) {
                    if let Some(prepared) = st.prepared.as_mut() {
                        prepared.activate()?;
                    }
                    st.prepared = None;
                    return Ok(st.reply.clone());
                }
                let Reply::Confirm {
                    account_id: expected,
                    ..
                } = &st.reply
                else {
                    return Err("Complete CLI sign-in first.".into());
                };
                if expected != &account_id {
                    return Err("The shared account changed. Review it again.".into());
                }
                if allow_from.len() > 64 {
                    return Err("Too many device grants.".into());
                }
                if job.cancel.load(Ordering::Acquire) {
                    return Err("Sign-in was cancelled.".into());
                }
                let State {
                    prepared, review, ..
                } = &mut *st;
                let review = review.as_ref().ok_or("Sign-in verification expired.")?;
                let linked = node_accounts::link_login(
                    &data,
                    login.kind,
                    &login.label,
                    account_id.as_ref(),
                    &allow_from,
                    review,
                    || {
                        if job.cancel.load(Ordering::Acquire) {
                            return Err("Sign-in was cancelled.".into());
                        }
                        check_management(&data, &owner)?;
                        if let Some(prepared) = prepared.as_mut() {
                            prepared.preserve();
                        }
                        Ok(())
                    },
                )?;
                st.reply = Reply::Linked {
                    account_id: linked.id,
                };
                if let Some(prepared) = st.prepared.as_mut() {
                    prepared.activate()?;
                }
                st.prepared = None;
                Ok(st.reply.clone())
            }
            Action::Unlink {
                provider,
                account,
                account_id,
            } => {
                node_accounts::unlink_expected(
                    &data,
                    provider.id(),
                    &account,
                    &account_id,
                    &|| check_management(&data, &owner),
                )?;
                Ok(Reply::Ready)
            }
            Action::CancelLogin { id } => {
                let job = self.job(&id, &owner, true)?;
                job.cancel.store(true, Ordering::Release);
                job.state.lock().unwrap().prepared = None;
                Ok(Reply::Ready)
            }
            Action::Probe(selection) => {
                let label = authorized(&data, &owner, &selection)?;
                let gate = self.admission(&data, selection.provider, &label.0);
                let _admission = gate.lock().unwrap();
                let profile = native_cli::Profile::open_generation(
                    &data,
                    selection.provider,
                    &label.0,
                    &label.1,
                )?;
                profile.executable()?;
                node_accounts::verify_delegate_identity(&data, &selection, || {
                    native_cli::profile_identity(&profile)
                })?;
                Ok(Reply::Ready)
            }
            Action::Start {
                id,
                selection,
                task,
                tools,
            } => {
                let mut names = std::collections::BTreeSet::new();
                if task.trim().is_empty()
                    || task.len() > 128 * 1024
                    || tools.len() > 48
                    || tools.iter().any(|t| {
                        t.name.is_empty()
                            || t.name.len() > 64
                            || !t
                                .name
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                            || !names.insert(t.name.as_str())
                            || !t.schema.is_object()
                    })
                {
                    return Err("Invalid delegated task.".into());
                }
                let profile = authorized(&data, &owner, &selection)?;
                let gate = self.admission(&data, selection.provider, &profile.0);
                let job = Job::new(owner.clone(), None, Some(selection.clone()), Reply::Running);
                self.start(id.clone(), job, move |job| {
                    let path = data
                        .providers_dir()
                        .join("delegated-tasks")
                        .join(owner.node.as_str())
                        .join(id.as_str());
                    use sinomo_runtime::core::storage::durable_file::{
                        DurableAtomicFileOptions, write_file_create_new_atomic,
                    };
                    write_file_create_new_atomic(
                        &path,
                        selection.binding.as_str().as_bytes(),
                        DurableAtomicFileOptions::new("delegate", "admission"),
                    )
                    .map_err(|e| {
                        format!("Cannot admit task {id} again or establish a durable receipt: {e}")
                    })?;
                    let profile_guard = {
                        let _admission = gate.lock().unwrap();
                        native_cli::Profile::open_generation(
                            &data,
                            selection.provider,
                            &profile.0,
                            &profile.1,
                        )?
                    };
                    if authorized(&data, &owner, &selection)? != profile {
                        return Err("The login changed during admission.".into());
                    }
                    // Codex reads its current identity from the same app-server that runs the turn.
                    if selection.provider != TaskDelegate::Codex {
                        node_accounts::verify_delegate_identity(&data, &selection, || {
                            native_cli::profile_identity(&profile_guard)
                        })?;
                    }
                    let started = Instant::now();
                    let outcome = process::task(&data, &profile_guard, &task, tools, job);
                    use sinomo_runtime::api::app::usage::{
                        UsageAttribution, UsageEvent, UsageStatus,
                    };
                    let units = match &outcome {
                        Ok(Reply::Finished { usage, .. }) => usage.clone().unwrap_or_default(),
                        _ => Default::default(),
                    };
                    let status = if outcome.is_ok() {
                        UsageStatus::Succeeded
                    } else if job.cancel.load(Ordering::Acquire) {
                        UsageStatus::Cancelled
                    } else {
                        UsageStatus::Failed
                    };
                    sinomo_lm::usage::submit_usage(
                        &data,
                        sinomo_lm::usage::record(
                            UsageAttribution {
                                shared_account_id: Some(selection.account_id.to_string()),
                                task: Some(id.to_string()),
                                origin: "agent".into(),
                                purpose: "delegated_task".into(),
                                ..Default::default()
                            },
                            UsageEvent::ModelRequest {
                                provider: selection.provider.id().into(),
                                account: selection.account.clone(),
                                model: "provider-default".into(),
                                operation: "delegated_task".into(),
                                status,
                                error_class: None,
                                retry_count: None,
                                duration_ms: Some(started.elapsed().as_millis() as u64),
                                first_output_ms: None,
                                reported: units.reported(),
                                units,
                            },
                        ),
                    );
                    outcome
                })
            }
            Action::Cancel { id } => {
                self.job(&id, &owner, false)?
                    .cancel
                    .store(true, Ordering::Release);
                Ok(Reply::Ready)
            }
            Action::Poll { ref id } | Action::ToolResult { ref id, .. } => {
                let job = self.job(id, &owner, false)?;
                if matches!(action, Action::Poll { .. }) && matches!(job.reply(), Reply::Running) {
                    return Ok(Reply::Running);
                }

                let selection = job.selection.as_ref().unwrap();
                if let Err(e) = authorized(&data, &owner, selection) {
                    job.cancel.store(true, Ordering::Release);
                    return Err(e);
                }
                let mut st = job.state.lock().unwrap();
                if let Action::ToolResult {
                    sequence,
                    result,
                    error,
                    ..
                } = action
                {
                    if sequence > st.last_result {
                        if !matches!(&st.reply,Reply::Call{sequence:s,..} if *s==sequence) {
                            return Err("Tool call sequence changed.".into());
                        }
                        st.last_result = sequence;
                        st.tool_result = Some((sequence, result, error));
                        st.reply = Reply::Running;
                    }
                }
                Ok(st.reply.clone())
            }
        }
    }
}
fn check_management(data: &SinomoDataDir, owner: &Owner) -> Result<(), String> {
    if owner.remote
        && !LocalNodePermissionStore::new(data.root())
            .try_permission_granted(LocalNodePermission::RemoteManagement)
            .map_err(|e| e.to_string())?
    {
        return Err(
            "Enable remote management locally on the execution node to manage its CLI sign-ins."
                .into(),
        );
    }
    Ok(())
}
fn authorized(
    data: &SinomoDataDir,
    owner: &Owner,
    s: &Selection,
) -> Result<(String, String), String> {
    let account = node_accounts::account(data, s.provider.id(), &s.account)?;
    let (_, host, key) = node_accounts::local_member(data)?;
    if account.credential_ref.is_some()
        || account.api_key.is_some()
        || !account.node_account.as_ref().is_some_and(|a| {
            a.id == s.account_id
                && a.nodes
                    .get(&host)
                    .is_some_and(|l| l.binding == s.binding && l.member_key == key)
        })
    {
        return Err("The selected account or login has changed.".into());
    }
    let (label, generation) =
        node_accounts::authorized_profile(data, &account, &owner.node, &owner.key)?;
    Ok((label, generation.ok_or("Missing linked CLI login.")?))
}

impl Service for NativeService {
    fn name(&self) -> &'static str {
        "provider-delegation"
    }
    fn routes(&self) -> &'static [&'static str] {
        &[wire::LOCAL, wire::PEER]
    }
    fn route_categories(&self) -> Vec<ServiceRoute> {
        vec![
            ServiceRoute::from_route_metadata(
                wire::LOCAL,
                wire::CATEGORY,
                "local-command",
                ["chat.session.write"],
            ),
            ServiceRoute::from_route_metadata(
                wire::PEER,
                wire::CATEGORY,
                "local-or-cluster-member",
                ["chat.session.write"],
            )
            .require_exact_member_identity(),
        ]
    }
    fn handle(&self, mut ctx: ServiceContext, request: ObjectRpcRequest) -> ServiceFuture<'_> {
        let service = self.clone();
        Box::pin(async move {
            let data = ctx.data_dir.as_ref().clone();
            let fail = ServiceError::Service;
            let action;
            let owner;
            if request.route == wire::LOCAL && ctx.signer.is_local() {
                let checked_component = ctx.component_caller().is_some();
                let q: wire::Request = ctx
                    .decode_request_body_bounded(&request, wire::MAX_BODY)
                    .await?;
                if checked_component && q.action.operator() {
                    return Err(fail("CLI sign-in requires an operator.".into()));
                }
                let (node, key) = if !sinomo_runtime::network::ClusterPaths::new(&data)
                    .state
                    .try_exists()
                    .map_err(|e| fail(e.to_string()))?
                    && q.target.is_none()
                    && q.action.operator()
                {
                    (
                        Id::derived(
                            "sinomo.provider-local-operator.v1",
                            data.root().to_string_lossy().as_bytes(),
                        ),
                        String::new(),
                    )
                } else {
                    let (_, id, key) = node_accounts::local_member(&data).map_err(fail)?;
                    (id, key)
                };
                if let Some(target) = q.target.filter(|t| t != &node) {
                    let transport = service
                        .transport
                        .as_ref()
                        .ok_or_else(|| fail("Cluster transport is unavailable.".into()))?;
                    let opts = ClusterObjectRpcOptions::default()
                        .with_destination_process_affinity(DestinationProcessAffinity::MainDaemon)
                        .with_routed_session_protection(RoutedSessionProtection::Aead)
                        .with_overall_timeout(Duration::from_secs(25));
                    let response = transport
                        .call_async(
                            &target,
                            ObjectRpcCall::encode_value(wire::PEER, wire::CATEGORY, q.action)?,
                            opts,
                            true,
                        )
                        .await?
                        .into_materialized_value_response(wire::MAX_BODY)
                        .await?;
                    response.error_detail()?;
                    if response.route != wire::PEER {
                        return Err(fail("Invalid delegated provider response.".into()));
                    }
                    ctx.respond_value(wire::LOCAL, response.decode_body::<Reply>()?)?;
                    return Ok(ServiceDisposition::Continue);
                }
                owner = Owner {
                    node,
                    key,
                    remote: false,
                };
                action = q.action;
            } else if request.route == wire::PEER
                && !ctx.signer.is_local()
                && ctx.routed_protection() == Some(RoutedSessionProtection::Aead)
            {
                let (node, key) = ctx
                    .signer
                    .cluster_identity()
                    .ok_or_else(|| fail("Authenticated cluster member required.".into()))?;
                owner = Owner {
                    node: Id::new(node).map_err(|e| fail(e.to_string()))?,
                    key: key.to_owned(),
                    remote: true,
                };
                action = ctx
                    .decode_request_body_bounded(&request, wire::MAX_BODY)
                    .await?;
            } else {
                return Err(fail(
                    "A local operator or an encrypted authenticated peer is required.".into(),
                ));
            }
            let reply =
                tokio::task::spawn_blocking(move || service.handle_action(data, owner, action))
                    .await
                    .map_err(|e| fail(e.to_string()))?
                    .map_err(fail)?;
            ctx.respond_value(&request.route, reply)?;
            Ok(ServiceDisposition::Continue)
        })
    }
}
