//! Admission of the node's content root by the managed owner. Native fixtures
//! use the actual scoped owner.
use super::*;
use crate::content::ContentRoot;
use sinomo_dfs::LocalContentStore;

#[test]
fn managed_owner_preserves_current_initialization_at_every_durable_phase() {
    use sinomo_dfs::test_support::DfsTestRuntime;
    for phase in 1..=5 {
        let name = format!("managed-current-initialization-{phase}");
        let node = DfsTestRuntime::ordered_node_ids(&name, 1).remove(0);
        let mut native = DfsTestRuntime::new(&name, node.clone()).unwrap();
        let live = native.data_dir(&node).dfs_dir().join("content");
        let original = LocalContentStore::interrupt_current_initialization_for_test(&live, phase).unwrap();
        assert!(LocalContentStore::has_current_initialization(&live).unwrap());
        native.configure_component_factories(vec![
            Arc::new(sinomo_dfs::component_factory_with_storage_preparation(Arc::new(storage_preparation_provider)).unwrap()),
            Arc::new(staged_import_component_factory().unwrap()),
        ]).unwrap();
        native.start_nodes().unwrap();
        let store = LocalContentStore::new(&live).unwrap();
        assert_eq!(store.store_incarnation().unwrap(), original);
        assert!(!LocalContentStore::has_current_initialization(&live).unwrap());
        let object = sinomo_core::Id::generate().to_string();
        let version = sinomo_core::Id::generate().to_string();
        store.put_object_version(&object, &version, b"same native incarnation").unwrap();
        assert_eq!(store.read_object_version(&object, &version).unwrap().1, b"same native incarnation");
        drop(store);
        native.close().unwrap();
    }
}

#[test]
fn virgin_content_requires_observed_physical_absence() {
    let data = sinomo_testdir::TestDir::new("managed-content-absence-evidence");
    let live = data.join("dfs/content");
    std::fs::create_dir_all(data.join("dfs")).unwrap();
    assert_eq!(content_exposure::admit(&live).unwrap(), ContentRoot::Virgin);
    assert!(!content_exposure::has_retained_sources(data.path()).unwrap());
    std::fs::write(data.join("dfs/.content-retained"), b"unreadable as source directory").unwrap();
    assert!(content_exposure::has_retained_sources(data.path()).is_err());
    assert!(content_exposure::admit(&live).is_err());
    std::fs::remove_file(data.join("dfs/.content-retained")).unwrap();
    std::fs::create_dir_all(data.join("dfs/.content-retained/original")).unwrap();
    let refusal = content_exposure::admit(&live).unwrap_err().to_string();
    assert!(refusal.contains("carries an unfinished conversion of an older format"), "{refusal}");
    std::fs::remove_dir_all(data.join("dfs/.content-retained")).unwrap();
    std::fs::write(&live, b"existing DATA is not absent").unwrap();
    assert!(content_exposure::admit(&live).is_err());
}
