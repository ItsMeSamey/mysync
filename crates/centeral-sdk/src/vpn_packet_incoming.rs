//! Incoming packet bindings carry an existing local approval, never an outgoing operation.
use super::*;
use crate::protocol::SessionPeerRecord;
use crate::vpn::ExitNodeGrant;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IncomingVpnPacketApproval {
    pub account_public_key: String,
    pub session_id: String,
    pub peer: SessionPeerRecord,
    pub grant: ExitNodeGrant,
    pub network: ExitNetwork,
}
impl IncomingVpnPacketApproval {
    pub fn validate(&self) -> Result<()> {
        if !hex(&self.account_public_key, 64)
            || self.session_id.is_empty()
            || self.session_id.len() > 256
            || self.session_id.chars().any(char::is_control)
            || self.peer.session_id != self.session_id
            || self.peer.initiated_by_local
            || !hex(&self.peer.account_public_key, 64)
            || !hex(&self.peer.device_id, 64)
            || self.grant.account_public_key != self.peer.account_public_key
            || self.grant.device_id != self.peer.device_id
            || self.grant.grant_id.is_empty()
            || self.grant.grant_id.len() > 256
            || self.grant.grant_id.chars().any(char::is_control)
            || self.grant.dns_service != self.network.dns_service
        {
            return Err(protocol("invalid incoming VPN approval binding"));
        }
        self.network
            .validate_destination_policy(self.grant.destination_policy)
            .map_err(|_| protocol("incoming VPN configuration exceeds original approval"))
    }
}

/// A Provider-returned identifier. Deserialization alone grants no authority: the
/// original Provider compares every field against its retained admission ledger.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IncomingVpnPacketAdmission {
    pub admission_id: String,
    pub approval: IncomingVpnPacketApproval,
}
impl IncomingVpnPacketAdmission {
    pub fn validate(&self) -> Result<()> {
        if !hex(&self.admission_id, 32) {
            return Err(protocol("invalid incoming admission identity"));
        }
        self.approval.validate()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IncomingVpnPacketBinding {
    pub version: u16,
    pub admission: IncomingVpnPacketAdmission,
    pub handshake_nonce: String,
    pub access: ExitDestinationPolicy,
    pub after_sequence: u64,
}
impl IncomingVpnPacketBinding {
    pub fn validate(&self) -> Result<()> {
        self.admission.validate()?;
        if self.version != VERSION
            || !hex(&self.handshake_nonce, 32)
            || (self.admission.approval.grant.destination_policy
                == ExitDestinationPolicy::InternetOnly
                && self.access != ExitDestinationPolicy::InternetOnly)
        {
            return Err(protocol("incoming lane exceeds its original binding"));
        }
        self.admission
            .approval
            .network
            .validate_destination_policy(self.access)
            .map_err(|_| protocol("incoming selected policy cannot carry original DNS"))
    }
    pub fn session_id(&self) -> &str {
        &self.admission.approval.session_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    fn binding() -> IncomingVpnPacketBinding {
        let peer = SessionPeerRecord {
            session_id: "incoming".into(),
            account_public_key: "22".repeat(32),
            device_id: "33".repeat(32),
            initiated_by_local: false,
        };
        IncomingVpnPacketBinding {
            version: 1,
            admission: IncomingVpnPacketAdmission {
                admission_id: "44".repeat(16),
                approval: IncomingVpnPacketApproval {
                    account_public_key: "11".repeat(32),
                    session_id: peer.session_id.clone(),
                    peer: peer.clone(),
                    grant: ExitNodeGrant {
                        grant_id: "grant".into(),
                        account_public_key: peer.account_public_key,
                        device_id: peer.device_id,
                        expires_at_unix_seconds: 1,
                        destination_policy: ExitDestinationPolicy::InternetOnly,
                        dns_service: None,
                    },
                    network: ExitNetwork {
                        mtu: 1280,
                        ipv4: Ipv4Addr::new(10, 4, 0, 2),
                        ipv6: None,
                        dns: vec![Ipv4Addr::new(1, 1, 1, 1).into()],
                        dns_service: None,
                    },
                },
            },
            handshake_nonce: "55".repeat(16),
            access: ExitDestinationPolicy::InternetOnly,
            after_sequence: 9,
        }
    }
    fn datagram(from_client: bool) -> Vec<u8> {
        let mut packet = vec![0; 28];
        packet[0] = 0x45;
        packet[3] = 28;
        packet[8] = 64;
        packet[9] = 17;
        packet[24..26].copy_from_slice(&8u16.to_be_bytes());
        let client = [10, 4, 0, 2];
        let public = [8, 8, 8, 8];
        packet[12..16].copy_from_slice(if from_client { &client } else { &public });
        packet[16..20].copy_from_slice(if from_client { &public } else { &client });
        let mut frame = b"CVPN\x01\x00\x00\x1c".to_vec();
        frame.extend(packet);
        frame
    }
    #[test]
    fn incoming_binding_cannot_reuse_locally_initiated_or_mismatched_peer_grant() {
        let mut b = binding();
        assert!(b.validate().is_ok());
        b.admission.approval.peer.initiated_by_local = true;
        assert!(b.validate().is_err());
        b.admission.approval.peer.initiated_by_local = false;
        b.admission.approval.grant.device_id = "66".repeat(32);
        assert!(b.validate().is_err());
    }
    #[test]
    fn incoming_direction_is_derived_from_its_typed_binding_not_a_caller_flag() {
        let lane = LaneBinding::Incoming(binding());
        assert_eq!(lane.outgoing(), PacketDirection::ToClient);
        assert_eq!(lane.incoming(), PacketDirection::FromClient);
        assert!(
            lane.validate_datagram(&datagram(false), lane.outgoing())
                .is_ok()
        );
        assert!(
            lane.validate_datagram(&datagram(true), lane.incoming())
                .is_ok()
        );
        assert!(
            lane.validate_datagram(&datagram(true), lane.outgoing())
                .is_err()
        );
        assert!(
            lane.validate_datagram(&datagram(false), lane.incoming())
                .is_err()
        );
    }
    #[test]
    fn incoming_selection_cannot_expand_original_access_or_replace_dns_capability() {
        let mut b = binding();
        b.access = ExitDestinationPolicy::InternetAndPrivateNetworks;
        assert!(b.validate().is_err());
        b.access = ExitDestinationPolicy::InternetOnly;
        b.admission.approval.network.dns = vec![Ipv4Addr::new(192, 168, 0, 53).into()];
        assert!(b.validate().is_err());
    }
    #[tokio::test]
    async fn withdrawn_while_budget_blocked_keeps_reader_witness_until_handler_returns() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Blocked {
            original: Mutex<Option<std::sync::Weak<()>>>,
            withdrawn: AtomicBool,
            observed: tokio::sync::Notify,
        }
        impl Handler for Blocked {
            async fn handle(&self, _: &str, _: Request) -> Response {
                unreachable!()
            }
            async fn observe_incoming_lane_lifetime(
                &self,
                _: &str,
                actual: &IncomingVpnPacketBinding,
                witness: std::sync::Weak<()>,
            ) -> Result<()> {
                assert_eq!(actual, &binding());
                *self.original.lock().unwrap() = Some(witness);
                self.observed.notify_one();
                Ok(())
            }
            async fn vpn_incoming_packet_lane_admission(
                &self,
                _: &str,
                _: &IncomingVpnPacketBinding,
            ) -> Result<()> {
                assert!(self.withdrawn.load(Ordering::Acquire));
                Err(protocol("original grant withdrawn"))
            }
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let (stream, _) = listener.accept().await.unwrap();
            let owner = Arc::new(Blocked {
                original: Default::default(),
                withdrawn: AtomicBool::new(false),
                observed: Default::default(),
            });
            let registry = Arc::new(LaneRegistry::default());
            let budget = Arc::new(Semaphore::new(0));
            let task = tokio::spawn(serve(
                stream,
                owner.clone(),
                "owned.app".into(),
                binding(),
                registry.clone(),
                budget.clone(),
            ));
            owner.observed.notified().await;
            owner.withdrawn.store(true, Ordering::Release);
            let original = owner.original.lock().unwrap().as_ref().unwrap().clone();
            assert_eq!(original.strong_count(), 1);
            assert!(registry.claim("owned.app", "incoming").is_err());
            budget.add_permits(MAX_BATCH_BYTES * 2);
            assert!(matches!(
                read_json::<_, Response>(&mut client).await.unwrap(),
                Response::Error { .. }
            ));
            assert!(task.await.unwrap().is_err());
            assert_eq!(original.strong_count(), 0);
            assert!(registry.claim("owned.app", "incoming").is_ok());
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn original_handler_exit_survives_unacknowledged_lane_close() {
        #[derive(Clone, Default)]
        struct Observer(Arc<Mutex<Option<std::sync::Weak<()>>>>);
        impl Handler for Observer {
            async fn vpn_packet_lane_admission(&self, _: &str, _: &str) -> Result<()> {
                Ok(())
            }
            async fn vpn_incoming_packet_lane_admission(
                &self,
                _: &str,
                actual: &IncomingVpnPacketBinding,
            ) -> Result<()> {
                assert_eq!(actual, &binding());
                Ok(())
            }
            async fn observe_incoming_lane_lifetime(
                &self,
                _: &str,
                _: &IncomingVpnPacketBinding,
                witness: std::sync::Weak<()>,
            ) -> Result<()> {
                assert!(self.0.lock().unwrap().replace(witness).is_none());
                Ok(())
            }
            async fn handle(&self, _: &str, _: Request) -> Response {
                unreachable!()
            }
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            let owner = Observer::default();
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("endpoint.json");
            let server = crate::Server::bind(&path, owner.clone()).await.unwrap();
            let endpoint = serde_json::from_slice(&tokio::fs::read(path).await.unwrap()).unwrap();
            let (stop, receive) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(server.run_until(async {
                receive.await.unwrap();
            }));
            let mut lane = VpnPacketLane::connect_incoming(endpoint, "owned.app".into(), binding())
                .await
                .unwrap();
            let original = owner.0.lock().unwrap().as_ref().unwrap().clone();
            assert_eq!(original.strong_count(), 1);
            stop.send(()).unwrap();
            task.await.unwrap().unwrap();
            assert!(lane.close().await.is_err());
            assert_eq!(original.strong_count(), 0);
        })
        .await
        .unwrap();
    }
    struct DefaultHandler;
    impl Handler for DefaultHandler {
        async fn handle(&self, _: &str, _: Request) -> Response {
            panic!("incoming proof must not use outgoing operation authority")
        }
    }
    #[tokio::test]
    async fn handler_without_incoming_authority_rejects_even_a_well_formed_binding() {
        tokio::time::timeout(Duration::from_secs(1), async {
            assert!(
                validate_owner(
                    &DefaultHandler,
                    "owned.app",
                    &LaneBinding::Incoming(binding())
                )
                .await
                .is_err()
            );
        })
        .await
        .unwrap();
    }
    #[test]
    fn incoming_and_outgoing_consumers_share_the_existing_single_reader_registry() {
        let registry = Arc::new(LaneRegistry::default());
        let incoming = LaneBinding::Incoming(binding());
        let lease = registry.claim("owned.app", incoming.session_id()).unwrap();
        assert!(registry.claim("owned.app", incoming.session_id()).is_err());
        drop(lease);
        assert!(registry.claim("owned.app", incoming.session_id()).is_ok());
    }
}
