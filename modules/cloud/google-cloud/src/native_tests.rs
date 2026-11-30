use super::{
    google::{Google, OAuthClient},
    grants, hosting,
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use rusqlite::Connection;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{BufRead, Write},
    path::Path,
    sync::{Arc, Mutex},
    thread,
};

const OWNER: &str = "cluster-fixture";
const CLIENT: &str = "fixture.apps.googleusercontent.com";
fn client(dir: &Path) {
    fs::write(
        dir.join("desktop-oauth-client.json"),
        json!({"installed":{"client_id":CLIENT,"client_secret":"desktop"}}).to_string(),
    )
    .unwrap();
}
fn target() -> Value {
    json!({"project":"123","site":"report","identity":"site-id","owner":OWNER})
}
fn transport<F>(handler: F) -> (Google, tiny_http::ListenAddr, impl Drop)
where
    F: Fn(&mut tiny_http::Request) -> (u16, Value) + Send + 'static,
{
    struct Server(
        Arc<tiny_http::Server>,
        Option<thread::JoinHandle<()>>,
        Arc<std::sync::atomic::AtomicBool>,
    );
    impl Drop for Server {
        fn drop(&mut self) {
            self.2.store(true, std::sync::atomic::Ordering::Release);
            self.0.unblock();
            self.1.take().unwrap().join().unwrap();
        }
    }
    let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
    let addr = server.server_addr();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s = server.clone();
    let done = stop.clone();
    let t = thread::spawn(move || {
        while !done.load(std::sync::atomic::Ordering::Acquire) {
            let Ok(mut req) = s.recv() else {
                break;
            };
            let (status, value) = handler(&mut req);
            let _ = req.respond(
                tiny_http::Response::from_string(value.to_string()).with_status_code(status),
            );
        }
    });
    (
        Google::fixture(&format!("http://{addr}")),
        addr,
        Server(server, Some(t), stop),
    )
}
// This peer substitutes the host callback in module domain tests. It uses the
// real recipient-encrypted ABI and Hosting adapter against the fixture transport.
fn fixture_broker(
    dir: &Path,
    g: &Google,
) -> (crate::google_client::Client, std::thread::JoinHandle<()>) {
    use sinomo_module_api::vault::{self as w, ModuleSecretRequest as Q, ModuleSecretReply as R};
    use sinomo_runtime::api::vault::{VaultAction, SecretValue, CredentialEffectError as Failure};
    use std::{collections::BTreeMap, sync::OnceLock};
    type Records = BTreeMap<(std::path::PathBuf, String), Value>;
    static RECORDS: OnceLock<Mutex<Records>> = OnceLock::new();
    let root = dir.to_path_buf();
    let oauth = OAuthClient::configured(dir).ok();
    let google = Google::fixture(g.hosting.strip_suffix("/v1beta1").unwrap());
    let (tx, rx) = std::sync::mpsc::sync_channel::<crate::google_client::Pending>(1);
    let worker = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        static KEY: OnceLock<age::x25519::Identity> = OnceLock::new();
        let key = KEY.get_or_init(age::x25519::Identity::generate);
        while let Ok((request, reply)) = rx.recv() {
            let records = RECORDS.get_or_init(Default::default);
            let outcome = rt.block_on(async {
                match request {
                    Q::Recipient => R::Recipient {
                        key: key.to_public().to_string(),
                        namespace: "fixture-namespace".into(),
                    },
                    Q::ConnectFirebase {
                        name,
                        envelope,
                        site,
                        actions,
                    } => {
                        let data = age::decrypt(key, &envelope).unwrap();
                        let msg: w::PrivateInput = serde_json::from_slice(&data).unwrap();
                        assert_eq!(msg.name, name);
                        let mut tokens = match msg.value {
                            w::InputValue::Firebase { tokens, .. } => tokens,
                            w::InputValue::FirebaseCode {
                                proof,
                                code,
                                client_secret,
                            } => {
                                let proof = age::decrypt(key, &proof).unwrap();
                                let input: w::PrivateInput =
                                    serde_json::from_slice(&proof).unwrap();
                                let w::InputValue::FirebaseProof(p) = input.value else {
                                    panic!("expected proof")
                                };
                                match sinomo_firebase_hosting::testing::redeem_at(
                                    &google,
                                    &p,
                                    &code,
                                    client_secret.as_deref(),
                                )
                                .await
                                {
                                    Ok(v) => serde_json::from_str(v.expose_secret()).unwrap(),
                                    Err(_) => return R::Reconnect,
                                }
                            }
                            _ => panic!("wrong credential type"),
                        };
                        tokens["site"] = json!(site);
                        tokens["actions"] = json!(actions);
                        records
                            .lock()
                            .unwrap()
                            .insert((root.clone(), name.clone()), tokens);
                        R::Stored {
                            reference: name,
                            revision: 2,
                        }
                    }
                    Q::UseFirebase {
                        name: _,
                        reference,
                        site,
                        action,
                        expected_release,
                        version,
                        confirm_site,
                    } => {
                        let id = (root.clone(), reference);
                        let mut token = records.lock().unwrap().get(&id).unwrap().clone();
                        let action = VaultAction::Firebase {
                            endpoint: site.destination().unwrap(),
                            site,
                            action,
                            expected_release,
                            version,
                            confirm_site,
                        };
                        let mut refreshed = false;
                        loop {
                            match sinomo_firebase_hosting::testing::protected_site_at(
                                &google,
                                &action,
                                &SecretValue::new(token.to_string()),
                                None,
                            )
                            .await
                            {
                                Ok(v) => break R::Firebase(v),
                                Err(Failure::RefreshRequired) if !refreshed => {
                                    refreshed = true;
                                    let Some(oauth) = oauth.as_ref() else {
                                        break R::Reconnect;
                                    };
                                    let Ok(t) = google
                                        .token(
                                            oauth,
                                            vec![
                                                ("grant_type", "refresh_token"),
                                                (
                                                    "refresh_token",
                                                    token["refresh_token"].as_str().unwrap(),
                                                ),
                                            ],
                                        )
                                        .await
                                    else {
                                        break R::Reconnect;
                                    };
                                    token["access_token"] = t.access_token.into();
                                    if let Some(refresh) = t.refresh_token {
                                        token["refresh_token"] = refresh.into();
                                    }
                                    token["expires_at"] =
                                        (time::OffsetDateTime::now_utc().unix_timestamp() + 3600)
                                            .into();
                                    records.lock().unwrap().insert(id.clone(), token.clone());
                                }
                                Err(_) => break R::ReviewSite,
                            }
                        }
                    }
                    Q::Retire { name } => {
                        records.lock().unwrap().remove(&(root.clone(), name));
                        R::Retired
                    }
                    _ => panic!("unexpected fixture operation"),
                }
            });
            let _ = reply.send(Ok(outcome));
        }
    });
    (crate::google_client::Client(tx), worker)
}
async fn invoke(dir: &Path, g: &Google, op: &str, input: Value) -> Result<Value, String> {
    let (peer, worker) = fixture_broker(dir, g);
    let result = grants::run(dir, OWNER, op, &input, Some(&peer), std::future::pending())
        .await
        .map_err(|e| e.to_string());
    drop(peer);
    worker.join().unwrap();
    result
}
#[tokio::test]
async fn enroll_refresh_rotate_restrict_and_revoke() {
    let dir = tempfile::tempdir().unwrap();
    client(dir.path());
    #[derive(Default)]
    struct Cloud {
        challenge: String,
        refresh: u8,
        deny_read: bool,
        invalid: bool,
        writes: usize,
        identity: Option<String>,
        live: Value,
        default_site: bool,
    }
    let state = Arc::new(Mutex::new(Cloud {
        live: json!({"name":"r1","type":"DEPLOY","version":{"name":"sites/report/versions/v1"}}),
        ..Default::default()
    }));
    let mock = state.clone();
    let (g, _, _server) = transport(move |r| {
        let mut s = mock.lock().unwrap();
        let path = r.url().to_owned();
        let mut body = String::new();
        r.as_reader().read_to_string(&mut body).unwrap();
        if path == "/token" {
            let fields = url::form_urlencoded::parse(body.as_bytes())
                .into_owned()
                .collect::<std::collections::HashMap<_, _>>();
            assert_eq!(fields["client_id"], CLIENT);
            if fields["grant_type"] == "authorization_code" {
                assert_eq!(
                    URL_SAFE_NO_PAD.encode(Sha256::digest(fields["code_verifier"].as_bytes())),
                    s.challenge
                );
                return (
                    200,
                    json!({"access_token":"enroll-token","refresh_token":"refresh-0"}),
                );
            }
            assert_eq!(fields["refresh_token"], format!("refresh-{}", s.refresh));
            if s.invalid {
                return (
                    400,
                    json!({"error":"invalid_grant","error_description":"private detail"}),
                );
            }
            s.refresh += 1;
            return (
                200,
                json!({"access_token":"fixture-access","refresh_token":format!("refresh-{}",s.refresh),"expires_in":3600}),
            );
        }
        if s.deny_read && r.method() == &tiny_http::Method::Get {
            s.deny_read = false;
            return (401, json!({}));
        }
        if path == "/v1beta1/projects/123/sites/report" {
            assert_eq!(r.method(), &tiny_http::Method::Get);
            return (
                200,
                json!({"name":"projects/123/sites/report","type":if s.default_site{"DEFAULT_SITE"}else{"USER_SITE"},"labels":{"sinomo-owner":OWNER,"sinomo-publisher":"sites-v1","sinomo-resource":s.identity.as_deref().unwrap_or("site-id")}}),
            );
        }
        if path.ends_with("/channels/live") {
            return (200, json!({"release":s.live}));
        }
        if path.contains("/channels/live/releases") {
            return (
                200,
                json!({"releases":[{"type":"DEPLOY","version":{"name":"sites/report/versions/v1"}}]}),
            );
        }
        assert!(path.starts_with("/v1beta1/sites/report/releases"));
        s.writes += 1;
        s.live = if path.contains("versionName=") {
            json!({"name":"r3","type":"DEPLOY","version":{"name":"sites/report/versions/v1"}})
        } else {
            json!({"name":"r2","type":"SITE_DISABLE"})
        };
        (200, s.live.clone())
    });
    let dir = dir.path();
    let begin = json!({"action":"begin","owner":OWNER,"project":"123","site":"report","identity":"site-id","clientId":CLIENT,"redirect":"http://127.0.0.1:4591/","actions":["inspect","offline","restore"]});
    let attempt = invoke(dir, &g, "control", begin.clone()).await.unwrap();
    state.lock().unwrap().challenge = attempt["challenge"].as_str().unwrap().into();
    let finish = json!({"action":"complete","state":attempt["state"],"code":"once"});
    assert!(
        invoke(
            dir,
            &g,
            "control",
            json!({"action":"complete","state":"wrong","code":"x"})
        )
        .await
        .is_err()
    );
    let grant = invoke(dir, &g, "control", finish.clone()).await.unwrap();
    assert!(invoke(dir, &g, "control", finish).await.is_err());
    assert!(
        invoke(dir, &g, "delete", target())
            .await
            .unwrap_err()
            .contains("No active grant")
    );
    let mut input = target();
    assert_eq!(
        invoke(dir, &g, "inspect", input.clone()).await.unwrap()["release"],
        "r1"
    );
    state.lock().unwrap().deny_read = true;
    invoke(dir, &g, "inspect", input.clone()).await.unwrap();
    assert_eq!(state.lock().unwrap().refresh, 2);
    input["expectedRelease"] = json!("stale");
    assert!(
        invoke(dir, &g, "offline", input.clone())
            .await
            .unwrap_err()
            .contains("release changed")
    );
    input["expectedRelease"] = json!("r1");
    state.lock().unwrap().identity = Some("replaced".into());
    assert!(
        invoke(dir, &g, "offline", input.clone())
            .await
            .unwrap_err()
            .contains("ownership")
    );
    state.lock().unwrap().identity = None;
    assert_eq!(
        invoke(dir, &g, "offline", input.clone()).await.unwrap()["release"],
        "r2"
    );
    let info = invoke(dir, &g, "inspect", input.clone()).await.unwrap();
    input["expectedRelease"] = info["release"].clone();
    input["version"] = info["restorableVersion"].clone();
    assert_eq!(
        invoke(dir, &g, "restore", input).await.unwrap()["release"],
        "r3"
    );
    let status = invoke(dir, &g, "control", json!({"action":"status"}))
        .await
        .unwrap();
    assert_eq!(status["grants"][0]["lastOperation"]["action"], "restore");
    assert!(
        !status.to_string().contains("fixture-access") && !status.to_string().contains("refresh-")
    );
    {
        let mut s = state.lock().unwrap();
        s.invalid = true;
        s.deny_read = true;
    }
    assert!(
        invoke(dir, &g, "inspect", target())
            .await
            .unwrap_err()
            .contains("revoked")
    );
    assert_eq!(
        invoke(dir, &g, "list", json!({})).await.unwrap()["grants"][0]["needsReconnect"],
        true
    );
    let lock = Connection::open(dir.join("agent-grants.sqlite")).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let revoke =
        json!({"action":"revoke","project":"123","site":"report","grantId":grant["grantId"]});
    assert!(
        invoke(dir, &g, "control", revoke.clone())
            .await
            .unwrap_err()
            .contains("in progress")
    );
    drop(lock);
    invoke(dir, &g, "control", revoke).await.unwrap();
    assert_eq!(
        invoke(dir, &g, "list", json!({})).await.unwrap(),
        json!({"grants":[]})
    );
    assert!(invoke(dir, &g, "inspect", target()).await.is_err());
}

#[tokio::test]
async fn moves_retained_sqlite_grants_into_the_vault_without_reauthorization() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent-grants.sqlite");
    let db = Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE grants(id INTEGER PRIMARY KEY CHECK(id=1),state TEXT NOT NULL)")
        .unwrap();
    let legacy = json!({"schema":1,"pending":null,"grants":{"123/report":{"project":"123","site":"report","owner":OWNER,"identity":"site-id","grantId":"existing","actions":["inspect"],"authorizedAt":"2026-01-01T00:00:00.000Z","clientId":CLIENT,"refresh":"private","access":"previous-access","expires":4000000000000_i64}}});
    db.execute("INSERT INTO grants VALUES(1,?)", [legacy.to_string()])
        .unwrap();
    drop(db);
    let (g, _, _server) = transport(|req| {
        assert_eq!(
            req.headers()
                .iter()
                .find(|h| h.field.equiv("Authorization"))
                .unwrap()
                .value
                .as_str(),
            "Bearer previous-access"
        );
        assert_ne!(req.url(), "/token");
        (
            200,
            if req.url().ends_with("/channels/live") {
                json!({"release":{"name":"prior-release"}})
            } else {
                json!({"name":"projects/123/sites/report","labels":{"sinomo-owner":OWNER,"sinomo-publisher":"sites-v1","sinomo-resource":"site-id"}})
            },
        )
    });
    assert!(
        invoke(dir.path(), &g, "inspect", target())
            .await
            .unwrap_err()
            .contains("Migrate")
    );
    invoke(
        dir.path(),
        &g,
        "control",
        json!({"action":"migrate","project":"123","site":"report","grantId":"existing"}),
    )
    .await
    .unwrap();
    let bytes = std::fs::read(dir.path().join("agent-grants.sqlite")).unwrap();
    assert!(
        !bytes
            .windows(b"previous-access".len())
            .any(|s| s == b"previous-access")
    );
    let r = invoke(dir.path(), &g, "inspect", target()).await.unwrap();
    assert_eq!(r["release"], "prior-release");
    assert_eq!(r["grantId"], "existing");
    assert!(!r.to_string().contains("private"));
}

// Only the test executable accepts a mock Google endpoint. Browser acceptance
// sends real module controls over stdin and uses the same Rust HTTP and SQLite code.
#[test]
#[ignore = "fixture for the optional Playwright workflows"]
fn browser_fixture() {
    let base = std::env::var("SINOMO_TEST_FIREBASE").unwrap();
    assert!(base.starts_with("http://127.0.0.1:"));
    let owner = std::env::var("SINOMO_TEST_CLOUD_OWNER").unwrap();
    let tmp = tempfile::tempdir().unwrap();
    client(tmp.path());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        let call: Value = serde_json::from_str(&line).unwrap();
        let v = &call["input"];
        let op = call["operation"].as_str().unwrap();
        let file = call["attachment"].as_str().map(|s| {
            let mut f = tempfile::NamedTempFile::new_in(tmp.path()).unwrap();
            f.write_all(&STANDARD.decode(s).unwrap()).unwrap();
            f
        });
        let google = Google::fixture(&base);
        let (peer, worker) = fixture_broker(tmp.path(), &google);
        let run = runtime.block_on(async {
            crate::agents::dispatch(
                &google,
                Some(&peer),
                tmp.path(),
                &owner,
                op,
                v,
                file.as_ref().map(|f| f.path()),
                std::future::pending(),
            )
            .await
        });
        drop(peer);
        worker.join().unwrap();
        let result = match run {
            Ok(mut value) => {
                if op == "list" || v["action"] == "status" {
                    value["nodeId"] = json!("fixture-node");
                }
                value
            }
            Err(detail) => json!({"error":detail}),
        };
        println!("CLOUD_FIXTURE {}", json!({"id":call["id"],"result":result}));
        std::io::stdout().flush().unwrap();
    }
}

#[tokio::test]
async fn manual_delete_requires_confirmation_and_observed_absence_and_never_replays_a_write() {
    #[derive(Default)]
    struct Cloud {
        deleted: bool,
        attempts: usize,
        default_site: bool,
        write_status: u16,
    }
    let state = Arc::new(Mutex::new(Cloud::default()));
    let fixture = state.clone();
    let (g, _, _server) = transport(move |r| {
        let mut f = fixture.lock().unwrap();
        if r.url().ends_with("/channels/live") {
            return (200, json!({"release":{"name":"r1"}}));
        }
        assert_eq!(r.url(), "/v1beta1/projects/123/sites/report");
        if r.method() == &tiny_http::Method::Delete {
            f.attempts += 1;
            if f.write_status == 500 {
                f.deleted = true;
            }
            return (f.write_status, json!({}));
        }
        if f.deleted {
            return (404, json!({}));
        }
        (
            200,
            json!({"name":"projects/123/sites/report","type":if f.default_site{"DEFAULT_SITE"}else{"USER_SITE"},"labels":{"sinomo-publisher":"sites-v1","sinomo-owner":OWNER,"sinomo-resource":"site-id"}}),
        )
    });
    let mut v = target();
    v["operation"] = json!("delete");
    v["token"] = json!("temporary");
    v["expectedRelease"] = json!("r1");
    assert!(hosting::manual(&g, OWNER, &v, None).await.is_err());
    v["confirmSite"] = json!("report");
    state.lock().unwrap().default_site = true;
    assert!(
        hosting::manual(&g, OWNER, &v, None)
            .await
            .unwrap_err()
            .to_string()
            .contains("additional Firebase")
    );
    {
        let mut s = state.lock().unwrap();
        assert_eq!(s.attempts, 0);
        s.default_site = false;
        s.write_status = 401;
    }
    assert!(matches!(
        hosting::manual(&g, OWNER, &v, None).await,
        Err(crate::google::Error::Http(401))
    ));
    {
        let mut s = state.lock().unwrap();
        assert_eq!(s.attempts, 1);
        s.write_status = 200;
    }
    assert!(
        hosting::manual(&g, OWNER, &v, None)
            .await
            .unwrap_err()
            .to_string()
            .contains("unconfirmed")
    );
    state.lock().unwrap().write_status = 500;
    assert!(
        hosting::manual(&g, OWNER, &v, None)
            .await
            .unwrap()
            .is_null()
    );
    assert_eq!(state.lock().unwrap().attempts, 3);
}

fn attachment(dir: &Path) -> (std::path::PathBuf, Value, String) {
    use flate2::{Compression, write::GzEncoder};
    let mut gz = GzEncoder::new(vec![], Compression::default());
    gz.write_all(b"<h1>reviewed</h1>").unwrap();
    let bytes = gz.finish().unwrap();
    let hash = sinomo_firebase_hosting::testing::digest(&bytes);
    let manifest = json!({"/index.html":hash}).to_string();
    let revision = sinomo_firebase_hosting::testing::digest(manifest.as_bytes());
    let mut file = fs::File::create(dir.join("draft")).unwrap();
    for block in [manifest.as_bytes(), &bytes] {
        file.write_all(&(block.len() as u32).to_be_bytes()).unwrap();
        file.write_all(block).unwrap();
    }
    let mut v = target();
    v["token"] = json!("temporary");
    v["operation"] = json!("publish");
    v["revision"] = json!(revision);
    v["expectedRelease"] = Value::Null;
    (dir.join("draft"), v, hash)
}

#[tokio::test]
async fn publication_confines_uploads_rechecks_identity_and_reconciles_a_lost_release() {
    let dir = tempfile::tempdir().unwrap();
    let (file, mut v, hash) = attachment(dir.path());
    #[derive(Default)]
    struct Cloud {
        mode: u8,
        uploads: usize,
        releases: usize,
        site_reads: usize,
        live: Value,
    }
    let cloud = Arc::new(Mutex::new(Cloud::default()));
    let fixture = cloud.clone();
    let (g, _, _server) = transport(move |r| {
        let mut s = fixture.lock().unwrap();
        let path = r.url();
        let version = "sites/report/versions/v1";
        if path.ends_with("/sites/report") {
            s.site_reads += 1;
            return (
                200,
                json!({"name":"projects/123/sites/report","labels":{"sinomo-publisher":"sites-v1","sinomo-owner":OWNER,"sinomo-resource":if s.mode==3 && s.site_reads>=2 {"replaced"}else{"site-id"}}}),
            );
        }
        if path.ends_with("/channels/live") {
            return (200, json!({"release":s.live}));
        }
        if path.ends_with("/versions") {
            return (200, json!({"name":version}));
        }
        if path.ends_with(":populateFiles") {
            let host = r
                .headers()
                .iter()
                .find(|h| h.field.equiv("Host"))
                .unwrap()
                .value
                .as_str();
            return (
                200,
                json!({"uploadUrl":if s.mode==0{"https://example.invalid/files".into()}else{format!("http://{host}/upload/{version}/files")},"uploadRequiredHashes":[if s.mode==1{"unreviewed"}else{&hash}]}),
            );
        }
        if path.starts_with("/upload/") {
            s.uploads += 1;
            return (200, json!({}));
        }
        if r.method() == &tiny_http::Method::Patch {
            return (
                200,
                json!({"name":version,"status":if s.mode==2{"CREATED"}else{"FINALIZED"}}),
            );
        }
        assert!(path.starts_with("/v1beta1/sites/report/releases?"));
        s.releases += 1;
        let release: Value = serde_json::from_reader(r.as_reader()).unwrap();
        s.live = json!({"version":{"name":version},"message":release["message"],"name":"r1"});
        (503, json!({}))
    });
    for (mode, detail) in [
        (0, "destination"),
        (1, "outside"),
        (2, "finalize"),
        (3, "ownership"),
    ] {
        {
            let mut s = cloud.lock().unwrap();
            s.mode = mode;
            s.site_reads = 0;
        }
        let err = hosting::manual(&g, OWNER, &v, Some(&file))
            .await
            .unwrap_err();
        assert!(err.to_string().contains(detail), "{err}");
        let s = cloud.lock().unwrap();
        assert_eq!(s.releases, 0);
        if mode < 2 {
            assert_eq!(s.uploads, 0);
        }
    }
    cloud.lock().unwrap().mode = 4;
    assert_eq!(
        hosting::manual(&g, OWNER, &v, Some(&file)).await.unwrap()["name"],
        "r1"
    );
    assert_eq!(
        hosting::manual(&g, OWNER, &v, Some(&file)).await.unwrap()["name"],
        "r1"
    );
    assert_eq!(cloud.lock().unwrap().releases, 1);
    v["revision"] = json!("tampered");
    assert!(
        hosting::manual(&g, OWNER, &v, Some(&file))
            .await
            .unwrap_err()
            .to_string()
            .contains("revision mismatch")
    );
}

#[tokio::test]
async fn offline_consent_is_single_use_and_cannot_cross_the_agent_boundary() {
    let dir = tempfile::tempdir().unwrap();
    client(dir.path());
    let (google, _, _server) = transport(|request| {
        assert_eq!(request.url(), "/token");
        (200, json!({"access_token":"short-lived"}))
    });
    let begin = json!({"action":"begin","project":"123","site":"report","owner":OWNER,"identity":"site-id","actions":["inspect"],"clientId":CLIENT,"redirect":"http://127.0.0.1:4567/"});
    let attempt = invoke(dir.path(), &google, "control", begin.clone())
        .await
        .unwrap();
    let complete = json!({"action":"complete","state":attempt["state"],"code":"test-code"});
    let err = invoke(dir.path(), &google, "control", complete.clone())
        .await
        .unwrap_err();
    assert!(err.contains("Reconnect to Google"));
    assert!(
        invoke(dir.path(), &google, "control", complete)
            .await
            .unwrap_err()
            .contains("expired or was replaced")
    );
    let attempt = invoke(dir.path(), &google, "control", begin).await.unwrap();
    let db = Connection::open(dir.path().join("agent-grants.sqlite")).unwrap();
    db.execute(
        "UPDATE grants SET state=json_set(state,'$.pending.expires',0)",
        [],
    )
    .unwrap();
    let complete = json!({"action":"complete","state":attempt["state"],"code":"test-code"});
    assert!(
        invoke(dir.path(), &google, "control", complete)
            .await
            .unwrap_err()
            .contains("expired or was replaced")
    );
    let result = crate::agents::dispatch(
        &google,
        None,
        dir.path(),
        OWNER,
        "list",
        &json!({"action":"hosting","operation":"signIn","token":"manual"}),
        None,
        std::future::pending(),
    )
    .await
    .unwrap();
    assert_eq!(result, json!({"grants":[]}));
}

#[tokio::test]
async fn cancelled_grant_operation_releases_the_database_without_a_cloud_write() {
    let dir = tempfile::tempdir().unwrap();
    let (google, _, _server) = transport(|_| panic!("cancelled operation contacted Google"));
    let error = grants::run(
        dir.path(),
        OWNER,
        "control",
        &json!({"action":"status"}),
        None,
        std::future::ready(()),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("interrupted"));
    assert_eq!(
        invoke(dir.path(), &google, "list", json!({}))
            .await
            .unwrap(),
        json!({"grants":[]})
    );
}
