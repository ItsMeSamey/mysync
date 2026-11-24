//! Exercise the actual Provider send/event branch with isolated storage and no network.
//! Missing peer transport remains an error; these tests do not prove remote delivery.
use super::*;
use centeral_sdk::vpn::{ExitDestinationPolicy, ExitNetwork, PROTOCOL};
use centeral_vpn::negotiation::{Control, HostNegotiation};
use std::net::Ipv4Addr;
const APP: &str = "host.delivery.test";
const LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

fn network() -> ExitNetwork {
    ExitNetwork {
        mtu: 1280,
        ipv4: Ipv4Addr::new(10, 4, 0, 2),
        ipv6: None,
        dns: vec![Ipv4Addr::new(1, 1, 1, 1).into()],
        dns_service: None,
    }
}
async fn install(
    service: &CenteralService,
    id: &str,
    protocol: &str,
    transport: SessionTransport,
    target: Target,
    directions: &[bool],
) {
    let mut state = service.state.lock().await;
    state.sessions.push(SessionRecord {
        id: id.into(),
        owner_app: APP.into(),
        target,
        protocol: protocol.into(),
        transport,
        status: SessionStatus::Open,
        metadata: BTreeMap::new(),
        created_at: 0,
    });
    state.session_routes.insert(
        id.into(),
        directions
            .iter()
            .map(|local| SessionRoute {
                controlled: None,
                account_public_key: "22".repeat(32),
                device_id: Some("33".repeat(32)),
                initiated_by_local: *local,
                status: SessionStatus::Open,
            })
            .collect(),
    );
}
async fn events(service: &CenteralService, id: &str) -> Vec<(u64, Vec<u8>)> {
    let Response::Events(records) = service
        .handle(
            APP,
            Request::PollEvents {
                after_sequence: 0,
                limit: 256,
            },
        )
        .await
    else {
        panic!("actual Provider event query failed");
    };
    records
        .into_iter()
        .filter_map(|record| match record.event {
            Event::SessionDatagram {
                session_id,
                payload,
            }
            | Event::SessionData {
                session_id,
                payload,
            } if session_id == id => Some((record.sequence, payload)),
            _ => None,
        })
        .collect()
}
fn returned_packet() -> Vec<u8> {
    let mut ip = vec![0u8; 28];
    ip[0] = 0x45;
    ip[3] = 28;
    ip[8] = 64;
    ip[9] = 17;
    ip[12..16].copy_from_slice(&[8, 8, 8, 8]);
    ip[16..20].copy_from_slice(&[10, 4, 0, 2]);
    ip[24..26].copy_from_slice(&8u16.to_be_bytes());
    let mut frame = b"CVPN\x01\x00\x00\x1c".to_vec();
    frame.extend(ip);
    frame
}

#[tokio::test]
async fn incoming_host_replies_never_echo_into_hello_ready_order_or_return_packet_reader() {
    tokio::time::timeout(LIMIT, async {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        assert!(service.network.is_none());
        let local = service.state.lock().await.local_public_key.clone();
        install(
            &service,
            "incoming",
            PROTOCOL,
            SessionTransport::Datagram,
            Target::Account { public_key: local },
            &[false],
        )
        .await;
        let nonce = "44".repeat(16);
        let hello = Control::Hello {
            nonce: nonce.clone(),
            access: ExitDestinationPolicy::InternetOnly,
        };
        let ready = Control::Ready {
            nonce: nonce.clone(),
        };
        {
            let mut state = service.state.lock().await;
            push_event(
                &mut state,
                APP,
                Event::SessionDatagram {
                    session_id: "incoming".into(),
                    payload: hello.encode().unwrap(),
                },
            );
        }
        let configured = Control::Configured {
            nonce: nonce.clone(),
            network: network(),
            access: ExitDestinationPolicy::InternetOnly,
        };
        let response = service
            .send_session_payload_with_binary(
                APP,
                "incoming".into(),
                configured.encode().unwrap(),
                true,
                false,
            )
            .await;
        assert!(
            matches!(response,Response::Error { ref code,.. } if code=="network"),
            "an absent remote transport is not successful local delivery"
        );
        {
            let mut state = service.state.lock().await;
            push_event(
                &mut state,
                APP,
                Event::SessionDatagram {
                    session_id: "incoming".into(),
                    payload: ready.encode().unwrap(),
                },
            );
        }
        let established = Control::Established { nonce };
        assert!(matches!(
            service
                .send_session_payload_with_binary(
                    APP,
                    "incoming".into(),
                    established.encode().unwrap(),
                    true,
                    false
                )
                .await,
            Response::Error { .. }
        ));
        assert!(matches!(
            service
                .send_session_payload_with_binary(
                    APP,
                    "incoming".into(),
                    returned_packet(),
                    true,
                    true
                )
                .await,
            Response::Error { .. }
        ));
        let observed = events(&service, "incoming").await;
        assert_eq!(
            observed.len(),
            2,
            "host controls and returned CVPN must not enter the incoming event queue"
        );
        assert!(observed[0].0 < observed[1].0);
        assert_eq!(observed[0].1, hello.encode().unwrap());
        assert_eq!(observed[1].1, ready.encode().unwrap());
        // The actual host state machine can consume this Provider event order;
        // the old target-only branch inserted its own Configured and failed here.
        let mut host =
            HostNegotiation::new(network(), ExitDestinationPolicy::InternetOnly).unwrap();
        assert_eq!(
            host.handle(Control::decode(&observed[0].1).unwrap())
                .unwrap(),
            configured
        );
        assert_eq!(
            host.handle(Control::decode(&observed[1].1).unwrap())
                .unwrap(),
            established
        );
        assert!(host.established());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn locally_originated_self_and_group_session_delivery_remain_unchanged() {
    tokio::time::timeout(LIMIT, async {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let (local, device) = {
            let state = service.state.lock().await;
            (
                state.local_public_key.clone(),
                state.current_device_id.clone(),
            )
        };
        let Response::Group(group) = service
            .handle(
                APP,
                Request::CreateGroup {
                    name: "Local fixture".into(),
                },
            )
            .await
        else {
            panic!("group fixture failed");
        };
        for (protocol, transport, datagram) in [
            (PROTOCOL, SessionTransport::Datagram, true),
            ("voice.opus", SessionTransport::Datagram, true),
            (
                centeral_sdk::file_transfer::PROTOCOL,
                SessionTransport::ReliableStream,
                false,
            ),
            ("ordinary.stream", SessionTransport::ReliableStream, false),
        ] {
            for (label, target, directions) in [
                (
                    "self-account",
                    Target::Account {
                        public_key: local.clone(),
                    },
                    vec![true],
                ),
                (
                    "pure-local",
                    Target::Account {
                        public_key: local.clone(),
                    },
                    vec![],
                ),
                (
                    "self-device",
                    Target::Device {
                        device_id: device.clone(),
                    },
                    vec![],
                ),
                (
                    "self-account-device",
                    Target::AccountDevice {
                        public_key: local.clone(),
                        device_id: device.clone(),
                    },
                    vec![],
                ),
                (
                    "group",
                    Target::Group {
                        group_id: group.id.clone(),
                    },
                    vec![true],
                ),
                (
                    "mixed-origin",
                    Target::Group {
                        group_id: group.id.clone(),
                    },
                    vec![false, true],
                ),
            ] {
                let id = format!("{protocol}-{label}");
                install(&service, &id, protocol, transport, target, &directions).await;
                let payload = format!("owned local payload {id}").into_bytes();
                let request = if datagram {
                    Request::SessionSendDatagram {
                        session_id: id.clone(),
                        payload: payload.clone(),
                    }
                } else {
                    Request::SessionWrite {
                        session_id: id.clone(),
                        payload: payload.clone(),
                    }
                };
                assert_eq!(service.handle(APP, request).await, Response::Applied);
                let observed = events(&service, &id).await;
                assert_eq!(observed.len(), 1);
                assert_eq!(observed[0].1, payload);
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn incoming_ordinary_datagram_and_stream_replies_never_echo_to_the_receiver() {
    tokio::time::timeout(LIMIT, async {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        assert!(service.network.is_none());
        let (local, device) = {
            let state = service.state.lock().await;
            (state.local_public_key.clone(), state.current_device_id.clone())
        };
        let Response::Group(group) = service.handle(APP, Request::CreateGroup { name: "Incoming group fixture".into() }).await else {
            panic!("group fixture failed");
        };
        for (protocol, transport, datagram) in [
            ("voice.opus", SessionTransport::Datagram, true),
            ("ordinary.stream", SessionTransport::ReliableStream, false),
            (PROTOCOL, SessionTransport::ReliableStream, false),
            (centeral_sdk::file_transfer::PROTOCOL, SessionTransport::ReliableStream, false),
        ] {
            for (label, target) in [
                ("account", Target::Account { public_key: local.clone() }),
                ("device", Target::Device { device_id: device.clone() }),
                ("account-device", Target::AccountDevice { public_key: local.clone(), device_id: device.clone() }),
                ("group", Target::Group { group_id: group.id.clone() }),
            ] {
                let id = format!("incoming-{protocol}-{label}");
                install(&service, &id, protocol, transport, target, &[false]).await;
                let payload = if protocol == centeral_sdk::file_transfer::PROTOCOL {
                    centeral_sdk::file_transfer::TransferFrame::Checkpoint { next_offset: 0 }.encode().unwrap()
                } else {
                    format!("owned reply {id}").into_bytes()
                };
                let request = if datagram {
                    Request::SessionSendDatagram { session_id: id.clone(), payload }
                } else {
                    Request::SessionWrite { session_id: id.clone(), payload }
                };
                assert!(matches!(service.handle(APP, request).await, Response::Error { ref code, .. } if code == "network"),
                    "an absent initiating transport must not become successful local delivery");
                assert!(events(&service, &id).await.is_empty(),
                    "incoming replies must not enter the recipient's own receive queue");
                let state = service.state.lock().await;
                assert_eq!(state.sessions.iter().find(|session| session.id == id).unwrap().status, SessionStatus::Open);
                assert_eq!(state.session_routes[&id].len(), 1);
                assert!(!state.session_routes[&id][0].initiated_by_local);
            }
        }
    }).await.unwrap();
}
