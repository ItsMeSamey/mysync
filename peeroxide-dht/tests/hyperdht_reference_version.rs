//! Guard the Node interoperability harness against silently drifting away from
//! the HyperDHT version this crate targets.

use serde_json::Value;

const EXPECTED_HYPERDHT_VERSION: &str = "6.33.2";

#[test]
fn node_interop_harness_pins_hyperdht_6_33() {
    let package: Value = serde_json::from_str(include_str!("../../tests/node/package.json"))
        .expect("tests/node/package.json must be valid JSON");
    assert_eq!(
        package["dependencies"]["hyperdht"].as_str(),
        Some(EXPECTED_HYPERDHT_VERSION),
        "Node interop must use the exact compatibility target, not a floating range"
    );

    let lock: Value = serde_json::from_str(include_str!("../../tests/node/package-lock.json"))
        .expect("tests/node/package-lock.json must be valid JSON");
    assert_eq!(
        lock["packages"][""]["dependencies"]["hyperdht"].as_str(),
        Some(EXPECTED_HYPERDHT_VERSION)
    );
    assert_eq!(
        lock["packages"]["node_modules/hyperdht"]["version"].as_str(),
        Some(EXPECTED_HYPERDHT_VERSION)
    );
}

#[test]
fn golden_fixture_matches_current_hyperdht_target() {
    let fixtures: Value =
        serde_json::from_str(include_str!("../../tests/interop/hyperdht-fixtures.json"))
            .expect("HyperDHT golden fixture must be valid JSON");
    assert_eq!(
        fixtures["hyperdht_version"].as_str(),
        Some(EXPECTED_HYPERDHT_VERSION),
        "golden bytes must be regenerated with the exact compatibility target"
    );

    let plugin_fixtures = fixtures["fixtures"]
        .as_array()
        .expect("fixtures array")
        .iter()
        .filter(|fixture| fixture["type"].as_str() == Some("plugin_request"))
        .count();
    assert!(
        plugin_fixtures > 0,
        "HyperDHT 6.33 golden corpus must cover pluginRequest"
    );
}
