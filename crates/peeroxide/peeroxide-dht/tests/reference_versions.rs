use serde_json::Value;

#[test]
fn javascript_reference_versions_are_exact() {
    let package: Value =
        serde_json::from_str(include_str!("../../tests/node/package.json")).unwrap();
    let deps = package["dependencies"].as_object().unwrap();
    assert_eq!(deps["hyperdht"], "6.34.0");
    assert_eq!(deps["udx-native"], "1.21.1");
    assert_eq!(deps["@hyperswarm/secret-stream"], "6.9.1");
    assert_eq!(deps["protomux"], "3.11.0");
    assert_eq!(deps["dht-rpc"], "6.27.0");
}
