//! Actual normal production retained requester helper over genuine default local
//! SDK discovery, real encrypted actor and independent MIT process endpoints.
//! All endpoint credentials here are ephemeral owned synthetic fixture tokens.
use super::*;
use centeral_sdk::protocol::OwnAccountFolderContext;
use serde_json::{Value, json};
use std::{
    io::Read,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, SyncSender},
    thread::{self, JoinHandle},
};
type Joined = Result<HelperFrame>;
struct HelperFrame {
    value: Value,
    encoded: Vec<u8>,
}
enum Exchange {
    Frame {
        header: Vec<u8>,
        raw: Vec<u8>,
        reply: tokio::sync::oneshot::Sender<Joined>,
    },
    BreakOutput {
        header: Vec<u8>,
        reply: tokio::sync::oneshot::Sender<Result<()>>,
    },
    DrainOutput {
        reply: tokio::sync::oneshot::Sender<Result<Vec<u8>>>,
    },
}
fn send_frame(output: &mut impl Write, header: &[u8], raw: &[u8]) -> Result<()> {
    require(
        (1..=65536).contains(&header.len()) && raw.len() <= 65503,
        "Owned helper frame limits",
    )?;
    output
        .write_all(&(header.len() as u32).to_be_bytes())
        .and_then(|_| output.write_all(header))
        .and_then(|_| output.write_all(&(raw.len() as u32).to_be_bytes()))
        .and_then(|_| output.write_all(raw))
        .and_then(|_| output.flush())
        .map_err(fail)
}
fn receive_frame(input: &mut impl Read) -> Joined {
    let mut length = [0u8; 4];
    input
        .read_exact(&mut length)
        .map_err(|_| "Owned helper header incomplete")?;
    let len = u32::from_be_bytes(length) as usize;
    require((1..=65536).contains(&len), "Owned helper response size")?;
    let mut encoded = vec![0; len];
    input.read_exact(&mut encoded).map_err(fail)?;
    input.read_exact(&mut length).map_err(fail)?;
    require(
        u32::from_be_bytes(length) == 0,
        "Owned helper unexpected raw response",
    )?;
    let value = serde_json::from_slice(&encoded).map_err(fail)?;
    Ok(HelperFrame { value, encoded })
}
struct HelperProcess {
    child: Child,
    worker: Option<JoinHandle<()>>,
    sender: Option<SyncSender<Exchange>>,
    pending: Option<tokio::sync::oneshot::Receiver<Joined>>,
}
impl HelperProcess {
    fn spawn(runtime: &Path, status: bool) -> Result<Self> {
        let binary = PathBuf::from(
            std::env::var_os("CENTERAL_OWNED_RETAINED_UPLOAD_HELPER")
                .ok_or("Owned production helper absent")?,
        );
        let expected = std::env::var("CENTERAL_OWNED_RETAINED_UPLOAD_HELPER_SHA")
            .map_err(|_| "Owned production helper digest absent")?;
        require(
            binary.is_absolute() && expected.len() == 64,
            "Owned production helper identity invalid",
        )?;
        let file = std::fs::symlink_metadata(&binary).map_err(fail)?;
        require(
            file.is_file() && !file.file_type().is_symlink(),
            "Owned production helper not a regular original",
        )?;
        require(
            hex::encode(hash(&std::fs::read(&binary).map_err(fail)?)) == expected,
            "Owned production helper executable changed",
        )?;
        let mut child = Command::new(binary)
            .arg(if status {
                "--linked-upload-v1-status"
            } else {
                "--linked-upload-v1"
            })
            .env_clear()
            .env("XDG_RUNTIME_DIR", runtime)
            .env("HOME", runtime)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(fail)?;
        let Some(mut input) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Owned helper input absent".into());
        };
        let Some(mut output) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Owned helper output absent".into());
        };
        let (sender, receiver) = mpsc::sync_channel::<Exchange>(1);
        let worker = match thread::Builder::new()
            .name("owned-production-upload-helper".into())
            .spawn(move || {
                while let Ok(exchange) = receiver.recv() {
                    match exchange {
                        Exchange::Frame { header, raw, reply } => {
                            let result = send_frame(&mut input, &header, &raw)
                                .and_then(|_| receive_frame(&mut output));
                            let failed = result.is_err();
                            let _ = reply.send(result);
                            if failed {
                                break;
                            }
                        }
                        Exchange::BreakOutput { header, reply } => {
                            // Close actual pipe reader before the actual command.
                            drop(output);
                            let _ = reply.send(send_frame(&mut input, &header, &[]));
                            break;
                        }
                        Exchange::DrainOutput { reply } => {
                            // No more commands. Observe actual trailing bytes to EOF.
                            drop(input);
                            let _ = reply.send(bounded_read(output));
                            break;
                        }
                    }
                }
            }) {
            Ok(worker) => worker,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error.to_string());
            }
        };
        Ok(Self {
            child,
            worker: Some(worker),
            sender: Some(sender),
            pending: None,
        })
    }
    fn submit(&mut self, header: Value, raw: &[u8]) -> Result<()> {
        require(
            self.pending.is_none(),
            "Owned helper original exchange already pending",
        )?;
        let (reply, pending) = tokio::sync::oneshot::channel();
        let exchange = Exchange::Frame {
            header: serde_json::to_vec(&header).map_err(fail)?,
            raw: raw.to_vec(),
            reply,
        };
        self.sender
            .as_ref()
            .ok_or("Owned helper admission stopped")?
            .try_send(exchange)
            .map_err(|_| "Owned helper exchange admission failed")?;
        self.pending = Some(pending);
        Ok(())
    }
    async fn settle(&mut self) -> Joined {
        let result = self
            .pending
            .as_mut()
            .ok_or("Owned helper original exchange absent")?
            .await
            .map_err(|_| "Owned helper worker closed")?;
        self.pending.take();
        result
    }
    async fn exchange(&mut self, header: Value, raw: &[u8]) -> Joined {
        self.submit(header, raw)?;
        self.settle().await
    }
    async fn break_output_and_send(&mut self, header: Value) -> Result<()> {
        require(
            self.pending.is_none(),
            "Owned helper original exchange pending",
        )?;
        let (reply, done) = tokio::sync::oneshot::channel();
        self.sender
            .as_ref()
            .ok_or("Owned helper admission stopped")?
            .try_send(Exchange::BreakOutput {
                header: serde_json::to_vec(&header).map_err(fail)?,
                reply,
            })
            .map_err(|_| "Owned helper break-output admission failed")?;
        done.await
            .map_err(|_| "Owned helper break-output worker absent")?
    }
    async fn drain_output(&mut self) -> Result<Vec<u8>> {
        require(
            self.pending.is_none(),
            "Owned helper original exchange pending",
        )?;
        let (reply, done) = tokio::sync::oneshot::channel();
        self.sender
            .as_ref()
            .ok_or("Owned helper admission stopped")?
            .try_send(Exchange::DrainOutput { reply })
            .map_err(|_| "Owned helper drain admission failed")?;
        done.await.map_err(|_| "Owned helper drain worker absent")?
    }
    async fn join_exit(mut self) -> Result<std::process::ExitStatus> {
        require(self.pending.is_none(), "Owned helper original unfinished")?;
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            worker.join().map_err(|_| "Owned helper worker panicked")?;
        }
        loop {
            if let Some(status) = self.child.try_wait().map_err(fail)? {
                return Ok(status);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    async fn finish(self) -> Result<()> {
        require(
            self.join_exit().await?.success(),
            "Owned production helper failed",
        )
    }
}
impl Drop for HelperProcess {
    fn drop(&mut self) {
        self.sender.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

const PRODUCTION_PC_SHA: &str = "e95cd69b2ba4214915c04ea5fdf77c3b85b7db0144c83e593e0713a429a3b179";
struct ProductionPc {
    child: Child,
    output: Option<JoinHandle<Result<Vec<u8>>>>,
    errors: Option<JoinHandle<Result<Vec<u8>>>>,
    diagnostic_root: PathBuf,
}
fn bounded_read(mut input: impl Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    input
        .by_ref()
        .take(65537)
        .read_to_end(&mut bytes)
        .map_err(fail)?;
    require(
        bytes.len() <= 65536,
        "Owned production PC output exceeds fixture bound",
    )?;
    Ok(bytes)
}
impl ProductionPc {
    fn spawn(root: &Path, expected: &Path, host: &str, runtime: &Path) -> Result<Self> {
        let binary = PathBuf::from(
            std::env::var_os("CENTERAL_OWNED_PRODUCTION_PC")
                .ok_or("Owned production PC fixture absent")?,
        );
        let helper = PathBuf::from(
            std::env::var_os("CENTERAL_OWNED_RETAINED_UPLOAD_HELPER")
                .ok_or("Owned exact helper absent")?,
        );
        require(
            binary.is_absolute() && helper.is_absolute(),
            "Owned fixture binaries not absolute",
        )?;
        let metadata = std::fs::symlink_metadata(&binary).map_err(fail)?;
        require(
            metadata.is_file() && !metadata.file_type().is_symlink(),
            "Owned production PC binary not original",
        )?;
        require(
            hex::encode(hash(&std::fs::read(&binary).map_err(fail)?)) == PRODUCTION_PC_SHA,
            "Owned production PC binary digest changed",
        )?;
        let helper_sha = std::env::var("CENTERAL_OWNED_RETAINED_UPLOAD_HELPER_SHA")
            .map_err(|_| "Owned helper digest absent")?;
        require(
            hex::encode(hash(&std::fs::read(&helper).map_err(fail)?)) == helper_sha,
            "Owned helper executable digest changed",
        )?;
        // Synthetic default XDG path inherited solely for the genuine helper's
        // Provider discovery. MIT receives no endpoint credential bytes.
        let mut child = Command::new(binary)
            .arg(root)
            .arg(expected)
            .arg(host)
            .arg(helper)
            .env_clear()
            .env("MYFM_OWNED_TYPED_UPLOAD_FIXTURE", "1")
            .env("XDG_RUNTIME_DIR", runtime)
            .env("HOME", runtime)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(fail)?;
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Owned PC output absent".into());
        };
        let Some(stderr) = child.stderr.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Owned PC error stream absent".into());
        };
        let output = thread::spawn(move || bounded_read(stdout));
        let errors = thread::spawn(move || bounded_read(stderr));
        Ok(Self {
            child,
            output: Some(output),
            errors: Some(errors),
            diagnostic_root: root.to_path_buf(),
        })
    }
    async fn finish(mut self) -> Result<Value> {
        let status = loop {
            if let Some(status) = self.child.try_wait().map_err(fail)? {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        self.collect(status)
    }
    fn collect(&mut self, status: std::process::ExitStatus) -> Result<Value> {
        let output = self
            .output
            .take()
            .ok_or("Owned PC output owner absent")?
            .join()
            .map_err(|_| "Owned PC output worker panicked")??;
        let errors = self
            .errors
            .take()
            .ok_or("Owned PC error owner absent")?
            .join()
            .map_err(|_| "Owned PC error worker panicked")??;
        // Bounded exact synthetic child diagnostics stay in this owned test
        // root. Never print a binding, endpoint token or arbitrary body.
        for (name, bytes) in [
            ("fixture-child.stdout", &output),
            ("fixture-child.stderr", &errors),
        ] {
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(self.diagnostic_root.join(name))
                .map_err(fail)?;
            file.write_all(bytes)
                .and_then(|_| file.sync_all())
                .map_err(fail)?;
        }
        flush_dir(&self.diagnostic_root)?;
        if !status.success() {
            let code = std::str::from_utf8(&errors)
                .unwrap_or("invalid_error")
                .trim();
            let known = match code {
                "Original Open unresolved; no retry" => "original_open_unresolved",
                "Exact fixture reviewed offer absent or duplicate" => "reviewed_offer_absent",
                "Original helper exited without successful local close" => {
                    "original_local_close_failed"
                }
                _ => "production_pc_failed",
            };
            return Err(known.into());
        }
        serde_json::from_slice(&output).map_err(|_| "Owned PC result invalid".into())
    }
}
impl Drop for ProductionPc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(worker) = self.output.take() {
            let _ = worker.join();
        }
        if let Some(worker) = self.errors.take() {
            let _ = worker.join();
        }
    }
}
async fn observe_with_pc(
    actor: &AndroidUploadHostActor,
    original: &Observed,
    kind: &str,
    pc: &mut ProductionPc,
) -> Result<()> {
    fn early_exit(
        pc: &mut ProductionPc,
        status: std::process::ExitStatus,
        kind: &str,
    ) -> Result<()> {
        let code = status.code().unwrap_or(-1);
        let child_result = pc.collect(status);
        eprintln!("owned actual production PC exited before/at {kind}, status={code}");
        match child_result {
            Ok(_) => Err("Owned production PC exited before expected observation".into()),
            Err(error) => Err(error),
        }
    }
    // Race only the non-effectful event poll, not actual observation
    // publication or admission. After acquiring an original notice, its
    // submit/reject/ack is retained and never canceled on child exit.
    let task = next(actor);
    tokio::pin!(task);
    let one = loop {
        tokio::select! {
            result=&mut task=>break result?,
            _=tokio::time::sleep(Duration::from_millis(20))=>{
                if let Some(status)=pc.child.try_wait().map_err(fail)? {
                    return early_exit(pc,status,kind);
                }
            }
        }
    };
    let AndroidUploadNativeEvent::Observation(notice) = one else {
        return Err("Owned actor expected original observation".into());
    };
    if let Some(status) = pc.child.try_wait().map_err(fail)? {
        // Exact original unentered notice only; no broker or file effect.
        let outcome = actor.reject_observation(&notice.ticket).await?;
        actor.acknowledge_observation(&notice.ticket, outcome)?;
        return early_exit(pc, status, kind);
    }
    submit_observation_notice(actor, original, kind, notice).await?;
    eprintln!("owned actual production PC observation completed: {kind}");
    if let Some(status) = pc.child.try_wait().map_err(fail)? {
        return early_exit(pc, status, kind);
    }
    Ok(())
}
fn immutable_record(path: &Path, magic: &[u8; 4]) -> Result<Value> {
    let meta = std::fs::symlink_metadata(path).map_err(fail)?;
    require(
        meta.is_file() && !meta.file_type().is_symlink() && meta.len() <= 65536,
        "Owned caller immutable record invalid",
    )?;
    let bytes = std::fs::read(path).map_err(fail)?;
    require(
        bytes.len() >= 40 && &bytes[..4] == magic,
        "Owned caller record framing changed",
    )?;
    let len =
        u32::from_be_bytes(bytes[4..8].try_into().map_err(|_| "Owned record length")?) as usize;
    require(
        len == bytes.len() - 40 && bytes[8..40] == hash(&bytes[40..]),
        "Owned caller immutable record digest changed",
    )?;
    serde_json::from_slice(&bytes[40..]).map_err(fail)
}
fn caller_intent(journal: &Path) -> Result<(PathBuf, Value)> {
    let mut originals = Vec::new();
    for entry in std::fs::read_dir(journal).map_err(fail)? {
        let entry = entry.map_err(fail)?;
        let p = entry.path();
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.starts_with("pc-upload-session-") && name.ends_with("-intent.journal") {
            originals.push(p);
        }
    }
    require(
        originals.len() == 1,
        "Owned actual caller immutable prepared record absent/duplicate",
    )?;
    let path = originals.pop().unwrap();
    let value = immutable_record(&path, b"MUS1")?;
    let attempt = value["attempt"]
        .as_str()
        .ok_or("Owned caller attempt absent")?;
    require(
        attempt.len() == 64
            && attempt
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && path.file_name().and_then(|n| n.to_str())
                == Some(format!("pc-upload-session-{attempt}-intent.journal").as_str()),
        "Owned caller original intent filename mismatch",
    )?;
    let original = value
        .get("original")
        .cloned()
        .ok_or("Owned caller original intent absent")?;
    Ok((path, original))
}
fn verify_caller_records(
    intent_file: &Path,
    intent: &Value,
    requested: &SessionRecord,
    operation: &SessionOperationId,
) -> Result<()> {
    let stem = intent_file
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix("-intent.journal"))
        .ok_or("Owned caller typed intent filename invalid")?;
    let opened = immutable_record(
        &intent_file.with_file_name(format!("{stem}-opened.journal")),
        b"MUO1",
    )?;
    let closed = immutable_record(
        &intent_file.with_file_name(format!("{stem}-closed.journal")),
        b"MUC1",
    )?;
    let joined = immutable_record(
        &intent_file.with_file_name(format!("{stem}-joined.journal")),
        b"MUJ1",
    )?;
    let binding = opened["binding"]
        .as_str()
        .ok_or("Owned production binding absent")?;
    let parent = opened["parent"]
        .as_str()
        .ok_or("Owned production parent absent")?;
    let route: Value = serde_json::from_str(binding).map_err(fail)?;
    let guard: OwnAccountFolderContext =
        serde_json::from_value(route["guard"].clone()).map_err(fail)?;
    require(
        opened["intent"] == *intent
            && closed["intent"] == *intent
            && joined["intent"] == *intent
            && closed["binding"] == binding
            && joined["binding"] == binding
            && closed["parent"] == parent
            && joined["parent"] == parent
            && closed["local_closed"] == true
            && closed["recovery_required"] == false
            && joined["child_joined"] == true
            && joined["close_attempted"] == true
            && route["operation"] == intent["operation"]
            && route["offer"] == intent["offer"]
            && guard.operation == *operation
            && guard.write.provider_generation.len() == 32
            && guard.write.provider_generation.bytes().all(|b|
                b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && guard.write.local_policy_revision.is_none()
            && guard.write.session_id == requested.id
            && guard.write.session_created_at == requested.created_at
            && guard.write.expected_peer_device
                == intent["offer"]["scope"]["device"].as_str().unwrap_or("")
            && guard.write.expected_local_device == intent["local_device"].as_str().unwrap_or("")
            && guard.write.expected_initiated_by_local
            && guard.write.expected_protocol == upload::PROTOCOL,
        "Owned actual independent caller original binding/close/join receipt changed",
    )?;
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
        "Owned actual production requester helper",
        vec![upload::PROTOCOL.into()],
    )
    .await
    .map_err(fail)?;
    let registration = host
        .app_registration_binding()
        .await
        .map_err(fail)?
        .ok_or("Owned host registration absent")?;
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
            let left = {
                let state = host_service.state.lock().await;
                host_service
                    .android_upload_discovery
                    .with_capability(&host_service, &state, visitor_peer, |_| Ok(()))
                    .is_ok()
            };
            let right = {
                let state = requester_service.state.lock().await;
                requester_service
                    .android_upload_discovery
                    .with_capability(&requester_service, &state, host_peer, |_| Ok(()))
                    .is_ok()
            };
            if left && right {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    eprintln!("owned production helper actual encrypted peers and registration converged");
    let ce = pair.pair().root().join("owned-production-helper-ce");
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
    let run=async{
        let targets=controller.review_targets().await?;require(targets.len()==1,"Owned displayed target changed")?;
        let displayed=serde_json::to_value(&targets[0]).map_err(fail)?;
        let token=displayed["review_token"].as_str().ok_or("Owned original displayed token absent")?;
        let draft=hex::encode(rand::random::<[u8;32]>());
        let profile=upload::UploadProfile::streaming_with_chunk_bytes(32768).map_err(fail)?;
        let scope=actor.prepare_review(&draft,token,profile).await?;
        let host_dir=pair.pair().root().join("owned-production-helper-broker");private_dir(&host_dir)?;
        let binary=PathBuf::from(std::env::var_os("CENTERAL_OWNED_MIT_BROKER").ok_or("Owned MIT Store absent")?);
        let mut broker=ChildOwner::spawn(&binary,BROKER_SHA,&host_dir)?;
        let Incoming::Hello{grant,root_identity,profile:actual_profile}=broker.settle().await? else{return Err("Owned actual broker reviewed root absent".into());};
        require(actual_profile==scope.profile,"Owned selected root profile changed")?;
        let original=Observed{draft,grant,root:root_identity,scope};
        let published=actor.finalize_review(original.actual()).await?;
        require(published["published"]==true && actor.registration_status(original.actual()).await?==published,"Owned actual root publication changed")?;
        // Actual production default SDK discovery. Only this test-generated
        // endpoint is copied into its private runtime; MIT children never see
        // its token, path, or environment.
        let runtime=pair.pair().root().join("owned-production-helper-runtime");
        private_dir(&runtime)?;private_dir(&runtime.join("centeral"))?;
        let endpoint_file=runtime.join("centeral/endpoint.json");
        let mut file=OpenOptions::new().create_new(true).write(true).mode(0o600).open(&endpoint_file).map_err(fail)?;
        file.write_all(&serde_json::to_vec(&remote.endpoint).map_err(fail)?).and_then(|_|file.sync_all()).map_err(fail)?;
        flush_dir(&runtime.join("centeral"))?;flush_dir(&runtime)?;
        let pc_dir=pair.pair().root().join("owned-production-helper-pc");
        private_dir(&pc_dir)?;private_dir(&pc_dir.join("journal"))?;
        let expected:Vec<u8>=(0..70001).map(|i|(i%251) as u8).collect();
        std::fs::write(pc_dir.join("input"),&expected).map_err(fail)?;
        let offer=wire::Offer{version:wire::DISCOVERY_VERSION,protocol:upload::PROTOCOL.into(),
            scope:original.scope.clone(),new_file_only:true,root_handle:centeral_sdk::live_folder::ROOT_HANDLE.into(),
            root_identity:original.root.clone()};
        offer.validate().map_err(fail)?;
        let expected_offer=pc_dir.join("expected-offer.json");
        let mut offer_file=OpenOptions::new().create_new(true).write(true).mode(0o600).open(&expected_offer).map_err(fail)?;
        offer_file.write_all(&serde_json::to_vec(&offer).map_err(fail)?).and_then(|_|offer_file.sync_all()).map_err(fail)?;
        flush_dir(&pc_dir)?;
        let mut pc=ProductionPc::spawn(&pc_dir,&expected_offer,&local.device_id,&runtime)?;
        observe_with_pc(&actor,&original,"discovery",&mut pc).await?;
        observe_with_pc(&actor,&original,"requested",&mut pc).await?;
        let (intent_file,intent)=caller_intent(&pc_dir.join("journal"))?;
        let operation:SessionOperationId=serde_json::from_value(intent["operation"].clone()).map_err(fail)?;
        require(operation.is_valid() && intent["account"]==remote.account_id && intent["local_device"]==remote.device_id
            && intent["offer"]==serde_json::to_value(&offer).map_err(fail)?
            && intent["registration"]==serde_json::to_value(visitor.app_registration_binding().await.map_err(fail)?.ok_or("Owned current registration absent")?).map_err(fail)?,
            "Owned actual production PC durable selected original changed")?;
        let requested=visitor.session_operation(operation.clone()).await.map_err(fail)?.ok_or("Owned original helper operation absent")?;
        require(requested.status==SessionStatus::Requested && wire::is_dedicated_metadata(&requested.metadata),
            "Owned helper accepted before actual broker lease")?;
        // Do not cancel the host worker when the independent PC reports an
        // error: it still owns the original broker/queue retirement and ACK.
        let (cleanup_signal, cleanup_owner)=tokio::sync::oneshot::channel();
        let pc_task=async {
            let result=pc.finish().await;
            if result.as_ref().is_err() || result.as_ref().is_ok_and(|v|
                v["kind"]!="result" || v["cleanup_complete"]!=true || v["durable_result"]!=true || v["original_child_joined"]!=true) {
                let _=cleanup_signal.send(());
            }
            result
        };
        let (host_result,pc_result)=tokio::join!(
            host_work_with_cleanup(&actor,&original,&ce,broker,&requested.id,&local.account_id,&host_service.persistent_forward_instance,Some(cleanup_owner)),
            pc_task,
        );
        host_result?;
        let result=pc_result?;
        require(result["kind"]=="result" && result["cleanup_complete"]==true && result["durable_result"]==true
            && result["original_child_joined"]==true,"Owned actual production PC result/child join changed")?;
        let receipt:upload::Receipt=serde_json::from_value(result["outcome"]["receipt"].clone()).map_err(fail)?;
        require(receipt.phase==upload::Phase::Committed && receipt.bytes==expected.len() as u64
            && receipt.sha256==hex::encode(hash(&expected)) && receipt.intent.sha256==receipt.sha256,
            "Owned actual production PC final receipt changed")?;
        verify_caller_records(&intent_file,&intent,&requested,&operation)?;
        require(std::fs::read(host_dir.join("destination/owned-upload.bin")).map_err(fail)?==expected
            && std::fs::read(pc_dir.join("input")).map_err(fail)?==expected,"Owned actual production helper source/destination bytes differ")?;
        let mut status=HelperProcess::spawn(&runtime,true)?;
        let actual=status.exchange(json!({"kind":"status","intent":intent}),&[]).await?;
        require(actual.value["kind"]=="status" && actual.value["operation"]==serde_json::to_value(&operation).map_err(fail)?
            && actual.value["provider_replaced"]==false,"Owned production helper status original changed")?;
        let row:SessionRecord=serde_json::from_value(actual.value["status"].clone()).map_err(fail)?;
        require(row.id==requested.id && row.status==SessionStatus::Closed,"Owned production helper status not terminal")?;
        status.finish().await?;
        let withdrawal=actor.withdraw_review(&original.draft,&original.grant,&original.root,&original.scope).await?;
        let settled=actor.withdrawal_status(&original.draft,&original.grant,&original.root,&original.scope).await?;
        require(withdrawal==settled && settled["offer_withdrawn"]==true && settled["native_admission_stopped"]==true
            && settled["native_sessions_joined"]==true,"Owned production helper root withdrawal unjoined")?;
        actor.stop_admission().await?;
        let joined=actor.join_original_owner().await?;let settled=actor.original_join_status().await?;
        require(joined==settled && joined.admission_stopped && joined.native_workers_joined && joined.all_acks_settled
            && joined.endpoint_detached,"Owned actual production helper owner detach failed")?;
        eprintln!("owned production helper actual encrypted PC→MIT Store bytes, separate exact status and original owner closure verified");
        Ok(())
    }.await;
    if run.is_err() {
        let _ = actor.stop_admission().await;
        if let Ok(joined) = actor.join_original_owner().await {
            eprintln!(
                "owned failure original actor join: stopped={} workers={} acks={} detached={}",
                joined.admission_stopped,
                joined.native_workers_joined,
                joined.all_acks_settled,
                joined.endpoint_detached
            );
        }
    }
    run
}
#[tokio::test]
#[ignore = "actual normal production centeral-folders retained helper plus independent owned MIT subprocesses and encrypted native actor"]
async fn actual_production_retained_helper_encrypted_pc_to_mit_store() {
    let mut pair = OwnedMeshPair::new().expect("owned production helper pair");
    let result = {
        let task = exercise(&mut pair);
        tokio::pin!(task);
        let guarded = std::future::poll_fn(|cx| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task.as_mut().poll(cx)))
            {
                Ok(value) => value,
                Err(_) => {
                    std::task::Poll::Ready(Err("Owned production helper fixture panicked".into()))
                }
            }
        });
        tokio::time::timeout(Duration::from_secs(180), guarded).await
    };
    eprintln!("owned production helper result before cleanup: {result:?}");
    let cleanup = tokio::time::timeout(Duration::from_secs(75), pair.cleanup()).await;
    assert!(
        matches!(cleanup, Ok(Ok(()))),
        "Owned production helper runtime cleanup failed"
    );
    assert!(
        matches!(result, Ok(Ok(()))),
        "Owned production helper actual proof failed: {result:?}"
    );
}

#[path = "android_upload_helper_lifecycle_tests.rs"]
mod lifecycle;
