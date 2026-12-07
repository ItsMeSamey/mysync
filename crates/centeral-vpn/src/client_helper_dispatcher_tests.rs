//! Source-only dispatcher regressions. No privileged marks/routes are used by these tests.
use super::*;
use centeral_sdk::protocol::SessionOperationId;
use centeral_sdk::vpn::{ClientDnsPolicy, ExitNetwork};

fn binding() -> LeaseBinding {
    LeaseBinding {
        provider_instance_id: "instance-one".into(),
        provider_generation: 4,
        account_id: "a".repeat(64),
        session_id: "session-one".into(),
        owner_app_id: "com.smallthingz.centeral.network.qa".into(),
        peer_account_id: "b".repeat(64),
        peer_id: "device-one".into(),
        operation_id: SessionOperationId {
            namespace: "c".repeat(32),
            sequence: 7,
        },
        lease_id: "lease-one".into(),
        underlay_epoch: 3,
        config_digest: "d".repeat(64),
    }
}
fn metadata() -> DescriptorMetadata {
    DescriptorMetadata {
        binding: binding(),
        sequence: 1,
        purpose: SocketPurpose::ProviderTransport,
        identity: SocketIdentity {
            device: 1,
            inode: 2,
            kind: SocketKind::UdpV4,
        },
    }
}
/// These sockets are local fixture channels only. The fake attachment is compiled only in tests;
/// it cannot be selected by the production kernel-credential handshake.
fn fixture() -> (HelperDispatcher, UnixStream, UnixStream) {
    let (gui, gui_peer) = UnixStream::pair().unwrap();
    let (stream, provider_peer) = UnixStream::pair().unwrap();
    gui.set_nonblocking(true).unwrap();
    stream.set_nonblocking(true).unwrap();
    let (alive_tx, alive) = watch::channel(true);
    let (runtime_tx, runtime) = watch::channel(RuntimeState::Waiting);
    let (registration_tx, registration_rx) = mpsc::channel(1);
    let attachment = AuthenticatedAttachment {
        binding: binding(),
        uid: 1000,
        provider_pid: 9,
        access: ClientAccess::InternetOnly,
        alive,
    };
    let invocation = VerifiedInvocation {
        invoking_uid: 1000,
        gui_pid: 8,
        access: ClientAccess::InternetOnly,
        gui,
    };
    (
        HelperDispatcher {
            invocation,
            stream,
            attachment,
            alive_tx,
            runtime_tx,
            runtime,
            reader: FrameReceiver::default(),
            reply: None,
            registry: None,
            policy: None,
            allocation_id: None,
            revision: 0,
            revoked: false,
            metadata: BTreeMap::new(),
            route: RouteOwnership::NeverDispatched,
            next_route_ticket: 1,
            route_cleanup_confirmed: false,
            gui_state: GuiState::Active,
            last_gui_heartbeat: Instant::now(),
            provider_released: false,
            release_evidence_taken: false,
            allocation_released: false,
            offer_permit: None,
            provider_closed_normally: false,
            disable_requested: false,
            suspension_confirmed: false,
            packet_stream: None,
            configuration: ClientConfiguration {
                network: ExitNetwork {
                    mtu: 1280,
                    ipv4: "100.90.0.2".parse().unwrap(),
                    ipv6: None,
                    dns: vec!["1.1.1.1".parse().unwrap()],
                    dns_service: None,
                },
                access: ExitDestinationPolicy::InternetOnly,
                expires_at_unix_seconds: 4_000_000_000,
                dns_policy: ClientDnsPolicy::ExitOnly,
            },
            health_notice_pending: false,
            packet_owner: None,
            packet_start_attempted: false,
            packet_joined: true,
            packet_failure: None,
            packet_readiness: None,
            packet_activation_published: false,
            released_receipt: None,
            pending_release_proof: None,
            final_ack_pending: false,
            preparation_close_pending: false,
            network_close_started: false,
            packet_reporter: None,
            registration_tx,
            registration_rx,
            registration: None,
            registration_dispatched: false,
            registration_settled: None,
        },
        gui_peer,
        provider_peer,
    )
}

#[test]
fn lost_descriptor_ack_cannot_turn_into_a_second_descriptor_admission() {
    let (mut dispatcher, _gui, _provider) = fixture();
    let original = metadata();
    dispatcher
        .metadata
        .insert(original.sequence, original.clone());
    let (duplicate, _peer) = UnixStream::pair().unwrap();
    assert!(
        dispatcher
            .accept_descriptor(original.clone(), duplicate.into())
            .is_err()
    );
    assert_eq!(dispatcher.metadata.len(), 1);
    assert_eq!(dispatcher.metadata.get(&1), Some(&original));
    assert!(dispatcher.registry.is_none()); // No mark operation was attempted by this rejection.
}

#[test]
fn status_of_undelivered_descriptor_is_unknown_without_replay_or_new_ownership() {
    let (mut dispatcher, _gui, provider) = fixture();
    provider.set_nonblocking(true).unwrap();
    let requested = metadata();
    dispatcher
        .accept_frame(ReceivedFrame::Control(ControlPacket::QueryDescriptor {
            metadata: requested.clone(),
        }))
        .unwrap();
    dispatcher.try_progress().unwrap();
    let mut reader = FrameReceiver::default();
    for _ in 0..3 {
        if reader.try_progress(&provider).unwrap() {
            break;
        }
    }
    assert!(
        matches!(reader.into_frame().unwrap(), ReceivedFrame::Control(ControlPacket::DescriptorStatus {
        metadata, state: DescriptorState::Unknown }) if metadata == requested)
    );
    assert!(dispatcher.metadata.is_empty());
    assert!(dispatcher.registry.is_none());
}

#[test]
fn changed_epoch_purpose_and_kernel_identity_do_not_reconcile_original_operation() {
    let (mut dispatcher, _gui, _provider) = fixture();
    let original = metadata();
    dispatcher.metadata.insert(1, original.clone());
    let mut changed = original.clone();
    changed.binding.underlay_epoch += 1;
    assert!(dispatcher.check_metadata(&changed).is_err());
    changed = original.clone();
    changed.purpose = SocketPurpose::DisposableDns;
    assert!(dispatcher.check_metadata(&changed).is_err());
    changed = original.clone();
    changed.identity.inode += 1;
    assert!(dispatcher.check_metadata(&changed).is_err());
    assert_eq!(dispatcher.metadata.get(&1), Some(&original));
}

#[test]
fn ready_cannot_resurrect_after_revocation_or_arrive_without_reserved_policy() {
    let (mut dispatcher, _gui, _provider) = fixture();
    let policy = AllocatedPolicy {
        transport_mark: 17,
        route_table: 10017,
        rule_priority: 10017,
    };
    let ready = ControlPacket::UnderlayReady {
        binding: binding(),
        policy,
        coverage_revision: 1,
    };
    assert!(
        dispatcher
            .accept_frame(ReceivedFrame::Control(ready.clone()))
            .is_err()
    );
    dispatcher.policy = Some(policy);
    dispatcher.registry = Some(SocketRegistry::new(1000, 17).unwrap());
    dispatcher.revoke();
    assert!(
        dispatcher
            .accept_frame(ReceivedFrame::Control(ready))
            .is_err()
    );
    assert!(dispatcher.ready_evidence().is_err());
    assert_eq!(*dispatcher.runtime.borrow(), RuntimeState::Revoked);
}

#[test]
fn an_unresolved_installation_intent_never_authorizes_mark_restoration() {
    let (mut dispatcher, _gui, _provider) = fixture();
    let _ticket = dispatcher.begin_route_installation().unwrap();
    dispatcher.disable_requested = true;
    assert!(dispatcher.start_network_close().is_err());
    assert!(dispatcher.restore_owned_transports().is_err());
    assert!(!dispatcher.route_cleanup_confirmed);
    assert!(dispatcher.original_route_ticket().is_some());
}

#[test]
fn dns_retirement_cannot_be_claimed_for_live_provider_transport() {
    let (mut dispatcher, _gui, _provider) = fixture();
    let original = metadata();
    dispatcher.metadata.insert(1, original.clone());
    assert!(
        dispatcher
            .accept_frame(ReceivedFrame::Control(
                ControlPacket::ResolverReferencesClosed {
                    metadata: original.clone()
                }
            ))
            .is_err()
    );
    assert_eq!(dispatcher.metadata.get(&1), Some(&original));
}

#[test]
fn gui_eof_revokes_runtime_without_claiming_route_or_descriptor_cleanup() {
    let (mut dispatcher, gui, _provider) = fixture();
    drop(gui);
    dispatcher.observe_gui().unwrap();
    assert_eq!(dispatcher.gui_state(), GuiState::Lost);
    assert!(dispatcher.revoked);
    assert!(dispatcher.suspension_needed());
    assert!(!dispatcher.explicit_disable_requested());
    assert!(!dispatcher.route_cleanup_confirmed);
    assert!(!dispatcher.provider_released);
    assert!(dispatcher.take_underlay_release().is_err());
}

#[test]
fn helper_role_cannot_silently_expand_internet_consent() {
    assert_eq!(
        ClientAccess::from_argument("--client-internet-stdio-v1").unwrap(),
        ClientAccess::InternetOnly
    );
    assert_eq!(
        ClientAccess::from_argument("--client-private-networks-stdio-v1").unwrap(),
        ClientAccess::InternetAndPrivateNetworks
    );
    assert!(ClientAccess::from_argument("--private-networks-stdio-v1").is_err());
    assert!(ClientAccess::from_argument("--internet-only-stdio-v1").is_err());
    let (dispatcher, _gui, _provider) = fixture();
    assert_eq!(dispatcher.attachment().access(), ClientAccess::InternetOnly);
}

#[test]
fn final_release_requires_local_cleanup_before_authenticated_provider_ack() {
    let (mut dispatcher, _gui, _provider) = fixture();
    let policy = AllocatedPolicy {
        transport_mark: 17,
        route_table: 10017,
        rule_priority: 10017,
    };
    dispatcher.policy = Some(policy);
    assert!(
        dispatcher
            .accept_frame(ReceivedFrame::Control(ControlPacket::UnderlayReleased {
                binding: binding(),
                policy,
                coverage_revision: 1
            }))
            .is_err()
    );
    assert!(!dispatcher.provider_released);
    assert!(dispatcher.take_underlay_release().is_err());
}

#[test]
fn never_dispatched_failure_sends_preparation_closed_before_normal_eof() {
    let (mut dispatcher, _gui, provider) = fixture();
    provider.set_nonblocking(true).unwrap();
    dispatcher.close_before_reservation().unwrap();
    assert!(!dispatcher.is_closed_normally());
    assert!(!dispatcher.allocation_released);
    assert!(!dispatcher.route_cleanup_confirmed);
    dispatcher.try_progress().unwrap(); // Queue original terminal control.
    dispatcher.try_progress().unwrap(); // Write; then wait for Provider acknowledgment by EOF.
    let mut reader = FrameReceiver::default();
    for _ in 0..3 {
        if reader.try_progress(&provider).unwrap() {
            break;
        }
    }
    assert!(
        matches!(reader.into_frame().unwrap(), ReceivedFrame::Control(
        ControlPacket::PreparationClosed { binding: actual }) if actual == binding())
    );
    assert!(!dispatcher.is_closed_normally());
    drop(provider);
    dispatcher.try_progress().unwrap();
    assert!(dispatcher.is_closed_normally());
    assert!(dispatcher.released_receipt.is_none());
    assert!(dispatcher.take_underlay_release().is_err());
}

#[test]
fn missing_reservation_owner_does_not_prove_no_allocation() {
    let (mut dispatcher, _gui, _provider) = fixture();
    let _original_ticket = dispatcher.begin_route_installation().unwrap();
    assert!(dispatcher.close_before_reservation().is_err());
    assert!(!dispatcher.preparation_close_pending);
    assert!(!dispatcher.is_closed_normally());
    assert!(!dispatcher.allocation_released);
}

#[test]
fn pre_dispatch_closure_cannot_replace_any_offered_policy() {
    let (mut dispatcher, _gui, _provider) = fixture();
    dispatcher.policy = Some(AllocatedPolicy {
        transport_mark: 17,
        route_table: 10017,
        rule_priority: 10017,
    });
    assert!(dispatcher.close_before_reservation().is_err());
    assert!(!dispatcher.preparation_close_pending);
    assert!(!dispatcher.is_closed_normally());
}

#[test]
fn owned_link_ack_requires_an_original_registration() {
    let (mut dispatcher, _gui, _provider) = fixture();
    assert!(
        dispatcher
            .accept_frame(ReceivedFrame::Control(
                ControlPacket::OwnedClientLinkAccepted {
                    binding: binding(),
                    policy: AllocatedPolicy {
                        transport_mark: 17,
                        route_table: 10017,
                        rule_priority: 10017
                    },
                    ifindex: 7,
                    name: "cvp-owned".into(),
                }
            ))
            .is_err()
    );
    assert!(dispatcher.registration_settled.is_none());
    assert!(dispatcher.registration.is_none());
}

#[test]
fn settled_link_duplicate_cannot_change_interface_or_outcome() {
    let (mut dispatcher, _gui, _provider) = fixture();
    let original = OwnedClientLink {
        binding: binding(),
        policy: AllocatedPolicy {
            transport_mark: 17,
            route_table: 10017,
            rule_priority: 10017,
        },
        ifindex: 7,
        name: "cvp-owned".into(),
    };
    dispatcher.registration_settled = Some((original.clone(), true));
    assert!(
        dispatcher
            .settle_registration(original.clone(), true)
            .is_ok()
    );
    assert!(
        dispatcher
            .settle_registration(original.clone(), false)
            .is_err()
    );
    let mut changed = original.clone();
    changed.ifindex += 1;
    assert!(dispatcher.settle_registration(changed, true).is_err());
    let mut changed = original;
    changed.name = "other-link".into();
    assert!(dispatcher.settle_registration(changed, true).is_err());
}
