#[path = "fixtures/native_module.rs"]
mod native_module;

use sinomo_runtime::{module::*, module_api::app::*};

#[test]
fn active_google_cloud_serves_dashboard_controls_and_scoped_agent_tools() {
    let temp = sinomo_testdir::TestDir::new("google-cloud-sites");
    let root = temp.path();
    let library = native_module::build("sinomo-google-cloud");
    let descriptor = native_module::install(root, &library);
    native_module::install(root, &native_module::build("sinomo-agent-timeline"));
    let mut catalog = ComponentCatalog::builder();
    for registration in active_native_dylib_module_registrations(root).unwrap() {
        for resource in &registration.surfaces.declarative_resources {
            sinomo_agent::SkillCatalogWrite::from_embedded_module_resource(&registration, resource)
                .expect("valid agent skill")
                .expect("embedded skill available to agent");
        }
        catalog = catalog.register_module(registration).unwrap();
    }
    let catalog = catalog.build().unwrap();
    let bindings = sinomo_agent::AgentModuleToolProjection::from_registry(catalog.modules())
        .project_bindings();
    let cloud: Vec<_> = bindings
        .iter()
        .filter(|b| b.category == "google-cloud")
        .collect();
    assert_eq!(cloud.len(), 5);
    let delete = cloud.iter().find(|b| b.route.ends_with("/delete")).unwrap();
    assert_eq!(
        delete.descriptor.spec.name,
        "module_rpc_google_cloud_cloud_hosting_delete"
    );
    assert_eq!(
        delete.descriptor.input_schema["properties"]["input"]["properties"]["confirmSite"]["type"],
        "string"
    );
    let snapshots = ModuleRegistrySnapshotStore::new(catalog.modules().clone()).unwrap();
    let ui = ui_extension_catalog_response(
        &snapshots.active_snapshot().unwrap(),
        &UiExtensionCatalogRequest {
            extension_point_id: None,
        },
        root,
    )
    .unwrap();
    let entries: Vec<_> = ui
        .entries
        .iter()
        .filter(|entry| {
            entry.contribution.extension_point_id == APP_COMMANDS
                && entry.module_id
                    == ModuleId::from_legacy_named(&descriptor.module_id)
                        .unwrap()
                        .as_str()
        })
        .collect();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].module_id, "20mc1w7kg9wygavrqsc2w6g8fx");
    assert!(
        descriptor
            .surfaces
            .declarative_resources
            .iter()
            .any(|s| s.id == "publish-site")
    );
    for entry in entries {
        let req = AppCommandRequest {
            module_id: entry.module_id.clone(),
            contribution_id: entry.contribution.contribution_id.clone(),
            expected_generation: Some(ui.registry_generation),
            context: Default::default(),
        };
        let response = run_app_command(root, req.clone()).unwrap();
        if req.contribution_id.ends_with("show-resources") {
            let [AppEffect::ShowPanel { contribution_id }] = &response.effects[..] else {
                panic!("expected dock panel")
            };
            let panel = workspace_document(
                root,
                WorkspaceDocumentRequest {
                    module_id: req.module_id.clone(),
                    contribution_id: contribution_id.clone(),
                    expected_generation: ui.registry_generation,
                },
            )
            .unwrap();
            assert!(panel.html.contains("<title>Cloud Resources</title>"));
            assert!(panel.controls);
            let control = |input| {
                control_workspace_document(
                    root,
                    WorkspaceDocumentControlRequest {
                        document: WorkspaceDocumentRequest {
                            module_id: req.module_id.clone(),
                            contribution_id: contribution_id.clone(),
                            expected_generation: ui.registry_generation,
                        },
                        input,
                    },
                )
            };
            let status = control(serde_json::json!({"action":"status"})).unwrap();
            assert_eq!(status["grants"], serde_json::json!([]));
            let owner = format!("node-{}", status["nodeId"].as_str().unwrap());
            let client_id = "fixture.apps.googleusercontent.com";
            let dir = sinomo_runtime::local::SinomoDataDir::new(root)
                .module_runtime_dir()
                .join(&req.module_id);
            std::fs::write(
                dir.join("desktop-oauth-client.json"),
                serde_json::to_vec(&serde_json::json!({"installed":{"client_id":client_id}}))
                    .unwrap(),
            )
            .unwrap();
            let pending=control(serde_json::json!({"action":"begin","project":"123","site":"example","identity":"id-example","owner":owner,"clientId":client_id,"redirect":"http://127.0.0.1:4567/","actions":["inspect"]})).unwrap();
            assert_eq!(pending["challenge"].as_str().unwrap().len(), 43);
            assert!(pending.get("verifier").is_none());
            assert_eq!(
                control(serde_json::json!({"action":"status"})).unwrap()["grants"],
                serde_json::json!([])
            );
            assert!(control(serde_json::json!({"action":"begin","project":"123","site":"example","owner":"cluster-other"})).is_err());
        } else {
            assert!(
                matches!(&response.effects[..],[AppEffect::OpenBrowserDocument { html,request_site_draft,.. }] if html.contains("class Hosting") && *request_site_draft==req.contribution_id.ends_with("review-site"))
            );
        }
        assert!(
            run_app_command(
                root,
                AppCommandRequest {
                    expected_generation: Some(ui.registry_generation + 1),
                    ..req
                }
            )
            .is_err()
        );
    }
    let services = materialize_module_service_snapshot(
        sinomo_runtime::service::ServiceRegistry::default(),
        module_service_snapshot(&snapshots).unwrap(),
        root.to_owned(),
        std::sync::Arc::new(PassthroughNativeModuleRequestPreparer),
        NativeModuleServiceMaterialization::new("test.google-cloud"),
    )
    .unwrap();
    let route = services
        .route("/module/google-cloud/hosting/inspect")
        .unwrap();
    assert_eq!(route.auth_scope.as_deref(), Some("local-or-cluster-member"));
    // A standalone daemon has a signing key and no cluster member record.
    assert!(!route.exact_member_identity);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let invoke = |route: &str, input: serde_json::Value| {
        use sinomo_runtime::{
            network::ObjectRpcRequest,
            service::{ServiceContext, ServiceSigner},
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = ServiceContext::new(
            std::sync::Arc::new(sinomo_runtime::local::SinomoDataDir::new(root)),
            None,
            ServiceSigner::Local,
            Default::default(),
            Box::new(AgentReply(tx)),
        );
        let request = ObjectRpcRequest::encode_body(route, "google-cloud", &input).unwrap();
        runtime.block_on(services.dispatch(ctx, request))?;
        Ok::<_, sinomo_runtime::service::ServiceError>(
            rx.recv()
                .unwrap()
                .response
                .decode_body::<serde_json::Value>()
                .unwrap(),
        )
    };
    let result = invoke(
        "/module/google-cloud/hosting/list",
        serde_json::json!({"action":"begin"}),
    )
    .unwrap();
    assert_eq!(result["grants"], serde_json::json!([]));
    let denied = invoke(
        "/module/google-cloud/hosting/delete",
        serde_json::json!({"site":"example","project":"123","action":"complete"}),
    )
    .unwrap_err();
    assert!(denied.to_string().contains("No active grant"), "{denied}");
    remove_native_dylib_module_loader_state(
        root,
        &ModuleId::from_legacy_named(&descriptor.module_id).unwrap(),
    )
    .unwrap();
    assert!(
        run_app_command(
            root,
            AppCommandRequest {
                module_id: descriptor.module_id,
                contribution_id: "module.google-cloud.publications".into(),
                expected_generation: None,
                context: Default::default(),
            }
        )
        .is_err()
    );
}

struct AgentReply(std::sync::mpsc::Sender<sinomo_runtime::network::ObjectRpcOutgoingResponse>);
impl sinomo_runtime::service::ResponseSink for AgentReply {
    fn send(
        self: Box<Self>,
        response: sinomo_runtime::network::ObjectRpcOutgoingResponse,
    ) -> Result<(), sinomo_runtime::service::ServiceError> {
        self.0.send(response).unwrap();
        Ok(())
    }
}
