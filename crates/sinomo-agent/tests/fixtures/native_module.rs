use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub fn build(package: &str) -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let output = Command::new(env!("CARGO"))
        .current_dir(manifest.parent().unwrap().parent().unwrap())
        .args([
            "build",
            "--locked",
            "--message-format=json-render-diagnostics",
            "-p",
            package,
        ])
        .stderr(Stdio::inherit())
        .output()
        .expect("build native test module");
    assert!(output.status.success(), "failed to build {package}");

    let name = package.replace('-', "_");
    for line in output
        .stdout
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let message: serde_json::Value = serde_json::from_slice(line).expect("Cargo build message");
        if message["reason"] == "compiler-artifact" && message["target"]["name"] == name {
            for file in message["filenames"].as_array().expect("artifact filenames") {
                let file = file.as_str().expect("artifact path");
                if file.ends_with(std::env::consts::DLL_SUFFIX) {
                    return PathBuf::from(file);
                }
            }
        }
    }
    panic!("Cargo reported no dynamic library for {package}");
}

#[allow(dead_code)]
pub fn install(root: &Path, library: &Path) -> sinomo_runtime::module_api::NativeModuleDescriptor {
    use sinomo_runtime::module::*;
    let bytes = std::fs::read(library).unwrap();
    let hash = native_module_content_hash(&bytes);
    let module = unsafe { NativeModule::load_verified(library) }.unwrap();
    let descriptor = module.descriptor().clone();
    assert!(module.unload().shutdown_ok);
    let name = library.file_name().unwrap().to_str().unwrap().to_owned();
    let key = format!("test/{}", descriptor.module_id);
    let path = native_module_cache_path(root, &key, &hash, &name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
    write_native_dylib_module_loader_state(
        root,
        &NativeDylibModuleLoaderState {
            module_id: ModuleId::from_legacy_named(&descriptor.module_id).unwrap(),
            artifact_id: None,
            content_hash: hash,
            replaces_content_hash: None,
            cache_key: key,
            library_name: name,
            platform_triple: descriptor.platform_triple.clone(),
            native_abi_version: descriptor.native_abi_version,
            interface_version: descriptor.interface_version.clone(),
            activated_at: module_loader_applied_at_now(),
            source: "test".into(),
        },
    )
    .unwrap();
    descriptor
}
