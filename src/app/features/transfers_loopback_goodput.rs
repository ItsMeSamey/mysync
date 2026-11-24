//! Opt-in measurement of the actual desktop file-send Engine. No sender loop,
//! chunk sizing, durable checkpoint, protocol ACK or receiver behavior is replaced.
//! Root binds source/artifact/compiler flags, CPU and RSS externally. These are
//! descriptive software-loopback samples, never physical-LAN or maximum rates.
use super::*;
use crate::service::loopback_goodput::{GoodputSide, OwnedGoodputPair};
use futures::FutureExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{panic::AssertUnwindSafe, path::Path, time::Instant};

const WARMUP_BYTES: u64 = 1024 * 1024;
const MEASURED_BYTES: u64 = 8 * 1024 * 1024;
const SUSTAINED_BYTES: u64 = 64 * 1024 * 1024;
const SETUP_BOUND: Duration = Duration::from_secs(90);
const SAMPLE_BOUND: Duration = Duration::from_secs(120);
const CLEANUP_BOUND: Duration = Duration::from_secs(45);

#[derive(Serialize)]
struct Sample {
    label: &'static str,
    measurement_kind: &'static str,
    transfer_id: Option<String>,
    payload_bytes: u64,
    source_sha256: Option<String>,
    verified_digest: Option<String>,
    integrity_ok: bool,
    send_dispatched_ns: Option<u64>,
    send_command_returned_ns: Option<u64>,
    offer_observed_ns: Option<u64>,
    accept_dispatched_ns: Option<u64>,
    accept_command_returned_ns: Option<u64>,
    last_noncomplete_snapshot_observed_ns: Option<u64>,
    sender_complete_observed_ns: Option<u64>,
    receiver_complete_observed_ns: Option<u64>,
    elapsed_ns: Option<u64>,
    goodput_mib_s: Option<f64>,
    phases: Vec<String>,
    errors: Vec<String>,
    destination: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stage_timings: Option<stage_observation::Stages>,
    #[serde(skip_serializing_if = "Option::is_none")]
    payload_phase: Option<stage_observation::PayloadPhase>,
}
impl Sample {
    fn new(label: &'static str, bytes: u64) -> Self {
        Self {
            label,
            measurement_kind: "whole_operation_file",
            transfer_id: None,
            payload_bytes: bytes,
            source_sha256: None,
            verified_digest: None,
            integrity_ok: false,
            send_dispatched_ns: None,
            send_command_returned_ns: None,
            offer_observed_ns: None,
            accept_dispatched_ns: None,
            accept_command_returned_ns: None,
            last_noncomplete_snapshot_observed_ns: None,
            sender_complete_observed_ns: None,
            receiver_complete_observed_ns: None,
            elapsed_ns: None,
            goodput_mib_s: None,
            phases: Vec::new(),
            errors: Vec::new(),
            destination: None,
            stage_timings: None,
            payload_phase: None,
        }
    }
}

fn elapsed_ns(origin: Instant) -> Result<u64, String> {
    u64::try_from(origin.elapsed().as_nanos()).map_err(|_| "measurement clock overflow".into())
}

fn owned_context(side: &GoodputSide, root: &Path, name: &str) -> Context {
    Context {
        account_id: side.account_id.clone(),
        generation: 1,
        endpoint: side.endpoint.clone(),
        config_dir: root.join(name),
    }
}

/// A separate file and SHA-256 implementation, outside the timed Send interval.
/// The payload is synthetic and generated incrementally; no user content is read.
fn make_source(path: &Path, bytes: u64, salt: u8) -> Result<String, String> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| error.to_string())?;
    let mut buffer = [0u8; 64 * 1024];
    let mut hasher = Sha256::new();
    let mut offset = 0u64;
    while offset < bytes {
        let count = usize::try_from((bytes - offset).min(buffer.len() as u64)).map_err(describe)?;
        for (index, value) in buffer[..count].iter_mut().enumerate() {
            let position = offset + index as u64;
            *value = (position as u8).wrapping_mul(31) ^ ((position >> 8) as u8).wrapping_add(salt);
        }
        file.write_all(&buffer[..count]).map_err(describe)?;
        hasher.update(&buffer[..count]);
        offset += count as u64;
    }
    file.sync_all().map_err(describe)?;
    Ok(hex::encode(hasher.finalize()))
}

fn verify_destination(path: &Path, bytes: u64, expected: &str) -> Result<String, String> {
    let metadata = std::fs::symlink_metadata(path).map_err(describe)?;
    if !metadata.is_file() || metadata.len() != bytes {
        return Err("committed destination type or byte length differs".into());
    }
    let mut file = File::open(path).map_err(describe)?;
    let mut buffer = [0u8; 64 * 1024];
    let mut hasher = Sha256::new();
    let mut count = 0u64;
    loop {
        let read = file.read(&mut buffer).map_err(describe)?;
        if read == 0 {
            break;
        }
        count += read as u64;
        if count > bytes {
            return Err("committed destination grew during verification".into());
        }
        hasher.update(&buffer[..read]);
    }
    let actual = hex::encode(hasher.finalize());
    if count != bytes || actual != expected {
        return Err("committed destination SHA-256 or length differs".into());
    }
    Ok(actual)
}

fn valid_snapshot(snapshot: &Snapshot) -> Result<(), String> {
    if snapshot.recovery_required {
        return Err("Engine requires recovery".into());
    }
    if let Some(error) = &snapshot.error {
        return Err(format!("Engine reported: {error}"));
    }
    Ok(())
}

async fn recipient(engine: &Engine, peer: &GoodputSide) -> Result<Recipient, String> {
    let mut snapshots = engine.0.snapshot.clone();
    let target = Target::account_device(peer.account_id.clone(), peer.device_id.clone());
    loop {
        let state = snapshots.borrow_and_update().clone();
        valid_snapshot(&state)?;
        if !state.recipients_loading {
            let matches = state
                .recipients
                .iter()
                .filter(|recipient| recipient.target == target)
                .cloned()
                .collect::<Vec<_>>();
            if matches.len() == 1 {
                return Ok(matches[0].clone());
            }
            return Err("owned peer is not one exact normal Engine recipient".into());
        }
        snapshots
            .changed()
            .await
            .map_err(|_| "Engine snapshot channel closed".to_owned())?;
    }
}

async fn offer(
    snapshots: &mut watch::Receiver<Snapshot>,
    name: &str,
    bytes: u64,
) -> Result<Transfer, String> {
    loop {
        let state = snapshots.borrow_and_update().clone();
        valid_snapshot(&state)?;
        let matches = state
            .transfers
            .iter()
            .filter(|row| row.incoming && row.name == name && row.size == bytes)
            .cloned()
            .collect::<Vec<_>>();
        if matches.len() > 1 {
            return Err("duplicate owned incoming offer".into());
        }
        if let Some(row) = matches.into_iter().next() {
            if row.phase != Phase::Offered {
                return Err("incoming offer was not awaiting explicit acceptance".into());
            }
            return Ok(row);
        }
        snapshots
            .changed()
            .await
            .map_err(|_| "receiver snapshot channel closed".to_owned())?;
    }
}

async fn sender_complete(
    snapshots: &mut watch::Receiver<Snapshot>,
    id: &str,
    origin: Instant,
    sample: &mut Sample,
) -> Result<Transfer, String> {
    loop {
        let state = snapshots.borrow_and_update().clone();
        let observed = elapsed_ns(origin)?;
        valid_snapshot(&state)?;
        if let Some(row) = state
            .transfers
            .iter()
            .find(|row| row.id == id && !row.incoming)
        {
            if row.phase == Phase::Complete {
                // A recipient ACK alone does not prove our local cleanup succeeded.
                if !row.locally_settled {
                    return Err("sender completed receipt without local settlement".into());
                }
                if row.offset != sample.payload_bytes {
                    return Err("sender Complete snapshot has incomplete byte count".into());
                }
                sample.sender_complete_observed_ns = Some(observed);
                return Ok(row.clone());
            }
            if matches!(
                row.phase,
                Phase::Failed | Phase::Cancelled | Phase::Interrupted
            ) {
                return Err(format!("sender entered {:?}", row.phase));
            }
        }
        sample.last_noncomplete_snapshot_observed_ns = Some(observed);
        snapshots
            .changed()
            .await
            .map_err(|_| "sender snapshot channel closed".to_owned())?;
    }
}

async fn receiver_complete(
    snapshots: &mut watch::Receiver<Snapshot>,
    id: &str,
) -> Result<Transfer, String> {
    loop {
        let state = snapshots.borrow_and_update().clone();
        valid_snapshot(&state)?;
        if let Some(row) = state
            .transfers
            .iter()
            .find(|row| row.id == id && row.incoming)
        {
            if row.phase == Phase::Complete {
                return Ok(row.clone());
            }
            if matches!(
                row.phase,
                Phase::Failed | Phase::Cancelled | Phase::Interrupted
            ) {
                return Err(format!("receiver entered {:?}", row.phase));
            }
        }
        snapshots
            .changed()
            .await
            .map_err(|_| "receiver snapshot channel closed".to_owned())?;
    }
}

async fn run_sample(
    source: &Engine,
    destination: &Engine,
    target: Recipient,
    root: &Path,
    sample: &mut Sample,
    salt: u8,
) -> Result<(), String> {
    let name = format!("owned-{}-{}.bin", sample.label, sample.payload_bytes);
    let input = root.join(&name);
    let receive_root = root.join(format!("receive-{}", sample.label));
    std::fs::create_dir(&receive_root).map_err(describe)?;
    let receive_root = std::fs::canonicalize(receive_root).map_err(describe)?;
    let expected = make_source(&input, sample.payload_bytes, salt)?;
    sample.source_sha256 = Some(expected.clone());
    sample.phases.push("synthetic_source_synced".into());
    let mut outgoing = source.0.snapshot.clone();
    let mut incoming = destination.0.snapshot.clone();
    let probe = stage_observation::current();
    if let Some(probe) = &probe {
        probe.begin();
    }
    let origin = Instant::now();
    sample.send_dispatched_ns = Some(0);
    source
        .command(Command::Send {
            path: input,
            recipient: target,
        })
        .await?;
    sample.send_command_returned_ns = Some(elapsed_ns(origin)?);
    sample.phases.push("normal_send_command_returned".into());
    let offered = offer(&mut incoming, &name, sample.payload_bytes).await?;
    sample.offer_observed_ns = Some(elapsed_ns(origin)?);
    sample.transfer_id = Some(offered.id.clone());
    stage_observation::arm_payload(&offered.id, origin);
    sample.accept_dispatched_ns = Some(elapsed_ns(origin)?);
    destination
        .command(Command::Accept {
            id: offered.id.clone(),
            root: receive_root.clone(),
            resume: false,
        })
        .await?;
    sample.accept_command_returned_ns = Some(elapsed_ns(origin)?);
    sample.phases.push("normal_accept_command_returned".into());
    let sent = sender_complete(&mut outgoing, &offered.id, origin, sample).await?;
    sample.elapsed_ns = sample.sender_complete_observed_ns;
    sample.payload_phase = stage_observation::finish_payload(
        sample.payload_bytes,
        sample
            .sender_complete_observed_ns
            .ok_or("Missing sender completion time")?,
    )?;
    sample
        .phases
        .push("sender_complete_after_protocol_ack".into());
    let row = receiver_complete(&mut incoming, &offered.id).await?;
    sample.receiver_complete_observed_ns = Some(elapsed_ns(origin)?);
    sample.stage_timings = probe.map(|probe| probe.finish());
    if let Some(stages) = &sample.stage_timings {
        let writes = ["receive_storage_batch_sdk", "receive_storage_single_sdk"]
            .into_iter()
            .filter_map(|name| stages.get(name))
            .collect::<Vec<_>>();
        if writes.iter().map(|row| row.bytes).sum::<u64>() != sample.payload_bytes
            || writes
                .iter()
                .any(|row| row.source_derived_successful_sync_calls != row.calls * 3)
            || !stages
                .get("session_write_chunk_ipc")
                .is_some_and(|row| row.bytes >= sample.payload_bytes)
        {
            return Err("Opt-in timings do not account for the verified payload and writes".into());
        }
    }
    if row.phase != Phase::Complete
        || row.offset != sample.payload_bytes
        || sent.size != sample.payload_bytes
    {
        return Err("both Engines must report the exact completed payload".into());
    }
    let path = row
        .destination
        .clone()
        .ok_or("committed destination path missing")?;
    if path.parent() != Some(receive_root.as_path())
        || path.file_name() != Some(std::ffi::OsStr::new(&name))
    {
        return Err("commit is outside the owned selected receive directory".into());
    }
    // Inspect the real durable sender and receiver histories; a row alone is not
    // substituted for the FileReceiver commit or the sender's saved ACK result.
    let sent_history = read_record(&source.0.root.join(format!("{}.json", offered.id)))?;
    let received_history = read_incoming(
        &destination
            .0
            .root
            .join(format!("received-{}.json", offered.id)),
    )?;
    if !sent_history.completed
        || sent_history.offer.sha256 != expected
        || received_history.state != IncomingState::Complete
        || received_history.committed.as_ref() != Some(&path)
        || received_history.binding.offer.sha256 != expected
    {
        return Err("durable transfer histories do not confirm the verified delivery".into());
    }
    let receiver =
        FileReceiver::reopen(&receive_root, &received_history.binding).map_err(describe)?;
    if receiver.checkpoint().state != ReceiveState::Committed
        || receiver.committed_path().as_ref() != Some(&path)
    {
        return Err("actual FileReceiver commit is unconfirmed".into());
    }
    sample.verified_digest = Some(verify_destination(&path, sample.payload_bytes, &expected)?);
    sample.destination = Some(path);
    sample.integrity_ok = true;
    sample
        .phases
        .push("independent_digest_and_actual_commit_verified".into());
    Ok(())
}

async fn record_sample(
    source: &Engine,
    destination: &Engine,
    target: Recipient,
    root: &Path,
    sample: &mut Sample,
    salt: u8,
) -> Result<(), String> {
    match tokio::time::timeout(
        SAMPLE_BOUND,
        run_sample(source, destination, target, root, sample, salt),
    )
    .await
    {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => {
            sample.errors.push(error.clone());
            Err(error)
        }
        Err(_) => {
            let error =
                "bounded sample deadline elapsed; Engine owners retained for normal shutdown"
                    .to_owned();
            sample.errors.push(error.clone());
            Err(error)
        }
    }
}

async fn connect_owned(
    context: Context,
    owner: &mut Option<tokio::task::JoinHandle<Result<Engine, String>>>,
) -> Result<Engine, String> {
    if owner.is_some() {
        return Err("Engine connect owner is already retained".into());
    }
    *owner = Some(tokio::spawn(stage_observation::carry(Engine::connect(
        context,
    ))));
    match tokio::time::timeout(SETUP_BOUND, owner.as_mut().expect("owned connect task")).await {
        Ok(result) => {
            owner.take();
            result.map_err(|error| format!("Engine connect task failed: {error}"))?
        }
        Err(_) => Err(
            "Engine connect deadline; original task and any resulting Engine remain retained"
                .into(),
        ),
    }
}

async fn inspect_engine(label: &str, engine: &Engine) -> Result<(bool, Vec<String>), String> {
    let mut remaining = Vec::new();
    let join = engine.0.join.lock().await;
    let worker_unjoined = join.is_some();
    if let Some(worker) = join.as_ref() {
        remaining.push(format!(
            "{label} Engine Tokio worker {}:unjoined",
            worker.id()
        ));
    }
    drop(join);
    for session in engine.0.residual.lock().await.iter() {
        remaining.push(format!("{label} residual session {session}"));
    }
    let journal = engine.0.journal.lock().await.clone();
    if let Some(journal) = journal {
        match journal.pending().await {
            Ok(intents) => {
                for intent in intents {
                    remaining.push(format!(
                        "{label} operation {}:{} transfer {}",
                        intent.handle.operation.namespace,
                        intent.handle.operation.sequence,
                        intent.transfer_id
                    ));
                }
            }
            Err(error) => remaining.push(format!(
                "{label} operation ownership inspection unavailable: {error}"
            )),
        }
        if journal.has_pending().await.unwrap_or(true) && remaining.is_empty() {
            remaining.push(format!(
                "{label} durable journal write or cleanup remains unresolved"
            ));
        }
    }
    Ok((worker_unjoined, remaining))
}

fn save_report(path: &Path, report: &Value) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(report).map_err(describe)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(describe)?;
    file.write_all(&bytes).map_err(describe)?;
    file.write_all(b"\n").map_err(describe)?;
    file.sync_all().map_err(describe)?;
    if let Some(parent) = path.parent() {
        File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(describe)?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "owned encrypted software-loopback goodput; coordinator dispatch only"]
async fn actual_file_engine_whole_operation_goodput() {
    run_file_engine_goodput(MEASURED_BYTES, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "owned opt-in diagnostic; separate from descriptive goodput"]
async fn actual_file_engine_whole_operation_stage_timings() {
    stage_observation::observed(run_file_engine_goodput(MEASURED_BYTES, false)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit owned 64 MiB encrypted loopback transfer; coordinator dispatch only"]
async fn actual_file_engine_64_mib_payload_checkpoint_goodput() {
    stage_observation::observe_payload(run_file_engine_goodput(SUSTAINED_BYTES, false)).await;
}

#[cfg(not(feature = "desktop"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "owned real IPC file page observation; coordinator dispatch only"]
async fn actual_file_engine_page_boundary_readiness() {
    run_file_engine_goodput(2 * 1024 * 1024, true).await;
}

async fn zero_wait_samples(
    client: &Client,
    trace: &crate::service::file_page_observation::Trace,
) -> Result<Value, String> {
    let mut ready = Vec::new();
    let mut empty = Vec::new();
    const PROBES: usize = 5;
    for _ in 0..PROBES {
        if let Some((cursor, session)) = trace.ready_probe_cursor() {
            let start = Instant::now();
            let events = client
                .wait_events_compact(cursor, 128, Duration::ZERO)
                .await
                .map_err(describe)?;
            let elapsed = elapsed_ns(start)?;
            if events.iter().any(|record| {
                record.sequence == cursor + 1 && matches!(&record.event, Event::SessionData { session_id, .. } if session_id == session)
            }) {
                ready.push(elapsed);
            }
        }
        // No later sequence can exist beyond this explicit empty cursor.
        let start = Instant::now();
        let events = client
            .wait_events_compact(u64::MAX, 128, Duration::ZERO)
            .await
            .map_err(describe)?;
        let elapsed = elapsed_ns(start)?;
        if !events.is_empty() {
            return Err("Zero-wait empty cursor returned events".into());
        }
        empty.push(elapsed);
    }
    Ok(json!({"ready_unavailable": PROBES - ready.len(), "ready_ns": ready, "empty_ns": empty}))
}

async fn run_file_engine_goodput(measured_bytes: u64, observe_pages: bool) {
    let mut fixture = OwnedGoodputPair::new().expect("owned retained fixture directory");
    let root = fixture.root().to_path_buf();
    let report_path = root.join("file-engine-goodput-result.json");
    eprintln!("file_engine_goodput_fixture={}", root.display());
    let setup_receipt = root.join("file-engine-goodput-started.json");
    save_report(
        &setup_receipt,
        &json!({
            "status": "STARTED_NOT_QUALIFIED", "retained_fixture_path": root,
            "payload_bytes": measured_bytes, "warmup_bytes": WARMUP_BYTES,
            "cleanup_receipt": report_path,
        }),
    )
    .expect("retain started owned fixture receipt");
    let setup_started = Instant::now();
    let mut source: Option<Engine> = None;
    let mut destination: Option<Engine> = None;
    let mut connecting: [Option<tokio::task::JoinHandle<Result<Engine, String>>>; 2] = [None, None];
    let mut stopping: [Option<tokio::task::JoinHandle<Result<(), String>>>; 2] = [None, None];
    let mut errors = Vec::<String>::new();
    let mut cleanup_errors = Vec::<String>::new();
    let mut samples = [
        Sample::new("warmup", WARMUP_BYTES),
        Sample::new("measured", measured_bytes),
    ];
    let mut route_before = Value::Null;
    let mut route_after = Value::Null;
    let mut setup_ns = None;
    let mut page_report = Value::Null;
    let mut page_capture = None;
    let measured = AssertUnwindSafe(async {
        tokio::time::timeout(SETUP_BOUND, fixture.setup())
            .await
            .map_err(|_| "owned Provider setup deadline elapsed".to_owned())??;
        let left = fixture.side(0)?;
        let right = fixture.side(1)?;
        source = Some(
            connect_owned(
                owned_context(&left, &root, "sender-config"),
                &mut connecting[0],
            )
            .await?,
        );
        destination = Some(
            connect_owned(
                owned_context(&right, &root, "receiver-config"),
                &mut connecting[1],
            )
            .await?,
        );
        let sender = source.as_ref().expect("owned sender");
        let receiver = destination.as_ref().expect("owned receiver");
        let target = tokio::time::timeout(SETUP_BOUND, recipient(sender, &right))
            .await
            .map_err(|_| "exact owned recipient deadline elapsed".to_owned())??;
        valid_snapshot(&receiver.snapshot())?;
        let metrics = fixture.client(0, APP_ID).await?;
        route_before = serde_json::to_value(metrics.connection_metrics().await.map_err(describe)?)
            .map_err(describe)?;
        setup_ns = Some(elapsed_ns(setup_started)?);
        record_sample(sender, receiver, target.clone(), &root, &mut samples[0], 17).await?;
        if observe_pages {
            page_capture = Some(crate::service::file_page_observation::Capture::begin(
                right.account_id.clone(), APP_ID.into(),
            )?);
        }
        record_sample(sender, receiver, target, &root, &mut samples[1], 29).await?;
        if let Some(capture) = page_capture.take() {
            let trace = capture.finish();
            page_report = json!({
                "scope": "owned ordinary loopback; Provider queue admission bracket under its lock versus Worker page-end flush; no extra requests while transferring; separate RPC observation",
                "summary": trace.summarize(),
            });
            let client = fixture.client(1, APP_ID).await?;
            page_report["after_transfer_ipc"] = zero_wait_samples(&client, &trace).await?;
        }
        if samples[0].transfer_id == samples[1].transfer_id {
            return Err("warmup and measured operations reused an ID".into());
        }
        route_after = serde_json::to_value(metrics.connection_metrics().await.map_err(describe)?)
            .map_err(describe)?;
        Ok::<(), String>(())
    })
    .catch_unwind()
    .await;
    match measured {
        Ok(Ok(())) => {}
        Ok(Err(error)) => errors.push(error),
        Err(_) => {
            errors.push("measurement panicked; cleanup still attempted with retained owners".into())
        }
    }
    if let Some(capture) = page_capture.take() {
        page_report =
            json!({"scope": "incomplete transfer", "summary": capture.finish().summarize()});
    }
    // Cancel only the bounded exercise future, never its Engine workers. Both
    // workers retain their real disk/session ownership through normal shutdown.
    if let Some(engine) = &source {
        engine.request_stop();
    }
    if let Some(engine) = &destination {
        engine.request_stop();
    }
    // Each shutdown task owns an Engine clone. Timing out its borrowed join
    // does not cancel the lifecycle future or discard a completed task result.
    for (index, engine) in [&source, &destination].into_iter().enumerate() {
        if let Some(engine) = engine {
            let engine = engine.clone();
            stopping[index] = Some(tokio::spawn(async move { engine.shutdown().await }));
        }
    }
    for (index, label) in ["sender", "receiver"].into_iter().enumerate() {
        if let Some(task) = stopping[index].as_mut() {
            match tokio::time::timeout(CLEANUP_BOUND, task).await {
                Ok(result) => {
                    stopping[index] = None;
                    match result {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => cleanup_errors.push(format!("{label}: {error}")),
                        Err(error) => {
                            cleanup_errors.push(format!("{label} shutdown task failed: {error}"))
                        }
                    }
                }
                Err(_) => cleanup_errors.push(format!(
                    "{label}: shutdown deadline, original task and Engine clone retained"
                )),
            }
        }
    }
    let mut engine_remaining = Vec::new();
    let mut engine_worker_unjoined = false;
    for (index, label) in ["sender", "receiver"].into_iter().enumerate() {
        if let Some(task) = connecting[index].as_ref() {
            engine_worker_unjoined = true;
            engine_remaining.push(format!(
                "{label} connect task {}:unjoined, result and any Engine retained",
                task.id()
            ));
        }
        if let Some(task) = stopping[index].as_ref() {
            engine_worker_unjoined = true;
            engine_remaining.push(format!(
                "{label} shutdown task {}:unjoined, Engine clone retained",
                task.id()
            ));
        }
    }
    for (label, engine) in [("sender", &source), ("receiver", &destination)] {
        if let Some(engine) = engine {
            match tokio::time::timeout(
                Duration::from_secs(5),
                AssertUnwindSafe(inspect_engine(label, engine)).catch_unwind(),
            )
            .await
            {
                Ok(Ok(Ok((unjoined, remaining)))) => {
                    engine_worker_unjoined |= unjoined;
                    engine_remaining.extend(remaining);
                }
                _ => {
                    engine_worker_unjoined = true;
                    engine_remaining.push(format!(
                        "{label} Engine ownership inspection did not complete"
                    ));
                }
            }
        }
    }
    if engine_worker_unjoined {
        cleanup_errors.push("Provider cleanup withheld while an Engine worker remains unjoined; all owners retained through failure receipt".into());
    } else {
        match tokio::time::timeout(
            CLEANUP_BOUND,
            AssertUnwindSafe(fixture.cleanup()).catch_unwind(),
        )
        .await
        {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(error))) => cleanup_errors.push(format!("Provider fixture: {error}")),
            Ok(Err(_)) => cleanup_errors.push(
                "Provider cleanup panicked; original owners retained where unresolved".into(),
            ),
            Err(_) => {
                cleanup_errors.push("Provider cleanup deadline; original owners retained".into())
            }
        }
    }
    let mut owned_remaining = fixture.owned_remaining();
    owned_remaining.extend(engine_remaining);
    let passed = errors.is_empty()
        && cleanup_errors.is_empty()
        && owned_remaining.is_empty()
        && samples
            .iter()
            .all(|sample| sample.integrity_ok && sample.elapsed_ns.is_some_and(|time| time > 0));
    if passed {
        for sample in &mut samples {
            sample.goodput_mib_s = sample.elapsed_ns.map(|ns| {
                sample.payload_bytes as f64 / (1024.0 * 1024.0) / (ns as f64 / 1_000_000_000.0)
            });
        }
    }
    let mut report = json!({
        "status": if passed { "DESCRIPTIVE_SOFTWARE_LOOPBACK_MEASUREMENT" }
            else if !owned_remaining.is_empty() || !cleanup_errors.is_empty() { "FAILED_UNJOINED" }
            else { "FAILED_OR_INCOMPLETE" },
        "measurement_kind": "whole_operation_file", "payload_bytes": measured_bytes, "warmup_bytes": WARMUP_BYTES,
        "topology": "owned encrypted loopback Providers, actual SDK endpoints and desktop Engines",
        "physical_lan": false, "maximum_throughput_claim": false,
        "artifact_flags": "bound externally by coordinator; release directory is not optimization evidence",
        "clock": "same monotonic process clock per sample, starting immediately before normal Send",
        "clock_includes": ["source hashing", "offer", "automatic normal Accept", "local IPC", "durable checkpoints", "final verification", "sender settlement", "snapshot scheduling"],
        "observation_note": "last noncomplete snapshot to Complete observation brackets snapshot visibility, not remote ACK time; no cross-device latency inferred",
        "product_window": { "max_inflight_chunks": 16, "preferred_chunk_bytes": PREFERRED_CHUNK_BYTES, "protocol_max_chunk_bytes": MAX_CHUNK_BYTES, "chunk_policy": "ctf1_fits_one_session_payload" },
        "setup_ns": setup_ns, "samples": samples, "routes_before": route_before, "routes_after": route_after,
        "route_counter_note": "application frame counters are not wire throughput; loopback Direct is not physical LAN",
        "errors": errors, "cleanup_errors": cleanup_errors, "owned_remaining": owned_remaining,
        "retained_fixture_path": root, "process_cpu_and_rss": "external wrapper measurement required",
        "failure_containment": "Original Engine and Provider owners stay alive through this receipt. Later isolated test-process teardown is containment only, never join proof."
    });
    if observe_pages {
        report["file_page_observation"] = page_report;
    }
    if measured_bytes == SUSTAINED_BYTES {
        report["payload_phase_note"] = json!(concat!(
            "Sender observes the first positive and final validated durable checkpoint on the same clock as Send. ",
            "Rate uses only the additional bytes between those checkpoints. It includes receiver durability, ",
            "normal ACK/IPC and scheduling, and ends before final source recheck, Finish, destination commit and Complete."
        ));
    }
    if stage_observation::current().is_some() {
        report["stage_observation"] = json!(concat!(
            "Opt-in. Stage times are sums of elapsed wall time and can overlap. ",
            "*_join includes scheduling. *_sdk measures the blocking SDK storage method. ",
            "SessionWrite IPC excludes CTF1 encode and includes SDK and Provider work. ",
            "Bytes are CTF1 encoded for IPC and file payload for storage. ",
            "Sync counts follow the current source on successful SDK storage calls. ",
            "Individual sync durations were not measured."
        ));
    }
    let saved = save_report(&report_path, &report);
    eprintln!("file_engine_goodput_report={}", report_path.display());
    if let Err(error) = &saved {
        eprintln!("report persistence failed: {error}; result={report}");
    }
    assert!(
        passed && saved.is_ok(),
        "owned file Engine measurement failed; retained report: {}",
        report_path.display()
    );
}

async fn restart_snapshot_evidence(engine: &Engine, transfer: &str) -> serde_json::Value {
    let state = engine.snapshot();
    json!({
        "recipients_loading": state.recipients_loading,
        "row_count": state.transfers.len(),
        "rows": state.transfers.iter().map(|row| json!({
            "expected_transfer": row.id == transfer,
            "phase": format!("{:?}", row.phase),
            "incoming": row.incoming,
        })).collect::<Vec<_>>(),
        "residual_session_count": engine.0.residual.lock().await.len(),
    })
}

async fn connect_restart_engine(
    context: Context,
    owner: &mut Option<tokio::task::JoinHandle<Result<Engine, String>>>,
    unknown: &mut bool,
) -> Result<Engine, String> {
    if owner.is_some() {
        return Err("original Engine connect task is still retained".into());
    }
    *owner = Some(tokio::spawn(Engine::connect(context)));
    match tokio::time::timeout(SETUP_BOUND, owner.as_mut().ok_or("connect owner missing")?).await {
        Ok(result) => {
            owner.take();
            match result {
                Ok(result) => result,
                Err(error) => {
                    *unknown = true;
                    Err(format!(
                        "Engine connect task failed with ownership unknown: {error}"
                    ))
                }
            }
        }
        Err(_) => Err("Engine connect deadline; original task retained".into()),
    }
}

async fn stop_restart_engines(
    engines: &[Option<Engine>; 2],
    stopping: &mut [Option<tokio::task::JoinHandle<Result<(), String>>>; 2],
    stopped: &mut [bool; 2],
    unknown_shutdown: &mut bool,
    errors: &mut Vec<String>,
) {
    for engine in engines.iter().flatten() {
        engine.request_stop();
    }
    for index in 0..2 {
        if !stopped[index]
            && stopping[index].is_none()
            && let Some(engine) = &engines[index]
        {
            let engine = engine.clone();
            stopping[index] = Some(tokio::spawn(async move { engine.shutdown().await }));
        }
    }
    for index in 0..2 {
        if let Some(task) = stopping[index].as_mut() {
            match tokio::time::timeout(CLEANUP_BOUND, task).await {
                Ok(result) => {
                    stopping[index] = None;
                    stopped[index] = true;
                    match result {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => errors.push(format!("Engine {index}: {error}")),
                        Err(error) => {
                            *unknown_shutdown = true;
                            errors.push(format!("Engine {index} shutdown task: {error}"));
                        }
                    }
                }
                Err(_) => errors.push(format!(
                    "Engine {index} shutdown deadline; original task retained"
                )),
            }
        }
    }
}

fn read_restart_checkpoint(
    root: &Path,
    binding: &TransferBinding,
) -> Result<
    (
        centeral_sdk::file_transfer::ReceiveJournal,
        Option<String>,
        Vec<u8>,
    ),
    String,
> {
    // Inspection must not call FileReceiver::reopen: that API can repair/truncate
    // storage. Only the ordinary production Resume/re-offer/Accept path owns recovery.
    let path = root
        .join(format!(".centeral-transfer-{}", binding.offer.id))
        .join("journal.json");
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(describe)?
        .take((centeral_sdk::file_transfer::MAX_JOURNAL_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(describe)?;
    if bytes.len() > centeral_sdk::file_transfer::MAX_JOURNAL_BYTES {
        return Err("saved receiver journal exceeds its existing bound".into());
    }
    let stored: Value = serde_json::from_slice(&bytes).map_err(describe)?;
    let receive: centeral_sdk::file_transfer::ReceiveJournal =
        serde_json::from_value(stored["receive"].clone()).map_err(describe)?;
    receive.validate().map_err(describe)?;
    let commit_name: Option<String> =
        serde_json::from_value(stored["commit_name"].clone()).map_err(describe)?;
    if stored["version"] != 1 || receive.binding != *binding {
        return Err("saved receiver journal binding changed".into());
    }
    Ok((receive, commit_name, bytes))
}

fn verify_prefix(source: &Path, partial: &Path, bytes: u64) -> Result<(), String> {
    let mut left = File::open(source).map_err(describe)?;
    let mut right = File::open(partial).map_err(describe)?;
    let mut a = [0u8; 64 * 1024];
    let mut b = [0u8; 64 * 1024];
    let mut remaining = bytes;
    while remaining != 0 {
        let count = usize::try_from(remaining.min(a.len() as u64)).map_err(describe)?;
        left.read_exact(&mut a[..count]).map_err(describe)?;
        right.read_exact(&mut b[..count]).map_err(describe)?;
        if a[..count] != b[..count] {
            return Err("actual durable prefix bytes differ".into());
        }
        remaining -= count as u64;
    }
    Ok(())
}

async fn event_tail(client: &Client, mut after: u64) -> Result<(u64, Vec<EventRecord>), String> {
    let mut collected = Vec::new();
    // One owned transfer, bounded non-consuming reads; never clear event history.
    for _ in 0..32 {
        let events = client.poll_events(after, 128).await.map_err(describe)?;
        if events.is_empty() {
            return Ok((after, collected));
        }
        for event in events {
            if event.sequence <= after {
                return Err("event cursor did not advance".into());
            }
            after = event.sequence;
            collected.push(event);
        }
    }
    Err("owned transfer event evidence exceeds bounded inspection".into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "owned real Engines: durable partial stop, same-state reopen and resume; coordinator only"]
async fn actual_file_engine_restart_resumes_durable_prefix() {
    run_file_restart_resumes_durable_prefix(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "owned normal Provider close/reopen with retained transfer history; coordinator only"]
async fn actual_file_provider_restart_resumes_durable_prefix() {
    run_file_restart_resumes_durable_prefix(true).await;
}

async fn run_file_restart_resumes_durable_prefix(restart_providers: bool) {
    let mut fixture = OwnedGoodputPair::new().expect("owned retained fixture directory");
    let root = fixture.root().to_path_buf();
    let report_name = if restart_providers {
        "file-provider-restart"
    } else {
        "file-engine-restart"
    };
    let report_path = root.join(format!("{report_name}-result.json"));
    save_report(
        &root.join(format!("{report_name}-started.json")),
        &json!({
            "status": "STARTED_NOT_QUALIFIED", "retained_fixture_path": root,
            "payload_bytes": MEASURED_BYTES, "cleanup_receipt": report_path,
        }),
    )
    .expect("retain started receipt");
    eprintln!("file_engine_restart_fixture={}", root.display());
    let mut engines: [Option<Engine>; 2] = [None, None];
    let mut connecting: [Option<tokio::task::JoinHandle<Result<Engine, String>>>; 2] = [None, None];
    let mut stopping: [Option<tokio::task::JoinHandle<Result<(), String>>>; 2] = [None, None];
    let mut stopped = [false; 2];
    let mut errors = Vec::<String>::new();
    let mut cleanup_errors = Vec::<String>::new();
    let mut evidence = json!({"stage": "setup"});
    let mut unknown_connect = false;
    let mut unknown_shutdown = false;
    let exercise = AssertUnwindSafe(async {
        tokio::time::timeout(SETUP_BOUND, fixture.setup())
            .await
            .map_err(|_| "owned Provider setup deadline")??;
        let left = fixture.side(0)?;
        let mut right = fixture.side(1)?;
        let mut contexts = [
            owned_context(&left, &root, "restart-sender"),
            owned_context(&right, &root, "restart-receiver"),
        ];
        for index in 0..2 {
            engines[index] = Some(
                connect_restart_engine(
                    contexts[index].clone(),
                    &mut connecting[index],
                    &mut unknown_connect,
                )
                .await?,
            );
        }
        let sender = engines[0].as_ref().ok_or("sender missing")?;
        let receiver = engines[1].as_ref().ok_or("receiver missing")?;
        let target = recipient(sender, &right).await?;
        let input = root.join("owned-restart.bin");
        let receive_root = root.join("restart-destination");
        std::fs::create_dir(&receive_root).map_err(describe)?;
        let expected = make_source(&input, MEASURED_BYTES, 41)?;
        let mut incoming = receiver.0.snapshot.clone();
        sender
            .command(Command::Send {
                path: input.clone(),
                recipient: target,
            })
            .await?;
        let offered = offer(&mut incoming, "owned-restart.bin", MEASURED_BYTES).await?;
        evidence["transfer_id"] = json!(offered.id);
        let original_sessions = sender.0.residual.lock().await.clone();
        if original_sessions.len() != 1 {
            return Err("expected one original owned sender session".into());
        }
        evidence["original_session"] = json!(original_sessions[0]);
        evidence["stage"] = json!("initial_accept");
        receiver
            .command(Command::Accept {
                id: offered.id.clone(),
                root: receive_root.clone(),
                resume: false,
            })
            .await?;
        evidence["stage"] = json!("await_partial_prefix");
        let observed_prefix = loop {
            let state = incoming.borrow_and_update().clone();
            valid_snapshot(&state)?;
            let rows = state
                .transfers
                .iter()
                .filter(|r| r.incoming && r.id == offered.id)
                .collect::<Vec<_>>();
            if rows.len() != 1 {
                return Err("original receiving row changed".into());
            }
            let row = rows[0];
            if row.phase == Phase::Receiving && row.offset > 0 && row.offset < MEASURED_BYTES {
                // No await between the real partial observation and both Stop signals.
                sender.request_stop();
                receiver.request_stop();
                break row.offset;
            }
            if matches!(
                row.phase,
                Phase::Complete | Phase::Failed | Phase::Cancelled | Phase::Interrupted
            ) {
                return Err("interruption boundary not exercised before terminal state".into());
            }
            incoming
                .changed()
                .await
                .map_err(|_| "receiver observation closed")?;
        };
        evidence["observed_prefix"] = json!(observed_prefix);
        evidence["stage"] = json!("original_shutdown");
        stop_restart_engines(
            &engines,
            &mut stopping,
            &mut stopped,
            &mut unknown_shutdown,
            &mut cleanup_errors,
        )
        .await;
        if !cleanup_errors.is_empty() {
            return Err("original Engine shutdown failed".into());
        }
        for engine in engines.iter().flatten() {
            let (unjoined, remaining) = inspect_engine("original", engine).await?;
            if unjoined || !remaining.is_empty() {
                return Err("original Engine work remains owned".into());
            }
        }
        evidence["original_engines_joined"] = json!(true);
        let sender_root = engines[0].as_ref().ok_or("sender missing")?.0.root.clone();
        let receiver_root = engines[1]
            .as_ref()
            .ok_or("receiver missing")?
            .0
            .root
            .clone();
        let sent_before = read_record(&sender_root.join(format!("{}.json", offered.id)))?;
        let received_before =
            read_incoming(&receiver_root.join(format!("received-{}.json", offered.id)))?;
        if sent_before.completed
            || sent_before.cancelled
            || received_before.terminal()
            || sent_before.offer != received_before.binding.offer
            || received_before.root.as_ref() != Some(&receive_root)
        {
            return Err("stopped original histories are not the same resumable transfer".into());
        }
        let (checkpoint, commit_name, journal_bytes) =
            read_restart_checkpoint(&receive_root, &received_before.binding)?;
        if checkpoint.state != ReceiveState::Receiving
            || commit_name.is_some()
            || checkpoint.next_offset == 0
            || checkpoint.next_offset >= MEASURED_BYTES
        {
            return Err(
                "interruption boundary not exercised: exact nonterminal durable prefix required"
                    .into(),
            );
        }
        if checkpoint.next_offset < observed_prefix {
            return Err("durable prefix regressed behind observed progress".into());
        }
        let partial = receive_root
            .join(format!(".centeral-transfer-{}", offered.id))
            .join("payload.partial");
        verify_prefix(&input, &partial, checkpoint.next_offset)?;
        evidence["stopped_durable_prefix"] = json!(checkpoint.next_offset);
        evidence["prefix_bytes_match"] = json!(true);
        // Successful shutdown/join precedes dropping every Engine clone and its history lock.
        drop(incoming);
        engines = [None, None];
        stopped = [false; 2];
        let history_paths = [
            sender_root.join(format!("{}.json", offered.id)),
            receiver_root.join(format!("received-{}.json", offered.id)),
        ];
        let histories_before_reopen = if restart_providers {
            Some([
                std::fs::read(&history_paths[0]).map_err(describe)?,
                std::fs::read(&history_paths[1]).map_err(describe)?,
            ])
        } else {
            None
        };
        if let Some(histories_before_reopen) = &histories_before_reopen {
            evidence["stage"] = json!("original_provider_shutdown");
            fixture.cleanup().await?;
            if !fixture.owned_remaining().is_empty() {
                return Err("original Provider work remains owned before reopen".into());
            }
            evidence["original_providers_joined"] = json!(true);
            evidence["stage"] = json!("reopen_original_providers");
            // Reopen the same temporary profiles through the existing ordinary
            // owner, preserving trust and joining every original endpoint first.
            fixture.reopen_configuration(true).await?;
            let reopened = [fixture.side(0)?, fixture.side(1)?];
            for index in 0..2 {
                if reopened[index].account_id != contexts[index].account_id
                    || reopened[index].device_id != [&left, &right][index].device_id
                    || reopened[index].endpoint.token == contexts[index].endpoint.token
                {
                    return Err(
                        "reopened Provider identity or fresh endpoint binding differs".into(),
                    );
                }
                contexts[index].endpoint = reopened[index].endpoint.clone();
                contexts[index].generation = contexts[index]
                    .generation
                    .checked_add(1)
                    .ok_or("owned context generation exhausted")?;
            }
            right = reopened[1].clone();
            if std::fs::read(&history_paths[0]).map_err(describe)? != histories_before_reopen[0]
                || std::fs::read(&history_paths[1]).map_err(describe)? != histories_before_reopen[1]
                || read_restart_checkpoint(&receive_root, &received_before.binding)?.2
                    != journal_bytes
            {
                return Err(
                    "Provider reopen changed retained transfer history or checkpoint".into(),
                );
            }
            verify_prefix(&input, &partial, checkpoint.next_offset)?;
            evidence["provider_reopen_preserved_histories"] = json!(true);
            evidence["fresh_context_generations"] =
                json!(contexts.each_ref().map(|context| context.generation));
            evidence["fresh_ipc_endpoints"] = json!(true);
        }
        evidence["stage"] = json!("reopen_engines");
        for index in 0..2 {
            engines[index] = Some(
                connect_restart_engine(
                    contexts[index].clone(),
                    &mut connecting[index],
                    &mut unknown_connect,
                )
                .await?,
            );
        }
        let sender = engines[0].as_ref().ok_or("reopened sender missing")?;
        let receiver = engines[1].as_ref().ok_or("reopened receiver missing")?;
        evidence["reopened_before_readiness"] = json!([
            restart_snapshot_evidence(sender, &offered.id).await,
            restart_snapshot_evidence(receiver, &offered.id).await,
        ]);
        recipient(sender, &right).await?;
        // connect returns before the worker publishes its restored history.
        // Observe both initial refreshes before checking the retained rows;
        // never wait for the Interrupted/no-session assertions to become true.
        recipient(receiver, &left).await?;
        evidence["reopened_after_readiness"] = json!([
            restart_snapshot_evidence(sender, &offered.id).await,
            restart_snapshot_evidence(receiver, &offered.id).await,
        ]);
        if read_restart_checkpoint(&receive_root, &received_before.binding)?.2 != journal_bytes {
            return Err(
                "Engine startup changed the receiver checkpoint before public Resume".into(),
            );
        }
        if let Some(histories_before_reopen) = &histories_before_reopen {
            if std::fs::read(&history_paths[0]).map_err(describe)? != histories_before_reopen[0]
                || std::fs::read(&history_paths[1]).map_err(describe)? != histories_before_reopen[1]
            {
                return Err(
                    "Engine startup changed retained history before explicit Resume".into(),
                );
            }
            for engine in [sender, receiver] {
                let state = engine.snapshot();
                valid_snapshot(&state)?;
                if state.transfers.len() != 1
                    || state.transfers[0].id != offered.id
                    || state.transfers[0].phase != Phase::Interrupted
                    || !engine.0.residual.lock().await.is_empty()
                {
                    return Err(
                        "Provider restart automatically resumed or changed the retained transfer"
                            .into(),
                    );
                }
            }
            evidence["explicit_resume_required"] = json!(true);
        }
        let metrics = fixture.client(0, APP_ID).await?;
        let (before_resume, _) = event_tail(&metrics, 0).await?;
        let mut incoming = receiver.0.snapshot.clone();
        let mut outgoing = sender.0.snapshot.clone();
        evidence["stage"] = json!("public_resume");
        sender.command(Command::Resume(offered.id.clone())).await?;
        evidence["resume_command_returned"] = json!(true);
        let resumed_sessions = sender.0.residual.lock().await.clone();
        if resumed_sessions.len() != 1 || resumed_sessions == original_sessions {
            return Err("Resume did not admit one different owned session".into());
        }
        evidence["resumed_session"] = json!(resumed_sessions[0]);
        evidence["stage"] = json!("await_resumed_offer");
        // A reopened receiver initially displays its retained Interrupted row.
        // Wait for the new ordinary offer; do not admit a replacement transfer.
        loop {
            let state = incoming.borrow_and_update().clone();
            valid_snapshot(&state)?;
            if state.transfers.len() > 1 {
                return Err("duplicate resumed incoming row".into());
            }
            if let Some(row) = state.transfers.first() {
                if !row.incoming
                    || row.id != offered.id
                    || row.name != "owned-restart.bin"
                    || row.size != MEASURED_BYTES
                {
                    return Err("resumed incoming identity changed".into());
                }
                match row.phase {
                    Phase::Offered => break,
                    Phase::Interrupted => {}
                    _ => {
                        return Err(
                            "resumed offer reached an unexpected state before acceptance".into(),
                        );
                    }
                }
            }
            incoming
                .changed()
                .await
                .map_err(|_| "resumed receiver observation closed")?;
        }
        if read_record(&sender_root.join(format!("{}.json", offered.id)))?.offer
            != sent_before.offer
        {
            return Err("Resume changed the original transfer identity or offer".into());
        }
        evidence["receiver_sessions_before_accept"] =
            json!(receiver.0.residual.lock().await.clone());
        evidence["stage"] = json!("resumed_accept");
        receiver
            .command(Command::Accept {
                id: offered.id.clone(),
                root: receive_root.clone(),
                resume: true,
            })
            .await?;
        evidence["resume_accept_returned"] = json!(true);
        evidence["stage"] = json!("await_resumed_completion");
        let mut completion = Sample::new("restart_correctness_only", MEASURED_BYTES);
        let sent =
            sender_complete(&mut outgoing, &offered.id, Instant::now(), &mut completion).await?;
        let received = receiver_complete(&mut incoming, &offered.id).await?;
        let destination = received
            .destination
            .as_ref()
            .ok_or("committed destination missing")?;
        if destination != &receive_root.join("owned-restart.bin")
            || sent.offset != MEASURED_BYTES
            || received.offset != MEASURED_BYTES
        {
            return Err("resumed completion changed destination or length".into());
        }
        verify_destination(destination, MEASURED_BYTES, &expected)?;
        let files = std::fs::read_dir(&receive_root)
            .map_err(describe)?
            .map(|entry| {
                entry.map_err(describe).and_then(|entry| {
                    Ok((entry.path(), entry.file_type().map_err(describe)?.is_file()))
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let committed_files = files
            .into_iter()
            .filter_map(|(path, file)| file.then_some(path))
            .collect::<Vec<_>>();
        if committed_files != [destination.clone()] {
            return Err("more than one committed destination exists".into());
        }
        let sent_path = sender_root.join(format!("{}.json", offered.id));
        let received_path = receiver_root.join(format!("received-{}.json", offered.id));
        let sent_final = read_record(&sent_path)?;
        let received_final = read_incoming(&received_path)?;
        if !sent_final.completed
            || sent_final.cancelled
            || sent_final.offer != sent_before.offer
            || received_final.state != IncomingState::Complete
            || received_final.binding != received_before.binding
            || received_final.committed.as_ref() != Some(destination)
        {
            return Err("durable resumed completion differs from original binding".into());
        }
        let (committed, commit_name, _) =
            read_restart_checkpoint(&receive_root, &received_final.binding)?;
        if committed.state != ReceiveState::Committed
            || committed.next_offset != MEASURED_BYTES
            || commit_name.as_deref() != Some("owned-restart.bin")
        {
            return Err("real receiver commit is unconfirmed".into());
        }
        let (_, events) = event_tail(&metrics, before_resume).await?;
        let mut decoder = TransferFrameDecoder::default();
        let mut first_checkpoint = None;
        let mut complete_frames = 0;
        for event in events {
            if let Event::SessionData {
                session_id,
                payload,
            } = event.event
                && session_id == resumed_sessions[0]
            {
                for frame in decoder.push(&payload).map_err(describe)? {
                    match frame {
                        TransferFrame::Checkpoint { next_offset } => {
                            first_checkpoint.get_or_insert(next_offset);
                        }
                        TransferFrame::Complete => complete_frames += 1,
                        _ => return Err("unexpected receiver frame in resumed evidence".into()),
                    }
                }
            }
        }
        if first_checkpoint != Some(checkpoint.next_offset) || complete_frames != 1 {
            return Err("actual resumed checkpoint or single completion frame differs".into());
        }
        evidence["resumed_initial_checkpoint"] = json!(first_checkpoint);
        evidence["new_session_same_transfer"] = json!(true);
        evidence["complete_frames"] = json!(complete_frames);
        let histories_before = [
            std::fs::read(&sent_path).map_err(describe)?,
            std::fs::read(&received_path).map_err(describe)?,
        ];
        evidence["stage"] = json!("terminal_resume_rejection");
        let rejected = sender.command(Command::Resume(offered.id.clone())).await;
        if rejected.as_ref().err().map(String::as_str) != Some("This transfer has already finished")
            || !sender.0.residual.lock().await.is_empty()
            || std::fs::read(&sent_path).map_err(describe)? != histories_before[0]
            || std::fs::read(&received_path).map_err(describe)? != histories_before[1]
        {
            return Err("terminal Resume was not rejected without another transfer".into());
        }
        let journal = sender
            .0
            .journal
            .lock()
            .await
            .clone()
            .ok_or("sender operation journal unavailable")?;
        if journal.has_pending().await.map_err(describe)? {
            return Err("terminal Resume left a pending operation before shutdown".into());
        }
        evidence["terminal_resume_no_pending_operation"] = json!(true);
        for engine in [sender, receiver] {
            let state = engine.snapshot();
            if state.transfers.len() != 1
                || state.transfers[0].id != offered.id
                || state.transfers[0].phase != Phase::Complete
            {
                return Err("duplicate or changed completed transfer row".into());
            }
        }
        verify_destination(destination, MEASURED_BYTES, &expected)?;
        evidence["terminal_resume_rejected"] = json!(true);
        evidence["integrity_ok"] = json!(true);
        evidence["source_sha256"] = json!(expected);
        evidence["stage"] = json!("exercise_complete");
        Ok::<(), String>(())
    });
    match tokio::time::timeout(Duration::from_secs(240), exercise.catch_unwind()).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(error))) => errors.push(error),
        Ok(Err(_)) => {
            errors.push("restart exercise panicked; original owners retained for cleanup".into())
        }
        Err(_) => {
            errors.push("restart exercise deadline; original owners retained for cleanup".into())
        }
    }
    // A timed-out connect keeps its original task/result; never reconnect over it.
    for index in 0..2 {
        if let Some(task) = connecting[index].as_mut() {
            match tokio::time::timeout(CLEANUP_BOUND, task).await {
                Ok(result) => {
                    connecting[index] = None;
                    match result {
                        Ok(Ok(engine)) => engines[index] = Some(engine),
                        Ok(Err(error)) => cleanup_errors.push(format!("connect {index}: {error}")),
                        Err(error) => {
                            unknown_connect = true;
                            cleanup_errors.push(format!("connect {index} panicked: {error}"));
                        }
                    }
                }
                Err(_) => {
                    cleanup_errors.push(format!("connect {index} still pending; task retained"))
                }
            }
        }
    }
    stop_restart_engines(
        &engines,
        &mut stopping,
        &mut stopped,
        &mut unknown_shutdown,
        &mut cleanup_errors,
    )
    .await;
    let mut remaining = Vec::new();
    for engine in engines.iter().flatten() {
        let inspection = AssertUnwindSafe(async {
            let (unjoined, mut owners) = inspect_engine("restart", engine).await?;
            if let Some(error) = engine.0.join_failure.lock().await.as_ref() {
                owners.push(format!(
                    "Engine worker join failed; ownership unresolved: {error}"
                ));
            }
            Ok::<_, String>((unjoined, owners))
        });
        match tokio::time::timeout(CLEANUP_BOUND, inspection.catch_unwind()).await {
            Ok(Ok(Ok((unjoined, owners)))) => {
                if unjoined {
                    remaining.push("Engine worker unjoined".into());
                }
                remaining.extend(owners);
            }
            _ => remaining.push("Engine ownership inspection unavailable".into()),
        }
    }
    if unknown_connect
        || unknown_shutdown
        || connecting.iter().any(Option::is_some)
        || stopping.iter().any(Option::is_some)
    {
        remaining.push("original connect or shutdown owner unresolved".into());
    }
    if remaining.is_empty() {
        match tokio::time::timeout(
            CLEANUP_BOUND,
            AssertUnwindSafe(fixture.cleanup()).catch_unwind(),
        )
        .await
        {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(error))) => cleanup_errors.push(error),
            Ok(Err(_)) => cleanup_errors.push("Provider cleanup panicked".into()),
            Err(_) => {
                cleanup_errors.push("Provider cleanup deadline; original owners retained".into())
            }
        }
    }
    remaining.extend(fixture.owned_remaining());
    let passed = errors.is_empty()
        && cleanup_errors.is_empty()
        && remaining.is_empty()
        && evidence["integrity_ok"] == true;
    let report = json!({
        "status": if !passed { "FAILED_OR_INCOMPLETE" } else if restart_providers {
            "REAL_PROVIDER_RESTART_RESUME_PASSED"
        } else { "REAL_ENGINE_RESTART_RESUME_PASSED" },
        "scope": if restart_providers {
            "Normal owned Provider/IPC/network close and same-profile reopen within one process; no process kill, UI or physical LAN"
        } else { "Engine-state restart on the same two owned loopback Providers; no process kill or Provider restart" },
        "payload_bytes": MEASURED_BYTES, "evidence": evidence, "errors": errors,
        "cleanup_errors": cleanup_errors, "owned_remaining": remaining,
        "unknown_connect": unknown_connect, "unknown_shutdown": unknown_shutdown,
        "physical_lan": false, "goodput_measurement": false,
        "retained_fixture_path": root, "retry_or_replacement_transfer": false,
    });
    let saved = save_report(&report_path, &report);
    eprintln!("file_engine_restart_report={}", report_path.display());
    if let Err(error) = &saved {
        eprintln!("report persistence failed: {error}; result={report}");
    }
    if !remaining.is_empty() {
        // Process containment is not proof of join: retain original owners for reconciliation.
        std::future::pending::<()>().await;
    }
    assert!(
        passed && saved.is_ok(),
        "real Engine restart/resume failed: {}",
        report_path.display()
    );
}

// Separate from the two-Provider loopback experiment: one externally admitted
// production sender, with Android accepting through its ordinary SAF UI.
#[cfg(all(target_os = "linux", feature = "qa-app-id"))]
mod external_android {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};

    const BYTES: u64 = 2 * 1024 * 1024 + 257;
    const SHA: &str = "86257af0e43affd956f91fdbfe5a5e534172fae396f829332e92f7765b3e2f8a";

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Admission {
        version: u32,
        selected: bool,
        endpoint_path: PathBuf,
        endpoint_sha256: String,
        provider_pid: u32,
        provider_birth_ticks: u64,
        local_account: String,
        local_device: String,
        peer_account: String,
        peer_device: String,
        context_generation: u64,
        fixture_root: PathBuf,
        basename: String,
        // The native owner verifies actual source/artifacts/profiles/phone custody
        // before publishing this immutable, public admission receipt.
        owner_receipt: PathBuf,
        owner_receipt_sha256: String,
        app_registration_before: Option<centeral_sdk::app_unregister::AppRegistrationBinding>,
        operation_bound_seconds: u64,
    }

    fn is_hex(value: &str, len: usize) -> bool {
        value.len() == len
            && value
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    }

    fn bounded_file(path: &Path, maximum: u64) -> Result<Vec<u8>, String> {
        let before =
            std::fs::symlink_metadata(path).map_err(|_| "selected file metadata unavailable")?;
        if !before.is_file() || before.len() > maximum {
            return Err("selected input is not a bounded regular file".into());
        }
        let file = File::open(path).map_err(|_| "selected file open failed")?;
        let opened = file
            .metadata()
            .map_err(|_| "selected descriptor metadata failed")?;
        let identity = |m: &std::fs::Metadata| {
            (
                m.dev(),
                m.ino(),
                m.len(),
                m.mtime(),
                m.mtime_nsec(),
                m.ctime(),
                m.ctime_nsec(),
            )
        };
        if identity(&before) != identity(&opened) {
            return Err("selected input changed before open".into());
        }
        let mut bytes = Vec::new();
        (&file)
            .take(maximum + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "selected input read failed")?;
        let after = file
            .metadata()
            .map_err(|_| "selected descriptor recheck failed")?;
        if bytes.len() as u64 != opened.len() || identity(&opened) != identity(&after) {
            return Err("selected input changed during read".into());
        }
        Ok(bytes)
    }

    impl Admission {
        fn validate(&self) -> Result<(), String> {
            if self.version != 1
                || !self.selected
                || APP_ID != "com.smallthingz.centeral.files.qa"
                || self.provider_pid == 0
                || self.provider_birth_ticks == 0
                || self.context_generation == 0
                || !(30..=600).contains(&self.operation_bound_seconds)
                || [
                    &self.local_account,
                    &self.local_device,
                    &self.peer_account,
                    &self.peer_device,
                    &self.endpoint_sha256,
                    &self.owner_receipt_sha256,
                ]
                .iter()
                .any(|s| !is_hex(s, 64))
                || self.local_account == self.peer_account
                || self.local_device == self.peer_device
                || !self.endpoint_path.is_absolute()
                || !self.owner_receipt.is_absolute()
                || !self.fixture_root.is_absolute()
                || self.fixture_root.exists()
                || !self.basename.starts_with("centeral-qa-transfer-")
                || !self.basename.ends_with(".bin")
                || self.basename.len() > 128
                || !self
                    .basename
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
            {
                return Err("invalid external Android transfer admission".into());
            }
            let parent = self.fixture_root.parent().ok_or("fixture parent missing")?;
            if std::fs::canonicalize(parent).map_err(|_| "fixture parent unavailable")? != parent {
                return Err(
                    "fixture parent must be an already selected canonical directory".into(),
                );
            }
            self.guard().map(|_| ())
        }

        fn guard(&self) -> Result<centeral_sdk::Endpoint, String> {
            let proc = std::fs::read_to_string(format!("/proc/{}/stat", self.provider_pid))
                .map_err(|_| "selected Provider generation unavailable")?;
            let fields = proc
                .rsplit_once(')')
                .ok_or("invalid Provider generation record")?
                .1;
            let birth = fields
                .split_whitespace()
                .nth(19)
                .and_then(|s| s.parse::<u64>().ok());
            if birth != Some(self.provider_birth_ticks) {
                return Err("selected Provider generation changed".into());
            }
            let receipt = bounded_file(&self.owner_receipt, 1024 * 1024)?;
            if hex::encode(Sha256::digest(&receipt)) != self.owner_receipt_sha256 {
                return Err("external owner admission receipt changed".into());
            }
            let bytes = bounded_file(&self.endpoint_path, 64 * 1024)?;
            if hex::encode(Sha256::digest(&bytes)) != self.endpoint_sha256 {
                return Err("selected endpoint generation changed".into());
            }
            let endpoint: centeral_sdk::Endpoint =
                serde_json::from_slice(&bytes).map_err(|_| "selected endpoint is invalid")?;
            if endpoint.port == 0 || endpoint.token.is_empty() {
                return Err("selected endpoint is incomplete".into());
            }
            Ok(endpoint)
        }
    }

    fn generated_source(path: &Path) -> Result<(), String> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|_| "fresh generated source creation failed")?;
        let mut digest = Sha256::new();
        let mut offset = 0u64;
        let mut bytes = [0u8; 64 * 1024];
        while offset < BYTES {
            let count = (BYTES - offset).min(bytes.len() as u64) as usize;
            for (index, byte) in bytes[..count].iter_mut().enumerate() {
                let n = offset + index as u64;
                *byte = ((n.wrapping_mul(131) ^ (n >> 7) ^ 0x5a) & 255) as u8;
            }
            file.write_all(&bytes[..count])
                .map_err(|_| "generated source write failed")?;
            digest.update(&bytes[..count]);
            offset += count as u64;
        }
        file.sync_all()
            .map_err(|_| "generated source sync failed")?;
        if hex::encode(digest.finalize()) != SHA {
            return Err("generated source digest differs".into());
        }
        Ok(())
    }

    async fn exact_recipient(engine: &Engine, target: &Target) -> Result<Recipient, String> {
        let mut snapshots = engine.0.snapshot.clone();
        loop {
            let state = snapshots.borrow_and_update().clone();
            valid_snapshot(&state)
                .map_err(|_| "sender snapshot unavailable or requires recovery")?;
            if !state.recipients_loading {
                let matches = state
                    .recipients
                    .iter()
                    .filter(|r| &r.target == target)
                    .cloned()
                    .collect::<Vec<_>>();
                return match matches.as_slice() {
                    [recipient] => Ok(recipient.clone()),
                    _ => Err("selected peer is not one exact production recipient".into()),
                };
            }
            snapshots
                .changed()
                .await
                .map_err(|_| "sender snapshot channel closed")?;
        }
    }

    async fn preconnect_history(client: &Client, admission: &Admission) -> Result<u64, String> {
        let registration = client
            .app_registration_binding()
            .await
            .map_err(|_| "public Files registration observation failed")?;
        if registration != admission.app_registration_before {
            return Err("selected Files registration changed before connect".into());
        }
        let mut cursor = 0;
        for _ in 0..40 {
            let records = client
                .poll_events(cursor, 256)
                .await
                .map_err(|_| "read-only Files event admission failed")?;
            if records.is_empty() {
                if client
                    .app_registration_binding()
                    .await
                    .map_err(|_| "Files registration recheck failed")?
                    != registration
                {
                    return Err("Files registration changed during event admission".into());
                }
                return Ok(cursor);
            }
            for record in records {
                if record.sequence <= cursor {
                    return Err("Files event admission sequence did not advance".into());
                }
                cursor = record.sequence;
                if matches!(
                    record.event,
                    Event::SessionRequested(_)
                        | Event::SessionChanged(_)
                        | Event::SessionData { .. }
                        | Event::SessionDatagram { .. }
                ) {
                    return Err("existing session event history forbids fresh Engine attachment; preserve it".into());
                }
            }
        }
        Err("Files event admission exceeded its finite observation bound".into())
    }

    async fn observe_routes(client: &Client) -> Value {
        match tokio::time::timeout(Duration::from_secs(5), client.connection_metrics()).await {
            Ok(Ok(metrics)) => serde_json::to_value(metrics).unwrap_or(Value::Null),
            _ => json!({ "unavailable": true, "scope": "optional public path observation" }),
        }
    }

    fn matching_record(
        engine: &Engine,
        row: &Transfer,
        target: &Target,
        source: &Path,
        admission: &Admission,
        terminal: bool,
    ) -> Result<(), String> {
        if !is_hex(&row.id, 32)
            || row.incoming
            || row.name != admission.basename
            || row.size != BYTES
        {
            return Err("new outgoing row does not match the selected fixture".into());
        }
        let bytes = bounded_file(&engine.0.root.join(format!("{}.json", row.id)), 16 * 1024)?;
        let record: Outgoing =
            serde_json::from_slice(&bytes).map_err(|_| "outgoing record is invalid")?;
        record
            .offer
            .validate()
            .map_err(|_| "outgoing offer is invalid")?;
        if record.offer.id != row.id
            || record.offer.file_name != admission.basename
            || record.offer.size != BYTES
            || record.offer.sha256 != SHA
            || record.path != source
            || &record.target != target
            || record.cancelled
        {
            return Err("durable outgoing offer/source/target differs".into());
        }
        let expected = (
            admission.peer_account.clone(),
            admission.peer_device.clone(),
        );
        if record.peer.as_ref().is_some_and(|peer| peer != &expected)
            || row.peer_identity.as_ref().is_some_and(|peer| {
                peer.account_id != admission.peer_account || peer.device_id != admission.peer_device
            })
            || (terminal
                && (!record.completed
                    || record.peer.as_ref() != Some(&expected)
                    || row.peer_identity.as_ref().is_none_or(|peer| {
                        peer.account_id != admission.peer_account
                            || peer.device_id != admission.peer_device
                    })))
        {
            return Err("authenticated receiver identity or completed record differs".into());
        }
        Ok(())
    }

    async fn observe_one(
        engine: &Engine,
        before: &[String],
        target: &Target,
        source: &Path,
        admission: &Admission,
        origin: Instant,
        sample: &mut Sample,
    ) -> Result<(), String> {
        let mut snapshots = engine.0.snapshot.clone();
        loop {
            let state = snapshots.borrow_and_update().clone();
            let observed = elapsed_ns(origin)?;
            valid_snapshot(&state).map_err(|_| "sender reported failure or recovery required")?;
            let new = state
                .transfers
                .iter()
                .filter(|row| !before.contains(&row.id))
                .collect::<Vec<_>>();
            if new.len() > 1 {
                return Err("more than one new transfer appeared".into());
            }
            if let Some(row) = new.first() {
                if sample.transfer_id.as_ref().is_some_and(|id| id != &row.id) {
                    return Err("new transfer identity changed".into());
                }
                matching_record(
                    engine,
                    row,
                    target,
                    source,
                    admission,
                    row.phase == Phase::Complete,
                )?;
                sample.transfer_id = Some(row.id.clone());
                if row.phase == Phase::Complete {
                    if row.offset != BYTES {
                        return Err("terminal checkpoint length differs".into());
                    }
                    sample.sender_complete_observed_ns = Some(observed);
                    sample.elapsed_ns = Some(observed);
                    // This is authenticated protocol completion, not independent SAF readback.
                    return Ok(());
                }
                if matches!(
                    row.phase,
                    Phase::Failed | Phase::Cancelled | Phase::Interrupted
                ) {
                    return Err("selected transfer failed or was interrupted".into());
                }
            }
            sample.last_noncomplete_snapshot_observed_ns = Some(observed);
            snapshots
                .changed()
                .await
                .map_err(|_| "sender snapshot channel closed")?;
        }
    }

    fn pending_receipt(root: &Path, label: &str) {
        // Create-new phase names preserve all deadline/error evidence. Failure to
        // persist never abandons the original task or triggers a second operation.
        let _ = save_report(
            &root.join(format!("{label}.json")),
            &json!({
                "status": "FAILED_UNJOINED_OWNER_RETAINED", "phase": label,
                "return_helper_allowed": false, "retry_dispatched": false,
                "policy": "Original task/Engine stays in this process. External owner must reconcile actual PID/birth and sessions; process containment is not join proof."
            }),
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "one admitted production sender to actual Android SAF receiver; native owner dispatch only"]
    async fn actual_file_engine_external_android_receive() {
        let path = std::env::var_os("CENTERAL_FILE_ENGINE_ANDROID_ADMISSION")
            .map(PathBuf::from)
            .expect("explicit external Android admission required");
        let bytes = bounded_file(&path, 64 * 1024).expect("bounded admission file required");
        let admission: Admission =
            serde_json::from_slice(&bytes).expect("valid public admission required");
        admission
            .validate()
            .expect("exact selected external admission required");
        let root = admission.fixture_root.clone();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .expect("fresh owned fixture directory required");
        let mut sample = Sample::new("external_android", BYTES);
        let mut errors = Vec::<String>::new();
        let mut cleanup_errors = Vec::<String>::new();
        let mut engine: Option<Engine> = None;
        let mut unknown_owner = false;
        let mut connecting: Option<tokio::task::JoinHandle<Result<Engine, String>>> = None;
        let mut sending: Option<tokio::task::JoinHandle<Result<(), String>>> = None;
        let source = root.join(&admission.basename);
        let mut routes_before = Value::Null;
        let mut routes_after = Value::Null;
        let measured = AssertUnwindSafe(async {
            save_report(&root.join("started.json"), &json!({
                "status": "STARTED_NOT_QUALIFIED", "admission_sha256": hex::encode(Sha256::digest(&bytes)),
                "payload_bytes": BYTES, "payload_sha256": SHA, "app_id": APP_ID,
                "one_send_only": true, "independent_readback": "pending separate ordinary SAF return",
            }))?;
            generated_source(&source)?;
            sample.source_sha256 = Some(SHA.into());
            let config = root.join("engine-config");
            std::fs::DirBuilder::new().mode(0o700).create(&config).map_err(|_| "owned Engine config creation failed")?;
            let context = Context { account_id: admission.local_account.clone(),
                generation: admission.context_generation, endpoint: admission.guard()?, config_dir: config };
            let client = tokio::time::timeout(SETUP_BOUND,
                Client::connect_to_endpoint(APP_ID, context.endpoint.clone())).await
                .map_err(|_| "selected Provider read-only connection deadline")?
                .map_err(|_| "selected Provider public client unavailable")?;
            let scope = tokio::time::timeout(SETUP_BOUND, operation_driver::live_scope(&client, &context)).await
                .map_err(|_| "selected Provider public identity deadline")?
                .map_err(|_| "selected Provider public identity unavailable")?;
            if scope.account_id != admission.local_account || scope.device_id != admission.local_device {
                return Err("selected Provider public identity differs".into());
            }
            let inspected_cursor = tokio::time::timeout(SETUP_BOUND, preconnect_history(&client, &admission))
                .await.map_err(|_| "read-only preconnect admission deadline")??;
            save_report(&root.join("preconnect-history.json"), &json!({
                "session_events_absent": true, "observed_cursor": inspected_cursor,
                "registration_matches_selected": true,
                "scope": "Read-only existing event history, not a fence against new remote arrivals; external owner retains exclusive Files custody."
            }))?;
            admission.guard()?;
            connecting = Some(tokio::spawn(Engine::connect(context)));
            match tokio::time::timeout(SETUP_BOUND, connecting.as_mut().ok_or("connect task absent")?).await {
                Ok(result) => {
                    connecting = None;
                    match result {
                        Ok(Ok(sender)) => engine = Some(sender),
                        Ok(Err(_)) => return Err("original Engine connect failed".into()),
                        Err(_) => {
                            unknown_owner = true;
                            return Err("original Engine connect panicked; ownership unknown".into());
                        }
                    }
                }
                Err(_) => return Err("original Engine connect deadline; task retained".into()),
            }
            let sender = engine.as_ref().ok_or("sender owner absent")?;
            let target = Target::account_device(admission.peer_account.clone(), admission.peer_device.clone());
            let recipient = tokio::time::timeout(SETUP_BOUND, exact_recipient(sender, &target)).await
                .map_err(|_| "exact recipient observation deadline")??;
            let before = sender.snapshot().transfers.iter().map(|r| r.id.clone()).collect::<Vec<_>>();
            // A fresh Engine root must not silently import unsettled old app events.
            if !before.is_empty() { return Err("fresh selected Engine has preexisting transfers".into()); }
            routes_before = observe_routes(&client).await;
            admission.guard()?;
            let origin = Instant::now();
            sample.send_dispatched_ns = Some(0);
            let send_owner = sender.clone();
            let selected_source = source.clone();
            sending = Some(tokio::spawn(async move {
                send_owner.command(Command::Send { path: selected_source, recipient }).await
            }));
            match tokio::time::timeout(Duration::from_secs(admission.operation_bound_seconds),
                sending.as_mut().ok_or("Send task absent")?).await
            {
                Ok(result) => {
                    sending = None;
                    result.map_err(|_| "original Send task panicked")?.map_err(|_| "original Send command failed")?;
                }
                Err(_) => return Err("original Send command deadline; task retained".into()),
            }
            sample.send_command_returned_ns = Some(elapsed_ns(origin)?);
            let remaining = Duration::from_secs(admission.operation_bound_seconds).saturating_sub(origin.elapsed());
            tokio::time::timeout(remaining, observe_one(sender, &before, &target, &source, &admission, origin, &mut sample))
                .await.map_err(|_| "whole-operation observation deadline")??;
            admission.guard()?;
            routes_after = observe_routes(&client).await;
            Ok::<(), String>(())
        }).catch_unwind().await;
        match measured {
            Ok(Ok(())) => {}
            Ok(Err(error)) => errors.push(error),
            Err(_) => errors.push("adapter panic; original owners retained for cleanup".into()),
        }
        if let Some(sender) = &engine {
            sender.request_stop();
        }
        if let Some(mut task) = connecting.take() {
            pending_receipt(&root, "connect-deadline");
            // A connect future may have acquired history/session ownership. Await
            // its original result even after the measurement deadline.
            match (&mut task).await {
                Ok(Ok(sender)) => {
                    sender.request_stop();
                    engine = Some(sender);
                }
                Ok(Err(_)) => cleanup_errors.push("original connect task failed".into()),
                Err(_) => {
                    unknown_owner = true;
                    cleanup_errors.push("original connect task panicked; ownership unknown".into());
                }
            }
        }
        if let Some(mut task) = sending.take() {
            pending_receipt(&root, "send-deadline");
            if !matches!((&mut task).await, Ok(Ok(()))) {
                cleanup_errors.push("original Send task did not return success".into());
            }
        }
        let mut remaining = Vec::new();
        if unknown_owner {
            remaining.push("connect task panic leaves ownership unknown".into());
        }
        if let Some(sender) = &engine {
            sender.request_stop();
            let stop_owner = sender.clone();
            let mut stopping = tokio::spawn(async move { stop_owner.shutdown().await });
            let stopped = match tokio::time::timeout(CLEANUP_BOUND, &mut stopping).await {
                Ok(result) => result,
                Err(_) => {
                    cleanup_errors
                        .push("shutdown deadline exceeded; original task retained".into());
                    pending_receipt(&root, "shutdown-deadline");
                    (&mut stopping).await
                }
            };
            if !matches!(stopped, Ok(Ok(()))) {
                cleanup_errors.push("original shutdown did not return success".into());
                remaining.push("shutdown did not prove complete ownership release".into());
            }
            match inspect_engine("sender", sender).await {
                Ok((unjoined, owners)) => {
                    remaining.extend(owners);
                    if unjoined {
                        remaining.push("sender worker remains unjoined".into());
                    }
                }
                Err(_) => remaining.push("sender ownership inspection failed".into()),
            }
        }
        let passed = errors.is_empty()
            && cleanup_errors.is_empty()
            && remaining.is_empty()
            && sample.sender_complete_observed_ns.is_some();
        let result = save_report(
            &root.join("result.json"),
            &json!({
                "status": if passed { "PRODUCTION_ANDROID_RECEIVE_PROTOCOL_COMPLETE" }
                    else if !remaining.is_empty() { "FAILED_UNJOINED_OWNER_RETAINED" } else { "FAILED_OR_INCOMPLETE" },
                "measurement_kind": "whole_operation_file", "sample": sample,
                "clock_includes": ["source checks", "human destination choice", "payload and durable checkpoints", "SAF copy and product readback", "Complete and sender settlement", "snapshot observation"],
                "precise_receiver_payload_time": null, "actual_batch_histogram": null,
                "independent_saved_file_readback": "pending separately declared ordinary SAF return",
                "physical_lan": null, "routes_before": routes_before, "routes_after": routes_after,
                "route_note": "Direct/candidate snapshots alone do not prove physical egress or continuity",
                "maximum_throughput_claim": false, "numerical_speed_gate": false,
                "product_window": { "max_inflight_chunks": 16, "preferred_chunk_bytes": PREFERRED_CHUNK_BYTES },
                "errors": errors, "cleanup_errors": cleanup_errors, "owned_remaining": remaining,
                "return_helper_allowed_after_actual_test_process_closure": passed,
                "external_provider_lifecycle_not_stopped": true,
            }),
        );
        if !remaining.is_empty() {
            // Do not let Tokio teardown turn a retained owner into an implicit
            // abort. Only the existing native owner can reconcile/contain this
            // exact process; the return helper remains blocked.
            pending_receipt(&root, "unresolved-owner");
            std::future::pending::<()>().await;
        }
        drop(engine);
        assert!(
            passed && result.is_ok(),
            "external Android receive failed; inspect owned fixture receipts"
        );
    }
}
