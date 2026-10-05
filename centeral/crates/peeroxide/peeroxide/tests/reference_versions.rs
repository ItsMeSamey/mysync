use serde_json::Value;

#[test]
fn javascript_reference_versions_are_exact() {
    let package: Value =
        serde_json::from_str(include_str!("../../tests/node/package.json")).unwrap();
    let deps = package["dependencies"].as_object().unwrap();
    assert_eq!(deps["hyperswarm"], "4.17.0");
    assert_eq!(deps["hyperdht"], "6.34.0");
}
