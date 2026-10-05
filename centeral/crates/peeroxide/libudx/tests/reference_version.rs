use serde_json::Value;

#[test]
fn javascript_reference_version_is_exact() {
    let package: Value =
        serde_json::from_str(include_str!("../../tests/node/package.json")).unwrap();
    assert_eq!(package["dependencies"]["udx-native"], "1.21.1");
}
