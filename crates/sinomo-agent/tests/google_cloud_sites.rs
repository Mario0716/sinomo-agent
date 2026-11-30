#[path = "fixtures/native_module.rs"]
mod native_module;

use sinomo_runtime::{module::*, module_api::app::*};

#[test]
fn active_google_cloud_serves_the_review_command_from_the_catalog() {
    let temp = sinomo_testdir::TestDir::new("google-cloud-sites");
    let root = temp.path();
    let descriptor = native_module::install(root, &native_module::build("sinomo-google-cloud"));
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
    assert_eq!(entries.len(), 2);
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
        assert!(
            matches!(&response.effects[..],[AppEffect::OpenBrowserDocument { html,request_site_draft,.. }] if html.contains("class Hosting") && *request_site_draft==req.contribution_id.ends_with("review-site"))
        );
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
