// SPDX-License-Identifier: MIT
//! Exact real C ABI client at the verified installed principal in an
//! isolated UID-mapped mount/network namespace; no live user endpoint.
use super::{super::*, APP, Owner, PROTOCOL, actual_tests::Lease, provider::Pinned};
use crate::service::{
    folder_read_platform::guarded_requester_tests::{Host, owned_linux_root_proof},
    loopback_goodput::paired_fixture::OwnedMeshPair,
};
use centeral_sdk::{
    live_folder as folder,
    live_folder_catalog::ReadSelection,
    live_folder_policy::{FolderGrant, FolderPolicy, FolderPrincipal, FolderRights},
    live_folder_request::FolderMessage,
    protocol::{AppRegistration, ResourceKind, ResourceRegistration},
};
use std::{
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    process::{Child, Command, Stdio},
    time::Duration,
};

type R<T> = std::result::Result<T, String>;
fn fail(error: impl std::fmt::Display) -> String {
    error.to_string()
}
fn exact(condition: bool, message: &str) -> R<()> {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}
struct Probe {
    binary: PathBuf,
    library: PathBuf,
    loaded: PathBuf,
}
impl Probe {
    fn capture() -> R<Self> {
        let binary = PathBuf::from("/usr/bin/myfm");
        let library = PathBuf::from(
            std::env::var_os("MYSYNC_MYFM_ABI_LIBRARY_DIR")
                .ok_or("Owned fixture library absent")?,
        );
        let loaded = std::fs::canonicalize(library.join("libmysync.so.1")).map_err(fail)?;
        exact(
            loaded.starts_with(&library),
            "Owned exact client DSO path changed",
        )?;
        for path in [
            Path::new("/"),
            Path::new("/usr"),
            Path::new("/usr/bin"),
            binary.as_path(),
        ] {
            let row = std::fs::symlink_metadata(path).map_err(fail)?;
            exact(
                row.uid() == 0 && (row.mode() & 0o022) == 0,
                "Owned fixture OS principal not root-owned immutable path",
            )?;
        }
        exact(
            std::fs::canonicalize(&binary).map_err(fail)? == binary,
            "Owned fixture executable path changed",
        )?;
        for (path, variable) in [
            (&binary, "MYSYNC_MYFM_ABI_PROBE_SHA"),
            (&loaded, "MYSYNC_MYFM_ABI_LIBRARY_SHA"),
        ] {
            let wanted = std::env::var(variable).map_err(fail)?;
            exact(
                hex::encode(Sha256::digest(std::fs::read(path).map_err(fail)?)) == wanted,
                "Owned fixture artifact digest changed",
            )?;
        }
        Ok(Self {
            binary,
            library,
            loaded,
        })
    }
    fn spawn(&self, runtime: &Path, args: &[&str]) -> R<ProbeChild> {
        let child = Command::new(&self.binary)
            .env_clear()
            .env("XDG_RUNTIME_DIR", runtime)
            .env("LD_LIBRARY_PATH", &self.library)
            .env("MYSYNC_EXPECTED_LIBRARY", &self.loaded)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(fail)?;
        Ok(ProbeChild {
            child,
            stdout: None,
        })
    }
}
struct ProbeChild {
    child: Child,
    stdout: Option<BufReader<std::process::ChildStdout>>,
}
impl ProbeChild {
    async fn line(&mut self) -> R<String> {
        let stdout = self
            .stdout
            .take()
            .or_else(|| self.child.stdout.take().map(BufReader::new))
            .ok_or("Original fixture process output unavailable")?;
        let task = tokio::task::spawn_blocking(move || {
            let mut stdout = stdout;
            let mut line = String::new();
            let result = stdout.read_line(&mut line).map(|_| line);
            (stdout, result)
        });
        let (stdout, result) = tokio::time::timeout(Duration::from_secs(30), task)
            .await
            .map_err(|_| "Original fixture readiness timed out")?
            .map_err(fail)?;
        self.stdout = Some(stdout);
        result.map_err(fail)
    }
    async fn finish(&mut self, marker: &str) -> R<()> {
        let status = tokio::time::timeout(Duration::from_secs(75), async {
            loop {
                if let Some(status) = self.child.try_wait().map_err(fail)? {
                    break Ok::<_, String>(status);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "Original fixture process timed out")??;
        let mut out = String::new();
        self.stdout
            .take()
            .or_else(|| self.child.stdout.take().map(BufReader::new))
            .ok_or("Original fixture output unavailable")?
            .read_to_string(&mut out)
            .map_err(fail)?;
        exact(
            status.success() && out.lines().any(|line| line == marker),
            "Original fixture C ABI operation or terminal receipt failed",
        )
    }
}
impl Drop for ProbeChild {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
struct Server {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    running: tokio::task::JoinHandle<centeral_sdk::Result<()>>,
    runtime: PathBuf,
    endpoint: PathBuf,
}
impl Server {
    async fn start(service: CenteralService, runtime: PathBuf) -> R<Self> {
        std::fs::create_dir(&runtime).map_err(fail)?;
        let endpoint = runtime.join("centeral/endpoint.json");
        let server = centeral_sdk::Server::bind(&endpoint, service)
            .await
            .map_err(fail)?;
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let running = tokio::spawn(server.run_until(async {
            let _ = stopped.await;
        }));
        Ok(Self {
            stop: Some(stop),
            running,
            runtime,
            endpoint,
        })
    }
    async fn close(&mut self) -> R<()> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        tokio::time::timeout(Duration::from_secs(15), &mut self.running)
            .await
            .map_err(|_| "Original fixture provider not joined")?
            .map_err(fail)?
            .map_err(fail)
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}
async fn broad(pair: &mut OwnedMeshPair, probe: &Probe) -> R<()> {
    pair.setup_runtime_pair().await?;
    let left = pair.pair().side(0)?;
    let right = pair.pair().side(1)?;
    let a = pair.service(0)?;
    let b = pair.service(1)?;
    let mut lease = Lease { live: true };
    // Canonical initial app replicated once before either real client opens.
    let pinned = Pinned::capture(
        &a,
        Owner {
            account: left.account_id.clone(),
            local: left.device_id.clone(),
        },
        &mut lease,
    )
    .await?;
    drop(pinned);
    let original = {
        let state = a.state.lock().await;
        a.app_registration_binding(&state, APP)
            .map_err(|_|"Actual registration binding rejected")?
            .ok_or("Actual folder registration missing")?
    };
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let observed = {
                let state = b.state.lock().await;
                b.app_registration_binding(&state, APP).map_err(|_|"Actual registration binding rejected")?
            };
            if observed.as_ref().is_some_and(|row| {
                row.app == original.app
                    && row.account_public_key == original.account_public_key
                    && row.registration_revision == original.registration_revision
            }) {
                break Ok::<(), String>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "Actual canonical registration did not converge")??;
    let mut left_server =
        Server::start(a.clone(), pair.pair().root().join("abi-broad-left")).await?;
    let mut right_server =
        Server::start(b.clone(), pair.pair().root().join("abi-broad-right")).await?;
    let run=async{
        exact(centeral_sdk::Client::connect_to(APP,&left_server.endpoint).await.is_err(),"Actual feature-on raw MyFM app admitted")?;
        let path=pair.pair().root().join("abi-broad-owned-item");
        let mut host=probe.spawn(&right_server.runtime,&["host",path.to_str().ok_or("Owned fixture path invalid")?])?;
        exact(host.line().await?=="HOST_READY\n","Actual host did not claim exact retained native slot")?;
        let outer=format!("{}_{}",left.account_id,right.device_id);
        let mut requester=probe.spawn(&left_server.runtime,&["requester",&outer])?;
        requester.finish("REQUESTER_ROSTER_RAW_256K_RECEIPT_AND_READ_EXACT").await?;
        host.finish("HOST_RAW_WRITE_READ_EXACT_AND_IDLE_RETIRED").await?;
        let bytes=std::fs::read(path).map_err(fail)?;
        exact(bytes.len()==262144&&bytes.iter().enumerate().all(|(i,b)|*b==(i*17)as u8),"Actual broad owned bytes changed")?;
        tokio::time::timeout(Duration::from_secs(4),async{
            while b.desktop_folder_hosts.claimed.load(std::sync::atomic::Ordering::Acquire){tokio::time::sleep(Duration::from_millis(10)).await;}
        }).await.map_err(|_|"Original actual retained host slot not released")?;
        eprintln!("actual_myfm_abi_broad_verified_principal=true raw_bytes=262144 host_original_retired=true");
        Ok::<(),String>(())
    }.await;
    let (l, r) = tokio::join!(left_server.close(), right_server.close());
    l?;
    r?;
    run
}
async fn reviewed(pair: &mut OwnedMeshPair, probe: &Probe, v2: bool) -> R<()> {
    pair.setup_runtime_pair().await?;
    let local = pair.pair().side(0)?;
    let remote = pair.pair().side(1)?;
    let host_service = pair.service(0)?;
    let service = pair.service(1)?;
    let app = "centeral.shared-folders";
    exact(
        matches!(
            host_service
                .handle(
                    app,
                    Request::RegisterApp(AppRegistration {
                        display_name: "Owned native reviewed".into(),
                        protocols: vec![folder::PROTOCOL.into()]
                    })
                )
                .await,
            Response::App(_)
        ),
        "Actual reviewed registration unavailable",
    )?;
    let actual = {
        let state = host_service.state.lock().await;
        host_service
            .app_registration_binding(&state, app)
            .map_err(|_|"Actual registration binding rejected")?
            .ok_or("Actual reviewed binding absent")?
    };
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let observed = {
                let state = service.state.lock().await;
                service
                    .app_registration_binding(&state, app)
                    .map_err(|_|"Actual registration binding rejected")?
            };
            if observed.as_ref().is_some_and(|row| {
                row.app == actual.app
                    && row.account_public_key == actual.account_public_key
                    && row.registration_revision == actual.registration_revision
            }) {
                break Ok::<(), String>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "Actual reviewed registration not replicated")??;
    let Response::Resource(resource) = host_service
        .handle(
            app,
            Request::RegisterResource(ResourceRegistration {
                id: "owned-native-reviewed".into(),
                display_name: "Owned native read".into(),
                kind: ResourceKind::BlobStore,
                metadata: BTreeMap::new(),
            }),
        )
        .await
    else {
        return Err("Actual reviewed resource unavailable".into());
    };
    let source_dir = pair.pair().root().join("abi-reviewed-owned-source");
    std::fs::create_dir(&source_dir).map_err(fail)?;
    std::fs::set_permissions(&source_dir, std::fs::Permissions::from_mode(0o700)).map_err(fail)?;
    let root = File::open(&source_dir).map_err(fail)?;
    let expected = (0..70001).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    let mut source = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(source_dir.join("owned-source.bin"))
        .map_err(fail)?;
    source
        .write_all(&expected)
        .and_then(|_| source.sync_all())
        .map_err(fail)?;
    drop(source);
    root.sync_all().map_err(fail)?;
    let controller = pair
        .android_upload_test_runtime(0)?
        .folder_read_controller()?;
    let identity = FolderExportIdentity {
        id: hex::encode(rand::random::<[u8; 16]>()),
        revision: 1,
        account: local.account_id.clone(),
        device: local.device_id.clone(),
        app: app.into(),
        resource: resource.key.clone(),
        public_key: resource.public_key.clone(),
        root_identity: hex::encode(rand::random::<[u8; 16]>()),
    };
    let mut review = controller
        .prepare_with_policy_root(identity.clone(), owned_linux_root_proof(&root)?)
        .await?;
    review
        .preview_policy(FolderPolicy {
            version: 1,
            ceiling: FolderRights {
                read: true,
                write: false,
            },
            grants: vec![FolderGrant {
                principal: FolderPrincipal::Account {
                    account: remote.account_id.clone(),
                },
                rights: FolderRights {
                    read: true,
                    write: false,
                },
            }],
        })
        .await?;
    let lease = controller.approve(review).await?;
    let run=async{
        lease.publish().await?;
        // Observe exact actual catalogue advertisement before C client starts,
        // not a fabricated selection or linked root.
        tokio::time::timeout(Duration::from_secs(12),async{
            loop{
                let Response::FolderExports(rows)=service.folder_export_catalog(app).await else{return Err("Actual reviewed catalogue unavailable".into());};
                if rows.iter().any(|row|ReadSelection::from_entry(row).is_ok_and(|selected|selected.resource==resource.key&&selected.descriptor.export_id==identity.id)){break Ok::<(),String>(());}
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.map_err(|_|"Actual reviewed export not replicated")??;
        let mut server=Server::start(service.clone(),pair.pair().root().join("abi-reviewed-requester")).await?;
        let result=async{
            exact(centeral_sdk::Client::connect_to(app,&server.endpoint).await.is_err(),"Actual feature-on raw reviewed app admitted")?;
            let namespace=hex::encode(rand::random::<[u8;16]>());
            let digest=hex::encode(Sha256::digest(&expected));
            // The durable advertisement exists before the retained native
            // demand owner is attached. A v2 catalog must not infer Ready.
            let wake_host=if v2 {
                Some(controller.attach_read_wake_host(&local.account_id,&local.device_id).await?)
            }else{None};
            let mode=if v2{"reviewed-v2"}else{"reviewed"};
            let mut requester=probe.spawn(&server.runtime,&[mode,&namespace,&local.device_id,&digest])?;
            let mut host=Host::new(root);
            let serving=async{
                if let Some(wake_host)=wake_host {
                    use centeral_sdk::read_wake::{Outcome,State,Reason};
                    for (request_id,wrong) in [
                        ("11111111111111111111111111111111",true),
                        ("22222222222222222222222222222222",false),
                    ]{
                        let request=tokio::time::timeout(Duration::from_secs(12),async{
                            loop{if let Some(q)=wake_host.next().await?{return Ok::<_,String>(q);}}
                        }).await.map_err(|_|"Actual native reviewed C wake not observed")??;
                        // A duplicate original or unrostered request must not
                        // produce any work: only these exact two demands exist.
                        exact(request.request_id==request_id&&request.account==remote.account_id&&
                            request.requester_device==remote.device_id&&request.host_device==local.device_id,
                            "Unexpected native C wake or owner changed")?;
                        let mut observed=identity.clone();
                        if wrong{observed.root_identity=hex::encode(rand::random::<[u8;16]>());}
                        wake_host.complete(request_id,Outcome::new(State::Ready,Reason::VerifiedRoot),Some(&observed)).await?;
                    }
                    exact(tokio::time::timeout(Duration::from_millis(100),wake_host.next()).await.is_err(),
                          "Duplicate or unrostered native C wake emitted host work")?;
                    // Keep actual approved folder lease for the subsequent
                    // retained reviewed read; wake query owner is no longer needed.
                    drop(wake_host);
                    eprintln!("actual_myfm_abi_reviewed_v2_native_demands=2 wrong_root_refused=true duplicate_not_forwarded=true");
                }
                let session=loop{
                    let batch=lease.wait_host_events(host.cursor,128,250).await?;
                    host.cursor=batch.after_sequence;
                    let mut found=None;
                    for event in batch.events{
                        if let Event::SessionRequested(row)=event.event{
                            if row.metadata.get("centeral.live_folder.export_id")==Some(&identity.id){
                                lease.accept_session(&row).await?;found=Some(row.id);break;
                            }
                        }
                    }
                    if let Some(id)=found{break id;}
                };
                for _ in 0..8{host.serve(&lease,&session).await?;}
                let FolderMessage::Close{close}=host.message(&lease,&session).await? else{return Err("Actual C final reviewed Close missing".into());};
                exact(close.acknowledged_through==host.observed&&close.export_id==identity.id&&close.export_revision==identity.revision,"Actual C consumed ACK changed")?;
                host.settle_prefix(&lease,&session,close.acknowledged_through).await?;
                Ok::<String,String>(session)
            };
            let (client,served)=tokio::join!(requester.finish("REVIEWED_LIST_RAW_70001_CONSUMED_ACK_ORIGINAL_CLOSE"),serving);
            client?;let session=served?;
            let state=service.state.lock().await;
            exact(state.sessions.iter().any(|s|s.id==session&&s.status==SessionStatus::Closed)&&session_operation::native_read_session(&state,app,&session),"Actual C reviewed terminal durable receipt changed")?;
            eprintln!("actual_myfm_abi_reviewed_verified_principal=true raw_bytes=70001 consumed_ack=true durable_close=true");
            Ok::<(),String>(())
        }.await;
        server.close().await?;result
    }.await;
    let joined = lease.stop_and_join().await;
    match (run, joined) {
        (Ok(()), Ok(proof)) => exact(
            proof.identity() == &identity,
            "Original reviewed host cleanup changed",
        ),
        (Err(e), Ok(_)) | (Ok(()), Err(e)) => Err(e),
        (Err(e), Err(join)) => Err(format!("{e}; original cleanup {join}")),
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "exact C ABI and root-owned principal in a private namespace only"]
async fn actual_myfm_public_abi_broad_verified_principal() {
    let probe = Probe::capture().expect("owned C probe exact artifact");
    let mut pair = OwnedMeshPair::new().expect("owned pair");
    let run = tokio::time::timeout(Duration::from_secs(140), broad(&mut pair, &probe)).await;
    let cleanup = tokio::time::timeout(Duration::from_secs(75), pair.cleanup()).await;
    assert!(
        matches!(cleanup, Ok(Ok(()))),
        "Original pair cleanup: {cleanup:?}"
    );
    assert!(matches!(run, Ok(Ok(()))), "Actual C ABI broad: {run:?}");
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "exact C ABI and reviewed approved descriptor in private namespace only"]
async fn actual_myfm_public_abi_reviewed_verified_principal() {
    let probe = Probe::capture().expect("owned C probe exact artifact");
    let mut pair = OwnedMeshPair::new().expect("owned pair");
    let run = tokio::time::timeout(Duration::from_secs(160), reviewed(&mut pair, &probe, false)).await;
    let cleanup = tokio::time::timeout(Duration::from_secs(75), pair.cleanup()).await;
    assert!(
        matches!(cleanup, Ok(Ok(()))),
        "Original pair cleanup: {cleanup:?}"
    );
    assert!(matches!(run, Ok(Ok(()))), "Actual C ABI reviewed: {run:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "exact C ABI v2 and reviewed original demand/descriptor in private namespace only"]
#[cfg(feature="reviewed-read-wake")]
async fn actual_myfm_public_abi_reviewed_v2_verified_principal_cold_wake() {
    let probe = Probe::capture().expect("owned exact v2 C probe artifact");
    let mut pair = OwnedMeshPair::new().expect("owned pair");
    let run = tokio::time::timeout(Duration::from_secs(180), reviewed(&mut pair, &probe, true)).await;
    let cleanup = tokio::time::timeout(Duration::from_secs(75), pair.cleanup()).await;
    assert!(matches!(cleanup, Ok(Ok(()))), "Original v2 pair cleanup: {cleanup:?}");
    assert!(matches!(run, Ok(Ok(()))), "Actual C ABI v2 reviewed: {run:?}");
}
