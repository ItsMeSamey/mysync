//! Durable, registration-bound application removal operations.
//!
//! A snapshot is read without mutation under the Provider's state lock. It binds
//! an exact account, live Provider instance, AppRecord and opaque registration
//! revision. The revision is a lifecycle value, not an application fingerprint.
//! Persist the snapshot and operation identity before dispatch. A successful
//! logical deletion may still have queued cleanup; it is not physical closure.

use crate::protocol::{AppRecord, SessionOperationId, validate_app_id, validate_protocol};
use crate::{Error, Result};
use serde::{Deserialize, Deserializer, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppRegistrationBinding {
    pub account_public_key: String,
    /// Fresh live-Provider comparison identity, not a credential or grant.
    pub provider_instance: String,
    pub app: AppRecord,
    /// Opaque revision from the Provider. Preserve remote/legacy values exactly.
    pub registration_revision: String,
}

impl AppRegistrationBinding {
    /// Shape validation only; current account, instance and registration must be
    /// revalidated by the Provider atomically with the operation.
    pub fn validate_for(&self, app_id: &str) -> Result<()> {
        if !validate_app_id(app_id) || self.app.id != app_id || !validate_app_id(&self.app.id) {
            return Err(invalid("application identity does not match the caller"));
        }
        if !Self::valid_account(&self.account_public_key) || !lower_hex(&self.provider_instance, 32)
        {
            return Err(invalid("invalid account or Provider instance identity"));
        }
        // Match the current persisted AppRecord shape. Do not normalize, sort or
        // trim the snapshot: exact equality is part of the removal precondition.
        if self.app.display_name.trim().is_empty()
            || self.app.display_name.len() > 256
            || self.app.protocols.len() > 64
            || self
                .app
                .protocols
                .iter()
                .any(|protocol| !validate_protocol(protocol))
        {
            return Err(invalid("invalid application registration shape"));
        }
        if self.registration_revision.is_empty() || self.registration_revision.len() > 256 {
            return Err(invalid("invalid registration revision shape"));
        }
        Ok(())
    }

    pub fn valid_account(account: &str) -> bool {
        lower_hex(account, 64)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppUnregisterRejection {
    ProviderChanged,
    RegistrationMissing,
    RegistrationChanged,
    ResourceDeletionLimit,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AppUnregisterOutcome {
    /// Registration/resource deletion was committed and cleanup was queued.
    /// This does not assert that remote work, child processes or I/O have joined.
    Applied,
    /// Durable cancellation fence, including cancellation before first dispatch.
    Cancelled,
    /// Terminal recorded decision; distinct from a transport or persistence error.
    Rejected { reason: AppUnregisterRejection },
}

/// Response evidence authored by the core only after an opaque shutdown token
/// proves the original Provider actually joined on the same store and account.
/// This DTO is not an authority-bearing token; no public request accepts it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AppUnregisterClosureBasis {
    JoinedOriginalProvider {
        #[serde(deserialize_with = "deserialize_provider_instance")]
        provider_instance: String,
        #[serde(deserialize_with = "deserialize_retirement_id")]
        retirement_id: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppUnregisterOperationRecord {
    pub operation_id: SessionOperationId,
    pub expected: AppRegistrationBinding,
    /// Live Provider that first persisted this decision; unchanged on replay.
    /// A new-generation fence/rejection is not original-owner completion proof.
    #[serde(deserialize_with = "deserialize_provider_instance")]
    pub decision_provider_instance: String,
    pub outcome: AppUnregisterOutcome,
    /// Optional monotonic evidence for a new-generation Cancelled/Rejected
    /// receipt. The core checks the original expected instance and real join;
    /// outcome, decision generation and expected intent remain unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closure_basis: Option<AppUnregisterClosureBasis>,
}

fn deserialize_provider_instance<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    if lower_hex(&value, 32) {
        Ok(value)
    } else {
        Err(serde::de::Error::custom("invalid Provider instance"))
    }
}

fn deserialize_retirement_id<'de, D>(deserializer: D) -> std::result::Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    let value = u64::deserialize(deserializer)?;
    if value != 0 {
        Ok(value)
    } else {
        Err(serde::de::Error::custom(
            "invalid Provider retirement identity",
        ))
    }
}

fn lower_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn invalid(reason: &str) -> Error {
    Error::Protocol(format!("invalid application unregister binding: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Request, Response};

    fn binding() -> AppRegistrationBinding {
        AppRegistrationBinding {
            account_public_key: "a".repeat(64),
            provider_instance: "b".repeat(32),
            app: AppRecord {
                id: "example.app".into(),
                display_name: " Example app ".into(),
                protocols: vec!["example.v2".into(), "example.v1".into()],
            },
            registration_revision: "legacy/remote:revision-v1".into(),
        }
    }

    fn operation() -> SessionOperationId {
        SessionOperationId {
            namespace: "c".repeat(32),
            sequence: 1,
        }
    }

    #[test]
    fn snapshot_preserves_opaque_revision_and_exact_registration_values() {
        let value = binding();
        value.validate_for("example.app").unwrap();
        let restored: AppRegistrationBinding =
            serde_json::from_value(serde_json::to_value(&value).unwrap()).unwrap();
        assert_eq!(restored, value);
        assert_eq!(restored.app.display_name, " Example app ");
        assert_eq!(restored.app.protocols, ["example.v2", "example.v1"]);
        let mut value = binding();
        value.registration_revision = "x".repeat(256);
        value.validate_for("example.app").unwrap();
        value.registration_revision.push('x');
        assert!(value.validate_for("example.app").is_err());
        value.registration_revision.clear();
        assert!(value.validate_for("example.app").is_err());
    }

    #[test]
    fn binding_rejects_wrong_caller_and_invalid_current_record_shapes() {
        assert!(binding().validate_for("other.app").is_err());
        let mut value = binding();
        value.account_public_key = "A".repeat(64);
        assert!(value.validate_for("example.app").is_err());
        let mut value = binding();
        value.provider_instance = "b".repeat(31);
        assert!(value.validate_for("example.app").is_err());
        let mut value = binding();
        value.app.display_name = " ".into();
        assert!(value.validate_for("example.app").is_err());
        let mut value = binding();
        value.app.protocols = vec!["valid.v1".into(); 65];
        assert!(value.validate_for("example.app").is_err());
        let mut value = binding();
        value.app.protocols = vec!["invalid\nprotocol".into()];
        assert!(value.validate_for("example.app").is_err());
    }

    #[test]
    fn durable_outcomes_round_trip_without_conflating_rejections_and_errors() {
        let mut outcomes = vec![
            AppUnregisterOutcome::Applied,
            AppUnregisterOutcome::Cancelled,
        ];
        outcomes.extend(
            [
                AppUnregisterRejection::ProviderChanged,
                AppUnregisterRejection::RegistrationMissing,
                AppUnregisterRejection::RegistrationChanged,
                AppUnregisterRejection::ResourceDeletionLimit,
            ]
            .into_iter()
            .map(|reason| AppUnregisterOutcome::Rejected { reason }),
        );
        for outcome in outcomes {
            let record = AppUnregisterOperationRecord {
                operation_id: operation(),
                expected: binding(),
                decision_provider_instance: "b".repeat(32),
                outcome,
                closure_basis: None,
            };
            let response = Response::AppUnregisterOperation(Some(record));
            assert_eq!(
                serde_json::from_value::<Response>(serde_json::to_value(&response).unwrap())
                    .unwrap(),
                response
            );
        }
        assert_eq!(
            serde_json::to_value(AppUnregisterOutcome::Applied).unwrap(),
            serde_json::json!({"kind":"applied"})
        );
        assert!(
            serde_json::from_value::<AppUnregisterOutcome>(serde_json::json!({"kind":"unknown"}))
                .is_err()
        );
        let absent = serde_json::to_value(Response::AppUnregisterOperation(None)).unwrap();
        let retired = serde_json::to_value(Response::Error {
            code: "operation_retired".into(),
            message: "retired".into(),
        })
        .unwrap();
        assert_eq!(absent["result"], "app_unregister_operation");
        assert!(absent["data"].is_null());
        assert_eq!(retired["result"], "error");
        assert_ne!(absent, retired);
    }

    #[test]
    fn decision_provider_is_required_and_distinct_from_the_original_expected_owner() {
        for outcome in [
            AppUnregisterOutcome::Cancelled,
            AppUnregisterOutcome::Rejected {
                reason: AppUnregisterRejection::ProviderChanged,
            },
        ] {
            let record = AppUnregisterOperationRecord {
                operation_id: operation(),
                expected: binding(),
                decision_provider_instance: "d".repeat(32),
                outcome,
                closure_basis: None,
            };
            let wire = serde_json::to_value(&record).unwrap();
            assert_eq!(wire["expected"]["provider_instance"], "b".repeat(32));
            assert_eq!(wire["decision_provider_instance"], "d".repeat(32));
            assert_eq!(
                serde_json::from_value::<AppUnregisterOperationRecord>(wire.clone()).unwrap(),
                record
            );
            let mut missing = wire.clone();
            missing
                .as_object_mut()
                .unwrap()
                .remove("decision_provider_instance");
            assert!(serde_json::from_value::<AppUnregisterOperationRecord>(missing).is_err());
            for invalid in [
                serde_json::Value::Null,
                serde_json::json!("D".repeat(32)),
                serde_json::json!("d".repeat(31)),
                serde_json::json!("not-an-instance"),
            ] {
                let mut malformed = wire.clone();
                malformed["decision_provider_instance"] = invalid;
                assert!(serde_json::from_value::<AppUnregisterOperationRecord>(malformed).is_err());
            }
        }
    }

    #[test]
    fn all_new_requests_round_trip_with_operation_id_distinct_from_discriminator() {
        for request in [
            Request::GetAppRegistrationBinding,
            Request::UnregisterAppIdempotent {
                operation_id: operation(),
                expected: binding(),
            },
            Request::GetAppUnregisterOperation {
                operation_id: operation(),
                expected_account: "a".repeat(64),
            },
            Request::CancelAppUnregisterOperation {
                operation_id: operation(),
                expected: binding(),
            },
            Request::RetireAppUnregisterThrough {
                namespace: "c".repeat(32),
                through: 1,
                expected_account: "a".repeat(64),
            },
        ] {
            let wire = serde_json::to_value(&request).unwrap();
            assert!(wire["operation"].is_string());
            assert_eq!(serde_json::from_value::<Request>(wire).unwrap(), request);
        }
        let mut value = serde_json::to_value(binding()).unwrap();
        value["endpoint_token"] = serde_json::json!("not-a-field");
        assert!(serde_json::from_value::<AppRegistrationBinding>(value).is_err());
    }

    #[test]
    fn optional_closure_basis_defaults_missing_and_validates_only_its_wire_shape() {
        let mut record = AppUnregisterOperationRecord {
            operation_id: operation(),
            expected: binding(),
            decision_provider_instance: "d".repeat(32),
            outcome: AppUnregisterOutcome::Cancelled,
            closure_basis: None,
        };
        let mut wire = serde_json::to_value(&record).unwrap();
        assert!(wire.get("closure_basis").is_none());
        assert_eq!(
            serde_json::from_value::<AppUnregisterOperationRecord>(wire.clone()).unwrap(),
            record
        );
        wire["closure_basis"] = serde_json::Value::Null;
        assert_eq!(
            serde_json::from_value::<AppUnregisterOperationRecord>(wire).unwrap(),
            record
        );
        record.closure_basis = Some(AppUnregisterClosureBasis::JoinedOriginalProvider {
            provider_instance: "b".repeat(32),
            retirement_id: 42,
        });
        let wire = serde_json::to_value(&record).unwrap();
        assert_eq!(wire["closure_basis"]["kind"], "joined_original_provider");
        assert_eq!(wire["closure_basis"]["retirement_id"], 42);
        assert_eq!(
            serde_json::from_value::<AppUnregisterOperationRecord>(wire.clone()).unwrap(),
            record
        );
        for invalid in [
            serde_json::json!({"kind":"joined_original_provider","provider_instance":"b".repeat(32),"retirement_id":0}),
            serde_json::json!({"kind":"unknown","provider_instance":"b".repeat(32),"retirement_id":42}),
            serde_json::json!({"kind":"joined_original_provider","provider_instance":"B".repeat(32),"retirement_id":42}),
            serde_json::json!({"kind":"joined_original_provider","provider_instance":"b".repeat(32)}),
            serde_json::json!({"kind":"joined_original_provider","provider_instance":"b".repeat(32),"retirement_id":42,"caller_joined":true}),
        ] {
            let mut malformed = wire.clone();
            malformed["closure_basis"] = invalid;
            assert!(serde_json::from_value::<AppUnregisterOperationRecord>(malformed).is_err());
        }
    }
}
