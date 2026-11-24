//! Durable admission data for the original pinned Windows Provider.
use super::{Failure, Intent, Request, Result, SystemDnsReview, is_network_client_app};
#[cfg(windows)]
use centeral_sdk::Client;
use centeral_sdk::{
    protocol::SessionOperationId, underlay::WindowsUnderlayProviderIdentity,
    vpn::ExitDestinationPolicy,
};
use serde::{Deserialize, Serialize};

pub const MAX_WINDOWS_ADMISSION_BYTES: usize = 8 * 1024;
const MAX_OPAQUE_ID_BYTES: usize = 1024;

/// Exact Windows identity returned by the pinned Provider. The SID and creation
/// time distinguish a process lifetime. This record carries no bearer token.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowsProviderBinding {
    identity: WindowsUnderlayProviderIdentity,
    app_id: String,
}

impl WindowsProviderBinding {
    fn from_observation(
        app_id: &str,
        identity: WindowsUnderlayProviderIdentity,
        request: &Request,
    ) -> Result<Self> {
        let binding = Self {
            identity,
            app_id: app_id.to_owned(),
        };
        binding
            .valid_for(request)
            .then_some(binding)
            .ok_or(Failure::OwnerChanged)
    }

    /// Read through the existing original endpoint pin. The SDK dispatches
    /// the Windows identity request and authenticates that pinned endpoint.
    #[cfg(windows)]
    pub async fn read_pinned(provider: &Client, request: &Request) -> Result<Self> {
        if !provider.shares_pinned_provider_generation(provider) {
            return Err(Failure::Provider);
        }
        let identity = provider
            .windows_underlay_provider_identity()
            .await
            .map_err(|_| Failure::Provider)?;
        Self::from_observation(provider.app_id(), identity, request)
    }

    /// Re-observe the original generation before dispatch or recovery mutation.
    /// The caller retains the same pinned client for any subsequent requests.
    #[cfg(windows)]
    pub async fn verify_original(&self, provider: &Client) -> Result<()> {
        if !provider.shares_pinned_provider_generation(provider) || self.app_id != provider.app_id()
        {
            return Err(Failure::Provider);
        }
        let current = provider
            .windows_underlay_provider_identity()
            .await
            .map_err(|_| Failure::Provider)?;
        self.matches_observation(provider.app_id(), &current)
            .then_some(())
            .ok_or(Failure::OwnerChanged)
    }

    pub fn identity(&self) -> &WindowsUnderlayProviderIdentity {
        &self.identity
    }

    pub fn app_id(&self) -> &str {
        &self.app_id
    }

    pub fn valid_for(&self, request: &Request) -> bool {
        request.validate().is_ok()
            && bounded_id(&request.exit_device)
            && is_network_client_app(&self.app_id)
            && self
                .identity
                .account_id
                .eq_ignore_ascii_case(&request.own_account)
            && self.identity.provider_instance_id.len() == 64
            && self
                .identity
                .provider_instance_id
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
            && self.identity.provider_generation != 0
            && self.identity.process.is_well_formed()
    }

    pub fn matches_observation(
        &self,
        app_id: &str,
        observed: &WindowsUnderlayProviderIdentity,
    ) -> bool {
        self.app_id == app_id && self.identity == *observed
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum WindowsAdmissionFormat {
    #[serde(rename = "centeral.vpn.windows.admission.v1")]
    V1,
}

/// One Windows record for a caller-owned durable journal. It cannot be read as
/// a Linux admission and includes no Provider credentials or native authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowsAdmissionRecord {
    format: WindowsAdmissionFormat,
    operation: SessionOperationId,
    provider: WindowsProviderBinding,
    own_account: String,
    owner_epoch: u64,
    exit_account: String,
    exit_device: String,
    access: ExitDestinationPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    system_dns: Option<SystemDnsReview>,
    session_id: Option<String>,
}

impl WindowsAdmissionRecord {
    pub fn new(
        operation: SessionOperationId,
        request: &Request,
        provider: &WindowsProviderBinding,
    ) -> Result<Self> {
        if !operation.is_valid() || !provider.valid_for(request) {
            return Err(Failure::Journal);
        }
        let record = Self {
            format: WindowsAdmissionFormat::V1,
            operation,
            provider: provider.clone(),
            own_account: request.own_account.clone(),
            owner_epoch: request.owner_epoch,
            exit_account: request.exit_account.clone(),
            exit_device: request.exit_device.clone(),
            access: request.access,
            system_dns: request.system_dns.clone(),
            session_id: None,
        };
        record.validate()?;
        Ok(record)
    }

    pub fn provider(&self) -> &WindowsProviderBinding {
        &self.provider
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    pub fn bind_session(&mut self, operation: &SessionOperationId, session_id: &str) -> Result<()> {
        self.validate()?;
        if operation != &self.operation
            || !bounded_id(session_id)
            || self
                .session_id
                .as_deref()
                .is_some_and(|original| original != session_id)
        {
            return Err(Failure::Journal);
        }
        if self.session_id.is_none() {
            self.session_id = Some(session_id.to_owned());
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let bytes = serde_json::to_vec(self).map_err(|_| Failure::Journal)?;
        if bytes.len() > MAX_WINDOWS_ADMISSION_BYTES {
            return Err(Failure::Journal);
        }
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.is_empty() || bytes.len() > MAX_WINDOWS_ADMISSION_BYTES {
            return Err(Failure::Journal);
        }
        let record: Self = serde_json::from_slice(bytes).map_err(|_| Failure::Journal)?;
        record.validate()?;
        Ok(record)
    }

    pub fn intent(&self) -> Result<Intent> {
        self.validate()?;
        Ok(Intent {
            operation: self.operation.clone(),
            request: self.request(),
        })
    }

    // Correlation only. The journal owner supplies freshness and persistence.
    pub(super) fn newly_allocated_intent(
        &self,
        request: &Request,
        provider: &WindowsProviderBinding,
    ) -> Result<Intent> {
        if &self.provider != provider
            || self.session_id.is_some()
            || self.own_account != request.own_account
            || self.owner_epoch != request.owner_epoch
            || self.exit_account != request.exit_account
            || self.exit_device != request.exit_device
            || self.access != request.access
            || self.system_dns != request.system_dns
        {
            return Err(Failure::Journal);
        }
        self.intent()
    }

    fn request(&self) -> Request {
        Request {
            own_account: self.own_account.clone(),
            owner_epoch: self.owner_epoch,
            exit_account: self.exit_account.clone(),
            exit_device: self.exit_device.clone(),
            access: self.access,
            system_dns: self.system_dns.clone(),
        }
    }

    fn validate(&self) -> Result<()> {
        if !self.operation.is_valid()
            || !self.provider.valid_for(&self.request())
            || self
                .session_id
                .as_deref()
                .is_some_and(|session| !bounded_id(session))
        {
            return Err(Failure::Journal);
        }
        Ok(())
    }
}

fn bounded_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_OPAQUE_ID_BYTES && !value.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::super::{AdmissionJournal, ProviderBinding};
    use super::*;
    use centeral_sdk::underlay::{UnderlayProviderIdentity, WindowsProcessStamp};

    const APP: &str = "com.smallthingz.centeral.network";
    const QA: &str = "com.smallthingz.centeral.network.qa";

    fn fixture() -> (Request, WindowsUnderlayProviderIdentity, SessionOperationId) {
        let request = Request {
            own_account: "aa".repeat(32),
            owner_epoch: 17,
            exit_account: "bb".repeat(32),
            exit_device: "original-exit".into(),
            access: ExitDestinationPolicy::InternetOnly,
            system_dns: None,
        };
        let identity = WindowsUnderlayProviderIdentity {
            provider_instance_id: "cc".repeat(32),
            provider_generation: 19,
            account_id: request.own_account.clone(),
            process: WindowsProcessStamp {
                pid: 23,
                creation_filetime: 29,
                user_sid: vec![1, 1, 0, 0, 0, 0, 0, 5, 20, 0, 0, 0],
            },
        };
        let operation = SessionOperationId {
            namespace: "de".repeat(16),
            sequence: 3,
        };
        (request, identity, operation)
    }

    #[test]
    fn exact_windows_record_round_trips_and_binds_only_one_session() {
        let (request, identity, operation) = fixture();
        let provider =
            WindowsProviderBinding::from_observation(APP, identity.clone(), &request).unwrap();
        assert!(provider.matches_observation(APP, &identity));
        let record = WindowsAdmissionRecord::new(operation.clone(), &request, &provider).unwrap();
        let encoded = record.encode().unwrap();
        let mut decoded = WindowsAdmissionRecord::decode(&encoded).unwrap();
        assert_eq!(decoded, record);
        assert_eq!(
            decoded
                .newly_allocated_intent(&request, &provider)
                .unwrap()
                .operation,
            operation
        );
        let mut foreign = operation.clone();
        foreign.sequence += 1;
        assert_eq!(
            decoded.bind_session(&foreign, "original-session"),
            Err(Failure::Journal)
        );
        decoded
            .bind_session(&operation, "original-session")
            .unwrap();
        decoded
            .bind_session(&operation, "original-session")
            .unwrap();
        assert_eq!(
            decoded.bind_session(&operation, "replacement-session"),
            Err(Failure::Journal)
        );
        assert_eq!(decoded.session_id(), Some("original-session"));
        assert!(matches!(
            decoded.newly_allocated_intent(&request, &provider),
            Err(Failure::Journal)
        ));
        assert!(!String::from_utf8(encoded).unwrap().contains("provider_uid"));
    }

    #[test]
    fn proxy_review_survives_windows_journal_roundtrip_without_changing_legacy_format() {
        use centeral_sdk::vpn::{HostAvailability, HostAvailabilityObservation, SystemDnsOffer};
        let (mut request, identity, operation) = fixture();
        let provider = WindowsProviderBinding::from_observation(APP, identity, &request).unwrap();
        let legacy = WindowsAdmissionRecord::new(operation.clone(), &request, &provider)
            .unwrap()
            .encode()
            .unwrap();
        assert!(
            serde_json::from_slice::<serde_json::Value>(&legacy)
                .unwrap()
                .get("system_dns")
                .is_none()
        );
        assert!(
            WindowsAdmissionRecord::decode(&legacy)
                .unwrap()
                .intent()
                .unwrap()
                .request
                .system_dns
                .is_none()
        );
        let mut report = HostAvailabilityObservation {
            generation: 23,
            availability: HostAvailability::Accepting,
            valid_for_millis: 2_000,
            system_dns: Some(SystemDnsOffer {
                endpoint: "100.103.0.53".parse().unwrap(),
                revision: 17,
            }),
        };
        request.system_dns = SystemDnsReview::observed(
            "local-device",
            &request.exit_account,
            &request.exit_device,
            &report,
        );
        assert!(request.system_dns.is_some());
        let record = WindowsAdmissionRecord::new(operation, &request, &provider).unwrap();
        let restored = WindowsAdmissionRecord::decode(&record.encode().unwrap()).unwrap();
        assert_eq!(
            restored.intent().unwrap().request.system_dns,
            request.system_dns
        );
        report.system_dns.as_mut().unwrap().revision += 1;
        request.system_dns = SystemDnsReview::observed(
            "local-device",
            &request.exit_account,
            &request.exit_device,
            &report,
        );
        assert!(matches!(
            restored.newly_allocated_intent(&request, &provider),
            Err(Failure::Journal)
        ));
    }

    #[test]
    fn repeated_observation_and_journal_admission_reject_replaced_windows_identity() {
        let (request, identity, operation) = fixture();
        let provider =
            WindowsProviderBinding::from_observation(APP, identity.clone(), &request).unwrap();
        let changes: [fn(&mut WindowsUnderlayProviderIdentity); 5] = [
            |identity| identity.provider_instance_id = "dd".repeat(32),
            |identity| identity.provider_generation += 1,
            |identity| identity.process.pid += 1,
            |identity| identity.process.creation_filetime += 1,
            |identity| identity.process.user_sid[8] ^= 1,
        ];
        for change in changes {
            let mut current = identity.clone();
            change(&mut current);
            assert!(!provider.matches_observation(APP, &current));
            let replacement =
                WindowsProviderBinding::from_observation(APP, current, &request).unwrap();
            let record =
                WindowsAdmissionRecord::new(operation.clone(), &request, &replacement).unwrap();
            assert!(matches!(
                record.newly_allocated_intent(&request, &provider),
                Err(Failure::Journal)
            ));
        }
        assert!(!provider.matches_observation(QA, &identity));
        assert!(
            WindowsProviderBinding::from_observation("unrelated", identity.clone(), &request)
                .is_err()
        );
        let mut wrong = request.clone();
        wrong.own_account = "ee".repeat(32);
        assert!(WindowsProviderBinding::from_observation(APP, identity, &wrong).is_err());
    }

    #[test]
    fn windows_record_rejects_wrong_platform_shape_and_unbounded_input() {
        let (request, identity, operation) = fixture();
        let provider =
            WindowsProviderBinding::from_observation(APP, identity.clone(), &request).unwrap();
        let record = WindowsAdmissionRecord::new(operation, &request, &provider).unwrap();
        let old = ProviderBinding {
            identity: UnderlayProviderIdentity {
                provider_instance_id: identity.provider_instance_id,
                provider_generation: identity.provider_generation,
                account_id: identity.account_id,
                provider_uid: 1000,
                provider_pid: identity.process.pid,
            },
            app_id: APP.into(),
        };
        let old_json = serde_json::to_value(&old).unwrap();
        assert_eq!(old_json["identity"]["provider_uid"], 1000);
        assert!(old_json["identity"].get("process").is_none());
        assert_eq!(
            serde_json::from_value::<ProviderBinding>(old_json.clone()).unwrap(),
            old
        );
        let mut json = serde_json::to_value(&record).unwrap();
        json["provider"] = old_json;
        assert!(matches!(
            WindowsAdmissionRecord::decode(&serde_json::to_vec(&json).unwrap()),
            Err(Failure::Journal)
        ));
        assert!(matches!(
            WindowsAdmissionRecord::decode(&vec![b' '; MAX_WINDOWS_ADMISSION_BYTES + 1]),
            Err(Failure::Journal)
        ));

        let mut json = serde_json::to_value(&record).unwrap();
        json["provider"]["identity"]["process"]["creation_filetime"] = 0.into();
        assert!(matches!(
            WindowsAdmissionRecord::decode(&serde_json::to_vec(&json).unwrap()),
            Err(Failure::Journal)
        ));
        let mut oversized = request.clone();
        oversized.exit_device = "x".repeat(MAX_OPAQUE_ID_BYTES + 1);
        assert!(matches!(
            WindowsAdmissionRecord::new(record.operation.clone(), &oversized, &provider),
            Err(Failure::Journal)
        ));
    }

    struct LinuxOnlyJournal;
    impl AdmissionJournal for LinuxOnlyJournal {
        async fn allocate(&self, _: &Request) -> Result<Intent> {
            panic!("legacy admission is not a Windows fallback")
        }
        async fn session_returned(&self, _: &SessionOperationId, _: &str) -> Result<()> {
            unreachable!()
        }
        async fn retired(&self, _: &SessionOperationId) -> Result<()> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn absent_windows_durable_owner_does_not_fall_back_to_linux_admission() {
        let (request, identity, _) = fixture();
        let provider = WindowsProviderBinding::from_observation(APP, identity, &request).unwrap();
        assert!(matches!(
            LinuxOnlyJournal
                .allocate_windows_bound(&request, &provider)
                .await,
            Err(Failure::Journal)
        ));
    }
}
