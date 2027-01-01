//! Owned Linux/CE fixture of the actual dedicated actor and encrypted native SDK.
//! Real independent MIT subprocesses; synthetic Android owner facts are not OS proof.
use super::*;
use crate::service::{
    android_upload_e2e_broker as ipc,
    android_upload_host_actor::{
        AndroidUploadHostActor, AndroidUploadNativeEvent, AndroidUploadObservationOutcome,
        AndroidUploadObservedGrant,
    },
    android_upload_session_owner::AndroidUploadSessionEvent,
    folder_read::upload::android_broker::BrokerBinding,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use centeral_sdk::protocol::SessionOperationId;
use sha2::{Digest, Sha256};
use std::{
    fs::{DirBuilder, File, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
};
const PC_SHA: &str = "0aaa8e38698d1f02647f9191989a9c9aa34a37501d9ef0eba5604690ca1229e0";
const PACKAGE: &str = "app.itsmesamey.myfm";
const SIGNER: &str = "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe";

fn private_dir(path: &Path) -> Result<()> {
    DirBuilder::new().mode(0o700).create(path).map_err(fail)
}
fn hash(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}
fn digest_hex(s: &str) -> Result<[u8; 32]> {
    hex::decode(s)
        .map_err(fail)?
        .try_into()
        .map_err(|_| "Owned digest length".into())
}
fn flush_dir(path: &Path) -> Result<()> {
    File::open(path).and_then(|f| f.sync_all()).map_err(fail)
}

/// Same CUHJ1 binary contract as the actually qualified Kotlin journal. Only
/// synthetic fixture data, no native private authority/proof constructor used.
struct OwnedJournal {
    file: File,
    revision: u64,
    chain: [u8; 32],
}
impl OwnedJournal {
    fn new(ce: &Path, attempt: &str) -> Result<Self> {
        let backup = ce.join("no_backup");
        let root = backup.join("linked-upload-host-v1");
        let original = root.join(attempt);
        private_dir(&backup)?;
        private_dir(&root)?;
        private_dir(&original)?;
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(original.join("receipt.frames"))
            .map_err(fail)?;
        file.write_all(b"CUHJ1\0").map_err(fail)?;
        // Persist every original name edge then later each exact frame.
        flush_dir(&original)?;
        flush_dir(&root)?;
        flush_dir(&backup)?;
        flush_dir(ce)?;
        Ok(Self {
            file,
            revision: 0,
            chain: [0; 32],
        })
    }
    fn append(&mut self, kind: u8, body: &[u8]) -> Result<(u64, [u8; 32])> {
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or("Owned journal revision exhausted")?;
        let mut data = vec![kind];
        data.extend_from_slice(body);
        let mut prefix = Vec::new();
        prefix.extend_from_slice(&(u32::try_from(data.len()).map_err(fail)?).to_be_bytes());
        prefix.extend_from_slice(&self.revision.to_be_bytes());
        self.chain = Sha256::new()
            .chain_update(self.chain)
            .chain_update(&prefix)
            .chain_update(&data)
            .finalize()
            .into();
        self.file
            .write_all(&prefix)
            .and_then(|_| self.file.write_all(&data))
            .and_then(|_| self.file.write_all(&self.chain))
            .and_then(|_| self.file.sync_all())
            .map_err(fail)?;
        Ok((self.revision, self.chain))
    }
}
#[derive(Clone)]
struct Observed {
    draft: String,
    grant: String,
    root: String,
    scope: wire::ReviewRequest,
}
impl Observed {
    fn actual(&self) -> AndroidUploadObservedGrant {
        AndroidUploadObservedGrant {
            draft: self.draft.clone(),
            grant: self.grant.clone(),
            approval: self.scope.clone(),
            root_identity: self.root.clone(),
            package: PACKAGE.into(),
            signer: SIGNER.into(),
            uid: 12345,
            install_epoch: "c".repeat(64),
        }
    }
}
async fn next(actor: &AndroidUploadHostActor) -> Result<AndroidUploadNativeEvent> {
    loop {
        if let Some(event) = actor.next(1000).await? {
            return Ok(event);
        }
    }
}
async fn observation(
    actor: &AndroidUploadHostActor,
    original: &Observed,
    kind: &str,
) -> Result<()> {
    let AndroidUploadNativeEvent::Observation(notice) = next(actor).await? else {
        return Err("Owned actor expected original observation".into());
    };
    submit_observation_notice(actor, original, kind, notice).await
}
async fn submit_observation_notice(
    actor: &AndroidUploadHostActor,
    original: &Observed,
    kind: &str,
    notice: crate::service::android_upload_host_actor::AndroidUploadObservationNotice,
) -> Result<()> {
    require(notice.kind == kind, "Owned actor observation kind changed")?;
    let json = serde_json::to_value(&notice).map_err(fail)?;
    require(
        json["roots"]
            == serde_json::json!([{
                "draft":original.draft,"grant":original.grant,"approval":original.scope,"root_identity":original.root
            }]),
        "Owned actor observed original root changed",
    )?;
    let outcome = actor
        .submit_observation(&notice.ticket, vec![original.actual()])
        .await?;
    require(
        outcome == AndroidUploadObservationOutcome::Committed,
        "Owned actor original observation not committed",
    )?;
    actor.acknowledge_observation(&notice.ticket, outcome)?;
    Ok(())
}
async fn host_work(
    actor: &AndroidUploadHostActor,
    original: &Observed,
    ce: &Path,
    broker: ChildOwner,
    original_session: &str,
    account: &str,
    instance: &str,
) -> Result<()> {
    host_work_with_cleanup(actor, original, ce, broker, original_session, account, instance, None).await
}
async fn host_work_with_cleanup(
    actor: &AndroidUploadHostActor,
    original: &Observed,
    ce: &Path,
    broker: ChildOwner,
    original_session: &str,
    account: &str,
    instance: &str,
    cleanup: Option<tokio::sync::oneshot::Receiver<()>>,
) -> Result<()> {
    host_work_for_expected(actor,original,ce,broker,original_session,account,instance,cleanup,true).await
}
async fn host_work_for_expected(
    actor: &AndroidUploadHostActor,
    original: &Observed,
    ce: &Path,
    mut broker: ChildOwner,
    original_session: &str,
    account: &str,
    instance: &str,
    mut cleanup: Option<tokio::sync::oneshot::Receiver<()>>,
    expect_transfer: bool,
) -> Result<()> {
    let AndroidUploadNativeEvent::Session(AndroidUploadSessionEvent::Open(open)) =
        next(actor).await?
    else {
        return Err("Owned actor expected original Open".into());
    };
    let binding = std::str::from_utf8(&open.binding).map_err(fail)?;
    let binding_json: serde_json::Value = serde_json::from_str(binding).map_err(fail)?;
    require(
        open.grant == original.grant
            && binding_json["session"] == original_session
            && binding_json["provider"] == instance
            && binding_json["account"] == account
            && binding_json["root_identity"] == original.root
            && binding_json["resource"] == original.scope.resource,
        "Owned host Open binding changed",
    )?;
    let attempt = open.attempt;
    // A fixture caller may fail before an external effect. Retire only
    // this actual native never-dispatched original, no reconstructed lease.
    if let Some(signal) = cleanup.as_mut() {
        match signal.try_recv() {
            Ok(()) => {
                actor.retire_session(&attempt)?;
                require(actor.retire_setup(&attempt).await?, "Owned original no-effect retirement failed")?;
                let settled = actor.session_settlement_status(&attempt).await?.ok_or("Owned exact no-effect settlement absent")?;
                require(settled.lease.is_none() && settled.ack_digest.is_none() && settled.native_workers_joined, "Owned no-effect receipt changed")?;
                actor.acknowledge_session_settlement(&settled).await?;
                broker.finish(false)?;
                return Err("Owned production PC failed before external Open".into());
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => cleanup = None,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
        }
    }
    let mut journal = OwnedJournal::new(ce, &attempt)?;
    let header = serde_json::to_vec(&serde_json::json!({
        "format":"centeral.myfm-upload-host.v1","attempt":attempt,"grant":original.grant,
        "root_identity":original.root,"service_instance":instance,
        "android_provider_generation":"a".repeat(64),"account":account,"account_generation":1,
        "fgs_owner_nonce":"b".repeat(64),"package":PACKAGE,"uid":12345,"signer":SIGNER,
        "install_epoch":"c".repeat(64),"binding":STANDARD.encode(&open.binding)
    }))
    .map_err(fail)?;
    let (rev, chain) = journal.append(1, &header)?;
    actor
        .admit_open(&attempt, original.actual(), rev, chain)
        .await?;
    require(
        actor
            .admit_open(&attempt, original.actual(), rev, chain)
            .await
            .is_err(),
        "Owned actor Open dispatch replay admitted",
    )?;
    broker.submit(
        ipc::Outgoing::Open {
            grant: &original.grant,
            attempt: &attempt,
            binding,
        },
        &[],
    )?;
    let Incoming::Opened { lease } = broker.settle().await? else {
        return Err("Owned broker original lease absent".into());
    };
    let digest = actor.observe_joined_open(&attempt, lease.clone(), Some(original.actual()))?;
    let mut independently = Sha256::new();
    independently.update(b"centeral-myfm-original-upload-open-v1");
    for part in [
        open.binding.as_slice(),
        attempt.as_bytes(),
        original.grant.as_bytes(),
        lease.as_bytes(),
    ] {
        independently.update((part.len() as u64).to_be_bytes());
        independently.update(part);
    }
    require(
        hex::encode(independently.finalize()) == digest,
        "Owned Open digest mismatch",
    )?;
    let mut joined = hex::decode(&lease).map_err(fail)?;
    joined.extend_from_slice(&digest_hex(&digest)?);
    require(joined.len() == 64, "Owned OpenJoined length")?;
    let (rev, chain) = journal.append(2, &joined)?;
    require(
        actor.publish_joined_open(&attempt, rev, chain).await?,
        "Owned actor Open publication denied",
    )?;
    eprintln!("owned dedicated actual lease and Open published");
    let mut previous = [0u8; 32];
    let mut seq = 0u64;
    let mut prior_id = 0u64;
    let mut chunks = 0usize;
    let mut begin = 0usize;
    let mut commit = 0usize;
    let mut forget = 0usize;
    loop {
        let event = if let Some(signal) = cleanup.as_mut() {
            tokio::select! {
                result = signal => {
                    if result.is_ok() { actor.retire_session(&attempt)?; }
                    None
                }
                event = next(actor) => Some(event?),
            }
        } else { Some(next(actor).await?) };
        let Some(event) = event else { cleanup = None; continue; };
        match event {
            AndroidUploadNativeEvent::Session(AndroidUploadSessionEvent::Work(work)) => {
                require(
                    work.attempt == attempt
                        && work.sequence == seq + 1
                        && work.request_id > prior_id,
                    "Owned actual actor original work sequence changed",
                )?;
                seq = work.sequence;
                prior_id = work.request_id;
                let metadata = std::str::from_utf8(&work.metadata).map_err(fail)?;
                let raw = work.chunk.as_deref().unwrap_or(&[]);
                require(
                    ipc::command_fingerprint(work.request_id, metadata, raw) == work.fingerprint,
                    "Owned actual actor original fingerprint differs",
                )?;
                let cmd = ipc::pc_command(metadata, raw.to_vec())?;
                if matches!(cmd, upload::Command::Begin { .. }) {
                    begin += 1;
                }
                if matches!(cmd, upload::Command::Chunk { .. }) {
                    chunks += 1;
                }
                if matches!(cmd, upload::Command::Commit { .. }) {
                    commit += 1;
                }
                if matches!(cmd, upload::Command::Forget { .. }) {
                    forget += 1;
                }
                let mut body = [0u8; 148];
                body[..8].copy_from_slice(&work.request_id.to_be_bytes());
                body[8..16].copy_from_slice(&work.sequence.to_be_bytes());
                body[16..48].copy_from_slice(&hash(&work.metadata));
                body[48..52]
                    .copy_from_slice(&(u32::try_from(raw.len()).map_err(fail)?).to_be_bytes());
                if !raw.is_empty() {
                    body[52..84].copy_from_slice(&hash(raw));
                }
                body[84..116].copy_from_slice(&previous);
                body[116..148].copy_from_slice(&digest_hex(&work.fingerprint)?);
                let (rev, chain) = journal.append(3, &body)?;
                actor
                    .admit_work(
                        &attempt,
                        work.request_id,
                        work.sequence,
                        original.actual(),
                        rev,
                        chain,
                    )
                    .await?;
                require(
                    actor
                        .admit_work(
                            &attempt,
                            work.request_id,
                            work.sequence,
                            original.actual(),
                            rev,
                            chain,
                        )
                        .await
                        .is_err(),
                    "Owned actor repeated work dispatch admitted",
                )?;
                broker.submit(
                    ipc::Outgoing::Request {
                        lease: &lease,
                        sequence: work.sequence,
                        request_id: work.request_id,
                        fingerprint: &work.fingerprint,
                        command: metadata,
                    },
                    raw,
                )?;
                let Incoming::Reply {
                    lease: got,
                    sequence,
                    request_id,
                    fingerprint,
                    reply,
                } = broker.settle().await?
                else {
                    return Err("Owned original broker reply absent".into());
                };
                require(
                    got == lease
                        && sequence == work.sequence
                        && request_id == work.request_id
                        && fingerprint == work.fingerprint,
                    "Owned original broker reply correlation changed",
                )?;
                let digest = actor.observe_joined_work(
                    &attempt,
                    request_id,
                    sequence,
                    reply.as_bytes(),
                    Some(original.actual()),
                )?;
                let normalized = digest_hex(&digest)?;
                let mut body = [0u8; 80];
                body[..8].copy_from_slice(&request_id.to_be_bytes());
                body[8..16].copy_from_slice(&sequence.to_be_bytes());
                body[16..48].copy_from_slice(&hash(reply.as_bytes()));
                body[48..80].copy_from_slice(&normalized);
                let (rev, chain) = journal.append(4, &body)?;
                let output = actor
                    .publish_joined_work(&attempt, request_id, sequence, rev, chain)
                    .await?;
                require(
                    output.as_deref() == Some(digest.as_str()),
                    "Owned native actual reply publication denied",
                )?;
                previous = normalized;
            }
            AndroidUploadNativeEvent::Session(AndroidUploadSessionEvent::Retire {
                attempt: retired,
            }) => {
                require(
                    retired == attempt,
                    "Owned actor retirement original changed",
                )?;
                // Always retire the actual original broker/queue before
                // reporting a partial-transfer test failure.
                let counts_ok = if expect_transfer { begin == 1 && chunks == 3 && commit == 1 && forget == 1 }
                    else { begin == 0 && chunks == 0 && commit == 0 && forget == 0 };
                broker.submit(ipc::Outgoing::Close { lease: &lease }, &[])?;
                let Incoming::Retirement { receipt } = broker.settle().await? else {
                    return Err("Owned broker retirement absent".into());
                };
                let digest = actor.observe_retirement(&attempt, receipt.as_bytes())?;
                require(
                    digest == hex::encode(hash(receipt.as_bytes())),
                    "Owned retirement digest changed",
                )?;
                let (rev, chain) = journal.append(5, receipt.as_bytes())?;
                require(
                    actor
                        .may_acknowledge_retirement(&attempt, rev, chain)
                        .await?,
                    "Owned original retirement ACK admission denied",
                )?;
                require(
                    !actor
                        .may_acknowledge_retirement(&attempt, rev, chain)
                        .await?,
                    "Owned retirement ACK replay admitted",
                )?;
                broker.submit(
                    ipc::Outgoing::Ack {
                        lease: &lease,
                        receipt: &receipt,
                    },
                    &[],
                )?;
                require(
                    matches!(broker.settle().await?, Incoming::Acknowledged),
                    "Owned broker actual ACK missing",
                )?;
                actor.confirm_retirement_ack(&attempt, &digest).await?;
                let settlement = actor
                    .session_settlement_status(&attempt)
                    .await?
                    .ok_or("Owned exact settlement absent")?;
                require(
                    settlement.attempt == attempt
                        && settlement.session == original_session
                        && settlement.grant == original.grant
                        && settlement.root_identity == original.root
                        && settlement.lease.as_deref() == Some(lease.as_str())
                        && settlement.ack_digest.as_deref() == Some(digest.as_str())
                        && settlement.native_workers_joined
                        && !settlement.recovery_required,
                    "Owned exact terminal settlement changed",
                )?;
                actor.acknowledge_session_settlement(&settlement).await?;
                broker.finish(true)?;
                eprintln!("owned dedicated actual broker ACK and native session joined");
                require(counts_ok, "Owned host actual transfer counts changed")?;
                return Ok(());
            }
            _ => return Err("Owned actor unexpected event while active".into()),
        }
    }
}

async fn pc_transfer(
    pair: &OwnedMeshPair,
    visitor: &centeral_sdk::Client,
    requester_service: &CenteralService,
    requested: &SessionRecord,
    offer: &wire::Offer,
    operation: SessionOperationId,
    mut cursor: u64,
    root: &Path,
) -> Result<()> {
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
                    if session.status == SessionStatus::Rejected
                        || session.status == SessionStatus::Closed
                    {
                        return Err("Owned actual dedicated requester rejected".into());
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
    let Event::SessionChanged(session) = &opened.event else {
        return Err("Owned Open event absent".into());
    };
    let session = session.clone();
    let remote = pair.pair().side(1)?;
    let registration = visitor
        .app_registration_binding()
        .await
        .map_err(fail)?
        .ok_or("Owned requester registration absent")?;
    let peer = visitor.session_peer(&session.id).await.map_err(fail)?;
    let mut requester = upload::UploadRequester::adopt_own_account_for(
        remote.endpoint.clone(),
        upload::Context {
            registration: registration.clone(),
            session: session.clone(),
            peer: peer.clone(),
            export_id: offer.scope.export.clone(),
            export_revision: offer.scope.revision,
        },
        opened,
        offer,
        &remote.device_id,
        operation,
    )
    .await
    .map_err(fail)?;
    let binding = serde_json::to_string(&BrokerBinding {
        provider: requester_service.persistent_forward_instance.clone(),
        account: remote.account_id.clone(),
        device: remote.device_id.clone(),
        app: offer.scope.app.clone(),
        resource: offer.scope.resource.clone(),
        public_key: offer.scope.public_key.clone(),
        export: offer.scope.export.clone(),
        revision: offer.scope.revision,
        root_identity: offer.root_identity.clone(),
        session: session.id.clone(),
        peer_account: peer.account_public_key,
        peer_device: peer.device_id,
        profile: offer.scope.profile,
        registration_revision: registration.registration_revision,
        protocol: upload::PROTOCOL.into(),
    })
    .map_err(fail)?;
    private_dir(root)?;
    let source: Vec<u8> = (0..70001).map(|i| (i % 251) as u8).collect();
    let sha = hex::encode(hash(&source));
    std::fs::write(root.join("input"), &source).map_err(fail)?;
    private_dir(&root.join("journal"))?;
    let binding_file = root.with_extension("expected-binding");
    let mut f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&binding_file)
        .map_err(fail)?;
    f.write_all(binding.as_bytes())
        .and_then(|_| f.sync_all())
        .map_err(fail)?;
    let binary = PathBuf::from(
        std::env::var_os("CENTERAL_OWNED_MIT_PC").ok_or("Owned MIT PC fixture absent")?,
    );
    let mut pc = ipc::PcOwner::spawn(
        &binary,
        PC_SHA,
        root,
        &binding_file,
        &binding,
        centeral_sdk::live_folder::ROOT_HANDLE,
    )?;
    let mut expected = 1u64;
    let mut begin = None;
    let mut chunks = 0;
    let mut commits = 0;
    let mut forget = 0;
    loop {
        let exchange = pc
            .receive
            .recv()
            .await
            .ok_or("Owned PC fixture channel closed")??;
        match &exchange.message {
            ipc::PcIncoming::Next => {
                require(
                    exchange.raw.is_empty()
                        && requester.next_request_id().map_err(fail)? == expected,
                    "Owned actual SDK next mismatch",
                )?;
                exchange.respond(ipc::PcOutgoing::Next {
                    request_id: expected,
                })?;
            }
            ipc::PcIncoming::Request {
                request_id,
                command,
            } => {
                let id = *request_id;
                require(
                    id == expected && requester.next_request_id().map_err(fail)? == id,
                    "Owned actual PC request ID changed",
                )?;
                let cmd = ipc::pc_command(command, exchange.raw.clone())?;
                if matches!(cmd, upload::Command::Begin { .. }) {
                    require(begin.replace(id).is_none(), "Owned PC Begin replayed")?;
                }
                if matches!(cmd, upload::Command::Chunk { .. }) {
                    chunks += 1;
                }
                if matches!(cmd, upload::Command::Commit { .. }) {
                    commits += 1;
                }
                if matches!(cmd, upload::Command::Forget { .. }) {
                    forget += 1;
                }
                let reply = requester
                    .request(cmd, Duration::from_secs(30))
                    .await
                    .map_err(fail)?;
                require(reply.id == id, "Owned encrypted dedicated reply ID changed")?;
                if begin == Some(id) {
                    require(
                        matches!(&reply.reply,upload::Reply::State{receipt} if receipt.operation==id),
                        "Owned Begin receipt changed",
                    )?;
                }
                expected = expected
                    .checked_add(1)
                    .ok_or("Owned PC request exhausted")?;
                let reply = serde_json::to_string(&reply.reply).map_err(fail)?;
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
                    "Owned PC uncertain Close",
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
                    "Owned PC result not durable",
                )?;
                let receipt: upload::Receipt = serde_json::from_value(
                    outcome
                        .get("receipt")
                        .cloned()
                        .ok_or("Owned PC commit absent")?,
                )
                .map_err(fail)?;
                require(
                    receipt.phase == upload::Phase::Committed
                        && receipt.operation == begin.ok_or("Owned PC Begin absent")?
                        && receipt.bytes == source.len() as u64
                        && receipt.sha256 == sha
                        && receipt.intent.sha256 == sha,
                    "Owned actual PC committed receipt changed",
                )?;
                break;
            }
        }
    }
    require(
        chunks == 3 && commits == 1 && forget == 1,
        "Owned actual PC phase counts changed",
    )?;
    pc.finish()?;
    Ok(())
}

async fn exercise(pair: &mut OwnedMeshPair) -> Result<()> {
    pair.setup_runtime_pair().await?;
    let host_service = pair.service(0)?;
    let requester_service = pair.service(1)?;
    host_service
        .android_upload_test_advertise
        .store(true, std::sync::atomic::Ordering::Release);
    requester_service
        .android_upload_test_advertise
        .store(true, std::sync::atomic::Ordering::Release);
    pair.replace_keyboard_test_transport().await?;
    let local = pair.pair().side(0)?;
    let remote = pair.pair().side(1)?;
    let host_peer = decode_public_key(&local.device_id)?;
    let visitor_peer = decode_public_key(&remote.device_id)?;
    let host = pair.pair().client(0, wire::APP).await?;
    let visitor = pair
        .pair()
        .client(1, wire::APP)
        .await?
        .pin_provider_generation()
        .await
        .map_err(fail)?;
    host.register_app(
        "Owned actual dedicated actor encrypted transfer",
        vec![upload::PROTOCOL.into()],
    )
    .await
    .map_err(fail)?;
    let registration = host
        .app_registration_binding()
        .await
        .map_err(fail)?
        .ok_or("Owned original host registration absent")?;
    loop {
        if visitor
            .app_registration_binding()
            .await
            .map_err(fail)?
            .as_ref()
            .is_some_and(|r| {
                r.account_public_key == registration.account_public_key
                    && r.app == registration.app
                    && r.registration_revision == registration.registration_revision
            })
        {
            let host_ready = {
                let state = host_service.state.lock().await;
                host_service
                    .android_upload_discovery
                    .with_capability(&host_service, &state, visitor_peer, |_| Ok(()))
                    .is_ok()
            };
            let visitor_ready = {
                let state = requester_service.state.lock().await;
                requester_service
                    .android_upload_discovery
                    .with_capability(&requester_service, &state, host_peer, |_| Ok(()))
                    .is_ok()
            };
            if host_ready && visitor_ready {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    eprintln!("owned dedicated actual encrypted registration and capability converged");
    let ce = pair.pair().root().join("owned-actor-effect-ce");
    let files = ce.join("files");
    private_dir(&ce)?;
    private_dir(&files)?;
    let controller = std::sync::Arc::new(
        pair.android_upload_test_runtime(0)?
            .android_upload_platform_review(
                &local.account_id,
                &"a".repeat(64),
                1,
                1,
                &"b".repeat(64),
                12345,
                &"c".repeat(64),
                &files,
            )
            .await?,
    );
    let actor = AndroidUploadHostActor::bind(controller.clone()).await?;
    let run=async {
        let targets=controller.review_targets().await?;
        require(targets.len()==1,"Owned actor selected roster differs")?;
        let displayed=serde_json::to_value(&targets[0]).map_err(fail)?;
        let token=displayed["review_token"].as_str().ok_or("Owned displayed native review token absent")?;
        let draft=hex::encode(rand::random::<[u8;32]>());
        let profile=upload::UploadProfile::streaming_with_chunk_bytes(32768).map_err(fail)?;
        let scope=actor.prepare_review(&draft,token,profile).await?;
        let host_dir=pair.pair().root().join("owned-actor-effect-broker");
        private_dir(&host_dir)?;
        let binary=PathBuf::from(std::env::var_os("CENTERAL_OWNED_MIT_BROKER").ok_or("Owned MIT broker absent")?);
        let mut broker=ChildOwner::spawn(&binary,BROKER_SHA,&host_dir)?;
        let Incoming::Hello{grant,root_identity,profile:actual_profile}=broker.settle().await? else {
            return Err("Owned actual MIT reviewed root absent".into());
        };
        require(actual_profile==scope.profile,"Owned reviewed root profile changed")?;
        let original=Observed{draft,grant,root:root_identity,scope};
        let published=actor.finalize_review(original.actual()).await?;
        require(published["published"]==true && actor.registration_status(original.actual()).await?==published,
            "Owned exact original root publication/status changed")?;
        let (offers,host_result)=tokio::join!(
            visitor.list_android_upload_only_offers(&local.device_id),
            observation(&actor,&original,"discovery"),
        );
        host_result?;
        let offers=offers.map_err(fail)?;
        require(offers.len()==1 && offers[0].offer.root_identity==original.root
            && offers[0].offer.scope==original.scope && offers[0].offer.new_file_only,
            "Owned exact typed offer changed")?;
        let selected=&offers[0];
        let operation=SessionOperationId{namespace:hex::encode(rand::random::<[u8;16]>()),sequence:1};
        let cursor=visitor.poll_events(0,512).await.map_err(fail)?.last().map_or(0,|e|e.sequence);
        let requested=visitor.open_android_upload_only_selected(&selected.selection,operation.clone()).await.map_err(fail)?;
        require(requested.status==SessionStatus::Requested && wire::is_dedicated_metadata(&requested.metadata),
            "Owned dedicated early Open status changed")?;
        observation(&actor,&original,"requested").await?;
        // Host has durably reserved original, but no external broker Open or publication yet.
        require(visitor.current_session(&requested.id).await.map_err(fail)?.is_some_and(|s|s.status==SessionStatus::Requested),
            "Owned requester opened before original broker admission")?;
        let pc_dir=pair.pair().root().join("owned-actor-effect-pc");
        let ((),())=tokio::try_join!(
            host_work(&actor,&original,&ce,broker,&requested.id,&local.account_id,&host_service.persistent_forward_instance),
            pc_transfer(pair,&visitor,&requester_service,&requested,&selected.offer,operation.clone(),cursor,&pc_dir),
        )?;
        let expected:Vec<u8>=(0..70001).map(|i|(i%251) as u8).collect();
        require(std::fs::read(host_dir.join("destination/owned-upload.bin")).map_err(fail)?==expected
            && std::fs::read(pc_dir.join("input")).map_err(fail)?==expected,"Owned independent actual destination/source bytes differ")?;
        let closed=visitor.session_operation(operation).await.map_err(fail)?.ok_or("Owned original durable operation absent")?;
        require(closed.id==requested.id && closed.status==SessionStatus::Closed,"Owned original terminal operation changed")?;
        let withdrawal=actor.withdraw_review(&original.draft,&original.grant,&original.root,&original.scope).await?;
        let settled=actor.withdrawal_status(&original.draft,&original.grant,&original.root,&original.scope).await?;
        require(withdrawal==settled && settled["offer_withdrawn"]==true
            && settled["native_admission_stopped"]==true && settled["native_sessions_joined"]==true,
            "Owned exact root withdrawal not fully joined")?;
        actor.stop_admission().await?;
        let joined=actor.join_original_owner().await?;
        let status=actor.original_join_status().await?;
        require(joined==status && joined.admission_stopped && joined.native_workers_joined
            && joined.all_acks_settled && joined.endpoint_detached,"Owned actual original actor not fully detached")?;
        eprintln!("owned dedicated actual encrypted PC and MIT Store bytes and full original owner closure verified");
        Ok(())
    }.await;
    if run.is_err() {
        // Do not fabricate an ACK or re-dispatch an uncertain effect. Close
        // exact local admission; the outer owned-runtime cleanup is checked.
        let _ = actor.stop_admission().await;
    }
    run
}

#[tokio::test]
#[ignore = "owned actual dedicated actor encrypted SDK and independent MIT subprocesses; synthetic CE owner not physical Android"]
async fn actual_dedicated_actor_encrypted_pc_to_mit_store() {
    let mut pair = OwnedMeshPair::new().expect("owned actual dedicated pair");
    let result = {
        let task = exercise(&mut pair);
        tokio::pin!(task);
        let guarded = std::future::poll_fn(|cx| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task.as_mut().poll(cx)))
            {
                Ok(value) => value,
                Err(_) => {
                    std::task::Poll::Ready(Err("Owned dedicated actual actor panicked".into()))
                }
            }
        });
        tokio::time::timeout(Duration::from_secs(180), guarded).await
    };
    eprintln!("owned dedicated actor result before cleanup: {result:?}");
    let cleanup = tokio::time::timeout(Duration::from_secs(75), pair.cleanup()).await;
    assert!(
        matches!(cleanup, Ok(Ok(()))),
        "Owned actual dedicated actor cleanup failed"
    );
    assert!(
        matches!(result, Ok(Ok(()))),
        "Owned actual dedicated actor failed: {result:?}"
    );
}

#[path = "android_upload_production_helper_tests.rs"]
mod production_helper;
