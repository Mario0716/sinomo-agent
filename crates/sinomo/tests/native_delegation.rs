//! Exercise the Settings RPC, node-local sign-ins and delegated tool callbacks.
#![cfg(unix)]
use sinomo_runtime::{
    api::{
        app::delegation::{Action, Reply, Selection, Tool},
        lm::TaskDelegate,
    },
    core::Id,
    local::SinomoDataDir,
};
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const BINARY: &str = env!("CARGO_BIN_EXE_sinomo");
struct Node {
    data: SinomoDataDir,
    process: Child,
}
fn cli(data: &SinomoDataDir, args: &[&str]) -> String {
    let output = Command::new(BINARY)
        .env("SINOMO_DATA_DIR", data.root())
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}
impl Node {
    fn start(root: &Path, bin: &Path, port: u16) -> Self {
        let data = SinomoDataDir::new(root);
        let mut process = Command::new(BINARY)
            .env("SINOMO_DATA_DIR", root)
            .env(
                "PATH",
                std::env::join_paths(std::iter::once(bin.to_path_buf()).chain(
                    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
                ))
                .unwrap(),
            )
            .env("ANTHROPIC_API_KEY", "fixture-ambient")
            .env("GOOGLE_API_KEY", "fixture-ambient")
            .env("OPENAI_API_KEY", "fixture-ambient")
            .env("CODEX_API_KEY", "fixture-ambient")
            .env("CODEX_HOME", root.join("ambient-codex-home"))
            .env("SINOMO_DISABLE_IROH", "1")
            .args([
                "daemon",
                "run",
                "--host",
                "0.0.0.0",
                "--port",
                &port.to_string(),
                "--no-port-fallback",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(25);
        while sinomo_client::api::DaemonApiClient::connect_for_paths(
            &sinomo_client::api::DaemonPaths::new(&data),
        )
        .is_err()
        {
            assert!(process.try_wait().unwrap().is_none() && Instant::now() < deadline);
            thread::sleep(Duration::from_millis(100));
        }
        Self { data, process }
    }
}
impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}
fn binaries(root: &Path) -> PathBuf {
    let bin = root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    for name in ["claude", "agy", "codex"] {
        let path = bin.join(name);
        std::fs::write(&path, include_str!("fixtures/delegated_cli.py")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

fn check(
    origin: &SinomoDataDir,
    target: Option<Id>,
    kind: TaskDelegate,
    remote_host: Option<&SinomoDataDir>,
) {
    let rpc = |a| sinomo_client::delegation::request(origin, target.clone(), a);
    let local = node_id(origin);
    let node = target.clone().unwrap_or_else(|| local.clone());
    let login = Id::generate();
    let mut status = rpc(Action::Login {
        id: login.clone(),
        provider: kind,
        profile: "work".into(),
        account_id: None,
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(35);
    let mut submitted = false;
    let shared = loop {
        assert!(Instant::now() < deadline, "no login result");
        match status {
            Reply::Login {
                ref output,
                next_input,
            } if !submitted && output.contains("https://example.test/login") => {
                if kind == TaskDelegate::Codex {
                    assert!(output.contains("https://example.test/login and enter CODE-1234"));
                    assert!(
                        rpc(Action::LoginInput {
                            id: login.clone(),
                            sequence: next_input,
                            input: "TEST-1234".into()
                        })
                        .is_err()
                    );
                    let profile = sinomo_lm::native_cli::profile_dir(
                        remote_host.unwrap_or(origin),
                        kind,
                        "work",
                    );
                    std::fs::write(profile.join("home/device-approved"), "approved").unwrap();
                    submitted = true;
                    continue;
                }
                status = rpc(Action::LoginInput {
                    id: login.clone(),
                    sequence: next_input,
                    input: "fixture-code".into(),
                })
                .unwrap();
                submitted = true;
                continue;
            }
            Reply::Confirm {
                account_id,
                identity_observed,
                ..
            } => {
                if kind == TaskDelegate::Codex {
                    assert!(submitted && identity_observed);
                }
                let Reply::Linked { account_id } = rpc(Action::Link {
                    id: login.clone(),
                    account_id,
                    allow_from: vec![local.clone()],
                })
                .unwrap() else {
                    panic!("link")
                };
                break account_id;
            }
            Reply::Failed(e) => panic!("{e}"),
            _ => {}
        }
        thread::sleep(Duration::from_millis(50));
        status = rpc(Action::LoginStatus { id: login.clone() }).unwrap();
    };
    let row = sinomo_lm::node_accounts::account(origin, kind.id(), "work")
        .unwrap()
        .node_account
        .unwrap();
    assert_eq!(row.id, shared);
    let mut selection = Selection {
        provider: kind,
        account: "work".into(),
        account_id: shared.clone(),
        binding: row.nodes[&node].binding.clone(),
    };
    if let Some(host) = remote_host {
        cli(host, &["node", "permissions", "deny", "remote-management"]);
    }
    let task = Id::generate();
    let start = || Action::Start {
        id: task.clone(),
        selection: selection.clone(),
        task: "inspect".into(),
        tools: vec![Tool {
            name: "cluster_status".into(),
            description: "Inspect this cluster".into(),
            schema: serde_json::json!({"type":"object"}),
        }],
    };
    let mut result = rpc(start()).unwrap();
    let mut calls = 0;
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        assert!(Instant::now() < deadline, "no task result");
        match result {
            Reply::Call {
                sequence, ref name, ..
            } => {
                assert_eq!(name, "cluster_status");
                calls += 1;
                result = rpc(Action::ToolResult {
                    id: task.clone(),
                    sequence,
                    result: serde_json::json!("two nodes"),
                    error: false,
                })
                .unwrap();
                continue;
            }
            Reply::Finished { text, usage } => {
                assert!(text.contains("two nodes"));
                assert_eq!(usage.unwrap().output_tokens, Some(2));
                break;
            }
            Reply::Failed(e) => panic!("{e}"),
            Reply::Running => (),
            _ => panic!("unexpected task reply"),
        }
        thread::sleep(Duration::from_millis(50));
        result = rpc(Action::Poll { id: task.clone() }).unwrap();
    }
    assert_eq!(calls, 1);
    assert!(rpc(start()).is_err());
    let text = cli(
        origin,
        &[
            "providers",
            "delegate",
            kind.id(),
            "--account",
            "work",
            "--task",
            "hello",
        ],
    );
    assert!(text.contains("hello") && text.contains(node.as_str()));
    if kind == TaskDelegate::Codex && remote_host.is_none() {
        let home = sinomo_lm::native_cli::profile_dir(origin, kind, "work").join("home");
        let fixture = home.join("fixture-login");
        let original = std::fs::read(&fixture).unwrap();
        std::fs::write(&fixture, "other-workspace").unwrap();
        assert!(
            matches!(rpc(Action::Probe(selection.clone())), Err(message) if message.contains("different account"))
        );
        std::fs::write(&fixture, original).unwrap();

        std::fs::write(home.join("attached-environment"), "").unwrap();
        let id = Id::generate();
        let mut state = rpc(Action::Start {
            id: id.clone(),
            selection: selection.clone(),
            task: "hello".into(),
            tools: vec![],
        })
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while matches!(state, Reply::Running) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
            state = rpc(Action::Poll { id: id.clone() }).unwrap();
        }
        assert!(matches!(state, Reply::Failed(e) if e.contains("task permissions")));
        std::fs::remove_file(home.join("attached-environment")).unwrap();
    }
    if let Some(host) = remote_host {
        cli(host, &["node", "permissions", "allow", "remote-management"]);
    }
    if kind == TaskDelegate::Codex {
        check_replacement(
            origin,
            remote_host.unwrap_or(origin),
            &rpc,
            &node,
            &local,
            &mut selection,
        );
    }
    // Access can be edited without repeating the vendor sign-in.
    let review = Id::generate();
    let mut state = rpc(Action::ManageAccess {
        id: review.clone(),
        provider: kind,
        account: "work".into(),
        account_id: shared.clone(),
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        assert!(Instant::now() < deadline);
        match state {
            Reply::Confirm {
                account_id,
                allowed,
                ..
            } => {
                if remote_host.is_some() {
                    assert!(allowed.contains(&local));
                }
                rpc(Action::Link {
                    id: review.clone(),
                    account_id,
                    allow_from: vec![],
                })
                .unwrap();
                break;
            }
            Reply::Failed(error) => panic!("{error}"),
            _ => {
                thread::sleep(Duration::from_millis(50));
                state = rpc(Action::LoginStatus { id: review.clone() }).unwrap();
            }
        }
    }
    if remote_host.is_some() {
        let row = sinomo_lm::node_accounts::account(origin, kind.id(), "work")
            .unwrap()
            .node_account
            .unwrap();
        assert!(
            rpc(Action::Probe(Selection {
                binding: row.nodes[&node].binding.clone(),
                ..selection.clone()
            }))
            .is_err()
        );
    }
    rpc(Action::Unlink {
        provider: kind,
        account: "work".into(),
        account_id: shared,
    })
    .unwrap();
    assert!(rpc(Action::Probe(selection)).is_err());
}
// An approved holder remains usable during the browser step and after the CLI
// exits. Only the confirmed shared binding selects the replacement.
fn check_replacement(
    origin: &SinomoDataDir,
    host: &SinomoDataDir,
    rpc: &impl Fn(Action) -> Result<Reply, String>,
    node: &Id,
    local: &Id,
    selection: &mut Selection,
) {
    let directory =
        sinomo_lm::native_cli::profile_dir(host, selection.provider, &selection.account);
    let wait_for = |id: &Id, wanted: fn(&Reply) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let reply = rpc(Action::LoginStatus { id: id.clone() }).unwrap();
            if wanted(&reply) {
                return reply;
            }
            if let Reply::Failed(error) = reply {
                panic!("{error}");
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(40));
        }
    };
    for step in 0..3 {
        let id = Id::generate();
        rpc(Action::ReplaceLogin {
            id: id.clone(),
            provider: selection.provider,
            account: selection.account.clone(),
            account_id: selection.account_id.clone(),
        })
        .unwrap();
        wait_for(
            &id,
            |r| matches!(r,Reply::Login{output,..} if output.contains("CODE-1234")),
        );
        assert!(matches!(
            rpc(Action::Probe(selection.clone())).unwrap(),
            Reply::Ready
        ));
        let revisions = directory.join("revisions");
        let candidate = std::fs::read_dir(&revisions)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        if step != 0 {
            std::fs::write(candidate.join("home/device-approved"), "approved").unwrap();
            wait_for(&id, |r| matches!(r, Reply::Confirm { .. }));
            assert!(matches!(
                rpc(Action::Probe(selection.clone())).unwrap(),
                Reply::Ready
            ));
        }
        if step != 2 {
            rpc(Action::CancelLogin { id }).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while candidate.exists() {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(20));
            }
            assert!(matches!(
                rpc(Action::Probe(selection.clone())).unwrap(),
                Reply::Ready
            ));
        } else {
            rpc(Action::Link {
                id,
                account_id: Some(selection.account_id.clone()),
                allow_from: vec![local.clone()],
            })
            .unwrap();
            assert!(rpc(Action::Probe(selection.clone())).is_err());
            let row = sinomo_lm::node_accounts::account(
                origin,
                selection.provider.id(),
                &selection.account,
            )
            .unwrap();
            selection.binding = row.node_account.unwrap().nodes[node].binding.clone();
            assert!(matches!(
                rpc(Action::Probe(selection.clone())).unwrap(),
                Reply::Ready
            ));
            assert_eq!(
                sinomo_lm::native_cli::Profile::open(host, selection.provider, &selection.account)
                    .unwrap()
                    .root,
                candidate
            );
        }
    }
}
fn node_id(data: &SinomoDataDir) -> Id {
    sinomo_lm::node_accounts::local_member(data).unwrap().1
}
#[test]
fn native_settings_login_and_delegated_tools() {
    let root = sinomo_testdir::TestDir::new("delegate-cli");
    let bin = binaries(&root);
    let data = SinomoDataDir::new(root.join("local"));
    cli(&data, &["cluster", "init", "--name", "fixture"]);
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let node = Node::start(&data.root(), &bin, port);
    check(&node.data, None, TaskDelegate::Codex, None);
    check(&node.data, None, TaskDelegate::ClaudeCode, None);
    check(&node.data, None, TaskDelegate::Antigravity, None);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires unprivileged user, network and mount namespaces, iproute2 and python3"]
fn remote_login_requires_consent_and_runs_tasks_after_management_is_disabled() {
    if std::env::var_os("SINOMO_DELEGATION_TEST_NET").is_none() {
        let run = Command::new("unshare")
            .args(["-Urnm"])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "remote_login_requires_consent_and_runs_tasks_after_management_is_disabled",
                "--nocapture",
            ])
            .env("SINOMO_DELEGATION_TEST_NET", "1")
            .status()
            .unwrap();
        assert!(run.success());
        return;
    }
    for args in [
        &["link", "set", "lo", "up"][..],
        &["link", "add", "test0", "type", "dummy"],
        &["addr", "add", "10.99.0.11/24", "dev", "test0"],
        &["addr", "add", "10.99.0.12/24", "dev", "test0"],
        &["link", "set", "test0", "up"],
    ] {
        assert!(Command::new("ip").args(args).status().unwrap().success());
    }
    let root = sinomo_testdir::TestDir::new("remote-delegate");
    let bin = binaries(&root);
    let one = SinomoDataDir::new(root.join("one"));
    cli(&one, &["cluster", "init", "--name", "fixture"]);
    let first = Node::start(&one.root(), &bin, 32191);
    let invite = root.join("invite");
    cli(
        &one,
        &[
            "cluster",
            "invite",
            "--introducer",
            "10.99.0.11:32191",
            "--ttl-seconds",
            "600",
            "--output",
            invite.to_str().unwrap(),
        ],
    );
    let mut joining = Node::start(&root.join("two"), &bin, 32192);
    cli(
        &joining.data,
        &[
            "cluster",
            "join",
            invite.to_str().unwrap(),
            "--name",
            "requester",
        ],
    );
    joining.process.wait().unwrap();
    let second = Node::start(&root.join("two"), &bin, 32192);
    let host = node_id(&one);
    let requester = node_id(&second.data);
    // The join restarts the joining daemon before both members necessarily
    // project its committed membership. Installing the same hint is idempotent.
    for (data, peer, address) in [
        (&one, &requester, "10.99.0.12:32192"),
        (&second.data, &host, "10.99.0.11:32191"),
    ] {
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            let output = Command::new(BINARY)
                .env("SINOMO_DATA_DIR", data.root())
                .args(["cluster", "route-hint", peer.as_str(), address])
                .output()
                .unwrap();
            if output.status.success() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            thread::sleep(Duration::from_millis(150));
        }
    }
    let denied = sinomo_client::delegation::request(
        &second.data,
        Some(host.clone()),
        Action::Login {
            id: Id::generate(),
            provider: TaskDelegate::ClaudeCode,
            profile: "work".into(),
            account_id: None,
        },
    )
    .err()
    .unwrap();
    assert!(denied.contains("remote management"), "{denied}");
    cli(
        &first.data,
        &["node", "permissions", "allow", "remote-management"],
    );
    let interrupted = Id::generate();
    let remote =
        |action| sinomo_client::delegation::request(&second.data, Some(host.clone()), action);
    let mut status = remote(Action::Login {
        id: interrupted.clone(),
        provider: TaskDelegate::ClaudeCode,
        profile: "interrupted".into(),
        account_id: None,
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !matches!(&status,Reply::Login{output,..} if output.contains("https://example.test/login"))
    {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(50));
        status = remote(Action::LoginStatus {
            id: interrupted.clone(),
        })
        .unwrap();
    }
    assert!(
        sinomo_client::delegation::request(
            &one,
            None,
            Action::LoginStatus {
                id: interrupted.clone()
            }
        )
        .is_err()
    );
    cli(&one, &["node", "permissions", "deny", "remote-management"]);
    assert!(
        remote(Action::LoginInput {
            id: interrupted.clone(),
            sequence: 0,
            input: "fixture-code".into()
        })
        .is_err()
    );
    while sinomo_lm::native_cli::Profile::open(&one, TaskDelegate::ClaudeCode, "interrupted")
        .is_err()
    {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(50));
    }
    cli(&one, &["node", "permissions", "allow", "remote-management"]);
    assert!(matches!(
        remote(Action::LoginStatus { id: interrupted }).unwrap(),
        Reply::Failed(_)
    ));
    check(
        &second.data,
        Some(host.clone()),
        TaskDelegate::ClaudeCode,
        Some(&one),
    );
    check(
        &second.data,
        Some(host.clone()),
        TaskDelegate::Codex,
        Some(&one),
    );
    check(
        &second.data,
        Some(host),
        TaskDelegate::Antigravity,
        Some(&one),
    );
}
