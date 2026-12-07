#![forbid(unsafe_code)]

//! Immutable Provider binding for an accepted desktop datagram session.
//!
//! The controller must first correlate a fresh authenticated Message sender,
//! device, workspace instance and challenge with the requested session. A
//! SessionRequested record alone never establishes that correlation.

use crate::types::{ProviderContext, StreamBinding};
use centeral_sdk::Client;
use centeral_sdk::protocol::{
    Request, Response, SessionRecord, SessionStatus, SessionTransport, Target,
};
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;

#[cfg(not(feature = "qa-app-id"))]
pub const APP_ID: &str = "com.smallthingz.centeral.desktop";
#[cfg(feature = "qa-app-id")]
pub const APP_ID: &str = "com.smallthingz.centeral.desktop.qa";
pub const ROUTE_PROTOCOL: &str = "centeral.desktop.v1";
pub const MAX_DATAGRAM_BYTES: usize = 65_507;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

pub type ProviderFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionInitiator {
    Local,
    Remote,
}

/// Values come from the controller's matched, current authenticated exchange.
/// Neither metadata nor this value authenticates a peer by itself.
#[derive(Clone)]
pub struct RouteBinding {
    pub provider: ProviderContext,
    pub stream: StreamBinding,
    pub local_device: String,
    pub remote_device: String,
    pub local_instance: String,
    pub remote_instance: String,
    pub provider_session_id: String,
    pub initiator: SessionInitiator,
    pub route_nonce: String,
}

impl std::fmt::Debug for RouteBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RouteBinding")
            .field("provider", &self.provider)
            .field("local_device", &self.local_device)
            .field("remote_device", &self.remote_device)
            .field("stream_generation", &self.stream.generation)
            .field("initiator", &self.initiator)
            .field("session_and_challenge", &"<redacted>")
            .finish()
    }
}

impl RouteBinding {
    pub fn validate(&self) -> Result<(), String> {
        let ids = [
            self.provider.account_id.as_str(),
            self.stream.local_account.as_str(),
            self.stream.remote_account.as_str(),
            self.stream.session_id.as_str(),
            self.local_device.as_str(),
            self.remote_device.as_str(),
            self.provider_session_id.as_str(),
        ];
        if ids
            .iter()
            .any(|id| id.is_empty() || id.len() > 256 || id.chars().any(char::is_control))
            || self.provider.account_id != self.stream.local_account
            || self.provider.generation == 0
            || self.stream.generation == 0
            || self.provider.endpoint.port == 0
            || !nonce_valid(&self.provider.endpoint.token)
            || !nonce_valid(&self.local_instance)
            || !nonce_valid(&self.remote_instance)
            || !nonce_valid(&self.route_nonce)
            || (self.stream.local_account == self.stream.remote_account
                && self.local_device == self.remote_device)
        {
            return Err("The desktop Provider route binding is invalid".into());
        }
        Ok(())
    }

    pub fn matches_context(&self, context: &ProviderContext) -> bool {
        self.provider.account_id == context.account_id
            && self.provider.generation == context.generation
            && self.provider.endpoint.port == context.endpoint.port
            && self.provider.endpoint.token == context.endpoint.token
    }

    pub fn matches_binding(&self, other: &Self) -> bool {
        self.matches_context(&other.provider)
            && self.stream == other.stream
            && self.local_device == other.local_device
            && self.remote_device == other.remote_device
            && self.local_instance == other.local_instance
            && self.remote_instance == other.remote_instance
            && self.provider_session_id == other.provider_session_id
            && self.initiator == other.initiator
            && self.route_nonce == other.route_nonce
    }

    /// The SessionRecord retains the initiator's original destination on both
    /// peers. Incoming records therefore target this device, not the sender.
    pub fn expected_target(&self) -> Target {
        let (account, device) = match self.initiator {
            SessionInitiator::Local => (&self.stream.remote_account, &self.remote_device),
            SessionInitiator::Remote => (&self.stream.local_account, &self.local_device),
        };
        if self.stream.local_account == self.stream.remote_account {
            Target::Device {
                device_id: device.clone(),
            }
        } else {
            Target::AccountDevice {
                public_key: account.clone(),
                device_id: device.clone(),
            }
        }
    }

    /// This map can be prepared before OpenSession assigns provider_session_id.
    /// It is a correlation contract, never an independent authorization token.
    pub fn metadata(&self) -> BTreeMap<String, String> {
        let (
            sender_account,
            sender_device,
            sender_instance,
            recipient_account,
            recipient_device,
            recipient_instance,
        ) = match self.initiator {
            SessionInitiator::Local => (
                &self.stream.local_account,
                &self.local_device,
                &self.local_instance,
                &self.stream.remote_account,
                &self.remote_device,
                &self.remote_instance,
            ),
            SessionInitiator::Remote => (
                &self.stream.remote_account,
                &self.remote_device,
                &self.remote_instance,
                &self.stream.local_account,
                &self.local_device,
                &self.local_instance,
            ),
        };
        [
            ("routekind", "provider_datagram_v1".to_owned()),
            ("stream_id", self.stream.session_id.clone()),
            ("stream_generation", self.stream.generation.to_string()),
            ("initiator_account", sender_account.clone()),
            ("initiator_device", sender_device.clone()),
            ("initiator_instance", sender_instance.clone()),
            ("recipient_account", recipient_account.clone()),
            ("recipient_device", recipient_device.clone()),
            ("recipient_instance", recipient_instance.clone()),
            ("route_nonce", self.route_nonce.clone()),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
    }

    pub fn validate_open(&self, session: &SessionRecord) -> Result<(), String> {
        self.validate_record(session, SessionStatus::Open)
    }

    pub(crate) fn validate_closed(&self, session: &SessionRecord) -> Result<(), String> {
        self.validate_record(session, SessionStatus::Closed)
    }

    /// Structural correlation only; the caller must also match the fresh
    /// authenticated invitation before accepting this requested session.
    pub fn validate_requested(&self, session: &SessionRecord) -> Result<(), String> {
        self.validate_record(session, SessionStatus::Requested)
    }

    fn validate_record(
        &self,
        session: &SessionRecord,
        status: SessionStatus,
    ) -> Result<(), String> {
        self.validate()?;
        if session.id != self.provider_session_id
            || session.owner_app != APP_ID
            || session.protocol != ROUTE_PROTOCOL
            || session.transport != SessionTransport::Datagram
            || session.status != status
            || session.target != self.expected_target()
            || session.metadata != self.metadata()
        {
            return Err("The desktop Provider session does not match".into());
        }
        Ok(())
    }
}

/// Each instance is already bound to one accepted session. Implementations must
/// not retry an uncertain send: a timed-out request may already have arrived.
pub trait DatagramProvider: Send + Sync {
    fn binding(&self) -> &RouteBinding;
    fn send_datagram(&self, payload: Vec<u8>) -> ProviderFuture<'_, Result<(), String>>;
    /// Success acknowledges only the local Provider CloseSession response.
    /// It does not prove remote input release, remote worker joins, or peer ACK.
    fn close(&self) -> ProviderFuture<'_, Result<(), String>>;
}

trait RequestPort: Send + Sync {
    fn request(&self, request: Request) -> ProviderFuture<'_, Result<Response, String>>;
}

impl RequestPort for Client {
    fn request(&self, request: Request) -> ProviderFuture<'_, Result<Response, String>> {
        Box::pin(async move {
            Client::request(self, request)
                .await
                .map_err(|_| "The desktop Provider request failed".into())
        })
    }
}

/// Owns no tasks, event poller, registration or endpoint file. The caller owns
/// every send future and must join its sender before closing the route.
pub struct SdkDatagramProvider {
    binding: RouteBinding,
    client: Arc<dyn RequestPort>,
    gate: Mutex<()>,
    closing: AtomicBool,
}

impl std::fmt::Debug for SdkDatagramProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SdkDatagramProvider")
            .field("binding", &self.binding)
            .field("closing", &self.closing.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl SdkDatagramProvider {
    /// The caller must discard a completion from a replaced Provider generation.
    /// Subsequent IPC uses only these immutable credentials.
    pub async fn connect(
        binding: RouteBinding,
        open_session: &SessionRecord,
    ) -> Result<Self, String> {
        binding.validate_open(open_session)?;
        tokio::time::timeout(CONNECT_TIMEOUT, async {
            let client = Client::connect_to_endpoint(APP_ID, binding.provider.endpoint.clone())
                .await
                .map_err(|_| "The desktop Provider is unavailable".to_owned())?;
            Self::from_port(binding, Arc::new(client)).await
        })
        .await
        .map_err(|_| "The desktop Provider route connection timed out".to_owned())?
    }

    async fn from_port(
        binding: RouteBinding,
        client: Arc<dyn RequestPort>,
    ) -> Result<Self, String> {
        binding.validate()?;
        match client.request(Request::GetIdentity).await? {
            Response::Identity { public_key, .. } if public_key == binding.provider.account_id => {}
            _ => return Err("The desktop Provider account changed".into()),
        }
        match client.request(Request::ListDevices).await? {
            Response::Devices(devices) => {
                let mut current = devices.iter().filter(|d| d.current && !d.revoked);
                let Some(device) = current.next() else {
                    return Err("The current desktop Provider device is unavailable".into());
                };
                if device.id != binding.local_device || current.next().is_some() {
                    return Err("The current desktop Provider device changed".into());
                }
            }
            _ => return Err("The desktop Provider device response was unexpected".into()),
        }
        Ok(Self {
            binding,
            client,
            gate: Mutex::new(()),
            closing: AtomicBool::new(false),
        })
    }

    pub fn binding(&self) -> &RouteBinding {
        &self.binding
    }
}

impl DatagramProvider for SdkDatagramProvider {
    fn binding(&self) -> &RouteBinding {
        &self.binding
    }

    fn send_datagram(&self, payload: Vec<u8>) -> ProviderFuture<'_, Result<(), String>> {
        Box::pin(async move {
            if payload.is_empty() || payload.len() > MAX_DATAGRAM_BYTES {
                return Err("The desktop Provider datagram has an invalid size".into());
            }
            if self.closing.load(Ordering::Acquire) {
                return Err("The desktop Provider route is closing".into());
            }
            tokio::time::timeout(REQUEST_TIMEOUT, async {
                let _guard = self.gate.lock().await;
                if self.closing.load(Ordering::Acquire) {
                    return Err("The desktop Provider route is closing".into());
                }
                expect_applied(
                    self.client
                        .request(Request::SessionSendDatagram {
                            session_id: self.binding.provider_session_id.clone(),
                            payload,
                        })
                        .await?,
                )
            })
            .await
            .map_err(|_| "The desktop Provider datagram response timed out".to_owned())?
        })
    }

    fn close(&self) -> ProviderFuture<'_, Result<(), String>> {
        self.closing.store(true, Ordering::Release);
        Box::pin(async move {
            tokio::time::timeout(REQUEST_TIMEOUT, async {
                let _guard = self.gate.lock().await;
                expect_applied(
                    self.client
                        .request(Request::CloseSession {
                            session_id: self.binding.provider_session_id.clone(),
                        })
                        .await?,
                )
            })
            .await
            .map_err(|_| "The local desktop Provider close response timed out".to_owned())?
        })
    }
}

fn expect_applied(response: Response) -> Result<(), String> {
    match response {
        Response::Applied => Ok(()),
        _ => Err("The desktop Provider response was unexpected".into()),
    }
}

fn nonce_valid(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::protocol::{ConnectionPolicy, DeviceRecord};
    use std::sync::Mutex as StdMutex;

    fn binding() -> RouteBinding {
        RouteBinding {
            provider: ProviderContext {
                account_id: "local-account".into(),
                generation: 3,
                endpoint: centeral_sdk::Endpoint {
                    port: 1,
                    token: "a".repeat(64),
                },
            },
            stream: StreamBinding {
                local_account: "local-account".into(),
                remote_account: "remote-account".into(),
                session_id: "desktop-stream".into(),
                generation: 9,
            },
            local_device: "local-device".into(),
            remote_device: "remote-device".into(),
            local_instance: "b".repeat(64),
            remote_instance: "c".repeat(64),
            provider_session_id: "provider-session".into(),
            initiator: SessionInitiator::Local,
            route_nonce: "d".repeat(64),
        }
    }

    fn record(binding: &RouteBinding) -> SessionRecord {
        SessionRecord {
            id: binding.provider_session_id.clone(),
            owner_app: APP_ID.into(),
            target: binding.expected_target(),
            protocol: ROUTE_PROTOCOL.into(),
            transport: SessionTransport::Datagram,
            status: SessionStatus::Open,
            metadata: binding.metadata(),
            created_at: 1,
        }
    }

    fn receiver(sender: &RouteBinding) -> RouteBinding {
        let mut receiver = sender.clone();
        receiver.provider.account_id = sender.stream.remote_account.clone();
        receiver.stream.local_account = sender.stream.remote_account.clone();
        receiver.stream.remote_account = sender.stream.local_account.clone();
        receiver.local_device = sender.remote_device.clone();
        receiver.remote_device = sender.local_device.clone();
        receiver.local_instance = sender.remote_instance.clone();
        receiver.remote_instance = sender.local_instance.clone();
        receiver.initiator = SessionInitiator::Remote;
        receiver
    }

    #[test]
    fn both_peers_validate_the_original_destination_and_metadata() {
        let sender = binding();
        let session = record(&sender);
        sender.validate_open(&session).unwrap();
        receiver(&sender).validate_open(&session).unwrap();
    }

    #[test]
    fn same_account_route_uses_specific_linked_device() {
        let mut sender = binding();
        sender.stream.remote_account = sender.stream.local_account.clone();
        let session = record(&sender);
        assert_eq!(
            session.target,
            Target::Device {
                device_id: sender.remote_device.clone()
            }
        );
        receiver(&sender).validate_open(&session).unwrap();
    }

    #[test]
    fn requested_closed_wrong_device_and_replaced_challenge_are_not_open_routes() {
        let binding = binding();
        for status in [
            SessionStatus::Requested,
            SessionStatus::Closed,
            SessionStatus::Rejected,
        ] {
            let mut session = record(&binding);
            session.status = status;
            assert!(binding.validate_open(&session).is_err());
            assert_eq!(
                binding.validate_requested(&session).is_ok(),
                status == SessionStatus::Requested
            );
        }
        let mut session = record(&binding);
        session.target = Target::Account {
            public_key: binding.stream.remote_account.clone(),
        };
        assert!(binding.validate_open(&session).is_err());
        let mut session = record(&binding);
        session
            .metadata
            .insert("route_nonce".into(), "e".repeat(64));
        assert!(binding.validate_open(&session).is_err());
    }

    #[test]
    fn other_app_protocol_session_or_transport_cannot_reuse_the_binding() {
        let binding = binding();
        let mut wrong_app = record(&binding);
        wrong_app.owner_app = "com.example.other".into();
        let mut wrong_protocol = record(&binding);
        wrong_protocol.protocol = "other.v1".into();
        let mut wrong_session = record(&binding);
        wrong_session.id = "replacement".into();
        let mut wrong_transport = record(&binding);
        wrong_transport.transport = SessionTransport::ReliableStream;
        for session in [wrong_app, wrong_protocol, wrong_session, wrong_transport] {
            assert!(binding.validate_open(&session).is_err());
        }
    }

    #[test]
    fn context_fence_checks_endpoint_account_and_generation() {
        let binding = binding();
        assert!(binding.matches_context(&binding.provider));
        let mut changed = binding.provider.clone();
        changed.generation += 1;
        assert!(!binding.matches_context(&changed));
        changed = binding.provider.clone();
        changed.endpoint.token = "e".repeat(64);
        assert!(!binding.matches_context(&changed));
        changed = binding.provider.clone();
        changed.account_id = "another-account".into();
        assert!(!binding.matches_context(&changed));
    }

    #[test]
    fn exact_binding_comparison_rejects_replaced_device_instance_session_or_challenge() {
        let original = binding();
        assert!(original.matches_binding(&original));
        let mut replacements = vec![original.clone(); 9];
        replacements[0].provider.generation += 1;
        replacements[1].stream.generation += 1;
        replacements[2].local_device = "other-local-device".into();
        replacements[3].remote_device = "other-remote-device".into();
        replacements[4].local_instance = "e".repeat(64);
        replacements[5].remote_instance = "e".repeat(64);
        replacements[6].provider_session_id = "other-session".into();
        replacements[7].initiator = SessionInitiator::Remote;
        replacements[8].route_nonce = "e".repeat(64);
        for replacement in replacements {
            assert!(!original.matches_binding(&replacement));
        }
    }

    #[test]
    fn diagnostics_do_not_print_credentials_or_route_challenge() {
        let binding = binding();
        let debug = format!("{binding:?}");
        assert!(!debug.contains(&binding.provider.endpoint.token));
        assert!(!debug.contains(&binding.route_nonce));
        assert!(!debug.contains(&binding.local_instance));
    }

    // In-process request fake only. These tests do not qualify SDK framing,
    // a running Provider, transport delivery, or remote cleanup.
    struct FakePort {
        account: String,
        device: String,
        hold_datagram_response: bool,
        requests: StdMutex<Vec<Request>>,
    }

    impl RequestPort for FakePort {
        fn request(&self, request: Request) -> ProviderFuture<'_, Result<Response, String>> {
            Box::pin(async move {
                let response = match &request {
                    Request::GetIdentity => Response::Identity {
                        public_key: self.account.clone(),
                        connection_policy: ConnectionPolicy::Open,
                    },
                    Request::ListDevices => Response::Devices(vec![DeviceRecord {
                        id: self.device.clone(),
                        name: "fixture".into(),
                        platform: "fixture".into(),
                        added_at: 0,
                        last_seen_at: 0,
                        current: true,
                        revoked: false,
                    }]),
                    Request::SessionSendDatagram { .. } | Request::CloseSession { .. } => {
                        Response::Applied
                    }
                    _ => return Err("Unexpected fake Provider request".into()),
                };
                let hold = self.hold_datagram_response
                    && matches!(request, Request::SessionSendDatagram { .. });
                self.requests.lock().unwrap().push(request);
                if hold {
                    std::future::pending::<()>().await;
                }
                Ok(response)
            })
        }
    }

    fn fake(binding: &RouteBinding) -> Arc<FakePort> {
        Arc::new(FakePort {
            account: binding.provider.account_id.clone(),
            device: binding.local_device.clone(),
            hold_datagram_response: false,
            requests: StdMutex::new(Vec::new()),
        })
    }

    #[tokio::test]
    async fn fake_provider_sees_exact_bound_session_and_local_close_only() {
        let binding = binding();
        let fake = fake(&binding);
        let provider = SdkDatagramProvider::from_port(binding.clone(), fake.clone())
            .await
            .unwrap();
        let bound: &dyn DatagramProvider = &provider;
        assert!(bound.binding().matches_binding(&binding));
        provider.send_datagram(vec![1, 2, 3]).await.unwrap();
        provider.close().await.unwrap();
        assert!(provider.send_datagram(vec![4]).await.is_err());
        let requests = fake.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(
            matches!(&requests[2], Request::SessionSendDatagram { session_id, payload }
            if session_id == &binding.provider_session_id && payload == &[1, 2, 3])
        );
        assert!(matches!(&requests[3], Request::CloseSession { session_id }
            if session_id == &binding.provider_session_id));
    }

    #[tokio::test]
    async fn cancelling_a_fake_response_does_not_retry_or_hold_the_close_gate() {
        let binding = binding();
        let mut fake = fake(&binding);
        Arc::get_mut(&mut fake).unwrap().hold_datagram_response = true;
        let provider = SdkDatagramProvider::from_port(binding, fake.clone())
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), provider.send_datagram(vec![1]))
                .await
                .is_err()
        );
        provider.close().await.unwrap();
        let requests = fake.requests.lock().unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|request| matches!(request, Request::SessionSendDatagram { .. }))
                .count(),
            1
        );
        assert!(matches!(
            requests.last(),
            Some(Request::CloseSession { .. })
        ));
    }

    #[tokio::test]
    async fn fake_provider_rejects_replaced_identity_before_any_session_request() {
        let binding = binding();
        let mut fake = fake(&binding);
        Arc::get_mut(&mut fake).unwrap().account = "other".into();
        assert!(
            SdkDatagramProvider::from_port(binding, fake.clone())
                .await
                .is_err()
        );
        assert_eq!(fake.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn fake_provider_does_not_receive_invalid_datagram_sizes() {
        let binding = binding();
        let fake = fake(&binding);
        let provider = SdkDatagramProvider::from_port(binding, fake.clone())
            .await
            .unwrap();
        assert!(provider.send_datagram(Vec::new()).await.is_err());
        assert!(
            provider
                .send_datagram(vec![0; MAX_DATAGRAM_BYTES + 1])
                .await
                .is_err()
        );
        assert_eq!(fake.requests.lock().unwrap().len(), 2);
    }
}
