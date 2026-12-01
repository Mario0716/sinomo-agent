use super::*;
use serde::Serialize;
use sinomo_core::object::LengthMode;

#[derive(Serialize, Deserialize)]
struct MarkerDocument {
    format_version: u32,
    marker: String,
    store_incarnation: String,
    catalog_scan_epoch: u64,
    content_binding_layout: String,
}
fn write_marker(path: &Path, marker: &MarkerDocument) {
    fs::write(path, serde_ext::to_bytes(marker, 1, LengthMode::U32).unwrap()).unwrap();
}

#[test]
fn current_content_gate_requires_current_header_and_matching_catalog_identity() {
    let dir = sinomo_testdir::TestDir::new("content-current-identity-gate");
    let root = dir.path().join("current");
    assert_eq!(admit(&root).unwrap(), ContentRoot::Virgin);
    let store = LocalContentStore::new(&root).unwrap();
    assert_eq!(admit(&root).unwrap(), ContentRoot::Current);
    drop(store);
    let marker_path = root.join(MARKER);
    let original = fs::read(&marker_path).unwrap();
    let mut marker: MarkerDocument = serde_ext::from_bytes(&original).unwrap();
    marker.format_version = 3;
    write_marker(&marker_path, &marker);
    let refusal = admit(&root).unwrap_err().to_string();
    assert!(refusal.contains("is in format 3"), "{refusal}");
    assert!(refusal.contains("must be recreated"), "{refusal}");
    marker.format_version = LocalContentStore::FORMAT_VERSION;
    marker.store_incarnation = sinomo_core::Id::generate().to_string();
    write_marker(&marker_path, &marker);
    assert!(
        admit(&root).is_err(),
        "a syntactically valid foreign header cannot match another catalog"
    );
    fs::write(&marker_path, &original).unwrap();
    fs::remove_file(root.join("inline-bindings/current.sobj")).unwrap();
    assert!(
        admit(&root).is_err(),
        "retained current header without catalog is not ready"
    );
}

#[test]
fn content_root_without_a_current_marker_is_refused_unless_it_is_empty() {
    let dir = sinomo_testdir::TestDir::new("content-unmarked-root");
    let root = dir.path().join("content");
    fs::create_dir(&root).unwrap();
    assert_eq!(admit(&root).unwrap(), ContentRoot::Virgin);
    fs::create_dir(root.join("blobs")).unwrap();
    let refusal = admit(&root).unwrap_err().to_string();
    assert!(refusal.contains("carries no current format marker"), "{refusal}");
    let marker_path = root.join(MARKER);
    fs::create_dir_all(marker_path.parent().unwrap()).unwrap();
    fs::write(&marker_path, b"SOBJ\x01\x00a document of another object encoding").unwrap();
    let refusal = admit(&root).unwrap_err().to_string();
    assert!(refusal.contains("carries no current format marker"), "{refusal}");
    assert!(refusal.contains("must be recreated"), "{refusal}");
}
