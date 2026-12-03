#![cfg(all(windows, feature = "sandbox"))]

use std::{env, fs, process::Command};

use sinomo_runtime::local::SinomoDataDir;
use sinomo_runtime::sandbox::{SandboxId, sandbox_store_from_data_dir};

#[test]
#[ignore = "guest executable for configured_path_launches_native_argv"]
fn record_native_argv() {
    assert_eq!(
        env::current_exe().unwrap().file_name().unwrap(),
        "sinomo-argv-fixture.exe"
    );
    let argv: Vec<_> = env::args().skip(1).collect();
    fs::write("received.json", serde_json::to_vec(&argv).unwrap()).unwrap();
}

#[test]
fn configured_path_launches_native_argv() {
    let root = sinomo_testdir::TestDir::new("native-cli");
    let data = SinomoDataDir::new(root.join("data"));
    let sandbox_id = SandboxId::generate();
    let exe = "sinomo-argv-fixture.exe";
    let id = sandbox_id.to_string();
    let cli = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_sinomo"))
            .arg("sandbox")
            .args(args)
            .env("SINOMO_DATA_DIR", data.root())
            .current_dir(&root)
            .output()
            .expect("start Sinomo CLI");
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    cli(&["create", "--id", &id]);
    let layout = sandbox_store_from_data_dir(&data).layout(&sandbox_id);
    let cwd = layout.work.join("working directory");
    let bin = cwd.join("fixture bin");
    fs::create_dir_all(&bin).unwrap();
    fs::copy(env::current_exe().unwrap(), bin.join(exe)).unwrap();
    cli(&[
        "config",
        &id,
        "--cwd",
        "/work/working directory",
        "--env",
        "Path=fixture bin",
    ]);

    // Libtest accepts multiple exact name filters. Only the fixture name matches.
    let args = [
        "--ignored",
        "--exact",
        "record_native_argv",
        "",
        "two words",
        r#"embedded"quote"#,
        r#"slash\"quote"#,
        r"trailing slash\",
        "&literal",
        "雪",
    ];
    let received = cwd.join("received.json");
    let check = || {
        let actual: Vec<String> = serde_json::from_slice(&fs::read(&received).unwrap()).unwrap();
        assert_eq!(actual, args);
        fs::remove_file(&received).unwrap();
    };
    let mut direct = vec!["run", &id, "--simple-native", exe, "--"];
    direct.extend(args);
    cli(&direct);
    check();
    cli(&[
        "run",
        &id,
        "--simple-native",
        "cmd.exe",
        "--",
        "/D",
        "/C",
        "exit 0",
    ]);

    // The step overrides the manifest PATH, including its Windows spelling.
    cli(&["config", &id, "--env", "Path=missing"]);
    let plan = root.join("plan.json");
    let stem = exe.strip_suffix(".exe").unwrap();
    let argv: Vec<_> = std::iter::once(stem).chain(args).collect();
    fs::write(
        &plan,
        serde_json::to_vec(&serde_json::json!({
            "steps": [{"command_name": stem, "argv": argv, "env": {"PATH": "fixture bin"}}]
        }))
        .unwrap(),
    )
    .unwrap();
    cli(&[
        "process-plan",
        &id,
        "--simple-native",
        plan.to_str().unwrap(),
    ]);
    check();
}
