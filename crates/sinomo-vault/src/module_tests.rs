use super::*;
use crate::{ReplicaStore, renewal::tests::Authority, service::renewal_test_service};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use sinomo_core::{
    ClusterBootstrapState, ClusterMemberRecord, node::load_or_create_main_node_identity,
    network::ClusterPaths,
};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

const MODULE: &str = "module.fixture";
const ISOLATED: &str = "SINOMO_VAULT_TEST_ISOLATED_RECIPIENT";

#[test]
fn isolated_recipient() {
    if std::env::var_os(ISOLATED).is_none() {
        return;
    }
    let private = age::x25519::Identity::generate();
    println!("VAULT-FIXTURE {}", private.to_public());
    std::io::stdout().flush().unwrap();
    let mut lines = std::io::stdin().lock().lines();
    let (key, namespace): (String, String) =
        serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    let value = Id::generate().to_string().into_bytes();
    let protected = wire::PrivateInput {
        namespace,
        module: MODULE.into(),
        name: "settings".into(),
        expected_revision: None,
        value: wire::InputValue::Private(value.clone()),
    };
    let bytes = age::encrypt(
        &key.parse::<age::x25519::Recipient>().unwrap(),
        &serde_json::to_vec(&protected).unwrap(),
    )
    .unwrap();
    println!("VAULT-FIXTURE {}", STANDARD.encode(bytes));
    std::io::stdout().flush().unwrap();
    let result = STANDARD.decode(lines.next().unwrap().unwrap()).unwrap();
    assert_eq!(age::decrypt(&private, &result).unwrap(), value);
}

#[test]
fn private_storage_binds_its_return_to_the_isolated_recipient_and_active_image() {
    let root = tempfile::tempdir().unwrap();
    let data = SinomoDataDir::new(root.path());
    let node = Id::generate();
    let cluster = Id::generate();
    let key = load_or_create_main_node_identity(&data.root())
        .unwrap()
        .public_key;
    let member = ClusterMemberRecord::local_voter(
        cluster.clone(),
        node.clone(),
        "fixture",
        key.clone(),
        time::OffsetDateTime::UNIX_EPOCH,
    );
    let paths = ClusterPaths::new(&data);
    sinomo_core::cluster::write_cluster_state(
        &paths,
        &ClusterBootstrapState {
            cluster_id: cluster.clone(),
            cluster_name: "fixture".into(),
            local_node_id: node.clone(),
            local_node_display_name: "fixture".into(),
            term: 1,
            kv_revision: 1,
            members: vec![member.clone()],
            initialized_at: time::OffsetDateTime::UNIX_EPOCH,
            updated_at: time::OffsetDateTime::UNIX_EPOCH,
        },
    )
    .unwrap();
    let db = Arc::new(Authority::default());
    db.0.lock()
        .unwrap()
        .put_serde(sinomo_core::node::cluster_member_key(&node), &member, None)
        .unwrap();
    let id = sinomo_module::parse_native_dylib_module_id(MODULE).unwrap();
    let mut image = NativeDylibModuleLoaderState {
        module_id: id.clone(),
        artifact_id: None,
        content_hash: format!("blake3:{}", "1".repeat(64)),
        replaces_content_hash: None,
        cache_key: "module/fixture".into(),
        library_name: "fixture.so".into(),
        platform_triple: "fixture".into(),
        native_abi_version: 2,
        interface_version: "1.0.0".into(),
        activated_at: "first".into(),
        source: "fixture".into(),
    };
    sinomo_module::write_native_dylib_module_loader_state(root.path(), &image).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "module_bridge::tests::isolated_recipient",
            "--nocapture",
        ])
        .env(ISOLATED, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut send = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut read = || {
        lines
            .by_ref()
            .find_map(|line| {
                line.unwrap()
                    .split_once("VAULT-FIXTURE ")
                    .map(|(_, message)| message.to_owned())
            })
            .expect("isolated recipient reply")
    };
    let recipient = read();
    let mut store = ReplicaStore::new(&data);
    store.initialize(b"module test").unwrap();
    store.enroll(&cluster, &node, &key).unwrap();
    store
        .approve_module(MODULE, &image.content_hash, Some(recipient.clone()), None)
        .unwrap();
    let mut service = renewal_test_service(
        data.clone(),
        store,
        Arc::new(|_, _| panic!("private item is not renewable")),
    );
    service.cluster = Some(db);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let host = Arc::new(Host {
        service,
        runtime: rt.handle().clone(),
    });
    let bound = BoundInvocation {
        host: Arc::downgrade(&host),
        data: data.clone(),
        module: MODULE.into(),
        digest: image.content_hash.clone(),
        activated: image.activated_at.clone(),
        id: id.clone(),
        cancel: NativeModuleOperationCancellationToken::new(),
    };
    let call = |op: wire::ModuleSecretRequest| {
        let request = HostServiceRequest {
            interface_id: wire::INTERFACE.into(),
            interface_version: wire::VERSION.into(),
            operation: wire::ACCESS.into(),
            payload_sobj: encode_sobj(&op).unwrap(),
        };
        bound
            .host_service(&request)
            .map(|v| decode_sobj::<wire::ModuleSecretReply>(&v).unwrap())
    };
    let wire::ModuleSecretReply::Recipient { key, namespace } =
        call(wire::ModuleSecretRequest::Recipient).unwrap()
    else {
        panic!("missing recipient")
    };
    writeln!(
        send,
        "{}",
        serde_json::to_string(&(key, namespace)).unwrap()
    )
    .unwrap();
    let created = call(wire::ModuleSecretRequest::PutPrivate {
        name: "settings".into(),
        envelope: STANDARD.decode(read()).unwrap(),
    })
    .unwrap();
    assert!(matches!(
        created,
        wire::ModuleSecretReply::Stored { revision: 2, .. }
    ));
    {
        let mut live = host.service.live.lock().unwrap();
        live.store = ReplicaStore::new(&data);
        live.store.unlock(b"module test").unwrap();
    }
    let wire::ModuleSecretReply::Encrypted(ciphertext) =
        call(wire::ModuleSecretRequest::ReadPrivate {
            name: "settings".into(),
        })
        .unwrap()
    else {
        panic!("raw read or missing item")
    };
    assert!(age::decrypt(&age::x25519::Identity::generate(), &ciphertext).is_err());
    writeln!(send, "{}", STANDARD.encode(ciphertext)).unwrap();
    drop(send);
    assert!(child.wait().unwrap().success());
    let stranger = BoundInvocation {
        module: "module.stranger".into(),
        host: bound.host.clone(),
        data: data.clone(),
        id: id.clone(),
        digest: image.content_hash.clone(),
        activated: image.activated_at.clone(),
        cancel: bound.cancel.clone(),
    };
    assert!(stranger.authorize(&host.service).is_err());
    image.activated_at = "replacement".into();
    sinomo_module::write_native_dylib_module_loader_state(root.path(), &image).unwrap();
    assert!(
        call(wire::ModuleSecretRequest::ReadPrivate {
            name: "settings".into()
        })
        .is_err()
    );
}
