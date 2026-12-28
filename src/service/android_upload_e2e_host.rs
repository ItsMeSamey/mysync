//! Owned test-only bridge to an actual MIT subprocess, using the existing
//! native read-approved upload registry as a seam qualification only. Not an
//! Android Binder/SAF/permission proof or upload-only product activation.
use super::*;
use crate::service::{
    android_upload_e2e_broker::{self as ipc, ChildOwner, Incoming, Outgoing},
    android_upload_reservations as reservations,
};
use std::{
    io::{Seek, SeekFrom},
    path::Path,
    time::Duration,
};
use tokio::sync::mpsc;
const BROKER_SHA: &str = "458c5a43f3d1d20f35840827c14f28f40a7740ec03a8e0dffcbfdf1b07f4fc69";
enum Input {
    Offer {
        service: CenteralService,
        session: String,
        attempt: String,
    },
    Payload {
        service: CenteralService,
        session: String,
        bytes: Vec<u8>,
    },
    Stop {
        service: CenteralService,
    },
}
pub(in crate::service) struct TestHost {
    host: Arc<Host>,
    tx: mpsc::Sender<Input>,
}
impl TestHost {
    pub(in crate::service) fn offer(
        &self,
        service: &CenteralService,
        state: &mut ServiceState,
        peer: [u8; 32],
        account: &str,
        row: &SessionRecord,
    ) -> bool {
        if row.owner_app != self.host.approved.app
            || row.protocol != upload::PROTOCOL
            || row.metadata.get("centeral.live_folder.export_id") != Some(&self.host.approved.id)
            || self.host.root_current(service, state).is_err()
        {
            return false;
        }
        let Ok(attempt) = reservations::e2e_test::persist_offer(service, state, peer, account, row)
        else {
            return false;
        };
        if self
            .tx
            .try_send(Input::Offer {
                service: service.clone(),
                session: row.id.clone(),
                attempt,
            })
            .is_err()
        {
            self.host.retire();
            return false;
        }
        true
    }
    pub(in crate::service) fn receive(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        row: &SessionRecord,
        peer: [u8; 32],
        bytes: &[u8],
        datagram: bool,
    ) {
        if datagram
            || row.owner_app != self.host.approved.app
            || row.protocol != upload::PROTOCOL
            || bytes.len() > 96 * 1024
            || self.host.root_current(service, state).is_err()
            || service
                .peer_event_generation
                .is_none_or(|(actual, _)| actual != peer)
        {
            self.host.retire();
            return;
        }
        if self
            .tx
            .try_send(Input::Payload {
                service: service.clone(),
                session: row.id.clone(),
                bytes: bytes.to_vec(),
            })
            .is_err()
        {
            self.host.retire();
        }
    }
}
/// Test-owned real fsynced journal, not Android CUHJ1. Derive proof only after
/// actual write/sync and exact record readback; no raw content in this journal.
struct Journal {
    file: std::fs::File,
    revision: u64,
}
impl Journal {
    fn new(path: &Path) -> Result<Self> {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).read(true).write(true);
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        let file = options
            .open(path)
            .map_err(|_| "Owned native journal unavailable")?;
        file.sync_all()
            .map_err(|_| "Owned native journal initial sync failed")?;
        std::fs::File::open(path.parent().ok_or("Owned journal parent absent")?)
            .and_then(|f| f.sync_all())
            .map_err(|_| "Owned native journal parent sync failed")?;
        Ok(Self { file, revision: 0 })
    }
    fn record(
        &mut self,
        root: &GrantedRoot,
        stamp: &SessionStamp,
        attempt: &str,
        kind: &str,
        details: serde_json::Value,
    ) -> Result<JournalFence> {
        let revision = self
            .revision
            .checked_add(1)
            .ok_or("Owned journal revision exhausted")?;
        let bytes=serde_json::to_vec(&serde_json::json!({"revision":revision,"kind":kind,"binding":stamp.binding,"created_at":stamp.created_at,"peer":hex::encode(stamp.peer),"generation":stamp.generation,"attempt":attempt,"grant":root.grant,"android_generation":root.android_provider_generation,"account_generation":root.account_generation,"install_epoch":root.install_epoch,"details":details})).map_err(|_|"Owned journal encoding failed")?;
        if bytes.len() > 8192 {
            return Err("Owned native journal metadata exceeded bound".into());
        }
        let offset = self
            .file
            .seek(SeekFrom::End(0))
            .map_err(|_| "Owned journal seek failed")?;
        self.file
            .write_all(&(bytes.len() as u32).to_be_bytes())
            .and_then(|_| self.file.write_all(&bytes))
            .and_then(|_| self.file.sync_all())
            .map_err(|_| "Owned journal publication failed")?;
        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(|_| "Owned journal readback seek failed")?;
        let mut len = [0; 4];
        self.file
            .read_exact(&mut len)
            .map_err(|_| "Owned journal readback absent")?;
        if u32::from_be_bytes(len) as usize != bytes.len() {
            return Err("Owned journal record length changed".into());
        }
        let mut actual = vec![0; bytes.len()];
        self.file
            .read_exact(&mut actual)
            .map_err(|_| "Owned journal record incomplete")?;
        if actual != bytes {
            return Err("Owned journal record changed".into());
        }
        self.revision = revision;
        Ok(JournalFence {
            stamp: stamp.clone(),
            grant: root.grant.clone(),
            opening_nonce: attempt.into(),
            android_provider_generation: root.android_provider_generation.clone(),
            account_generation: root.account_generation,
            install_epoch: root.install_epoch.clone(),
            revision,
        })
    }
}
fn observed(root: &GrantedRoot, lease: Option<String>) -> BrokerObservation {
    BrokerObservation {
        package: root.package.clone(),
        signer: root.signer.clone(),
        uid: root.uid,
        install_epoch: root.install_epoch.clone(),
        account_generation: root.account_generation,
        service_instance: root.service_instance.clone(),
        android_provider_generation: root.android_provider_generation.clone(),
        grant: root.grant.clone(),
        root_identity: root.root_identity.clone(),
        lease,
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Retirement {
    grant: String,
    attempt: String,
    lease: String,
    binding: serde_json::Value,
    admission_stopped: bool,
    worker_joined: bool,
    staging_retired: bool,
    recovery_required: bool,
    recovery_durable: bool,
}
struct SessionOwner {
    stamp: SessionStamp,
    attempt: String,
    lease: String,
    sequence: u64,
}
async fn worker(
    host: Arc<Host>,
    mut process: ChildOwner,
    mut journal: Journal,
    mut rx: mpsc::Receiver<Input>,
) -> Result<()> {
    let mut original: Option<SessionOwner> = None;
    while let Some(input) = rx.recv().await {
        match input {
            Input::Offer {
                service,
                session,
                attempt,
            } => {
                if original.is_some() {
                    return Err("Owned duplicate broker open denied".into());
                }
                let pending = host
                    .reserve_open_inner(&service, &session, Some(attempt.clone()))
                    .await?;
                let stamp = pending.stamp.clone();
                let j = journal.record(
                    &host.grant,
                    &stamp,
                    &attempt,
                    "pending_open",
                    serde_json::json!({}),
                )?;
                let admitted = host
                    .admit_open(
                        &service,
                        pending,
                        DurableOpenProof { journal: j },
                        &observed(&host.grant, None),
                    )
                    .await?;
                let binding = serde_json::to_string(&stamp.binding)
                    .map_err(|_| "Owned broker binding unavailable")?;
                process.submit(
                    Outgoing::Open {
                        grant: &host.grant.grant,
                        attempt: &attempt,
                        binding: &binding,
                    },
                    &[],
                )?;
                let Incoming::Opened { lease } = process.settle().await? else {
                    return Err("Owned broker open result changed".into());
                };
                if !digest_hex(&lease)
                    || lease == attempt
                    || lease == host.grant.grant
                    || lease == host.grant.root_identity
                {
                    return Err("Owned broker lease identity invalid".into());
                }
                // Actual returned lease retained in this original owner before any native
                // state publication. Exact native V4 marker and real test journal follow.
                original = Some(SessionOwner {
                    stamp: stamp.clone(),
                    attempt: attempt.clone(),
                    lease: lease.clone(),
                    sequence: 0,
                });
                {
                    let mut state = service.state.lock().await;
                    reservations::e2e_test::persist_lease(
                        &service, &mut state, &session, &attempt, &lease,
                    )?;
                }
                let j = journal.record(
                    &host.grant,
                    &stamp,
                    &attempt,
                    "lease_observed",
                    serde_json::json!({"lease":lease}),
                )?;
                host.joined_open(
                    &service,
                    admitted,
                    BrokerLeaseProof {
                        stamp,
                        nonce: attempt,
                        lease: lease.clone(),
                        original_grant: host.grant.grant.clone(),
                        install_epoch: host.grant.install_epoch.clone(),
                        observed_after_join: observed(&host.grant, Some(lease.clone())),
                        durable_lease: Some(DurableLeaseProof { journal: j, lease }),
                    },
                )
                .await?;
            }
            Input::Payload {
                service,
                session,
                bytes,
            } => {
                let Some(work) = host.offer_frame(&service, &session, &bytes).await? else {
                    continue;
                };
                let owner = original.as_mut().ok_or("Owned broker session absent")?;
                if owner.stamp != work.stamp || owner.lease != work.lease {
                    return Err("Owned broker original session changed".into());
                }
                let fingerprint = command_fingerprint(&work)?;
                let request_id = work.request.id;
                let sequence = owner
                    .sequence
                    .checked_add(1)
                    .ok_or("Original broker sequence exhausted")?;
                let j=journal.record(&host.grant,&owner.stamp,&owner.attempt,"work_pending",serde_json::json!({"lease":owner.lease,"sequence":sequence,"request_id":request_id,"command_fingerprint":fingerprint}))?;
                let admitted = host
                    .admit_work(
                        &service,
                        work,
                        &observed(&host.grant, Some(owner.lease.clone())),
                        DurableWorkProof {
                            journal: j,
                            lease: owner.lease.clone(),
                            request_id,
                            command_fingerprint: fingerprint.clone(),
                        },
                    )
                    .await?;
                let (id, metadata, raw) = admitted.binder_command()?;
                let command = String::from_utf8(metadata)
                    .map_err(|_| "Original command metadata not UTF8")?;
                let raw = raw.unwrap_or(&[]);
                if id != request_id || ipc::command_fingerprint(id, &command, raw) != fingerprint {
                    return Err("Owned command fingerprint diverged".into());
                }
                owner.sequence = sequence;
                process.submit(
                    Outgoing::Request {
                        lease: &owner.lease,
                        sequence,
                        request_id,
                        fingerprint: &fingerprint,
                        command: &command,
                    },
                    raw,
                )?;
                let Incoming::Reply {
                    lease,
                    sequence: actual_sequence,
                    request_id: actual_id,
                    fingerprint: actual_fingerprint,
                    reply,
                } = process.settle().await?
                else {
                    return Err("Owned broker command result changed".into());
                };
                if lease != owner.lease
                    || actual_sequence != sequence
                    || actual_id != request_id
                    || actual_fingerprint != fingerprint
                {
                    return Err("Owned broker reply lineage changed".into());
                }
                let response = upload::Response {
                    id: request_id,
                    reply: serde_json::from_str(&reply)
                        .map_err(|_| "Owned broker SDK reply invalid")?,
                };
                let pending = host.observe_joined_reply(JoinedReply {
                    work: admitted,
                    lease: lease.clone(),
                    response,
                    install_epoch: host.grant.install_epoch.clone(),
                    observed_after_join: observed(&host.grant, Some(lease)),
                })?;
                let hash = pending.response_fingerprint.clone();
                let j=journal.record(&host.grant,&owner.stamp,&owner.attempt,"work_reply",serde_json::json!({"lease":owner.lease,"sequence":sequence,"request_id":request_id,"normalized_response_sha":hash}))?;
                host.complete(
                    &service,
                    pending,
                    DurableReplyProof {
                        journal: j,
                        lease: owner.lease.clone(),
                        request_id,
                        response_fingerprint: hash,
                    },
                )
                .await?;
            }
            Input::Stop { service } => {
                host.retire();
                let owner = original
                    .take()
                    .ok_or("Actual original broker session absent")?;
                process.submit(
                    Outgoing::Close {
                        lease: &owner.lease,
                    },
                    &[],
                )?;
                let Incoming::Retirement { receipt } = process.settle().await? else {
                    return Err("Actual broker retirement absent".into());
                };
                let actual: Retirement = serde_json::from_str(&receipt)
                    .map_err(|_| "Owned broker retirement malformed")?;
                if actual.grant != host.grant.grant
                    || actual.attempt != owner.attempt
                    || actual.lease != owner.lease
                    || actual.binding
                        != serde_json::to_value(&owner.stamp.binding)
                            .map_err(|_| "Original broker binding unavailable")?
                    || !actual.admission_stopped
                    || !actual.worker_joined
                    || !actual.staging_retired
                    || actual.recovery_required
                {
                    return Err("Actual original broker closure remains uncertain".into());
                }
                service
                    .close_folder_adapter_session(&host.approved, &owner.stamp.binding.session)
                    .await?;
                let j=journal.record(&host.grant,&owner.stamp,&owner.attempt,"retirement_observed",serde_json::json!({"receipt_sha":hex::encode(Sha256::digest(receipt.as_bytes()))}))?;
                if !host
                    .settle_retired(BrokerRetirementProof {
                        stamp: owner.stamp,
                        grant: actual.grant,
                        lease: actual.lease,
                        install_epoch: host.grant.install_epoch.clone(),
                        admission_stopped: actual.admission_stopped,
                        worker_joined: actual.worker_joined,
                        staging_retired: actual.staging_retired,
                        recovery_required: actual.recovery_required,
                        recovery_durable: actual.recovery_durable,
                        journal: j,
                    })
                    .await?
                {
                    return Err("Actual broker cleanup debt remains".into());
                }
                process.submit(
                    Outgoing::Ack {
                        lease: &owner.lease,
                        receipt: &receipt,
                    },
                    &[],
                )?;
                if !matches!(process.settle().await?, Incoming::Acknowledged) {
                    return Err("Actual broker closure ACK absent".into());
                }
                return process.finish(true);
            }
        }
    }
    Err("Owned broker owner stopped without original retirement".into())
}

#[cfg(test)]
mod paired {
    use super::*;
    use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
    use centeral_sdk::live_folder_policy::*;
    use std::{future::Future, path::PathBuf};
    const PC_SHA: &str = "0aaa8e38698d1f02647f9191989a9c9aa34a37501d9ef0eba5604690ca1229e0";
    fn fail(e: impl std::fmt::Display) -> String {
        e.to_string()
    }
    fn require(ok: bool, msg: &str) -> Result<()> {
        if ok { Ok(()) } else { Err(msg.into()) }
    }
    struct Owners {
        actor: Option<tokio::task::JoinHandle<Result<()>>>,
        test_host: Option<Arc<TestHost>>,
        service: Option<CenteralService>,
    }
    impl Owners {
        fn new() -> Self {
            Self {
                actor: None,
                test_host: None,
                service: None,
            }
        }
        async fn join_clean(&mut self) -> Result<()> {
            let test_host = self.test_host.as_ref().ok_or("Owned host absent")?;
            let service = self
                .service
                .as_ref()
                .ok_or("Owned original service absent")?;
            test_host
                .tx
                .send(Input::Stop {
                    service: service.clone(),
                })
                .await
                .map_err(|_| "Owned host stop unavailable")?;
            let result = tokio::time::timeout(
                Duration::from_secs(25),
                self.actor.as_mut().ok_or("Owned actor absent")?,
            )
            .await
            .map_err(|_| "Owned host join timed out")?
            .map_err(|_| "Owned host actor failed")?;
            self.actor.take();
            result
        }
        async fn cleanup_failed(&mut self) {
            if let Some(mut actor) = self.actor.take() {
                if let (Some(host), Some(service)) = (&self.test_host, &self.service) {
                    let _ = host.tx.try_send(Input::Stop {
                        service: service.clone(),
                    });
                }
                if tokio::time::timeout(Duration::from_secs(10), &mut actor)
                    .await
                    .is_err()
                {
                    actor.abort();
                    let _ = actor.await;
                }
            }
        }
    }
    async fn exercise(pair: &mut OwnedMeshPair, owners: &mut Owners) -> Result<()> {
        pair.setup().await?;
        eprintln!("owned encrypted upload pair ready");
        let service = pair.service(0)?;
        let local = pair.pair().side(0)?;
        let remote = pair.pair().side(1)?;
        let app = "centeral.shared-folders";
        require(
            local.account_id == remote.account_id,
            "Owned encrypted pair not same-account",
        )?;
        let host_client = pair.pair().client(0, app).await?;
        let visitor = pair.pair().client(1, app).await?;
        host_client
            .register_app(
                "Owned encrypted MIT upload seam",
                vec![wire::PROTOCOL.into(), upload::PROTOCOL.into()],
            )
            .await
            .map_err(fail)?;
        let registration = {
            let state = service.state.lock().await;
            service
                .app_registration_binding(&state, app)
                .map_err(|_| "Owned registration unavailable")?
                .ok_or("Owned registration absent")?
        };
        loop {
            let current = {
                let state = service.state.lock().await;
                service
                    .app_registration_binding(&state, app)
                    .map_err(|_| "Owned registration unavailable")?
            };
            require(
                current.as_ref() == Some(&registration),
                "Original owned registration changed",
            )?;
            if let Some(seen) = visitor.app_registration_binding().await.map_err(fail)? {
                if seen.account_public_key == registration.account_public_key
                    && seen.app == registration.app
                    && seen.registration_revision == registration.registration_revision
                {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let binary = PathBuf::from(
            std::env::var_os("CENTERAL_OWNED_MIT_BROKER")
                .ok_or("Owned broker binary path absent")?,
        );
        let pc_binary = PathBuf::from(
            std::env::var_os("CENTERAL_OWNED_MIT_PC").ok_or("Owned PC binary path absent")?,
        );
        // Retain the actual owned fixture roots until both native and process
        // owners have joined. A cancelled exercise must not remove a live root.
        let host_dir = pair.pair().root().join("owned-mit-broker-root");
        let pc_dir = pair.pair().root().join("owned-mit-pc-root");
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&host_dir)
            .map_err(fail)?;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&pc_dir)
            .map_err(fail)?;
        let mut process = ChildOwner::spawn(&binary, BROKER_SHA, &host_dir)?;
        let Incoming::Hello {
            grant,
            root_identity,
            profile,
        } = process.settle().await?
        else {
            return Err("Actual synthetic MIT broker hello missing".into());
        };
        require(
            digest_hex(&grant)
                && digest_hex(&root_identity)
                && grant != root_identity
                && profile
                    == upload::UploadProfile::streaming_with_chunk_bytes(32768).map_err(fail)?,
            "Actual broker granted fixture profile changed",
        )?;
        let resource = host_client
            .register_resource(
                "owned-mit-upload",
                "Owned synthetic upload seam",
                ResourceKind::KeyValue,
                BTreeMap::new(),
            )
            .await
            .map_err(fail)?;
        let approved = ApprovedExport {
            id: "owned-mit-upload-root".into(),
            revision: 1,
            account: local.account_id.clone(),
            device: local.device_id.clone(),
            app: app.into(),
            resource: resource.key.clone(),
            public_key: resource.public_key.clone(),
            root_identity: root_identity.clone(),
        };
        service.approve_folder_export(approved.clone()).await?;
        let rights = FolderRights {
            read: true,
            write: true,
        };
        let review = host_client
            .preview_folder_policy(FolderPolicyPreviewRequest {
                target: FolderPolicyTarget {
                    provider_instance: service.persistent_forward_instance.clone(),
                    export_id: approved.id.clone(),
                    export_revision: approved.revision,
                },
                policy: FolderPolicy {
                    version: 1,
                    ceiling: rights,
                    grants: vec![FolderGrant {
                        principal: FolderPrincipal::Account {
                            account: local.account_id.clone(),
                        },
                        rights,
                    }],
                },
            })
            .await
            .map_err(fail)?
            .update;
        host_client
            .update_folder_policy(review.clone())
            .await
            .map_err(fail)?;
        // Actual native read-approved registry is a seam qualification for this
        // owned test. No Android read grant or product capability follows.
        let root = GrantedRoot {
            grant: grant.clone(),
            root_identity: root_identity.clone(),
            package: MYFM_PACKAGE.into(),
            signer: MYFM_SIGNER.into(),
            uid: 1234,
            install_epoch: "owned-test-process".into(),
            account_generation: 1,
            service_instance: service.persistent_forward_instance.clone(),
            android_provider_generation: "b".repeat(64),
            peer_device: remote.device_id.clone(),
            profile,
        };
        let host = Arc::new(Host::new(approved.clone(), registration.clone(), root));
        host.arm(&service, &review).await?;
        {
            let mut state = service.state.lock().await;
            require(
                crate::service::folder_read_policy::revision(&state, &approved) == 1,
                "Owned explicit upload policy revision changed",
            )?;
            reservations::e2e_test::install(
                &service,
                &mut state,
                &approved,
                registration.clone(),
                remote.device_id.clone(),
                grant,
                profile,
                "b".repeat(64),
                "c".repeat(64),
                "owned-test-process".into(),
            )?;
        }
        let journal_path = pair.pair().root().join("owned-native-test-upload-journal");
        let journal = Journal::new(&journal_path)?;
        let (tx, rx) = mpsc::channel(16);
        let test_host = Arc::new(TestHost {
            host: host.clone(),
            tx,
        });
        service
            .android_upload_e2e
            .set(test_host.clone())
            .map_err(|_| "Owned test host already installed")?;
        owners.service = Some(service.clone());
        owners.test_host = Some(test_host);
        owners.actor = Some(tokio::spawn(worker(host, process, journal, rx)));
        let mut meta = BTreeMap::from([
            ("centeral.live_folder.export_id".into(), approved.id.clone()),
            (
                "centeral.live_folder.export_revision".into(),
                approved.revision.to_string(),
            ),
        ]);
        profile.bind_metadata(&mut meta).map_err(fail)?;
        let mut cursor = visitor
            .poll_events(0, 512)
            .await
            .map_err(fail)?
            .last()
            .map_or(0, |record| record.sequence);
        let requested = visitor
            .open_session(
                Target::Device {
                    device_id: local.device_id.clone(),
                },
                upload::PROTOCOL,
                SessionTransport::ReliableStream,
                meta,
            )
            .await
            .map_err(fail)?;
        let opened = loop {
            let mut row = None;
            for event in visitor
                .wait_events(cursor, 128, Duration::from_millis(250))
                .await
                .map_err(fail)?
            {
                cursor = cursor.max(event.sequence);
                if let Event::SessionChanged(session) = &event.event {
                    if session.id == requested.id {
                        if session.status == SessionStatus::Rejected {
                            return Err("Actual original upload offer rejected".into());
                        }
                        if session.status == SessionStatus::Open {
                            row = Some(event);
                            break;
                        }
                    }
                }
            }
            if let Some(event) = row {
                break event;
            }
        };
        let session = match &opened.event {
            Event::SessionChanged(row) => row.clone(),
            _ => return Err("Original Open event absent".into()),
        };
        let pc_registration = visitor
            .app_registration_binding()
            .await
            .map_err(fail)?
            .ok_or("Original PC binding absent")?;
        let peer = visitor.session_peer(&requested.id).await.map_err(fail)?;
        let context = upload::Context {
            registration: pc_registration.clone(),
            session: session.clone(),
            peer: peer.clone(),
            export_id: approved.id.clone(),
            export_revision: approved.revision,
        };
        let mut requester =
            upload::UploadRequester::adopt_for(remote.endpoint.clone(), context, opened, profile)
                .await
                .map_err(fail)?;
        require(
            requester.next_request_id().map_err(fail)? == 1,
            "Actual first SDK request ID changed",
        )?;
        let binding = BrokerBinding {
            provider: pc_registration.provider_instance.clone(),
            account: remote.account_id.clone(),
            device: remote.device_id.clone(),
            app: approved.app.clone(),
            resource: approved.resource.resource_id.clone(),
            public_key: approved.public_key.clone(),
            export: approved.id.clone(),
            revision: approved.revision,
            root_identity,
            session: session.id.clone(),
            peer_account: peer.account_public_key,
            peer_device: peer.device_id,
            profile,
            registration_revision: pc_registration.registration_revision.clone(),
            protocol: upload::PROTOCOL.into(),
        };
        let binding = serde_json::to_string(&binding).map_err(fail)?;
        let source: Vec<u8> = (0..70001).map(|index| (index % 251) as u8).collect();
        let sha = hex::encode(Sha256::digest(&source));
        std::fs::write(pc_dir.join("input"), &source).map_err(fail)?;
        let mut directory = std::fs::DirBuilder::new();
        directory
            .mode(0o700)
            .create(pc_dir.join("journal"))
            .map_err(fail)?;
        let binding_file = pair.pair().root().join("owned-mit-pc-binding");
        let mut f = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&binding_file)
            .map_err(fail)?;
        f.write_all(binding.as_bytes())
            .and_then(|_| f.sync_all())
            .map_err(fail)?;
        let mut pc = ipc::PcOwner::spawn(
            &pc_binary,
            PC_SHA,
            &pc_dir,
            &binding_file,
            &binding,
            centeral_sdk::live_folder::ROOT_HANDLE,
        )?;
        let mut expected = 1u64;
        let mut begin = None;
        let mut chunks = 0;
        let mut commits = 0;
        let mut forgotten = 0;
        loop {
            let exchange = pc
                .receive
                .recv()
                .await
                .ok_or("Owned PC fixture channel closed")??;
            match &exchange.message {
                ipc::PcIncoming::Next => {
                    require(exchange.raw.is_empty(), "Owned PC Next raw unexpected")?;
                    let id = requester.next_request_id().map_err(fail)?;
                    require(id == expected, "Actual SDK Next ID mismatch")?;
                    exchange.respond(ipc::PcOutgoing::Next { request_id: id })?;
                }
                ipc::PcIncoming::Request {
                    request_id,
                    command,
                } => {
                    let id = *request_id;
                    require(
                        id == expected && requester.next_request_id().map_err(fail)? == id,
                        "PC durable original ID differs from SDK",
                    )?;
                    let cmd = ipc::pc_command(command, exchange.raw.clone())?;
                    let before = cmd.clone();
                    if matches!(before, upload::Command::Begin { .. }) {
                        require(begin.replace(id).is_none(), "Owned Begin replayed")?;
                    }
                    if matches!(before, upload::Command::Chunk { .. }) {
                        chunks += 1;
                    }
                    if matches!(before, upload::Command::Commit { .. }) {
                        commits += 1;
                    }
                    if matches!(before, upload::Command::Forget { .. }) {
                        forgotten += 1;
                    }
                    let response = requester
                        .request(cmd, Duration::from_secs(30))
                        .await
                        .map_err(fail)?;
                    require(response.id == id, "Actual encrypted SDK reply ID changed")?;
                    if matches!(before, upload::Command::Begin { .. }) {
                        require(
                            matches!(&response.reply,upload::Reply::State{receipt} if receipt.operation==id),
                            "Actual Store Begin ID differs from PC durable intent",
                        )?;
                    }
                    expected = expected.checked_add(1).ok_or("Owned SDK ID exhausted")?;
                    let reply = serde_json::to_string(&response.reply).map_err(fail)?;
                    exchange.respond(ipc::PcOutgoing::Reply {
                        request_id: id,
                        binding: &binding,
                        parent: centeral_sdk::live_folder::ROOT_HANDLE,
                        reply: &reply,
                    })?;
                }
                ipc::PcIncoming::Close => {
                    require(
                        exchange.raw.is_empty() && requester.uncertain_operation().is_none(),
                        "Owned PC close has uncertain mutation",
                    )?;
                    requester.close().await.map_err(fail)?;
                    exchange.respond(ipc::PcOutgoing::Closed {
                        binding: &binding,
                        parent: centeral_sdk::live_folder::ROOT_HANDLE,
                        local_closed: true,
                        recovery_required: false,
                    })?;
                }
                ipc::PcIncoming::Result {
                    outcome,
                    cleanup_complete,
                    durable_result,
                } => {
                    require(
                        exchange.raw.is_empty()
                            && *cleanup_complete
                            && durable_result == &serde_json::Value::Bool(true),
                        "Actual PC original result not durably settled",
                    )?;
                    let receipt: upload::Receipt = serde_json::from_value(
                        outcome
                            .get("receipt")
                            .cloned()
                            .ok_or("Actual PC committed receipt absent")?,
                    )
                    .map_err(fail)?;
                    require(
                        receipt.phase == upload::Phase::Committed
                            && receipt.operation == begin.ok_or("Original Begin absent")?
                            && receipt.bytes == source.len() as u64
                            && receipt.sha256 == sha
                            && receipt.intent.sha256 == sha,
                        "Actual PC committed receipt changed",
                    )?;
                    break;
                }
            }
        }
        require(
            chunks == 3 && commits == 1 && forgotten == 1,
            "Actual PC transfer phase counts changed",
        )?;
        pc.finish()?;
        owners.join_clean().await?;
        let actual = std::fs::read(host_dir.join("destination/owned-upload.bin")).map_err(fail)?;
        require(
            actual == source,
            "Actual independent MIT target bytes differ",
        )?;
        require(
            std::fs::read(pc_dir.join("input")).map_err(fail)? == source,
            "Actual held PC source changed",
        )?;
        {
            let state = service.state.lock().await;
            require(
                !state.events.get(app).is_some_and(|events| {
                    events.iter().any(|r| {
                        reservations::is_reserved_event(
                            &r.event,
                            &state.android_upload_reservations,
                        )
                    })
                }),
                "Typed upload session leaked generic event",
            )?;
        }
        service
            .stop_and_join_folder_export(app, &approved.id, approved.revision)
            .await?;
        eprintln!("owned actual encrypted PC->MIT Store exact bytes and retirement verified");
        Ok(())
    }
    #[tokio::test]
    #[ignore = "requires exact independent MIT broker/PC fixture ELFs and isolated owned loopback; no Android platform claim"]
    async fn actual_encrypted_pc_requester_to_independent_mit_store() {
        let mut pair = OwnedMeshPair::new().expect("owned pair");
        let mut owners = Owners::new();
        let result = {
            let f = exercise(&mut pair, &mut owners);
            tokio::pin!(f);
            let guarded = std::future::poll_fn(|cx| {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f.as_mut().poll(cx)))
                {
                    Ok(value) => value,
                    Err(_) => std::task::Poll::Ready(Err("Owned encrypted upload panicked".into())),
                }
            });
            tokio::time::timeout(Duration::from_secs(180), guarded).await
        };
        owners.cleanup_failed().await;
        owners.test_host.take();
        owners.service.take();
        let cleanup = tokio::time::timeout(Duration::from_secs(75), pair.cleanup()).await;
        assert!(
            matches!(cleanup, Ok(Ok(()))),
            "Owned encrypted upload cleanup failed: {:?}",
            pair.owned_remaining()
        );
        assert!(
            matches!(result, Ok(Ok(()))),
            "Owned encrypted upload failed: {result:?}"
        );
    }
}
