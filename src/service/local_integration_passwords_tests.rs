//! Synthetic admission fixtures. No user account, real vault or external IPC.
use super::*;
use centeral_sdk::protocol::{AppRegistration, ResourceRegistration};
use futures::FutureExt;
use std::panic::AssertUnwindSafe;

fn principal() -> LocalPackagePrincipal {
    LocalPackagePrincipal {
        package_name: PACKAGE.into(),
        uid: 10082,
        signer_sha256: vec![SIGNER.into()],
    }
}
fn policy(resource_key: &str, revision: u64) -> LocalIntegrationPolicy {
    let p = principal();
    LocalIntegrationPolicy {
        schema_version: 3,
        package_name: p.package_name,
        uid: p.uid,
        signer_sha256: p.signer_sha256,
        account_id: "a".repeat(64),
        revision,
        status: LocalPolicyStatus::Active,
        scopes: BTreeSet::from([LocalIntegrationScope::PasswordsSync]),
        resources: vec![LocalResourceGrant {
            resource_id: RESOURCE.into(),
            expected_public_key: resource_key.into(),
            read: true,
            write: true,
            share: false,
        }],
        connection_rules: vec![LocalConnectionRule {
            target: Target::Device {
                device_id: "c".repeat(64),
            },
            protocols: vec![REVIEW_PROTOCOL.into()],
            tunnel_ids: vec![],
            allow_incoming: false,
            allow_outgoing: true,
        }],
        publication_rules: vec![],
        sharing_approvals: vec![],
    }
}
fn device(id: &str, current: bool, revoked: bool) -> DeviceRecord {
    DeviceRecord {
        id: id.into(),
        name: "Synthetic".into(),
        platform: "test".into(),
        added_at: 1,
        last_seen_at: 1,
        current,
        revoked,
    }
}
fn roster() -> Roster {
    Roster::new(
        &"a".repeat(64),
        &"b".repeat(64),
        &[
            device(&"b".repeat(64), true, false),
            device(&"c".repeat(64), false, false),
        ],
    )
    .ok()
    .unwrap()
}

#[test]
fn dedicated_policy_cannot_be_a_generic_connection_or_resource_grant() {
    use LocalIntegrationScope as S;
    let key = "e".repeat(64);
    let original = policy(&key, 1);
    assert!(valid_policy(&original));
    let mut legacy = original.clone();
    legacy.package_name = "dev.mypass".into();
    assert!(!valid_policy(&legacy));
    assert!(requires_typed_package(&legacy.package_name));
    let mut wrong_signer = original.clone();
    wrong_signer.signer_sha256 = vec!["d".repeat(64)];
    assert!(!valid_policy(&wrong_signer));
    assert!(!valid_principal(&wrong_signer.principal()));
    assert!(original.validate().is_ok());
    for raw in [
        Request::RegisterApp(AppRegistration {
            display_name: "not admitted".into(),
            protocols: vec![],
        }),
        Request::RegisterResource(ResourceRegistration {
            id: RESOURCE.into(),
            display_name: "not admitted".into(),
            kind: ResourceKind::KeyValue,
            metadata: BTreeMap::from([(
                ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(),
                ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into(),
            )]),
        }),
        Request::KvGet {
            resource_id: RESOURCE.into(),
            key: "b".repeat(64),
        },
        Request::KvPut {
            resource_id: RESOURCE.into(),
            key: "b".repeat(64),
            value: b"not admitted".to_vec(),
        },
        Request::PollEvents {
            after_sequence: 0,
            limit: 1,
        },
    ] {
        assert!(classify(&original, &raw).is_err());
    }
    let mut alias = original.clone();
    alias.package_name = WIRE_APP.into();
    alias.scopes = BTreeSet::from([S::ResourceRegistration]);
    alias.resources.clear();
    alias.connection_rules.clear();
    assert!(alias.validate().is_err());
    assert!(
        classify(
            &alias,
            &Request::RegisterApp(AppRegistration {
                display_name: "not admitted".into(),
                protocols: vec![]
            })
        )
        .is_err()
    );
    let mut wrong_marker = original.clone();
    wrong_marker.package_name = "dev.other".into();
    wrong_marker.scopes = BTreeSet::from([S::UseConnections]);
    assert!(wrong_marker.validate().is_err());
    assert!(requires_typed_package(PACKAGE));
    assert!(reserved_wire_namespace(WIRE_APP));
    assert!(requires_typed_package(WIRE_APP));
    assert!(!requires_typed_package("dev.someother"));
    assert!(has_review_marker(&original));
    assert!(!LocalIntegrationController::permits_package_bootstrap(
        WIRE_APP,
        &Request::GetIdentity
    ));
    assert!(LocalIntegrationController::permits_package_bootstrap(
        PACKAGE,
        &Request::ListAppDataDevices
    ));
    assert!(LocalIntegrationController::permits_package_bootstrap(
        "dev.other",
        &Request::GetIdentity
    ));
    let register = Request::RegisterApp(AppRegistration {
        display_name: "not admitted".into(),
        protocols: vec![],
    });
    assert!(!LocalIntegrationController::permits_package_bootstrap(
        PACKAGE, &register
    ));
    assert!(!LocalIntegrationController::permits_package_bootstrap(
        WIRE_APP, &register
    ));
    // Ordinary package admission remains subject to the existing bootstrap
    // validator; this additional fence alone does not grant authority.
    assert!(LocalIntegrationController::permits_package_bootstrap(
        "dev.other",
        &register
    ));
    let mut changed = original.clone();
    changed.scopes.insert(S::UseConnections);
    assert!(!valid_policy(&changed));
    changed = original.clone();
    changed.resources[0].share = true;
    assert!(!valid_policy(&changed));
    changed = original.clone();
    changed.resources[0].resource_id = "account-only-v1:other".into();
    assert!(!valid_policy(&changed));
    changed = original.clone();
    changed.connection_rules[0].target = Target::Account {
        public_key: "c".repeat(64),
    };
    assert!(!valid_policy(&changed));
    changed = original.clone();
    changed.connection_rules[0].tunnel_ids.push("other".into());
    assert!(!valid_policy(&changed));
    changed = original.clone();
    changed.connection_rules[0]
        .protocols
        .push("arbitrary".into());
    assert!(!valid_policy(&changed));
    changed = original.clone();
    changed
        .connection_rules
        .push(changed.connection_rules[0].clone());
    assert!(!valid_policy(&changed));
    changed = original.clone();
    changed.package_name = WIRE_APP.into();
    assert!(!valid_policy(&changed));
    changed = original.clone();
    changed.resources.clear();
    changed.connection_rules.clear();
    changed.scopes = BTreeSet::from([S::PasswordsLocalResume]);
    assert!(valid_policy(&changed));
    changed.scopes.insert(S::PasswordsSync);
    assert!(!valid_policy(&changed));
    changed = original;
    changed.scopes.insert(S::PasswordsLocalResume);
    assert!(valid_policy(&changed));
}

#[test]
fn whole_roster_review_rejects_new_revoked_duplicate_and_noncurrent_devices() {
    let p = policy(&"e".repeat(64), 1);
    let current = roster();
    assert!(current.reviewed(&p));
    let mut missing = p.clone();
    missing.connection_rules.clear();
    assert!(!current.reviewed(&missing));
    let mut wrong = p.clone();
    wrong.connection_rules[0].target = Target::Device {
        device_id: "b".repeat(64),
    };
    assert!(!current.reviewed(&wrong));
    let changed = Roster::new(
        &"a".repeat(64),
        &"b".repeat(64),
        &[
            device(&"b".repeat(64), true, false),
            device(&"c".repeat(64), false, false),
            device(&"f".repeat(64), false, false),
        ],
    )
    .ok()
    .unwrap();
    assert!(!changed.reviewed(&p));
    let revoked = Roster::new(
        &"a".repeat(64),
        &"b".repeat(64),
        &[
            device(&"b".repeat(64), true, false),
            device(&"c".repeat(64), false, true),
        ],
    )
    .ok()
    .unwrap();
    assert!(!revoked.reviewed(&p));
    assert!(
        Roster::new(
            &"a".repeat(64),
            &"b".repeat(64),
            &[
                device(&"b".repeat(64), true, false),
                device(&"b".repeat(64), false, true),
            ]
        )
        .is_err()
    );
    assert!(
        Roster::new(
            &"a".repeat(64),
            &"b".repeat(64),
            &[
                device(&"b".repeat(64), true, true),
                device(&"c".repeat(64), false, false),
            ]
        )
        .is_err()
    );
}

fn absent() -> WriterSnapshot {
    WriterSnapshot {
        value: None,
        version: WriterVersion::Absent,
    }
}
fn snapshot(writer: &str, counter: u64, value: Vec<u8>) -> WriterSnapshot {
    let revision = Revision {
        counter,
        writer: decode_public_key(writer).unwrap(),
    };
    let hash = hex::encode(Sha256::digest(&value));
    WriterSnapshot {
        value: Some(value),
        version: WriterVersion::Present { revision, hash },
    }
}

#[test]
fn snapshot_exact_writer_order_absence_hash_and_aggregate_bounds() {
    let r = roster();
    let local = "b".repeat(64);
    let peer = "c".repeat(64);
    let fake = vec![7, 8, 9];
    let mut progress = Progress::default();
    assert!(progress.record(&r, &peer, absent()).is_err());
    let mut bad = snapshot(&local, 1, fake.clone());
    bad.version = WriterVersion::Present {
        revision: Revision {
            counter: 1,
            writer: decode_public_key(&local).unwrap(),
        },
        hash: "f".repeat(64),
    };
    assert!(progress.record(&r, &local, bad).is_err());
    assert!(
        progress
            .record(&r, &local, snapshot(&local, 1, Vec::new()))
            .is_err()
    );
    assert!(
        progress
            .record(&r, &local, snapshot(&peer, 1, fake.clone()))
            .is_err()
    );
    let expected_snapshot = snapshot(&local, 1, fake.clone());
    let expected_version = expected_snapshot.version.clone();
    let frame = progress
        .record(&r, &local, expected_snapshot)
        .unwrap()
        .unwrap();
    let mut actual = Vec::new();
    frame.write_to(&mut actual).unwrap();
    let mut expected = 3u32.to_be_bytes().to_vec();
    expected.extend(local.as_bytes());
    expected.extend(fake);
    assert_eq!(actual, expected);
    assert!(progress.record(&r, &local, absent()).is_err());
    assert!(progress.record(&r, &peer, absent()).unwrap().is_none());
    assert!(progress.finish(&r).unwrap() == expected_version);
    assert!(Progress::default().finish(&r).is_err());

    let mut none = Progress::default();
    assert!(none.record(&r, &local, absent()).unwrap().is_none());
    assert!(none.record(&r, &peer, absent()).unwrap().is_none());
    assert!(none.finish(&r).unwrap() == WriterVersion::Absent);

    let mut over = Progress {
        total: MAX_SNAPSHOT,
        ..Default::default()
    };
    assert!(
        over.record(&r, &local, snapshot(&local, 1, vec![1]))
            .is_err()
    );
    assert!(over.seen.is_empty());
}
#[test]
fn write_frame_is_bounded_complete_and_does_not_wait_for_socket_eof() {
    fn frame(value: &[u8]) -> Vec<u8> {
        let mut data = (value.len() as u32).to_be_bytes().to_vec();
        data.extend(value);
        data
    }
    assert_eq!(
        read_put(&mut frame(b"synthetic").as_slice()).unwrap(),
        b"synthetic"
    );
    assert!(read_put(&mut frame(b"").as_slice()).is_err());
    assert!(read_put(&mut ((MAX_VALUE_BYTES as u32 + 1).to_be_bytes()).as_slice()).is_err());
    let truncated = frame(b"truncated");
    assert!(read_put(&mut &truncated[..5]).is_err());
    // A full-duplex peer waits for ACK after the first frame without
    // closing its socket. An EOF probe would block indefinitely.
    struct AckWaiting(std::io::Cursor<Vec<u8>>);
    impl Read for AckWaiting {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            assert!(
                self.0.position() < self.0.get_ref().len() as u64,
                "attempted to wait for a peer EOF before ACK"
            );
            self.0.read(buf)
        }
    }
    assert_eq!(
        read_put(&mut AckWaiting(std::io::Cursor::new(frame(b"one")))).unwrap(),
        b"one"
    );
    let mut extra = frame(b"one");
    let first_len = extra.len();
    extra.extend(frame(b"two"));
    let mut socket = std::io::Cursor::new(extra);
    assert_eq!(read_put(&mut socket).unwrap(), b"one");
    assert_eq!(socket.position(), first_len as u64);
    // AwaitingCommit::read_commit consumes self; a second frame can never
    // reach the typed commit admission. The socket worker closes after ACK.
}

#[test]
fn legacy_duplex_peer_gets_ack_without_closing_original_socket() {
    use std::os::unix::net::UnixStream;
    use std::time::Duration;
    let (mut client, mut broker) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    broker
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();

    // Like the legacy Android ParcelFileDescriptor.dup output, close only
    // the sending duplicate. The original remains full-duplex and awaits ACK.
    let mut writer = client.try_clone().unwrap();
    writer.write_all(&3u32.to_be_bytes()).unwrap();
    writer.write_all(b"one").unwrap();
    // Hostile extra frame: the socket owner must never consume a second write.
    writer.write_all(&3u32.to_be_bytes()).unwrap();
    writer.write_all(b"two").unwrap();
    drop(writer);

    let value = read_put(&mut broker).unwrap();
    assert_eq!(value, b"one");
    // This is only a framing fixture, not an assertion of a durable append.
    // Actual typed backend tests must require a verified one-shot commit ACK.
    broker.write_all(&[1]).unwrap();
    drop(broker);
    let mut ack = [0; 1];
    client.read_exact(&mut ack).unwrap();
    assert_eq!(ack, [1]);
}

async fn fixture(service: &CenteralService) -> LocalIntegrationPolicy {
    fixture_for_account(service, &"a".repeat(64)).await
}
async fn fixture_for_account(service: &CenteralService, account: &str) -> LocalIntegrationPolicy {
    service
        .set_local_public_key(account.to_owned())
        .await
        .unwrap();
    {
        let mut state = service.state.lock().await;
        state.current_device_id = "b".repeat(64);
        state.devices = vec![
            device(&"b".repeat(64), true, false),
            device(&"c".repeat(64), false, false),
        ];
        service.persist(&state).unwrap();
    }
    assert!(matches!(
        service
            .handle(
                WIRE_APP,
                Request::RegisterApp(AppRegistration {
                    display_name: "MyPass".into(),
                    protocols: vec![],
                })
            )
            .await,
        Response::App(_)
    ));
    let Response::Resource(resource) = service
        .handle(
            WIRE_APP,
            Request::RegisterResource(ResourceRegistration {
                id: RESOURCE.into(),
                display_name: "Synthetic passwords".into(),
                kind: ResourceKind::KeyValue,
                metadata: BTreeMap::from([(
                    ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(),
                    ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into(),
                )]),
            }),
        )
        .await
    else {
        panic!("synthetic resource registration");
    };
    let mut reviewed = policy(&resource.public_key, 1);
    reviewed.account_id = account.to_owned();
    reviewed
}

async fn close(service: CenteralService) {
    service.local_integrations.shutdown().await.unwrap();
    service.controlled.stop();
    service.relay_tasks.close();
    service.pairing_invite_tasks.close();
    service.controlled.join().await;
    service.relay_tasks.shutdown().await;
    service.pairing_invite_tasks.shutdown().await;
    service.backends.shutdown().await.unwrap();
}
async fn scoped(service: &CenteralService, p: &LocalIntegrationPolicy) -> CenteralService {
    service
        .local_integrations
        .apply(service, p.clone())
        .await
        .unwrap();
    let auth = LocalPackageAuthorization {
        principal: p.principal(),
        policy: Some(p.clone()),
    };
    let owner = service
        .local_integrations
        .admission(&p.account_id, &auth)
        .unwrap();
    let mut scoped = service.clone();
    scoped.local_package_principal = Some(auth.principal);
    scoped.local_package_owner = Some(owner);
    scoped
}
async fn prepare(scoped: &CenteralService, value: &[u8]) -> PreparedCommit {
    let mut reader = Reading::start(scoped, &*scoped.state.lock().await)
        .ok()
        .unwrap();
    assert_eq!(
        reader.header(scoped, &*scoped.state.lock().await).unwrap(),
        "b".repeat(64)
    );
    loop {
        match reader.read_next(scoped).await.unwrap() {
            NextSnapshot::Complete => break,
            NextSnapshot::Missing | NextSnapshot::Frame(_) => {}
        }
    }
    let ready = reader
        .finish(scoped, &*scoped.state.lock().await)
        .ok()
        .unwrap();
    let mut frame = (value.len() as u32).to_be_bytes().to_vec();
    frame.extend(value);
    ready.read_commit(&mut frame.as_slice()).ok().unwrap()
}
async fn actual_writer(service: &CenteralService, writer: &str) -> WriterSnapshot {
    let resource = {
        let state = service.state.lock().await;
        CenteralService::owned_resource_locked(
            &state,
            WIRE_APP,
            RESOURCE,
            &[ResourceKind::KeyValue],
        )
        .ok()
        .unwrap()
    };
    let lifecycle = Arc::new(
        service
            .resource_lifecycle_lock(&storage_id(&resource.key))
            .lock_owned()
            .await,
    );
    let _state = service.state.lock().await;
    let backends = read_backend(service, &lifecycle);
    read_writer_locked(service, &resource, writer, &backends)
        .await
        .unwrap()
}
async fn put_desktop(service: &CenteralService, writer: &str, value: &[u8]) {
    assert_eq!(
        service
            .handle(
                WIRE_APP,
                Request::KvPut {
                    resource_id: RESOURCE.into(),
                    key: writer.into(),
                    value: value.to_vec()
                }
            )
            .await,
        Response::Applied
    );
}
async fn clocks(service: &CenteralService) -> (Option<u64>, Option<u64>) {
    let state = service.state.lock().await;
    let resource = CenteralService::owned_resource_locked(
        &state,
        WIRE_APP,
        RESOURCE,
        &[ResourceKind::KeyValue],
    )
    .ok()
    .unwrap();
    let storage = storage_id(&resource.key);
    (
        state.kv_revision_sequences.get(&storage).copied(),
        state.resource_mutation_sequences.get(&storage).copied(),
    )
}
fn revoked(mut p: LocalIntegrationPolicy) -> LocalIntegrationPolicy {
    p.revision += 1;
    p.status = LocalPolicyStatus::Revoked;
    p.scopes.clear();
    p.resources.clear();
    p.connection_rules.clear();
    p
}

#[tokio::test]
async fn exact_service_grant_resource_roster_and_actual_one_shot_append() {
    let directory = tempfile::tempdir().unwrap();
    let service = CenteralService::open(directory.path().to_path_buf()).unwrap();
    let checked = AssertUnwindSafe(async {
        let p = fixture(&service).await;
        assert!(Reading::start(&service, &*service.state.lock().await).is_err());
        let scoped_service = scoped(&service, &p).await;
        assert!(ResumeBinding::capture(&scoped_service, &*service.state.lock().await).is_err());
        for spoof in [
            LocalPackagePrincipal {
                package_name: WIRE_APP.into(),
                ..p.principal()
            },
            LocalPackagePrincipal {
                uid: p.uid + 1,
                ..p.principal()
            },
            LocalPackagePrincipal {
                signer_sha256: vec!["f".repeat(64)],
                ..p.principal()
            },
        ] {
            let mut forged = scoped_service.clone();
            forged.local_package_principal = Some(spoof);
            assert!(Reading::start(&forged, &*service.state.lock().await).is_err());
        }
        let local = "b".repeat(64);
        let peer = "c".repeat(64);
        put_desktop(&service, &local, b"synthetic-old").await;
        let before_resources = service.state.lock().await.resources.clone();
        let before = actual_writer(&service, &local).await.version;
        let first = prepare(&scoped_service, b"abc").await;
        let second = prepare(&scoped_service, b"other").await;
        assert_eq!(first.commit(&scoped_service).await, CommitOutcome::Applied);
        let observed = actual_writer(&service, &local).await;
        assert_eq!(observed.value.as_deref(), Some(b"abc".as_slice()));
        assert!(observed.version != before);
        let after = clocks(&service).await;
        assert!(matches!(
            second.commit(&scoped_service).await,
            CommitOutcome::Rejected(_)
        ));
        assert_eq!(clocks(&service).await, after);
        assert!(actual_writer(&service, &local).await.version == observed.version);
        let duplicate = prepare(&scoped_service, b"abc").await;
        assert_eq!(
            duplicate.commit(&scoped_service).await,
            CommitOutcome::Unchanged
        );
        assert_eq!(clocks(&service).await, after);
        assert_eq!(actual_writer(&service, &peer).await.value, None);
        assert_eq!(service.state.lock().await.resources, before_resources);
        // Trusted historic desktop namespace still reads actual typed append.
        assert_eq!(
            service
                .handle(
                    WIRE_APP,
                    Request::KvGet {
                        resource_id: RESOURCE.into(),
                        key: local.clone()
                    }
                )
                .await,
            Response::Value(Some(b"abc".to_vec()))
        );

        let pending = prepare(&scoped_service, b"review-old").await;
        {
            let mut state = service.state.lock().await;
            state.devices.push(device(&"f".repeat(64), false, false));
        }
        assert!(matches!(
            pending.commit(&scoped_service).await,
            CommitOutcome::Rejected(_)
        ));
        service.state.lock().await.devices.pop();
        assert_eq!(clocks(&service).await, after);
        assert_eq!(
            actual_writer(&service, &local).await.value,
            Some(b"abc".to_vec())
        );

        let pending = prepare(&scoped_service, b"resource-old").await;
        let old = {
            let mut state = service.state.lock().await;
            let resource = state
                .resources
                .iter_mut()
                .find(|r| r.key.app_id == WIRE_APP)
                .unwrap();
            let replacement = if resource.public_key == "e".repeat(64) {
                "f".repeat(64)
            } else {
                "e".repeat(64)
            };
            std::mem::replace(&mut resource.public_key, replacement)
        };
        assert!(matches!(
            pending.commit(&scoped_service).await,
            CommitOutcome::Rejected(_)
        ));
        service
            .state
            .lock()
            .await
            .resources
            .iter_mut()
            .find(|r| r.key.app_id == WIRE_APP)
            .unwrap()
            .public_key = old;
        assert_eq!(clocks(&service).await, after);

        let pending = prepare(&scoped_service, b"revoked-old").await;
        service
            .local_integrations
            .apply(&service, revoked(p))
            .await
            .unwrap();
        assert!(matches!(
            pending.commit(&scoped_service).await,
            CommitOutcome::Rejected(_)
        ));
        assert_eq!(clocks(&service).await, after);
        assert_eq!(
            actual_writer(&service, &local).await.value,
            Some(b"abc".to_vec())
        );
    })
    .catch_unwind()
    .await;
    close(service).await;
    if let Err(error) = checked {
        std::panic::resume_unwind(error);
    }
}

#[tokio::test]
async fn same_value_new_revision_and_foreign_writer_or_tombstone_never_overwrite() {
    let directory = tempfile::tempdir().unwrap();
    let service = CenteralService::open(directory.path().to_path_buf()).unwrap();
    let checked = AssertUnwindSafe(async {
        let p = fixture(&service).await;
        let scoped_service = scoped(&service, &p).await;
        let local = "b".repeat(64);
        put_desktop(&service, &local, b"same").await;
        let prior = actual_writer(&service, &local).await.version;
        let pending = prepare(&scoped_service, b"stale").await;
        put_desktop(&service, &local, b"same").await;
        let newer = actual_writer(&service, &local).await.version;
        assert!(newer != prior);
        let before = clocks(&service).await;
        assert!(matches!(
            pending.commit(&scoped_service).await,
            CommitOutcome::Rejected(_)
        ));
        assert!(actual_writer(&service, &local).await.version == newer);
        assert_eq!(clocks(&service).await, before);
        let pending = prepare(&scoped_service, b"cannot replace foreign").await;
        let resource = {
            let state = service.state.lock().await;
            CenteralService::owned_resource_locked(
                &state,
                WIRE_APP,
                RESOURCE,
                &[ResourceKind::KeyValue],
            )
            .ok()
            .unwrap()
        };
        // Actual synthetic foreign-writer winning block (not credentials).
        let foreign = centeral_core::kv::KvOp::put(
            local.clone(),
            b"foreign".to_vec(),
            Revision {
                counter: 10_000,
                writer: decode_public_key(&"c".repeat(64)).unwrap(),
            },
        )
        .unwrap()
        .encode()
        .unwrap();
        service
            .append_local_core_mutation(&resource, foreign)
            .await
            .unwrap();
        let before = clocks(&service).await;
        assert!(matches!(
            pending.commit(&scoped_service).await,
            CommitOutcome::Rejected(_)
        ));
        assert_eq!(clocks(&service).await, before);
        assert_eq!(
            service
                .handle(
                    WIRE_APP,
                    Request::KvGet {
                        resource_id: RESOURCE.into(),
                        key: local.clone()
                    }
                )
                .await,
            Response::Value(Some(b"foreign".to_vec()))
        );
        let mut reader = Reading::start(&scoped_service, &*service.state.lock().await)
            .ok()
            .unwrap();
        assert!(reader.read_next(&scoped_service).await.is_err());
        let tombstone = centeral_core::kv::KvOp::delete(
            local.clone(),
            Revision {
                counter: 20_000,
                writer: decode_public_key(&local).unwrap(),
            },
        )
        .unwrap()
        .encode()
        .unwrap();
        service
            .append_local_core_mutation(&resource, tombstone)
            .await
            .unwrap();
        let mut reader = Reading::start(&scoped_service, &*service.state.lock().await)
            .ok()
            .unwrap();
        assert!(reader.read_next(&scoped_service).await.is_err());
        assert_eq!(
            service
                .handle(
                    WIRE_APP,
                    Request::KvGet {
                        resource_id: RESOURCE.into(),
                        key: local
                    }
                )
                .await,
            Response::Value(None)
        );
    })
    .catch_unwind()
    .await;
    close(service).await;
    if let Err(error) = checked {
        std::panic::resume_unwind(error);
    }
}

#[tokio::test]
async fn queue_full_after_real_compare_has_no_append_or_provisional_clock_effect() {
    let directory = tempfile::tempdir().unwrap();
    let service = CenteralService::open(directory.path().to_path_buf()).unwrap();
    let checked = AssertUnwindSafe(async {
        let p = fixture(&service).await;
        let scoped_service = scoped(&service, &p).await;
        let local = "b".repeat(64);
        put_desktop(&service, &local, b"old").await;
        let before = actual_writer(&service, &local).await.version;
        let pending = prepare(&scoped_service, b"no admission").await;
        let clock = clocks(&service).await;
        let hook: ReserveHook = Box::new(|service| {
            let mut held = Vec::new();
            // All exact channel slots withheld after real read. Dropping
            // these private reservations never queues any dummy command.
            while let Ok(slot) = service
                .backends
                .try_prepare_completion_append(PathBuf::from("synthetic-uncommitted"), vec![1])
            {
                held.push(slot);
                assert!(held.len() <= 64);
            }
            assert_eq!(held.len(), 64);
            held
        });
        assert_eq!(
            pending.commit_owned(&scoped_service, Some(hook)).await,
            CommitOutcome::Rejected("storage append capacity unavailable".into())
        );
        assert_eq!(clocks(&service).await, clock);
        assert!(actual_writer(&service, &local).await.version == before);
        assert_eq!(
            actual_writer(&service, &local).await.value,
            Some(b"old".to_vec())
        );
        // Separately consume the exact full byte budget, while leaving queue
        // command slots free. Reservation still fails before any persistence.
        let pending = prepare(&scoped_service, b"no byte admission").await;
        let hook: ReserveHook = Box::new(|service| {
            vec![
                service
                    .backends
                    .try_prepare_completion_append(
                        PathBuf::from("synthetic-uncommitted"),
                        vec![0; 32 * 1024 * 1024],
                    )
                    .unwrap(),
            ]
        });
        assert_eq!(
            pending.commit_owned(&scoped_service, Some(hook)).await,
            CommitOutcome::Rejected("storage append capacity unavailable".into())
        );
        assert_eq!(clocks(&service).await, clock);
        assert!(actual_writer(&service, &local).await.version == before);
        // A fresh authenticated exchange can proceed after definite backpressure.
        let fresh = prepare(&scoped_service, b"after capacity").await;
        assert_eq!(fresh.commit(&scoped_service).await, CommitOutcome::Applied);
        assert_eq!(
            actual_writer(&service, &local).await.value,
            Some(b"after capacity".to_vec())
        );
    })
    .catch_unwind()
    .await;
    close(service).await;
    if let Err(error) = checked {
        std::panic::resume_unwind(error);
    }
}

#[tokio::test]
async fn admitted_queue_append_survives_abandoned_wait_and_original_policy_retirement() {
    let directory = tempfile::tempdir().unwrap();
    let service = CenteralService::open(directory.path().to_path_buf()).unwrap();
    let checked = AssertUnwindSafe(async {
        let p = fixture(&service).await;
        let scoped_service = scoped(&service, &p).await;
        let local = "b".repeat(64);
        put_desktop(&service, &local, b"before").await;
        let before = clocks(&service).await;
        let pending = prepare(&scoped_service, b"admitted").await;
        let stale = prepare(&scoped_service, b"must not replay").await;
        let (gate_send, gate_receive) = tokio::sync::oneshot::channel();
        let hook: ReserveHook = Box::new(|service| {
            let gate = service.backends.pause_before_completion_append_for_test();
            let _ = gate_send.send(gate);
            vec![]
        });
        let scoped_clone = scoped_service.clone();
        let request =
            tokio::spawn(async move { pending.commit_owned(&scoped_clone, Some(hook)).await });
        let (observed, resume) =
            tokio::time::timeout(std::time::Duration::from_secs(5), gate_receive)
                .await
                .unwrap()
                .unwrap();
        // If an assertion fails, dropping resume releases the actor pause.
        tokio::time::timeout(std::time::Duration::from_secs(5), observed)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while service.backends.queued_for_conditional_kv_test() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // The actual prepared append is queued behind this actor pause and
        // owns State/lifecycle. Dropping only the caller wait is not a
        // storage cancellation or permission to start a successor write.
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        let retirement_service = service.clone();
        let (retiring, retirement_started) = tokio::sync::oneshot::channel();
        let retire = tokio::spawn(async move {
            let _ = retiring.send(());
            retirement_service
                .local_integrations
                .apply(&retirement_service, revoked(p))
                .await
        });
        // Original policy retirement cannot acknowledge while accepted
        // State/lifecycle and owner task remain. Release the actual actor and
        // join the real original task through policy retirement.
        retirement_started.await.unwrap();
        assert!(service.state.try_lock().is_err());
        assert!(!retire.is_finished());
        resume.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), retire)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            actual_writer(&service, &local).await.value,
            Some(b"admitted".to_vec())
        );
        let after = clocks(&service).await;
        assert_eq!(after.0, before.0.map(|n| n + 1));
        assert_eq!(after.1, before.1.map(|n| n + 1));
        assert!(matches!(
            stale.commit(&scoped_service).await,
            CommitOutcome::Rejected(_)
        ));
        assert_eq!(clocks(&service).await, after);
    })
    .catch_unwind()
    .await;
    close(service).await;
    if let Err(error) = checked {
        std::panic::resume_unwind(error);
    }
}

// The user-owned 141af9d change deliberately permits a previously unknown
// transport with a valid account signature to become an account device.
// That does not constitute app-specific passwords review. Use the actual
// AccountHello handler, not a test-only vector insertion, and preserve the
// existing account-wide replication distinction.
#[tokio::test]
async fn signed_auto_enrollment_does_not_extend_existing_passwords_review() {
    let directory = tempfile::tempdir().unwrap();
    let seed = [51; 32];
    let account = SigningKey::from_bytes(&seed);
    let account_id = hex::encode(account.verifying_key().to_bytes());
    let service = CenteralService::open_with_state_key(
        directory.path().to_path_buf(),
        Some(derive_state_key(&seed)),
    )
    .unwrap()
    .with_pairing_seed(Some(seed));
    let checked = AssertUnwindSafe(async {
        let policy = fixture_for_account(&service, &account_id).await;
        let scoped_service = scoped(&service, &policy).await;
        let local = "b".repeat(64);
        put_desktop(&service, &local, b"before enrollment").await;
        let clocks_before = clocks(&service).await;
        let prepared = prepare(&scoped_service, b"must not append under old review").await;
        let mut old_reader = Reading::start(&scoped_service, &*service.state.lock().await)
            .ok()
            .unwrap();

        let device = peeroxide::KeyPair::from_seed([52; 32]);
        let device_id = hex::encode(device.public_key);
        let name = "Synthetic new transport";
        let platform = "test";
        let valid = account.sign(&account_hello_bytes(
            &account_id,
            &device_id,
            name,
            platform,
        ));
        let invalid = SigningKey::from_bytes(&[53; 32]).sign(&account_hello_bytes(
            &account_id,
            &device_id,
            name,
            platform,
        ));
        let hello = |signature: String| PeerFrame::AccountHello {
            stream_control_v1: false,
            tcp_stream_v2: false,
            tcp_payload_v1: false,
            tcp_window_v1: false,
            vpn_packet_v1: false,
            file_payload_v1: false,
            mysync_payload_v1: false,
            account_only_v1: true,
            owned_operations_v1: false,
            enrollment_control_v1: false,
            owned_record_v1: false,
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
            account_public_key: account_id.clone(),
            device_id: device_id.clone(),
            device_name: name.into(),
            platform: platform.into(),
            signature,
        };
        service
            .handle_peer_frame(device.public_key, hello(hex::encode(invalid.to_bytes())))
            .await;
        assert!(
            !service
                .state
                .lock()
                .await
                .devices
                .iter()
                .any(|d| d.id == device_id)
        );
        assert!(
            old_reader
                .header(&scoped_service, &*service.state.lock().await)
                .is_ok()
        );
        service
            .handle_peer_frame(device.public_key, hello(hex::encode(valid.to_bytes())))
            .await;
        {
            let state = service.state.lock().await;
            let enrolled = state.devices.iter().find(|d| d.id == device_id).unwrap();
            assert!(!enrolled.current && !enrolled.revoked);
            assert_eq!(enrolled.name, name);
        }
        assert_eq!(service.peer_account_id(device.public_key), account_id);
        assert!(old_reader.read_next(&scoped_service).await.is_err());
        assert!(Reading::start(&scoped_service, &*service.state.lock().await).is_err());
        assert!(matches!(
            prepared.commit(&scoped_service).await,
            CommitOutcome::Rejected(_)
        ));
        assert_eq!(clocks(&service).await, clocks_before);
        assert_eq!(
            actual_writer(&service, &local).await.value,
            Some(b"before enrollment".to_vec())
        );

        // Only a synthetic explicit reviewed revision including the complete
        // actual current roster can permit the typed local path again.
        let mut reviewed = policy.clone();
        reviewed.revision += 1;
        reviewed.connection_rules.push(LocalConnectionRule {
            target: Target::Device {
                device_id: device_id.clone(),
            },
            protocols: vec![REVIEW_PROTOCOL.into()],
            tunnel_ids: vec![],
            allow_incoming: false,
            allow_outgoing: true,
        });
        let reviewed_service = scoped(&service, &reviewed).await;
        assert_eq!(
            prepare(&reviewed_service, b"after explicit review")
                .await
                .commit(&reviewed_service)
                .await,
            CommitOutcome::Applied
        );
        assert_eq!(
            actual_writer(&service, &local).await.value,
            Some(b"after explicit review".to_vec())
        );
        let reviewed_clocks = clocks(&service).await;
        let retired_work = prepare(&reviewed_service, b"must not append after revoke").await;

        // Actual trusted management revoke; same valid signed exact transport
        // cannot revive the revoked identity under the user-owned new branch.
        assert_eq!(
            service
                .handle(
                    "mgmt",
                    Request::RevokeDevice {
                        device_id: device_id.clone()
                    }
                )
                .await,
            Response::Applied
        );
        service
            .handle_peer_frame(device.public_key, hello(hex::encode(valid.to_bytes())))
            .await;
        assert!(
            service
                .state
                .lock()
                .await
                .devices
                .iter()
                .find(|d| d.id == device_id)
                .unwrap()
                .revoked
        );
        assert!(Reading::start(&reviewed_service, &*service.state.lock().await).is_err());
        assert!(matches!(
            retired_work.commit(&reviewed_service).await,
            CommitOutcome::Rejected(_)
        ));
        assert_eq!(clocks(&service).await, reviewed_clocks);
        assert_eq!(
            actual_writer(&service, &local).await.value,
            Some(b"after explicit review".to_vec())
        );
    })
    .catch_unwind()
    .await;
    close(service).await;
    if let Err(error) = checked {
        std::panic::resume_unwind(error);
    }
}

#[cfg(all(feature = "mesh-core", any(target_os = "linux", target_os = "android")))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "owned actual encrypted paired historical replay fixture, no external endpoint"]
async fn historical_account_only_replay_is_independent_of_local_passwords_review() {
    use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
    use std::time::Duration;
    let mut pair = OwnedMeshPair::new().expect("owned fixture");
    async fn exercise(pair: &mut OwnedMeshPair) -> Result<(), String> {
        const VALUE: &[u8] = b"synthetic opaque bytes only\0\xff";
        let (writer, resource_key, old_review) = pair
            .setup_before_pairing(|sender| async move {
                let (account, writer) = {
                    let state = sender.state.lock().await;
                    if state.devices.iter().any(|d| !d.current && !d.revoked) {
                        return Err(
                            "historical fixture unexpectedly has an active recipient".into()
                        );
                    }
                    (
                        state.local_public_key.clone(),
                        state.current_device_id.clone(),
                    )
                };
                if !matches!(
                    sender
                        .handle(
                            WIRE_APP,
                            Request::RegisterApp(AppRegistration {
                                display_name: "MyPass historical fixture".into(),
                                protocols: vec![],
                            })
                        )
                        .await,
                    Response::App(_)
                ) {
                    return Err("historical fixture registration failed".into());
                }
                let Response::Resource(resource) = sender
                    .handle(
                        WIRE_APP,
                        Request::RegisterResource(ResourceRegistration {
                            id: RESOURCE.into(),
                            display_name: "Opaque historical fixture".into(),
                            kind: ResourceKind::KeyValue,
                            metadata: BTreeMap::from([(
                                ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(),
                                ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into(),
                            )]),
                        }),
                    )
                    .await
                else {
                    return Err("historical fixture resource failed".into());
                };
                if sender
                    .handle(
                        WIRE_APP,
                        Request::KvPut {
                            resource_id: RESOURCE.into(),
                            key: writer.clone(),
                            value: VALUE.to_vec(),
                        },
                    )
                    .await
                    != Response::Applied
                {
                    return Err("historical fixture append failed".into());
                }
                let mut reviewed = policy(&resource.public_key, 1);
                reviewed.account_id = account;
                reviewed.connection_rules.clear();
                let old_review = scoped(&sender, &reviewed).await;
                if Reading::start(&old_review, &*sender.state.lock().await).is_err() {
                    return Err("original exact empty-roster review failed".into());
                }
                Ok((writer, resource.public_key, old_review))
            })
            .await?;
        // Actual pairing starts only after the first owned provider's
        // historical value and zero-remote local review above. No manual
        // mutation delivery, later source write or synthetic route injection.
        if Reading::start(&old_review, &*old_review.state.lock().await).is_ok() {
            return Err("old passwords review silently broadened to paired device".into());
        }
        let recipient = pair.service(1)?;
        let sender = pair.service(0)?;
        // Verify same exact historical resource and stored bytes arrived via
        // ordinary account replay to capable linked peer without any Android
        // passwords policy at the recipient. This is intentional account
        // replication, not evidence of decrypted application credentials.
        loop {
            let value = recipient
                .handle(
                    WIRE_APP,
                    Request::KvGet {
                        resource_id: RESOURCE.into(),
                        key: writer.clone(),
                    },
                )
                .await;
            if value == Response::Value(Some(VALUE.to_vec())) {
                let same_resource = {
                    let state = recipient.state.lock().await;
                    state.resources.iter().any(|resource| {
                        resource.key.app_id == WIRE_APP
                            && resource.key.resource_id == RESOURCE
                            && resource.public_key == resource_key
                            && account_only_resource(resource)
                    })
                };
                if !same_resource {
                    return Err("historical replay resource incarnation differs".into());
                }
                let authoritative = sender
                    .handle(
                        WIRE_APP,
                        Request::KvGet {
                            resource_id: RESOURCE.into(),
                            key: writer.clone(),
                        },
                    )
                    .await;
                if authoritative != value {
                    return Err("historical replay value differs".into());
                }
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // After historical replay, ordinary same-account live opaque
        // writer slots must travel in both directions without local review
        // on the receiving provider. This is provider transport evidence,
        // not a decrypted vault or installed MyPass client test.
        let recipient_writer=recipient.state.lock().await.current_device_id.clone();
        assert_ne!(recipient_writer,writer);
        if !matches!(recipient.handle(WIRE_APP,Request::RegisterApp(AppRegistration{
            display_name:"MyPass historical fixture".into(),protocols:vec![]
        })).await,Response::App(_)){return Err("live recipient ordinary app registration failed".into());}
        let probe=|key:&str,value:&[u8]| Request::KvPut{resource_id:RESOURCE.into(),key:key.into(),value:value.to_vec()};
        if recipient.handle(WIRE_APP,probe(&recipient_writer,b"owned Android-like writer")) .await!=Response::Applied{
            return Err("live recipient writer append failed".into());
        }
        loop {
            if sender.handle(WIRE_APP,Request::KvGet{resource_id:RESOURCE.into(),key:recipient_writer.clone()}).await
                ==Response::Value(Some(b"owned Android-like writer".to_vec())){break;}
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if sender.handle(WIRE_APP,probe(&writer,b"owned desktop-like writer")).await!=Response::Applied{
            return Err("live original writer append failed".into());
        }
        loop{
            if recipient.handle(WIRE_APP,Request::KvGet{resource_id:RESOURCE.into(),key:writer.clone()}).await
                ==Response::Value(Some(b"owned desktop-like writer".to_vec())){break;}
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }
    let result = {
        let guarded = AssertUnwindSafe(exercise(&mut pair)).catch_unwind();
        tokio::time::timeout(Duration::from_secs(90), guarded).await
    };
    let cleanup = tokio::time::timeout(Duration::from_secs(60), pair.cleanup()).await;
    assert!(
        matches!(cleanup, Ok(Ok(()))) && pair.owned_remaining().is_empty(),
        "owned fixture cleanup incomplete"
    );
    assert!(
        matches!(result, Ok(Ok(Ok(())))),
        "historical account-only replay proof failed"
    );
}

#[tokio::test]
async fn review_metadata_and_native_apply_refuse_changed_resource_or_roster() {
    let directory = tempfile::tempdir().unwrap();
    let service = CenteralService::open(directory.path().to_path_buf()).unwrap();
    let checked = AssertUnwindSafe(async {
        let policy = fixture(&service).await;
        let metadata = {
            let state = service.state.lock().await;
            review_metadata_locked(&service, &state).unwrap()
        };
        assert_eq!(metadata["account"], policy.account_id);
        assert_eq!(
            metadata["resource_key"],
            policy.resources[0].expected_public_key
        );
        assert_eq!(metadata["devices"].as_array().unwrap().len(), 1);
        assert_eq!(
            metadata
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<BTreeSet<_>>(),
            BTreeSet::from_iter(
                [
                    "account",
                    "local_device",
                    "resource_key",
                    "registration_revision",
                    "provider_instance",
                    "devices"
                ]
                .map(str::to_owned)
            )
        );
        let mut stale = policy.clone();
        stale.resources[0].expected_public_key = "f".repeat(64);
        assert!(
            service
                .local_integrations
                .apply(&service, stale)
                .await
                .is_err()
        );
        assert!(
            service
                .local_integrations
                .apply(&service, policy.clone())
                .await
                .is_ok()
        );
        let mut next = policy.clone();
        next.revision += 1;
        {
            let mut state = service.state.lock().await;
            state.devices.push(device(&"f".repeat(64), false, false));
            service.persist(&state).unwrap();
        }
        assert!(
            service
                .local_integrations
                .apply(&service, next)
                .await
                .is_err()
        );
        let next = {
            let state = service.state.lock().await;
            review_metadata_locked(&service, &state).unwrap()
        };
        assert_ne!(metadata, next);
        assert_eq!(next["devices"].as_array().unwrap().len(), 2);
        let scoped_service = scoped(&service, &{
            let mut review = policy.clone();
            review.revision += 2;
            review.connection_rules.push(LocalConnectionRule {
                target: Target::Device {
                    device_id: "f".repeat(64),
                },
                protocols: vec![REVIEW_PROTOCOL.into()],
                tunnel_ids: vec![],
                allow_incoming: false,
                allow_outgoing: true,
            });
            review
        })
        .await;
        assert!(Reading::start(&scoped_service, &*service.state.lock().await).is_ok());
    })
    .catch_unwind()
    .await;
    close(service).await;
    if let Err(error) = checked {
        std::panic::resume_unwind(error);
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_typed_bridge_writes_once_after_legacy_duplex_and_refuses_partial_frame() {
    use super::super::passwords_bridge::{PasswordsTransport, open_exchange};
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;
    struct Socket(UnixStream);
    impl Read for Socket {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(out)
        }
    }
    impl Write for Socket {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.write(bytes)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.0.flush()
        }
    }
    impl PasswordsTransport for Socket {
        fn check_live(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    fn read_snapshot(client: &mut UnixStream) {
        let mut local = [0; 64];
        client.read_exact(&mut local).unwrap();
        assert_eq!(&local, &[b'b'; 64]);
        loop {
            let mut len = [0; 4];
            client.read_exact(&mut len).unwrap();
            let size = u32::from_be_bytes(len) as usize;
            if size == 0 {
                break;
            }
            let mut writer = [0; 64];
            client.read_exact(&mut writer).unwrap();
            let mut value = vec![0; size];
            client.read_exact(&mut value).unwrap();
            assert_eq!(&writer, &[b'b'; 64]);
            assert_eq!(value, b"seed");
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let service = CenteralService::open(directory.path().to_path_buf()).unwrap();
    let checked = AssertUnwindSafe(async {
        let policy = fixture(&service).await;
        let _scoped = scoped(&service, &policy).await;
        let local = "b".repeat(64);
        put_desktop(&service, &local, b"seed").await;
        let before = clocks(&service).await;
        let auth = || LocalPackageAuthorization {
            principal: policy.principal(),
            policy: Some(policy.clone()),
        };

        for partial in [true, false] {
            let exchange = open_exchange(service.clone(), policy.account_id.clone(), auth())
                .await
                .unwrap();
            let (mut client, server) = UnixStream::pair().unwrap();
            for stream in [&client, &server] {
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
            }
            let runtime = tokio::runtime::Handle::current();
            let worker = tokio::task::spawn_blocking(move || {
                runtime.block_on(exchange.serve(&mut Socket(server)))
            });
            let request = tokio::task::spawn_blocking(move || {
                read_snapshot(&mut client);
                if partial {
                    client.write_all(&5u32.to_be_bytes()).unwrap();
                    client.write_all(b"ab").unwrap();
                    // Partial frame, no mutation. Closing the real socket unblocks native.
                    return;
                }
                let mut two = 7u32.to_be_bytes().to_vec();
                two.extend_from_slice(b"changed");
                two.extend_from_slice(&6u32.to_be_bytes());
                two.extend_from_slice(b"second");
                client.write_all(&two).unwrap();
                // Original socket remains fully duplex while waiting for ACK.
                let mut ack = [0];
                client.read_exact(&mut ack).unwrap();
                assert_eq!(ack, [1]);
            });
            let client_result = request.await;
            let worker_result = worker.await;
            client_result.unwrap();
            let result = worker_result.unwrap();
            if partial {
                assert!(result.is_err());
                assert_eq!(clocks(&service).await, before);
                assert_eq!(
                    actual_writer(&service, &local).await.value,
                    Some(b"seed".to_vec())
                );
            } else {
                assert!(result.is_ok());
                assert_eq!(
                    clocks(&service).await,
                    (before.0.map(|n| n + 1), before.1.map(|n| n + 1))
                );
                assert_eq!(
                    actual_writer(&service, &local).await.value,
                    Some(b"changed".to_vec())
                );
            }
        }
    })
    .catch_unwind()
    .await;
    close(service).await;
    if let Err(error) = checked {
        std::panic::resume_unwind(error);
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn neutral_exchange_confirms_identity_before_read_and_never_adopts_replacement() {
    use super::super::passwords_bridge::{PasswordsTransport, open_exchange};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
        time::Duration,
    };
    struct Socket(UnixStream, Arc<AtomicBool>);
    impl Read for Socket {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(out)
        }
    }
    impl Write for Socket {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.write(bytes)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.0.flush()
        }
    }
    impl PasswordsTransport for Socket {
        fn check_live(&mut self) -> std::io::Result<()> {
            if self.1.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(std::io::Error::other("original owner retired"))
            }
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let service = CenteralService::open(directory.path().to_path_buf()).unwrap();
    let checked = AssertUnwindSafe(async {
        let policy = fixture(&service).await;
        let _scoped = scoped(&service, &policy).await;
        let local = "b".repeat(64);
        put_desktop(&service, &local, b"seed").await;
        let before = clocks(&service).await;
        let auth = || LocalPackageAuthorization {
            principal: policy.principal(),
            policy: Some(policy.clone()),
        };
        let resource = {
            let state = service.state.lock().await;
            CenteralService::owned_resource_locked(
                &state,
                WIRE_APP,
                RESOURCE,
                &[ResourceKind::KeyValue],
            )
            .unwrap()
        };
        for action in 0..7 {
            // Identity-only and invalid modes must finish even while real
            // materialization's original resource lifecycle gate is held.
            let held = if action < 5 {
                Some(
                    service
                        .resource_lifecycle_lock(&storage_id(&resource.key))
                        .lock_owned()
                        .await,
                )
            } else {
                None
            };
            let exchange = open_exchange(service.clone(), policy.account_id.clone(), auth())
                .await
                .unwrap();
            let (mut client, server) = UnixStream::pair().unwrap();
            for stream in [&client, &server] {
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
            }
            let live = Arc::new(AtomicBool::new(true));
            let owner = live.clone();
            let runtime = tokio::runtime::Handle::current();
            let worker = tokio::task::spawn_blocking(move || {
                runtime.block_on(exchange.serve_owned_resource(&mut Socket(server, owner)))
            });
            let request = tokio::task::spawn_blocking(move || {
                let mut header = [0; 132];
                client.read_exact(&mut header).unwrap();
                assert_eq!(&header[..4], b"ORE1");
                assert_eq!(&header[4..68], &[b'a'; 64]);
                assert_eq!(&header[68..], &[b'b'; 64]);
                match action {
                    0 => client.write_all(&[0]).unwrap(),
                    1 => client.write_all(&[9]).unwrap(),
                    2 => {
                        client.write_all(&[1]).unwrap();
                        client.write_all(&[b'f'; 64]).unwrap();
                    }
                    3 => {
                        client.write_all(&[1]).unwrap();
                        client.write_all(b"short").unwrap();
                        client.shutdown(std::net::Shutdown::Write).unwrap();
                    }
                    4 => {
                        live.store(false, Ordering::SeqCst);
                        client.write_all(&[1]).unwrap();
                    }
                    5 | 6 => {
                        client.write_all(&[1]).unwrap();
                        client.write_all(&[b'a'; 64]).unwrap();
                        let mut len = [0; 4];
                        client.read_exact(&mut len).unwrap();
                        assert_eq!(u32::from_be_bytes(len), 4);
                        let mut writer = [0; 64];
                        client.read_exact(&mut writer).unwrap();
                        assert_eq!(&writer, &[b'b'; 64]);
                        let mut seed = [0; 4];
                        client.read_exact(&mut seed).unwrap();
                        assert_eq!(&seed, b"seed");
                        client.read_exact(&mut len).unwrap();
                        assert_eq!(len, [0; 4]);
                        if action == 5 {
                            client
                                .write_all(&((MAX_VALUE_BYTES + 1) as u32).to_be_bytes())
                                .unwrap();
                        } else {
                            client
                                .write_all(&(MAX_VALUE_BYTES as u32).to_be_bytes())
                                .unwrap();
                            client.write_all(&vec![0xa5; MAX_VALUE_BYTES]).unwrap();
                            let mut ack = [0];
                            client.read_exact(&mut ack).unwrap();
                            assert_eq!(ack, [1]);
                            return;
                        }
                    }
                    _ => unreachable!(),
                }
                let mut trailing = [0];
                assert_eq!(
                    client.read(&mut trailing).unwrap(),
                    0,
                    "refusal/identity must not emit data or ACK"
                );
            });
            let client_result = request.await;
            drop(held);
            client_result.unwrap();
            let result = worker.await.unwrap();
            if action == 0 || action == 6 {
                assert!(result.is_ok());
            } else {
                assert!(result.is_err());
            }
            if action < 6 {
                assert_eq!(clocks(&service).await, before);
                assert_eq!(
                    actual_writer(&service, &local).await.value,
                    Some(b"seed".to_vec())
                );
            } else {
                assert_eq!(
                    actual_writer(&service, &local).await.value,
                    Some(vec![0xa5; MAX_VALUE_BYTES])
                );
                assert_eq!(
                    clocks(&service).await,
                    (before.0.map(|n| n + 1), before.1.map(|n| n + 1))
                );
            }
        }
    })
    .catch_unwind()
    .await;
    close(service).await;
    if let Err(error) = checked {
        std::panic::resume_unwind(error);
    }
}

#[cfg(unix)]
#[tokio::test(flavor="multi_thread",worker_threads=2)]
async fn local_resume_and_identity_do_not_require_peer_resource_but_mode_one_still_does(){
    use super::super::passwords_bridge::{open_local_dialogue,PasswordsTransport};
    use std::{io::{Read,Write},os::unix::net::UnixStream,time::Duration};
    use std::sync::atomic::{AtomicUsize,Ordering};
    struct Socket(UnixStream,Arc<AtomicUsize>,bool);
    impl Read for Socket{fn read(&mut self,b:&mut[u8])->std::io::Result<usize>{self.0.read(b)}}
    impl Write for Socket{fn write(&mut self,b:&[u8])->std::io::Result<usize>{self.0.write(b)}fn flush(&mut self)->std::io::Result<()>{self.0.flush()}}
    impl PasswordsTransport for Socket{
        fn check_live(&mut self)->std::io::Result<()>{Ok(())}
        fn write_local_resume_receipt(&mut self)->std::io::Result<bool>{
            self.1.fetch_add(1,Ordering::SeqCst);
            if !self.2{return Ok(false);}
            // Synthetic local callback marker only; production actual random
            // nonce is written by the original Kotlin secure screen owner.
            let mut receipt=[0x7a;33];receipt[0]=1;
            self.0.write_all(&receipt)?;self.0.flush()?;Ok(true)
        }
    }
    let directory=tempfile::tempdir().unwrap();
    let service=CenteralService::open(directory.path().to_path_buf()).unwrap();
    let checked=AssertUnwindSafe(async{
        service.set_local_public_key("a".repeat(64)).await.unwrap();
        {
            let mut state=service.state.lock().await;
            state.current_device_id="b".repeat(64);
            state.devices=vec![device(&"b".repeat(64),true,false)];
            service.persist(&state).unwrap();
        }
        let calls=Arc::new(AtomicUsize::new(0));
        for (mode,available,valid_account,valid_epoch) in [(0,false,true,true),(3,true,true,true),(3,false,true,true),(3,true,false,true),(3,true,true,false),(1,true,true,true),(2,true,true,true)]{
            let auth=LocalPackageAuthorization{principal:principal(),policy:None};
            let exchange=open_local_dialogue(service.clone(),"a".repeat(64),auth,"c".repeat(64)).await.unwrap();
            let (mut client,server)=UnixStream::pair().unwrap();
            for stream in [&client,&server]{stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();}
            let runtime=tokio::runtime::Handle::current();let observed=calls.clone();
            let worker=tokio::task::spawn_blocking(move||runtime.block_on(exchange.serve(&mut Socket(server,observed,available))));
            let request=tokio::task::spawn_blocking(move||{
                let mut header=[0;196];client.read_exact(&mut header).unwrap();
                assert_eq!(&header[..4],b"ORE2");assert_eq!(&header[4..68],&[b'a';64]);assert_eq!(&header[68..132],&[b'b';64]);assert_eq!(&header[132..],&[b'c';64]);
                let mut confirmation=vec![mode];
                if mode!=0{confirmation.extend_from_slice(&[if valid_account{b'a'}else{b'f'};64]);confirmation.extend_from_slice(&[if valid_epoch{b'c'}else{b'd'};64]);}
                client.write_all(&confirmation).unwrap();
                let mut reply=Vec::new();if let Err(error)=client.read_to_end(&mut reply){assert!(reply.is_empty()&&error.kind()==std::io::ErrorKind::ConnectionReset);}
                reply
            });
            let reply=request.await.unwrap();let result=worker.await.unwrap();
            if mode==0{assert!(result.is_ok()&&reply.is_empty());}
            else if mode==3&&valid_account&&valid_epoch{
                assert!(result.is_ok());
                if available{assert_eq!(reply.len(),33);assert_eq!(reply[0],1);assert_eq!(&reply[1..],&[0x7a;32]);}
                else{assert_eq!(reply,[0]);}
            }else{assert!(result.is_err()&&reply.is_empty());}
        }
        assert_eq!(calls.load(Ordering::SeqCst),2);
        let state=service.state.lock().await;
        assert!(state.resources.is_empty()&&state.kv_revision_sequences.is_empty()&&state.resource_mutation_sequences.is_empty());
    }).catch_unwind().await;
    close(service).await;
    if let Err(error)=checked{std::panic::resume_unwind(error);}
}


#[cfg(unix)]
#[tokio::test]
#[ignore = "synthetic opaque provider legacy snapshot amplification; no real vault"]
async fn legacy_password_snapshot_append_storage_growth_opaque_500_login_scale(){
    use std::os::unix::fs::MetadataExt;
    fn measure(path:&std::path::Path)->(u64,u64,u64){
        let mut out=(0u64,0u64,0u64);
        for entry in std::fs::read_dir(path).unwrap(){let p=entry.unwrap().path();let m=std::fs::symlink_metadata(&p).unwrap();
            if m.is_dir(){let q=measure(&p);out.0+=q.0;out.1+=q.1;out.2+=q.2;}
            else{assert!(m.is_file()&&!m.file_type().is_symlink());out.0+=m.len();out.1+=m.blocks()*512;out.2+=1;}}
        out
    }
    let directory=tempfile::tempdir().unwrap();let service=CenteralService::open(directory.path().to_path_buf()).unwrap();
    let checked=AssertUnwindSafe(async{
        let p=fixture(&service).await;let scoped_service=scoped(&service,&p).await;
        let resource={let state=service.state.lock().await;CenteralService::owned_resource_locked(&state,WIRE_APP,RESOURCE,&[ResourceKind::KeyValue]).unwrap()};
        let path=service.resource_path(&resource.key);let baseline=measure(&path);let mut previous=baseline;
        // Exact synthetic opaque size representative of user-supplied aggregate
        // vault bytes, not a decrypted vault or real credential. Real native
        // owner-side 500-login authenticated fixture is separately qualified.
        const SIZE:usize=1_188_909;let mut value=vec![0u8;SIZE];let mut seed=0x654329ab9d1f2a37u64;
        for revision in 1..=8u64{
            for byte in &mut value{seed^=seed<<13;seed^=seed>>7;seed^=seed<<17;*byte=seed as u8;}
            let start=std::time::Instant::now();let prepared=prepare(&scoped_service,&value).await;assert_eq!(prepared.commit(&scoped_service).await,CommitOutcome::Applied);
            assert_eq!(actual_writer(&service,&"b".repeat(64)).await.value.as_deref(),Some(value.as_slice()));
            let current=measure(&path);assert!(current.0>previous.0);assert!(current.0-baseline.0>=revision*SIZE as u64);
            println!("LEGACY_OPAQUE_PROVIDER_GROWTH revision={revision} body_bytes={SIZE} file_bytes={} allocated_bytes={} file_count={} elapsed_ms={}",current.0,current.1,current.2,start.elapsed().as_millis());previous=current;
            let before=clocks(&service).await;let duplicate=prepare(&scoped_service,&value).await;assert_eq!(duplicate.commit(&scoped_service).await,CommitOutcome::Unchanged);assert_eq!(clocks(&service).await,before);let after=measure(&path);println!("LEGACY_OPAQUE_PROVIDER_DUPLICATE revision={revision} file_bytes={} allocated_bytes={} file_count={} unchanged_physical={}",after.0,after.1,after.2,after==current);
        }
        println!("LEGACY_OPAQUE_PROVIDER_BASE file_bytes={} allocated_bytes={} file_count={}",baseline.0,baseline.1,baseline.2);
    }).catch_unwind().await;
    close(service).await;if let Err(error)=checked{std::panic::resume_unwind(error);}
}
