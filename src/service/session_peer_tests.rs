use super::*;
use centeral_sdk::protocol::AppRegistration;

const APP: &str = "transfer.identity.test";
const PROTOCOL: &str = "transfer.identity.test.v1";

async fn fixture() -> (tempfile::TempDir, CenteralService, String, [u8; 32]) {
    let temporary = tempfile::tempdir().unwrap();
    let service = CenteralService::open(temporary.path().to_path_buf()).unwrap();
    for app in [APP, "unrelated.application"] {
        assert!(matches!(
            service
                .handle(
                    app,
                    Request::RegisterApp(AppRegistration {
                        display_name: app.into(),
                        protocols: vec![PROTOCOL.into()],
                    }),
                )
                .await,
            Response::App(_)
        ));
    }
    let remote = "ab".repeat(32);
    let peer = [0x42; 32];
    {
        let mut state = service.state.lock().await;
        assert_ne!(remote, state.local_public_key);
        upsert_person(&mut state.people, &remote, ConnectionStatus::Connected);
        service.persist(&state).unwrap();
    }
    service
        .peer_accounts
        .write()
        .unwrap()
        .insert(peer, remote.clone());
    assert!(service.peer_is_trusted(peer).await);
    (temporary, service, remote, peer)
}

async fn query(service: &CenteralService, app: &str, session: &str) -> Response {
    service
        .handle(
            app,
            Request::GetSessionPeer {
                session_id: session.into(),
            },
        )
        .await
}

#[tokio::test]
async fn current_session_query_requires_registered_owner_and_preserves_terminal_rows() {
    let (_temporary, service, _remote, peer) = fixture().await;
    let local = service.state.lock().await.local_public_key.clone();
    for (index, status) in [
        SessionStatus::Requested,
        SessionStatus::Open,
        SessionStatus::Closed,
        SessionStatus::Rejected,
    ]
    .into_iter()
    .enumerate()
    {
        let requested = SessionRecord {
            id: format!("current-session-{index}"),
            owner_app: APP.into(),
            target: Target::Account {
                public_key: local.clone(),
            },
            protocol: PROTOCOL.into(),
            transport: SessionTransport::ReliableStream,
            status: SessionStatus::Requested,
            metadata: BTreeMap::from([("unchanged".into(), "metadata".into())]),
            created_at: unix_millis(),
        };
        service
            .handle_peer_frame(
                peer,
                PeerFrame::SessionRequest {
                    app_id: APP.into(),
                    session: requested.clone(),
                },
            )
            .await;
        if status != SessionStatus::Requested {
            assert_eq!(
                service.change_session(APP, &requested.id, status).await,
                Response::Applied
            );
        }
        let before = serde_json::to_value(&*service.state.lock().await).unwrap();
        assert_eq!(
            service
                .handle(
                    APP,
                    Request::GetSession {
                        session_id: requested.id.clone()
                    }
                )
                .await,
            Response::Session(SessionRecord {
                status,
                ..requested.clone()
            })
        );
        for app in ["unrelated.application", "unregistered.application"] {
            assert!(
                matches!(service.handle(app, Request::GetSession { session_id: requested.id.clone() }).await,
                Response::Error { code, .. } if code == if app == "unrelated.application" { "not_found" } else { "not_registered" })
            );
        }
        assert_eq!(
            serde_json::to_value(&*service.state.lock().await).unwrap(),
            before
        );
        if status == SessionStatus::Closed {
            assert!(
                matches!(
                    query(&service, APP, &requested.id).await,
                    Response::SessionPeer(_)
                ),
                "the separate authenticated peer-history contract is unchanged"
            );
        }
    }
    assert!(
        matches!(service.handle(APP, Request::GetSession { session_id: "absent".into() }).await,
        Response::Error { code, .. } if code == "not_found")
    );
}

#[tokio::test]
async fn incoming_session_peer_uses_transport_binding_and_requires_one_owned_route() {
    let (_temporary, service, remote, peer) = fixture().await;
    let local = service.state.lock().await.local_public_key.clone();
    let requested = SessionRecord {
        id: "owned-incoming-transfer".into(),
        owner_app: APP.into(),
        target: Target::Account { public_key: local },
        protocol: PROTOCOL.into(),
        transport: SessionTransport::ReliableStream,
        status: SessionStatus::Requested,
        metadata: BTreeMap::from([
            ("sender_account".into(), "cd".repeat(32)),
            ("sender_device".into(), "ef".repeat(32)),
        ]),
        created_at: unix_millis(),
    };
    service
        .handle_peer_frame(
            peer,
            PeerFrame::SessionRequest {
                app_id: APP.into(),
                session: requested.clone(),
            },
        )
        .await;
    let before = serde_json::to_value(&*service.state.lock().await).unwrap();
    assert_eq!(
        query(&service, APP, &requested.id).await,
        Response::SessionPeer(centeral_sdk::protocol::SessionPeerRecord {
            session_id: requested.id.clone(),
            account_public_key: remote.clone(),
            device_id: hex::encode(peer),
            initiated_by_local: false,
        })
    );
    assert!(matches!(
        query(&service, "unrelated.application", &requested.id).await,
        Response::Error { code, .. } if code == "not_found"
    ));
    assert_eq!(
        serde_json::to_value(&*service.state.lock().await).unwrap(),
        before,
        "identity queries must not mutate session ownership or state"
    );

    // A second authenticated device can repeat the same account-level request.
    // The API must report ambiguity rather than select either device arbitrarily.
    let second_peer = [0x43; 32];
    service
        .peer_accounts
        .write()
        .unwrap()
        .insert(second_peer, remote);
    service
        .handle_peer_frame(
            second_peer,
            PeerFrame::SessionRequest {
                app_id: APP.into(),
                session: requested.clone(),
            },
        )
        .await;
    assert_eq!(
        service.state.lock().await.session_routes[&requested.id].len(),
        2
    );
    assert!(matches!(
        query(&service, APP, &requested.id).await,
        Response::Error { code, .. } if code == "ambiguous_peer"
    ));
}

#[tokio::test]
async fn local_selection_accept_and_close_do_not_establish_a_session_peer() {
    let (_temporary, service, remote, peer) = fixture().await;
    let Response::Session(session) = service
        .handle(
            APP,
            Request::OpenSession {
                target: Target::AccountDevice {
                    public_key: remote,
                    device_id: hex::encode(peer),
                },
                protocol: PROTOCOL.into(),
                transport: SessionTransport::ReliableStream,
                metadata: BTreeMap::new(),
            },
        )
        .await
    else {
        panic!("outgoing session setup failed");
    };
    assert!(matches!(
        query(&service, APP, &session.id).await,
        Response::Error { .. }
    ));
    assert_eq!(
        service
            .handle(
                APP,
                Request::AcceptSession {
                    session_id: session.id.clone(),
                },
            )
            .await,
        Response::Applied
    );
    assert!(matches!(
        query(&service, APP, &session.id).await,
        Response::Error { .. }
    ));
    assert_eq!(
        service
            .handle(
                APP,
                Request::CloseSession {
                    session_id: session.id.clone(),
                },
            )
            .await,
        Response::Applied
    );
    assert!(matches!(
        query(&service, APP, &session.id).await,
        Response::Error { .. }
    ));
}

#[tokio::test]
async fn peer_acceptance_establishes_the_selected_outgoing_device() {
    let (_temporary, service, remote, peer) = fixture().await;
    let Response::Session(session) = service
        .handle(
            APP,
            Request::OpenSession {
                target: Target::AccountDevice {
                    public_key: remote.clone(),
                    device_id: hex::encode(peer),
                },
                protocol: PROTOCOL.into(),
                transport: SessionTransport::ReliableStream,
                metadata: BTreeMap::new(),
            },
        )
        .await
    else {
        panic!("outgoing session setup failed");
    };
    service
        .handle_peer_frame(
            peer,
            PeerFrame::SessionState {
                app_id: APP.into(),
                session_id: session.id.clone(),
                status: SessionStatus::Open,
            },
        )
        .await;
    assert_eq!(
        query(&service, APP, &session.id).await,
        Response::SessionPeer(centeral_sdk::protocol::SessionPeerRecord {
            session_id: session.id,
            account_public_key: remote,
            device_id: hex::encode(peer),
            initiated_by_local: true,
        })
    );
}
