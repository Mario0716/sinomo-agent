//! Desktop site publishing and resource management with optional node-local
//! renewable grants for scoped, unattended Firebase Hosting operations.
mod agents;
mod google;
mod grants;
mod google_client;
mod google_broker;
pub use google_broker::{protected_site, redeem_firebase};
mod hosting;
mod publish;
use serde::Serialize;
use sinomo_module_api::{app::*, host::InvocationHost, *};

const MODULE: &str = "module.google-cloud";
const SERVICE: &str = "google-cloud-publications";
const OPEN: &str = "module.google-cloud.publications";
const REVIEW: &str = "module.google-cloud.review-site";
const DASHBOARD: &str = "module.google-cloud.resources";
const SHOW_DASHBOARD: &str = "module.google-cloud.show-resources";
const DASHBOARD_SERVICE: &str = "google-cloud-resources";
fn document(template: &str) -> String {
    template.replace("/* HOSTING_MODULE */", include_str!("../web/hosting.mjs"))
}
static LIFECYCLE: NativeModuleLifecycle = NativeModuleLifecycle::new();

fn run_command(invocation: AppCommandInvocation) -> Result<AppCommandResponse, String> {
    if invocation.contribution_id == SHOW_DASHBOARD {
        return Ok(AppCommandResponse {
            effects: vec![AppEffect::ShowPanel {
                contribution_id: DASHBOARD.into(),
            }],
        });
    }
    let request_site_draft = match invocation.contribution_id.as_str() {
        OPEN => false,
        REVIEW => true,
        _ => return Err("unknown Google Cloud command".into()),
    };
    let html = document(include_str!("../web/publications.html"));
    let response = AppCommandResponse {
        effects: vec![AppEffect::OpenBrowserDocument {
            html,
            connect_origins: vec![],
            request_site_draft,
            control_contribution_id: Some(DASHBOARD.into()),
        }],
    };
    response.validate()?;
    Ok(response)
}

pub fn descriptor() -> NativeModuleDescriptor {
    let commands = [
        (SHOW_DASHBOARD, "Cloud Resources"),
        (OPEN, "Google Cloud Publications"),
        (REVIEW, "Review selected site draft"),
    ];
    let mut contributions: Vec<_> = commands
        .into_iter()
        .map(|(id, title)| UiExtensionContribution {
            contribution_id: id.into(),
            extension_point_id: APP_COMMANDS.into(),
            extension_point_version: "1.0.0".into(),
            group: "publishing".into(),
            order: 0,
            before: vec![],
            after: vec![],
            when: vec![],
            payload: UiContributionPayload::Declarative {
                schema_id: APP_COMMAND_SCHEMA.into(),
                payload_sobj: encode_sobj(&AppCommandDefinition {
                    title: title.into(),
                    keywords: "publish website Firebase hosting public link report".into(),
                    suggested_shortcut: None,
                    service_id: SERVICE.into(),
                })
                .expect("static command definition"),
            },
        })
        .collect();
    contributions.push(UiExtensionContribution {
        contribution_id: DASHBOARD.into(),
        extension_point_id: WORKSPACE_PANELS.into(),
        extension_point_version: "1.0.0".into(),
        group: "publishing".into(),
        order: 0,
        before: vec![],
        after: vec![],
        when: vec![],
        payload: UiContributionPayload::Declarative {
            schema_id: WORKSPACE_DOCUMENT_SCHEMA.into(),
            payload_sobj: encode_sobj(&WorkspacePanelDefinition {
                label: "Cloud Resources".into(),
                service_id: DASHBOARD_SERVICE.into(),
            })
            .expect("static panel definition"),
        },
    });
    let mut operations = vec![
        APP_COMMAND_RUN.into(),
        WORKSPACE_DOCUMENT_GET.into(),
        WORKSPACE_DOCUMENT_CONTROL.into(),
    ];
    operations.extend(
        agents::AGENT_OPERATIONS
            .iter()
            .map(|op| agents::operation(op)),
    );
    NativeModuleDescriptor {
        module_id: MODULE.into(),
        module_version: env!("CARGO_PKG_VERSION").into(),
        owner: MODULE.into(),
        native_abi_version: SINOMO_NATIVE_MODULE_ABI_VERSION,
        backend: NativeModuleBackend::NativeDylib,
        interface_version: "sinomo.google-cloud.sites.v1".into(),
        platform_triple: format!(
            "{}-{}-{}",
            std::env::consts::ARCH,
            std::env::consts::OS,
            std::env::consts::FAMILY
        ),
        supported_operations: operations.clone(),
        capabilities: operations.clone(),
        surfaces: NativeModuleSurfaces {
            ui_contributions: contributions,
            storage_owners: vec![MODULE.into()],
            object_rpc_routes: agents::AGENT_OPERATIONS.iter().map(|name|agents::route(name)).collect(),
            capability_exports: operations.clone(),
            declarative_resources: vec![NativeModuleDeclarativeResource {
                id: "publish-site".into(),
                kind: "skill".into(),
                path: "skills/publish-site/SKILL.md".into(),
                description: "Prepare a private static website for the user to review and publish through Google Cloud Publications.".into(),
                target_agents: vec![],
                model_families: vec![],
                activation_tags: vec!["publishing".into()],
                required_capabilities: vec![],
                embedded_text: Some(include_str!("../skills/publish-site/SKILL.md").into()),
            }, NativeModuleDeclarativeResource {
                id:"manage-hosting".into(),kind:"skill".into(),path:"skills/manage-hosting/SKILL.md".into(),
                description:"Inspect and manage explicitly delegated Firebase Hosting sites using the Google Cloud module.".into(),
                target_agents:vec![],model_families:vec![],activation_tags:vec!["hosting".into()],required_capabilities:vec![],
                embedded_text:Some(include_str!("../skills/manage-hosting/SKILL.md").into()),
            }],
            ..Default::default()
        },
        component: ComponentDescriptor::new(MODULE, env!("CARGO_PKG_VERSION"))
            .with_display_name("Google Cloud")
            .require(ServiceRequirement::new(vault::INTERFACE,vault::VERSION).with_operation(vault::ACCESS))
            .with_offer(ServiceOffer::new(DASHBOARD_SERVICE, WORKSPACE_DOCUMENT_INTERFACE, "1.0.0").with_operation(ServiceOperationOffer::new(WORKSPACE_DOCUMENT_GET)).with_operation(ServiceOperationOffer::new(WORKSPACE_DOCUMENT_CONTROL)))
            .with_offer(
                ServiceOffer::new(SERVICE, APP_COMMAND_INTERFACE, "1.0.0")
                    .with_operation(ServiceOperationOffer::new(APP_COMMAND_RUN)),
            ),
    }
}
#[unsafe(no_mangle)]
pub extern "C" fn sinomo_module_api_version() -> u32 {
    SINOMO_NATIVE_MODULE_ABI_VERSION
}
#[unsafe(no_mangle)]
pub extern "C" fn sinomo_module_descriptor(
    out: *mut SinomoModuleByteBuffer,
) -> SinomoModuleStatusCode {
    write(out, &descriptor())
}
#[unsafe(no_mangle)]
pub extern "C" fn sinomo_module_init(host: SinomoModuleHostApiV2) -> SinomoModuleStatusCode {
    if host.abi_version != SINOMO_NATIVE_MODULE_ABI_VERSION {
        return SINOMO_MODULE_STATUS_UNSUPPORTED_ABI;
    }
    if LIFECYCLE.initialize() {
        SINOMO_MODULE_STATUS_OK
    } else {
        SINOMO_MODULE_STATUS_RUNTIME_ERROR
    }
}
#[unsafe(no_mangle)]
pub extern "C" fn sinomo_module_shutdown() -> SinomoModuleStatusCode {
    if LIFECYCLE.begin_shutdown() {
        SINOMO_MODULE_STATUS_OK
    } else {
        SINOMO_MODULE_STATUS_RUNTIME_ERROR
    }
}
#[unsafe(no_mangle)]
pub extern "C" fn sinomo_module_free_buffer(buffer: SinomoModuleByteBuffer) {
    unsafe {
        drop(SinomoModuleByteBuffer::into_vec(buffer));
    }
}
#[unsafe(no_mangle)]
pub extern "C" fn sinomo_module_invoke(
    request: SinomoModuleByteSlice,
    out: *mut SinomoModuleByteBuffer,
) -> SinomoModuleStatusCode {
    invoke(request, out, None)
}
#[unsafe(no_mangle)]
pub extern "C" fn sinomo_module_invoke_with_host_v1(
    request: SinomoModuleByteSlice,
    host: InvocationHost,
    out: *mut SinomoModuleByteBuffer,
) -> SinomoModuleStatusCode {
    invoke(request, out, Some(&host))
}
fn invoke(
    request: SinomoModuleByteSlice,
    out: *mut SinomoModuleByteBuffer,
    host: Option<&InvocationHost>,
) -> SinomoModuleStatusCode {
    let Some(_lease) = LIFECYCLE.begin_invocation() else {
        return SINOMO_MODULE_STATUS_RUNTIME_ERROR;
    };
    let response = std::panic::catch_unwind(|| -> Result<NativeModuleResponse, String> {
        let request: NativeModuleRequest =
            decode_sobj(unsafe { request.as_slice() }).map_err(|e| e.to_string())?;
        match request {
            NativeModuleRequest::ProbeCapabilities(_) => Ok(NativeModuleResponse::Capabilities(
                NativeModuleCapabilitiesResponse {
                    descriptor: descriptor(),
                },
            )),
            NativeModuleRequest::Invoke(request) => {
                let payload_sobj = match request.operation.as_str() {
                    WORKSPACE_DOCUMENT_GET => {
                        let panel: String =
                            decode_sobj(&request.payload_sobj).map_err(|e| e.to_string())?;
                        if panel != DASHBOARD {
                            return Err("unknown dashboard".into());
                        }
                        let response = WorkspaceDocument {
                            controls: true,
                            html: document(include_str!("../web/dashboard.html")),
                            connect_origins: vec![],
                        };
                        response.validate()?;
                        encode_sobj(&response)
                    }
                    APP_COMMAND_RUN => {
                        let payload =
                            decode_sobj(&request.payload_sobj).map_err(|e| e.to_string())?;
                        let response = run_command(payload)?;
                        encode_sobj(&response)
                    }
                    op if op == WORKSPACE_DOCUMENT_CONTROL
                        || agents::AGENT_OPERATIONS
                            .iter()
                            .any(|a| agents::operation(a) == op) =>
                    {
                        let input = if op == WORKSPACE_DOCUMENT_CONTROL {
                            let control: WorkspaceDocumentControlRequest =
                                decode_sobj(&request.payload_sobj)
                                    .map_err(|_| "invalid panel control request")?;
                            if control.document.contribution_id != DASHBOARD {
                                return Err("unknown control panel".into());
                            }
                            control.input
                        } else {
                            decode_sobj(&request.payload_sobj)
                                .map_err(|_| "invalid Hosting request payload")?
                        };
                        let result = agents::execute(
                            request.host_data_dir_root.as_deref(),
                            op,
                            input,
                            request.request_body.as_ref(),
                            host,
                        )?;
                        encode_sobj(&result)
                    }
                    _ => return Err("unsupported Google Cloud operation".into()),
                }
                .map_err(|e| e.to_string())?;
                Ok(NativeModuleResponse::Invocation(
                    NativeModuleInvocationResponse {
                        operation: request.operation,
                        payload_sobj,
                        response_body: None,
                    },
                ))
            }
        }
    })
    .unwrap_or_else(|_| Err("Google Cloud module panicked".into()));
    write(
        out,
        &response.unwrap_or_else(|detail| {
            NativeModuleResponse::Error(NativeModuleErrorResponse {
                code: "google-cloud".into(),
                detail,
            })
        }),
    )
}
fn write<T: Serialize>(out: *mut SinomoModuleByteBuffer, value: &T) -> SinomoModuleStatusCode {
    if out.is_null() {
        return SINOMO_MODULE_STATUS_INVALID_ARGUMENT;
    }
    match encode_sobj(value) {
        Ok(bytes) => {
            unsafe {
                *out = SinomoModuleByteBuffer::from_vec(bytes);
            }
            SINOMO_MODULE_STATUS_OK
        }
        Err(_) => SINOMO_MODULE_STATUS_RUNTIME_ERROR,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn commands_only_deliver_review_documents() {
        let descriptor = descriptor();
        descriptor.component.validate().unwrap();
        for (id, selected) in [(OPEN, false), (REVIEW, true)] {
            let response = run_command(AppCommandInvocation {
                contribution_id: id.into(),
                context: Default::default(),
            })
            .unwrap();
            assert!(
                matches!(&response.effects[..], [AppEffect::OpenBrowserDocument {html,request_site_draft,..}] if *request_site_draft == selected && html.contains("class Hosting") && !html.contains("/* HOSTING_MODULE */"))
            );
        }
        assert!(
            run_command(AppCommandInvocation {
                contribution_id: "publish".into(),
                context: Default::default()
            })
            .is_err()
        );
    }
}

#[cfg(test)]
mod native_tests;
