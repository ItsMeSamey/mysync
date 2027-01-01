//! Private service test module; requires the proposed optional AccountHello field.
use super::*;

#[derive(Serialize, Deserialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
enum LegacyHello {
    AccountHello {
        #[serde(default)]
        stream_control_v1: bool,
        account_public_key: String,
        device_id: String,
        device_name: String,
        platform: String,
        signature: String,
    },
}

#[test]
fn tcp_v2_hello_is_additive_and_legacy_defaults_to_unsupported() {
    let old = serde_json::json!({
        "frame": "account_hello", "stream_control_v1": true,
        "account_public_key": "account", "device_id": "device",
        "device_name": "test", "platform": "linux", "signature": "signature"
    });
    let PeerFrame::AccountHello {
        tcp_stream_v2,
        tcp_payload_v1,
        tcp_window_v1,
        file_payload_v1,
        account_only_v1,
        enrollment_control_v1,
        owned_record_v1,
        late_lan_prepare_v1,
        late_lan_refresh_v1,
        ..
    } = serde_json::from_value(old.clone()).unwrap()
    else {
        panic!("wrong frame")
    };
    assert!(!tcp_stream_v2);
    assert!(!tcp_payload_v1);
    assert!(!tcp_window_v1);
    assert!(!file_payload_v1);
    assert!(!account_only_v1);
    assert!(!enrollment_control_v1);
    assert!(!owned_record_v1);
    assert!(!late_lan_prepare_v1);
    assert!(!late_lan_refresh_v1);
    let mut new = old;
    new["tcp_stream_v2"] = serde_json::Value::Bool(true);
    new["tcp_payload_v1"] = serde_json::Value::Bool(true);
    new["tcp_window_v1"] = serde_json::Value::Bool(true);
    new["file_payload_v1"] = serde_json::Value::Bool(true);
    new["account_only_v1"] = serde_json::Value::Bool(true);
    new["enrollment_control_v1"] = serde_json::Value::Bool(true);
    new["owned_record_v1"] = serde_json::Value::Bool(true);
    new["late_lan_prepare_v1"] = true.into();
    let PeerFrame::AccountHello {
        late_lan_prepare_v1: true,
        late_lan_activate_v1: false,
        ..
    } = serde_json::from_value(new.clone()).unwrap()
    else {
        panic!("a prepare-only peer must not authorize route activation")
    };
    new["late_lan_activate_v1"] = true.into();
    new["late_lan_refresh_v1"] = true.into();
    // Exact old AccountHello serde shape has no deny_unknown_fields: new field ignored.
    let LegacyHello::AccountHello {
        stream_control_v1, ..
    } = serde_json::from_value(new.clone()).unwrap();
    assert!(stream_control_v1);
    let PeerFrame::AccountHello {
        tcp_stream_v2,
        tcp_payload_v1,
        tcp_window_v1,
        file_payload_v1,
        account_only_v1,
        enrollment_control_v1,
        owned_record_v1,
        late_lan_prepare_v1,
        late_lan_activate_v1,
        late_lan_refresh_v1,
        ..
    } = serde_json::from_value(new).unwrap()
    else {
        panic!("wrong frame")
    };
    assert!(tcp_stream_v2);
    assert!(tcp_payload_v1);
    assert!(tcp_window_v1);
    assert!(file_payload_v1);
    assert!(account_only_v1);
    assert!(enrollment_control_v1);
    assert!(owned_record_v1);
    assert!(late_lan_prepare_v1);
    assert!(late_lan_activate_v1);
    assert!(late_lan_refresh_v1);
}

#[test]
fn malformed_capability_does_not_become_supported() {
    let malformed = serde_json::json!({
        "frame": "account_hello", "stream_control_v1": true,
        "tcp_stream_v2": "true",
        "account_public_key": "account", "device_id": "device",
        "device_name": "test", "platform": "linux", "signature": "signature"
    });
    assert!(serde_json::from_value::<PeerFrame>(malformed).is_err());
}

#[test]
fn account_signature_covers_identity_not_optional_capability() {
    use ed25519_dalek::{Signer, SigningKey};
    let key = SigningKey::from_bytes(&[41; 32]);
    let peer = [42; 32];
    let account = hex::encode(key.verifying_key().to_bytes());
    let device = hex::encode(peer);
    let signature = hex::encode(
        key.sign(&account_hello_bytes(
            &account,
            &device,
            "owned fixture",
            "linux",
        ))
        .to_bytes(),
    );
    assert!(verify_account_hello(
        peer,
        &account,
        &device,
        "owned fixture",
        "linux",
        &signature
    ));
    assert!(!verify_account_hello(
        peer,
        &account,
        &device,
        "different identity",
        "linux",
        &signature
    ));
    for capability in [false, true] {
        let frame = PeerFrame::AccountHello {
            stream_control_v1: true,
            tcp_stream_v2: capability,
            tcp_payload_v1: capability,
            tcp_window_v1: capability,
            vpn_packet_v1: false,
            file_payload_v1: false,
            mysync_payload_v1: false,
            account_only_v1: false,
            owned_operations_v1: false,
            enrollment_control_v1:false,
            owned_record_v1:false,
            late_lan_prepare_v1: false,
            late_lan_activate_v1: false,
            late_lan_refresh_v1: false,
            managed_folder_run_v1: false,
            completed_folder_view_v1: false,
            folder_action_report_v1: false,
        android_upload_discovery_v1: false,
        reviewed_read_wake_v1:false,
        resource_inventory_v1:true,
        logical_history_v1:true,
        live_receipt_v1:true,
        resource_compact_v1:false,
            account_public_key: account.clone(),
            device_id: device.clone(),
            device_name: "owned fixture".into(),
            platform: "linux".into(),
            signature: signature.clone(),
        };
        let PeerFrame::AccountHello {
            account_public_key,
            device_id,
            device_name,
            platform,
            signature,
            ..
        } = serde_json::from_slice(&serde_json::to_vec(&frame).unwrap()).unwrap()
        else {
            panic!("wrong frame")
        };
        assert!(verify_account_hello(
            peer,
            &account_public_key,
            &device_id,
            &device_name,
            &platform,
            &signature
        ));
    }
    // Therefore the capability must be accepted only from the current authenticated
    // encrypted transport after this proof, never from stored/replayed hello JSON.
}

#[test]
fn tcp_payload_capability_rejects_non_boolean_and_prior_tcp_peer_ignores_field() {
    #[derive(Deserialize)]
    #[serde(tag = "frame", rename_all = "snake_case")]
    enum PriorTcpHello {
        AccountHello {
            tcp_stream_v2: bool,
            account_public_key: String,
        },
    }
    let original = serde_json::json!({
        "frame": "account_hello", "tcp_stream_v2": true, "tcp_payload_v1": true, "tcp_window_v1": true,
        "account_public_key": "account", "device_id": "device",
        "device_name": "fixture", "platform": "linux", "signature": "signature"
    });
    let PriorTcpHello::AccountHello {
        tcp_stream_v2,
        account_public_key,
    } = serde_json::from_value(original.clone()).unwrap();
    assert!(tcp_stream_v2);
    assert_eq!(account_public_key, "account");
    for invalid in [
        serde_json::Value::Null,
        serde_json::json!(1),
        serde_json::json!("true"),
    ] {
        let mut changed = original.clone();
        changed["tcp_payload_v1"] = invalid.clone();
        assert!(serde_json::from_value::<PeerFrame>(changed).is_err());
        let mut changed = original.clone();
        changed["tcp_window_v1"] = invalid;
        assert!(serde_json::from_value::<PeerFrame>(changed).is_err());
    }
}
