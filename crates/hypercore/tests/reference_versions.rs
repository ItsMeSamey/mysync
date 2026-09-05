use serde_json::Value;

#[test]
fn javascript_reference_versions_are_exact() {
    let package: Value = serde_json::from_str(include_str!("js/package.json")).unwrap();
    let deps = package["dependencies"].as_object().unwrap();
    assert_eq!(deps["hypercore"], "11.35.3");
    assert_eq!(deps["hypercore-storage"], "3.2.1");
    assert_eq!(deps["corestore"], "7.12.2");
}
