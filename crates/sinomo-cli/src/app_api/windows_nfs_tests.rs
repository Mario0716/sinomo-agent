//! Opt-in native acceptance. Build sinomo first; Windows Client for NFS and
//! the loopback portmapper port must be available in this logon session.
use super::*;
use sinomo_client::SifsBrowser;
use sinomo_runtime::{
    api::DaemonApiClient,
    config::ConfigWriteTarget,
    dfs_nfs::{NFS_MOUNT_CONFIG_KEY, NfsMountConfig, WindowsNfsMount, nfs_config_store},
};
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct FixtureProcess(Child);
impl Drop for FixtureProcess {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

fn wait<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct Drive<'a> {
    process: Option<FixtureProcess>,
    bin: &'a Path,
    letter: &'a str,
    share: String,
}

impl Drop for Drive<'_> {
    fn drop(&mut self) {
        // Only disconnect the uniquely named export created by this fixture.
        let expected = PathBuf::from(format!(r"\\?\UNC\127.0.0.1\{}\", self.share));
        if fs::canonicalize(format!(r"{}\", self.letter)).ok().as_ref() == Some(&expected) {
            let _ = Command::new(self.bin)
                .args(["dfs", "nfs", "unmount", self.letter])
                .output();
        }
    }
}

#[test]
#[ignore = "requires native Windows Client for NFS, a free port 111 and a built sinomo.exe"]
fn agent_run_command_on_windows_nfs_work() {
    const CHILD: &str = "SINOMO_TEST_WINDOWS_NFS_WORK_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let root = sinomo_testdir::TestDir::new("native-windows-nfs");
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--ignored",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("SINOMO_DATA_DIR", root.join("data"))
            .env("SINOMO_DISABLE_IROH", "1")
            .env("SINOMO_WORK", root.join("unrelated-parent-directory"))
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let bin = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("sinomo.exe");
    let data = SinomoDataDir::from_env_or_home().unwrap();
    assert!(!data.root().exists(), "the NFS fixture requires fresh DATA");
    let init = Command::new(&bin)
        .args(["cluster", "init", "--name", "Windows NFS work fixture"])
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut daemon = FixtureProcess(
        Command::new(&bin)
            .args([
                "daemon",
                "run",
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--no-port-fallback",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(data.root().join("daemon.stderr")).unwrap())
            .spawn()
            .unwrap(),
    );
    let address = format!("127.0.0.1:{port}");
    let browser = wait("fixture DFS", || {
        assert!(
            daemon.0.try_wait().unwrap().is_none(),
            "fixture daemon exited"
        );
        let status = DaemonApiClient::at_address(&address).status().ok()?;
        assert_eq!(status.pid, daemon.0.id());
        SifsBrowser::open_daemon(&address).ok()
    });
    const EXPORT: &str = "/services/sandbox-shared/NfsTest";
    let source = format!("{EXPORT}/Project Space");
    let sub = format!("{source}/SubDir");
    browser.create_dir_all(&sub).unwrap();
    browser
        .write_file(&format!("{sub}/seed.txt"), b"from DFS")
        .unwrap();
    let mut permissions = sinomo_runtime::node::LocalNodePermissions::new();
    permissions.set_remote_management_enabled(true);
    sinomo_runtime::node::LocalNodePermissionStore::new(data.root())
        .save(&permissions)
        .unwrap();
    let letter = ('G'..='Z')
        .rev()
        .map(|c| format!("{c}:"))
        .find(|d| !Path::new(&format!(r"{d}\")).exists())
        .unwrap();

    let share = format!("sinomowork{}", sinomo_runtime::core::Id::generate());
    let mut prior: Option<WindowsNfsMount> = None;
    for read_only in [false, true] {
        let configure = |enabled| {
            nfs_config_store()
                .unwrap()
                .set_typed(
                    &data,
                    None,
                    NFS_MOUNT_CONFIG_KEY,
                    &NfsMountConfig {
                        enabled,
                        target: letter.clone(),
                        root_path: EXPORT.into(),
                        export_name: share.clone(),
                        read_only,
                        ..Default::default()
                    },
                    ConfigWriteTarget::Local,
                )
                .unwrap()
        };
        let process = if read_only {
            configure(true);
            None
        } else {
            Some(FixtureProcess(
                Command::new(&bin)
                    .args([
                        "dfs", "nfs", "mount", &letter, "--root", EXPORT, "--export", &share,
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(fs::File::create(data.root().join("mount.stderr")).unwrap())
                    .spawn()
                    .unwrap(),
            ))
        };
        let mut drive = Drive {
            bin: &bin,
            letter: &letter,
            share: share.clone(),
            process,
        };
        let view = wait("verified kernel drive", || {
            if let Some(process) = &mut drive.process {
                assert!(
                    process.0.try_wait().unwrap().is_none(),
                    "NFS owner exited: {}",
                    fs::read_to_string(data.root().join("mount.stderr")).unwrap()
                );
            } else {
                use sinomo_runtime::dfs_nfs::{
                    NFS_MOUNT_STATUS_CONFIG_KEY, NfsMountRuntimePhase, NfsMountRuntimeStatus,
                };
                let status: NfsMountRuntimeStatus = nfs_config_store()
                    .unwrap()
                    .get_typed(&data, None, NFS_MOUNT_STATUS_CONFIG_KEY)
                    .unwrap();
                assert!(
                    status.export_name != share || status.phase != NfsMountRuntimePhase::Error,
                    "supervised mount failed: {:?}",
                    status.last_error
                );
            }
            let view = WindowsNfsMount::discover(&data).ok()??;
            view.pin_directory(&source).ok()?;
            Some(view)
        });
        if let Some(old) = prior.replace(view.clone()) {
            assert!(
                old.pin_directory(&source).is_err(),
                "stale RW grant survived remount"
            );
        }
        assert_eq!(
            crate::mutating_agent_workspace_binding(&data, view.drive_root())
                .unwrap()
                .binding()
                .sifs_root
                .as_deref(),
            Some(EXPORT)
        );
        let mut chat = AgentChat::new(data.clone(), false).unwrap();
        chat.set_agent("coding-agent").unwrap();
        chat.replace_workspace_root(Some(view.host_path(&source).unwrap()))
            .unwrap();
        assert_eq!(
            chat.workspaces()[0].sifs_root.as_deref(),
            Some(source.as_str())
        );
        let session = chat.runtime.session().clone();
        let run = |input| {
            tui::execute_tui_workspace_tool(
                chat.runtime.handler(),
                &session,
                0,
                "run_command",
                input,
            )
        };
        let cwd = if read_only {
            view.host_path(&sub).unwrap()
        } else {
            "SubDir".into()
        };
        let read =
            run(serde_json::json!({"command":"type seed.txt","cwd":cwd,"cleanup_on_exit":true}));
        assert_eq!(
            read.status,
            sinomo_agent::AgentToolStatus::Succeeded,
            "{}",
            read.summary
        );
        assert_eq!(read.output["stdout"].as_str().unwrap().trim(), "from DFS");
        let work = run(
            serde_json::json!({"command":r#"type "%SINOMO_WORK%\SubDir\seed.txt""#,"cleanup_on_exit":true}),
        );
        assert_eq!(work.output["stdout"].as_str().unwrap().trim(), "from DFS");
        let id = sinomo_agent::local_workspace::agent_sandbox_id_for_session(&session.session_id);
        let store = sinomo_runtime::sandbox::sandbox_store_from_data_dir(&data);
        let (manifest, layout) = store.load(&id).unwrap();
        assert_eq!(manifest.mounts.len(), 1);
        assert_eq!(manifest.mounts[0].source_sifs_path, source);
        assert_eq!(manifest.mounts[0].mount_path.as_str(), "/work");
        assert_eq!(
            manifest.mounts[0].mode == sinomo_runtime::sandbox::SandboxMountMode::ReadOnly,
            read_only
        );
        let record = sinomo_runtime::sandbox::load_command_record(
            &mut sinomo_runtime::sandbox::LocalSandboxFileSystem::new(layout),
            manifest.command_history.last().unwrap(),
        )
        .unwrap();
        assert_eq!(record.cwd.as_str(), "/work");
        if !read_only {
            use sinomo_runtime::sandbox::{SandboxMountMode, SandboxUpdateInstanceRequest};
            let lifecycle = crate::sandbox_lifecycle_client(&data);
            let set_grants = |mounts| {
                lifecycle
                    .update(
                        None,
                        SandboxUpdateInstanceRequest {
                            sandbox_id: id.clone(),
                            cwd: None,
                            mounts: Some(mounts),
                            env_set: Default::default(),
                            env_unset: Vec::new(),
                        },
                    )
                    .expect("update fixture sandbox grants")
            };
            let mut ro = manifest.mounts.clone();
            ro[0].mode = SandboxMountMode::ReadOnly;
            set_grants(ro);
            let marker = data.root().join("unexpected-guest-start");
            let mismatch = run(
                serde_json::json!({"command":format!(r#"(echo unexpected)>"{}""#, marker.display())}),
            );
            assert_ne!(mismatch.status, sinomo_agent::AgentToolStatus::Succeeded);
            assert!(!marker.exists());
            let (rejected, layout) = store.load(&id).unwrap();
            let record = sinomo_runtime::sandbox::load_command_record(
                &mut sinomo_runtime::sandbox::LocalSandboxFileSystem::new(layout),
                rejected.command_history.last().unwrap(),
            )
            .unwrap();
            assert!(record.error.as_deref().unwrap().contains("export mode"));
            set_grants(manifest.mounts.clone());
        }
        let outcome = run(
            serde_json::json!({"command":"(echo first)>new.txt && (echo replaced)>new.txt && ren new.txt result.txt","cwd":"SubDir","cleanup_on_exit":true}),
        );
        if read_only {
            assert_ne!(outcome.status, sinomo_agent::AgentToolStatus::Succeeded);
            assert!(
                !browser
                    .list(&sub)
                    .unwrap()
                    .iter()
                    .any(|item| item.name == "new.txt")
            );
            // The same anonymous client created and modified this file on the RW export.
            let overwrite = run(
                serde_json::json!({"command":"(echo forbidden)>result.txt","cwd":"SubDir","cleanup_on_exit":true}),
            );
            assert_ne!(overwrite.status, sinomo_agent::AgentToolStatus::Succeeded);
            assert!(overwrite.output["status"].as_i64().is_some_and(|s| s != 0));
            assert_eq!(
                browser.read_file(&format!("{sub}/result.txt")).unwrap(),
                b"replaced\r\n"
            );
        } else {
            assert_eq!(
                outcome.status,
                sinomo_agent::AgentToolStatus::Succeeded,
                "{}; new.txt metadata: {:?}",
                outcome.summary,
                browser.stat(&format!("{sub}/new.txt")).ok().map(|s| (
                    s.mode,
                    s.uid,
                    s.gid,
                    s.size_bytes
                ))
            );
            assert_eq!(
                browser.read_file(&format!("{sub}/result.txt")).unwrap(),
                b"replaced\r\n"
            );
            let started = run(
                serde_json::json!({"action":"start","command":r#"start "" /b powershell.exe -NoProfile -NonInteractive -Command "$file = [IO.Path]::GetFullPath('child.txt'); Set-Location -LiteralPath $env:TEMP; [Environment]::CurrentDirectory = $env:TEMP; [IO.File]::WriteAllText($file,'live'); [Threading.Thread]::Sleep(60000)" & exit /b 7"#,"timeout_ms":45000}),
            );
            assert_eq!(
                started.status,
                sinomo_agent::AgentToolStatus::Succeeded,
                "{}",
                started.summary
            );
            let id = started.output["execution_id"].as_str().unwrap();
            wait("foreground exit with live NFS descendant", || {
                let poll = run(serde_json::json!({"action":"read","execution_id":id}));
                (poll.output["exit_status"] == 7
                    && poll.output["active"] == true
                    && browser
                        .read_file(&format!("{source}/child.txt"))
                        .is_ok_and(|v| v == b"live"))
                .then_some(())
            });
            // Another NFS client's normal MOUNT/UMNT must leave the job's
            // export serving, even after its foreground process has exited.
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let client = nfs3_client::Nfs3ConnectionBuilder::new(
                        nfs3_client::tokio::TokioConnector,
                        "127.0.0.1",
                        format!("/{share}"),
                    )
                    .connect_from_privileged_port(false)
                    .mount_port(111)
                    .nfs3_port(111)
                    .mount()
                    .await
                    .unwrap();
                    client.unmount().await.unwrap();
                });
            let peer = run(serde_json::json!({"command":"type child.txt","cleanup_on_exit":true}));
            assert_eq!(
                peer.status,
                sinomo_agent::AgentToolStatus::Succeeded,
                "{}",
                peer.summary
            );
            assert_eq!(peer.output["stdout"], "live");
            let busy = Command::new(&bin)
                .args(["dfs", "nfs", "unmount", &letter])
                .output()
                .unwrap();
            assert!(!busy.status.success(), "unmounted an active execution");
            let cancelled = run(serde_json::json!({"action":"cancel","execution_id":id}));
            assert_eq!(
                cancelled.status,
                sinomo_agent::AgentToolStatus::Succeeded,
                "{}",
                cancelled.summary
            );
            assert_eq!(cancelled.output["active"], false);
        }
        if let Some(process) = &mut drive.process {
            let end = Command::new(&bin)
                .args(["dfs", "nfs", "unmount", &letter])
                .output()
                .unwrap();
            assert!(
                end.status.success(),
                "{}",
                String::from_utf8_lossy(&end.stderr)
            );
            wait("NFS server retirement", || process.0.try_wait().unwrap());
        } else {
            configure(false);
            wait("supervised drive retirement", || {
                matches!(WindowsNfsMount::discover(&data), Ok(None)).then_some(())
            });
        }
        assert!(view.pin_directory(&source).is_err());
        drop(chat);
    }
    let stopped = Command::new(&bin)
        .args(["daemon", "stop"])
        .output()
        .unwrap();
    assert!(stopped.status.success());
    wait("daemon stop", || daemon.0.try_wait().unwrap());
}
