//! Actual private native provider / public ABI and encrypted wake fixtures.
#![cfg(all(test, target_os="linux", feature="desktop-owned-data"))]
use super::*;
use futures::FutureExt;
use std::{
    io::{BufRead, BufReader, Write},
    panic::AssertUnwindSafe,
    process::{Child, Command, Stdio},
    time::Duration,
};

struct OwnedChild(Child);
impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test(flavor="multi_thread", worker_threads=4)]
#[ignore="requires exact independently built public ABI probe and isolated owned runtime"]
async fn actual_public_abi_real_provider_uds_generation_and_raw_spoof() {
    let directory = tempfile::tempdir().unwrap();
    let state_root=directory.path().join("state");
    std::fs::create_dir(&state_root).unwrap();
    let service = CenteralService::open_with_state_key(state_root, Some([7;32])).unwrap();
    let checked = AssertUnwindSafe(async {
        service.set_local_public_key("a".repeat(64)).await.unwrap();
        {
            let mut state = service.state.lock().await;
            state.current_device_id = "b".repeat(64);
            state.devices = vec![DeviceRecord {id:"b".repeat(64), name:"Owned".into(),
                platform:"test".into(), added_at:1,last_seen_at:1,current:true,revoked:false}];
            service.persist(&state).unwrap();
        }
        let runtime = directory.path().join("runtime");
        std::fs::create_dir(&runtime).unwrap();
        let endpoint = runtime.join("centeral/endpoint.json");
        let original = centeral_sdk::Server::bind(&endpoint, service.clone()).await.unwrap();
        let (stop_original, stopped_original) = tokio::sync::oneshot::channel::<()>();
        let running_original = tokio::spawn(original.run_until(async { let _ = stopped_original.await; }));

        // Real authenticated legacy socket cannot claim either privileged
        // app now assigned to the opt-in verified executable descriptor.
        assert!(centeral_sdk::Client::connect_to("dev.mykb", &endpoint).await.is_err());
        // Feature-off releases must retain the existing MyFM raw connect
        // contract; only the explicitly selected new native flavor fences it.
        for app in ["dev.itsmesamey.mysync", "centeral.shared-folders"] {
            let result = centeral_sdk::Client::connect_to(app, &endpoint).await;
            assert_eq!(result.is_ok(), !cfg!(feature="desktop-native-folder"),
                "Unexpected typed folder admission gate for {app}");
        }
        let raw = centeral_sdk::Client::connect_to("app.smallthingz.dict", &endpoint).await.unwrap();
        assert!(raw.register_app("WikiDict", vec![]).await.is_err());
        drop(raw);
        assert!(service.state.lock().await.apps.is_empty());

        let probe = PathBuf::from(std::env::var_os("MYSYNC_ABI_PROBE").expect("owned fixture executable"));
        let expected = std::env::var("MYSYNC_ABI_PROBE_SHA").expect("owned fixture fingerprint");
        let library = PathBuf::from(std::env::var_os("MYSYNC_ABI_LIBRARY_DIR").expect("owned fixture library"));
        let library_digest = std::env::var("MYSYNC_ABI_LIBRARY_SHA").expect("owned fixture library fingerprint");
        let loaded_library=std::fs::canonicalize(library.join("libmysync.so.1")).unwrap();
        assert!(loaded_library.starts_with(std::fs::canonicalize(&library).unwrap()));
        assert_eq!(hex::encode(Sha256::digest(std::fs::read(&loaded_library).unwrap())),library_digest);
        let metadata = std::fs::symlink_metadata(&probe).unwrap();
        assert!(probe.is_absolute() && metadata.is_file() && metadata.len() <= 1024*1024);
        assert_eq!(std::fs::canonicalize(&probe).unwrap(),probe);
        assert_eq!(hex::encode(Sha256::digest(std::fs::read(&probe).unwrap())), expected);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<bool>();
        let (replace_tx, replace_rx) = std::sync::mpsc::channel::<()>();
        let child = tokio::task::spawn_blocking(move || {
            let mut child = OwnedChild(Command::new(probe).env_clear()
                .env("XDG_RUNTIME_DIR", runtime).env("LD_LIBRARY_PATH", library)
                .env("MYSYNC_EXPECTED_LIBRARY",loaded_library)
                .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit())
                .spawn().unwrap());
            let mut stdout = BufReader::new(child.0.stdout.take().unwrap());
            let mut line=String::new();
            let ready = stdout.read_line(&mut line).is_ok() && line == "ready\n";
            let _ = ready_tx.send(ready);
            if !ready || replace_rx.recv_timeout(Duration::from_secs(45)).is_err(){return false;}
            let mut input=child.0.stdin.take().unwrap();
            if input.write_all(b"x").is_err(){return false;}
            drop(input);
            child.0.wait().is_ok_and(|status|status.success())
        });
        assert!(tokio::time::timeout(Duration::from_secs(45),ready_rx).await.unwrap().unwrap());
        {
            let state=service.state.lock().await;
            assert_eq!(state.apps.len(),1);
            assert!(state.apps[0].id.starts_with("owned-app-v1:"));
            assert_eq!(state.resources.len(),1);
            assert_eq!(state.resources[0].key.app_id,state.apps[0].id);
            assert_eq!(state.resources[0].key.resource_id,"account-only-v1:fixture");
            assert!(scoped_local_owner(&state,&state.resources[0]));
        }
        stop_original.send(()).unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(10),running_original).await.unwrap().unwrap().is_ok());

        let successor = centeral_sdk::Server::bind(&endpoint, service.clone()).await.unwrap();
        let (stop_successor, stopped_successor) = tokio::sync::oneshot::channel::<()>();
        let running_successor = tokio::spawn(successor.run_until(async { let _ = stopped_successor.await; }));
        replace_tx.send(()).unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(15),child).await.unwrap().unwrap());
        stop_successor.send(()).unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(10),running_successor).await.unwrap().unwrap().is_ok());
    }).catch_unwind().await;
    service.local_integrations.shutdown().await.unwrap();
    service.controlled.stop();
    service.relay_tasks.close();
    service.pairing_invite_tasks.close();
    service.controlled.join().await;
    service.relay_tasks.shutdown().await;
    service.pairing_invite_tasks.shutdown().await;
    service.backends.shutdown().await.unwrap();
    if let Err(error)=checked { std::panic::resume_unwind(error); }
}

#[tokio::test(flavor="multi_thread", worker_threads=4)]
#[ignore="owned encrypted pair, exact accepted remote winner pulse"]
async fn actual_encrypted_remote_new_winner_pulses_only_current_subscription() {
    use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
    use centeral_sdk::protocol::{AppRegistration,ResourceRegistration,
        ACCOUNT_ONLY_RESOURCE_SCOPE_KEY,ACCOUNT_ONLY_RESOURCE_SCOPE_V1};
    const APP:&str="owned-resource-wake-fixture";
    const RESOURCE:&str="account-only-v1:opaque-state";
    const KEY:&str="opaque";

    async fn wait_value(service:&CenteralService,value:&[u8])->Result<(),String>{
        let limit=tokio::time::Instant::now()+Duration::from_secs(12);
        loop {
            if service.handle(APP,Request::KvGet{resource_id:RESOURCE.into(),key:KEY.into()}).await
                ==Response::Value(Some(value.to_vec())) {return Ok(());}
            if tokio::time::Instant::now()>=limit{return Err("owned replicated value unavailable".into());}
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    async fn put(service:&CenteralService,value:&[u8])->Result<(),String>{
        if service.handle(APP,Request::KvPut{resource_id:RESOURCE.into(),key:KEY.into(),value:value.to_vec()}).await!=Response::Applied{
            return Err("owned local append unavailable".into());
        }
        Ok(())
    }
    async fn exercise(pair:&mut OwnedMeshPair)->Result<(),String>{
        pair.setup().await?;
        let sender=pair.service(0)?;let receiver=pair.service(1)?;
        if !matches!(sender.handle(APP,Request::RegisterApp(AppRegistration{display_name:"Owned wake fixture".into(),protocols:vec![]})).await,Response::App(_)){
            return Err("owned fixture registration unavailable".into());
        }
        let Response::Resource(resource)=sender.handle(APP,Request::RegisterResource(ResourceRegistration{
            id:RESOURCE.into(),display_name:"Opaque".into(),kind:ResourceKind::KeyValue,
            metadata:BTreeMap::from([(ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(),ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into())]),
        })).await else{return Err("owned fixture resource unavailable".into());};
        put(&sender,b"first").await?;
        wait_value(&receiver,b"first").await?;
        let registry=&receiver.local_integrations.resource_wake;
        let mut events=registry.change_receiver();
        let subscription={
            let state=receiver.state.lock().await;
            registry.subscribe(&state,resource.clone(),false)?
        };
        put(&sender,b"second").await?;
        tokio::time::timeout(Duration::from_secs(12),events.changed()).await
            .map_err(|_|"owned wake unavailable")?.map_err(|_|"owned wake listener closed")?;
        wait_value(&receiver,b"second").await?;
        {
            let state=receiver.state.lock().await;
            if !subscription.take_current(&state)||subscription.take_current(&state){return Err("owned wake not exact-once coalesced".into());}
        }
        put(&sender,b"second").await?;
        if tokio::time::timeout(Duration::from_millis(500),events.changed()).await.is_ok(){
            return Err("unchanged opaque content signalled".into());
        }
        put(&sender,b"third").await?;
        tokio::time::timeout(Duration::from_secs(12),events.changed()).await
            .map_err(|_|"second owned wake unavailable")?.map_err(|_|"owned wake listener closed")?;
        wait_value(&receiver,b"third").await?;
        if !subscription.take_current(&*receiver.state.lock().await){return Err("second owned pulse missing".into());}
        drop(subscription);
        put(&sender,b"fourth").await?;
        wait_value(&receiver,b"fourth").await?;
        if tokio::time::timeout(Duration::from_millis(500),events.changed()).await.is_ok(){
            return Err("retired subscription signalled".into());
        }
        Ok(())
    }
    let mut pair=OwnedMeshPair::new().expect("owned fixture");
    let result=tokio::time::timeout(Duration::from_secs(100),AssertUnwindSafe(exercise(&mut pair)).catch_unwind()).await;
    let cleanup=tokio::time::timeout(Duration::from_secs(60),pair.cleanup()).await;
    assert!(matches!(cleanup,Ok(Ok(())))&&pair.owned_remaining().is_empty(),"owned wake cleanup incomplete");
    match result {
        Ok(Ok(Ok(())))=>{},
        Ok(Ok(Err(error)))=>panic!("Owned encrypted wake fixture: {error}"),
        Ok(Err(_))=>panic!("Owned encrypted wake fixture panicked"),
        Err(_)=>panic!("Owned encrypted wake fixture deadline"),
    }
}

// Add to service/local_typed_api_integration_tests.rs when private provider
// selected graph includes desktop-native-control. Existing OwnedChild retained.
#[cfg(feature = "desktop-native-control")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires exact native Control ABI probe/DSO in owned UID namespace"]
async fn actual_control_mode5_public_abi_paired_and_owner_generation() {
    use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
    use std::os::unix::fs::MetadataExt;
    const APP: &str = "app.smallthingz.control";
    const RESOURCE: &str = "account-only-v1:control.browser-sync.v1";
    async fn exercise(pair: &mut OwnedMeshPair) -> Result<(), String> {
        pair.setup().await?;
        let sender = pair.service(0)?;
        let peer = pair.service(1)?;
        let (account, sender_id) = {
            let state = sender.state.lock().await;
            (
                state.local_public_key.clone(),
                state.current_device_id.clone(),
            )
        };
        let peer_id = {
            let state = peer.state.lock().await;
            assert_eq!(state.local_public_key, account);
            state.current_device_id.clone()
        };
        assert_ne!(sender_id, peer_id);
        let root = tempfile::tempdir().map_err(|e| e.to_string())?;
        let runtime = root.path().join("runtime-a");
        let peer_runtime = root.path().join("runtime-b");
        std::fs::create_dir(&runtime).map_err(|e| e.to_string())?;
        std::fs::create_dir(&peer_runtime).map_err(|e| e.to_string())?;
        let ep = runtime.join("centeral/endpoint.json");
        let peer_ep = peer_runtime.join("centeral/endpoint.json");
        let probe = PathBuf::from("/usr/bin/control");
        for path in ["/", "/usr", "/usr/bin", "/usr/bin/control"] {
            let metadata = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
            assert_eq!(metadata.uid(), 0);
            assert_eq!(metadata.mode() & 0o022, 0);
            assert!(!metadata.file_type().is_symlink());
        }
        assert_eq!(std::fs::canonicalize(&probe).unwrap(), probe);
        assert_eq!(
            hex::encode(Sha256::digest(std::fs::read(&probe).unwrap())),
            std::env::var("MYSYNC_CONTROL_PROBE_SHA").unwrap()
        );
        let library = PathBuf::from(std::env::var_os("MYSYNC_ABI_LIBRARY_DIR").unwrap());
        let loaded = std::fs::canonicalize(library.join("libmysync.so.1")).unwrap();
        assert!(loaded.starts_with(std::fs::canonicalize(&library).unwrap()));
        assert_eq!(
            hex::encode(Sha256::digest(std::fs::read(&loaded).unwrap())),
            std::env::var("MYSYNC_ABI_LIBRARY_SHA").unwrap()
        );
        let original = centeral_sdk::Server::bind(&ep, sender.clone()).await.map_err(|e|e.to_string())?;
        let (stop_original, stopped) = tokio::sync::oneshot::channel::<()>();
        let original = tokio::spawn(original.run_until(async {
            let _ = stopped.await;
        }));
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<bool>();
        let (next_tx, next_rx) = std::sync::mpsc::channel::<()>();
        let child = {
            let probe = probe.clone();
            let library = library.clone();
            let loaded = loaded.clone();
            let account = account.clone();
            let sender_id = sender_id.clone();
            let peer_id = peer_id.clone();
            let runtime = runtime.clone();
            tokio::task::spawn_blocking(move || {
                let mut child = OwnedChild(
                    Command::new(probe)
                        .env_clear()
                        .env("XDG_RUNTIME_DIR", runtime)
                        .env("LD_LIBRARY_PATH", library)
                        .env("MYSYNC_EXPECTED_LIBRARY", loaded)
                        .env("MYSYNC_EXPECTED_ACCOUNT", account)
                        .env("MYSYNC_EXPECTED_LOCAL", sender_id)
                        .env("MYSYNC_EXPECTED_OTHER", peer_id)
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::inherit())
                        .spawn()
                        .unwrap(),
                );
                let proc_exe = std::fs::read_link(format!("/proc/{}/exe", child.0.id())).unwrap();
                assert_eq!(proc_exe, PathBuf::from("/usr/bin/control"));
                let mut stdout = BufReader::new(child.0.stdout.take().unwrap());
                let mut line = String::new();
                let ready = stdout.read_line(&mut line).is_ok() && line == "ready\n";
                let _ = ready_tx.send(ready);
                if !ready || next_rx.recv_timeout(Duration::from_secs(60)).is_err() {
                    return false;
                }
                let mut input = child.0.stdin.take().unwrap();
                if input.write_all(b"x").is_err() {
                    return false;
                }
                drop(input);
                let mut result = String::new();
                let _ = stdout.read_line(&mut result);
                println!("{result}");
                child.0.wait().is_ok_and(|s| s.success())
                    && result.contains("actual Control provider mode5")
            })
        };
        assert!(
            tokio::time::timeout(Duration::from_secs(55), ready_rx)
                .await
                .unwrap()
                .unwrap()
        );
        let writer = {
            let state = sender.state.lock().await;
            assert!(state.apps.iter().any(|row| row.id == APP));
            let row = state
                .resources
                .iter()
                .find(|row| row.key.app_id == APP && row.key.resource_id == RESOURCE)
                .expect("actual historical Control resource");
            assert!(scoped_local_owner(&state, row));
            state.current_device_id.clone()
        };
        // The retained peer uses its genuine independently paired account and
        // provider. Wait for exact historical registration to replicate before
        // allowing a read; never seed a new peer resource as a substitute.
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let found = {
                    let state = peer.state.lock().await;
                    state
                        .resources
                        .iter()
                        .any(|r| r.key.app_id == APP && r.key.resource_id == RESOURCE)
                };
                if found {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .map_err(|_| "Control historical peer registration not replicated")?;
        let peer_server = centeral_sdk::Server::bind(&peer_ep, peer.clone()).await.map_err(|e|e.to_string())?;
        let (stop_peer, stopped_peer) = tokio::sync::oneshot::channel::<()>();
        let peer_server = tokio::spawn(peer_server.run_until(async {
            let _ = stopped_peer.await;
        }));
        let checked = tokio::task::spawn_blocking(move || {
            let mut child = OwnedChild(
                Command::new(probe)
                    .env_clear()
                    .env("XDG_RUNTIME_DIR", peer_runtime)
                    .env("LD_LIBRARY_PATH", library)
                    .env("MYSYNC_EXPECTED_LIBRARY", loaded)
                    .env("MYSYNC_EXPECTED_ACCOUNT", account)
                    .env("MYSYNC_EXPECTED_LOCAL", peer_id)
                    .env("MYSYNC_EXPECTED_OTHER", sender_id)
                    .env("MYSYNC_CONTROL_PROBE_PEER_WRITER", writer)
                    .stdin(Stdio::null())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit())
                    .spawn()
                    .unwrap(),
            );
            child.0.wait().is_ok_and(|s| s.success())
        });
        assert!(
            tokio::time::timeout(Duration::from_secs(30), checked)
                .await
                .unwrap()
                .unwrap()
        );
        stop_peer.send(()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(10), peer_server)
                .await
                .unwrap()
                .unwrap()
                .is_ok()
        );
        stop_original.send(()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(10), original)
                .await
                .unwrap()
                .unwrap()
                .is_ok()
        );
        let successor = centeral_sdk::Server::bind(&ep, sender.clone()).await.map_err(|e|e.to_string())?;
        let (stop_successor, stopped_successor) = tokio::sync::oneshot::channel::<()>();
        let successor = tokio::spawn(successor.run_until(async {
            let _ = stopped_successor.await;
        }));
        next_tx.send(()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(20), child)
                .await
                .unwrap()
                .unwrap()
        );
        stop_successor.send(()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(10), successor)
                .await
                .unwrap()
                .unwrap()
                .is_ok()
        );
        Ok(())
    }
    let mut pair = OwnedMeshPair::new().unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(150),
        AssertUnwindSafe(exercise(&mut pair)).catch_unwind(),
    )
    .await;
    let cleanup = tokio::time::timeout(Duration::from_secs(60), pair.cleanup()).await;
    assert!(matches!(cleanup, Ok(Ok(()))) && pair.owned_remaining().is_empty());
    match result {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(e))) => panic!("Control paired fixture: {e}"),
        Ok(Err(_)) => panic!("Control paired fixture panicked"),
        Err(_) => panic!("Control paired fixture deadline"),
    }
}

// Append to src/service/local_typed_api_integration_tests.rs after the
// existing mode5 fixture. Exact real provider/receiver; no mock transport.
#[cfg(feature = "desktop-native-control-file")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires exact verified /usr/bin/control C probe and isolated actual encrypted pair"]
async fn actual_control_file_mode6_7_public_abi_paired() {
    use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
    use centeral_sdk::{
        file_transfer::{PROTOCOL, TransferOffer},
        protocol::Event,
    };
    use std::os::unix::fs::MetadataExt;
    const APP: &str = crate::direct_file_sender::APP_ID;
    struct Provider {
        stop: Option<tokio::sync::oneshot::Sender<()>>,
        join: Option<tokio::task::JoinHandle<Result<(), String>>>,
    }
    impl Drop for Provider {
        fn drop(&mut self) {
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
        }
    }
    impl Provider {
        async fn start(path: &Path, service: CenteralService) -> Result<Self, String> {
            let server = centeral_sdk::Server::bind(path, service)
                .await
                .map_err(|e| e.to_string())?;
            let (stop, stopped) = tokio::sync::oneshot::channel();
            let join = tokio::spawn(async move {
                server
                    .run_until(async {
                        let _ = stopped.await;
                    })
                    .await
                    .map_err(|e| e.to_string())
            });
            Ok(Self {
                stop: Some(stop),
                join: Some(join),
            })
        }
        async fn close(&mut self) -> Result<(), String> {
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
            if let Some(join) = self.join.as_mut() {
                tokio::time::timeout(Duration::from_secs(15), join)
                    .await
                    .map_err(|_| "provider stop deadline".to_string())?
                    .map_err(|e| e.to_string())??;
                self.join.take();
            }
            Ok(())
        }
    }
    #[derive(Clone)]
    struct Probe {
        path: PathBuf,
        library: PathBuf,
        loaded: PathBuf,
        runtime: PathBuf,
        account: String,
        local: String,
        peer: String,
        digest: String,
    }
    impl Probe {
        fn command(&self) -> Command {
            let mut c = Command::new(&self.path);
            c.env_clear()
                .env("XDG_RUNTIME_DIR", &self.runtime)
                .env("LD_LIBRARY_PATH", &self.library)
                .env("MYSYNC_EXPECTED_LIBRARY", &self.loaded)
                .env("MYSYNC_EXPECTED_ACCOUNT", &self.account)
                .env("MYSYNC_EXPECTED_LOCAL", &self.local)
                .env("MYSYNC_EXPECTED_OTHER", &self.peer)
                .env("MYSYNC_EXPECTED_SHA", &self.digest);
            c
        }
        fn verify_child(&self, c: &Child) -> Result<(), String> {
            if std::fs::read_link(format!("/proc/{}/exe", c.id())).map_err(|e| e.to_string())?
                != self.path
            {
                return Err("actual Control principal changed".into());
            }
            Ok(())
        }
    }
    async fn marker(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
        expected: &str,
    ) -> Result<(), String> {
        let actual = tokio::time::timeout(Duration::from_secs(100), rx.recv())
            .await
            .map_err(|_| "Control file marker deadline".to_string())?
            .ok_or("Control file probe ended before marker")?;
        if actual.trim() != expected {
            return Err(format!("Unexpected Control file marker: {actual:?}"));
        }
        Ok(())
    }
    async fn exercise(pair: &mut OwnedMeshPair) -> Result<(), String> {
        pair.enable_control_file_fixture()?;
        pair.setup().await?;
        let sender = pair.service(0)?;
        let peer = pair.service(1)?;
        let (account, local) = {
            let s = sender.state.lock().await;
            (s.local_public_key.clone(), s.current_device_id.clone())
        };
        let remote = {
            let s = peer.state.lock().await;
            assert_eq!(s.local_public_key, account);
            s.current_device_id.clone()
        };
        assert_ne!(local, remote);
        // Both original peer registrations are actual and independently local.
        let source_client = pair.pair().client(0, APP).await?;
        let receiver = pair.pair().client(1, APP).await?;
        for client in [&source_client, &receiver] {
            client
                .register_app("Centeral file transfers", vec![PROTOCOL.into()])
                .await
                .map_err(|e| e.to_string())?;
            let registration = client
                .app_registration_binding()
                .await
                .map_err(|e| e.to_string())?
                .ok_or("actual file registration absent")?;
            assert_eq!(registration.app.id, APP);
            assert_eq!(registration.app.protocols, vec![PROTOCOL.to_owned()]);
        }
        let root = tempfile::tempdir().map_err(|e| e.to_string())?;
        let runtime = root.path().join("runtime");
        std::fs::create_dir(&runtime).map_err(|e| e.to_string())?;
        let destination = root.path().join("received");
        std::fs::create_dir(&destination).map_err(|e| e.to_string())?;
        let path = PathBuf::from("/usr/bin/control");
        for item in ["/", "/usr", "/usr/bin", "/usr/bin/control"] {
            let m = std::fs::symlink_metadata(item).map_err(|e| e.to_string())?;
            assert_eq!(m.uid(), 0);
            assert_eq!(m.mode() & 0o022, 0);
            assert!(!m.file_type().is_symlink());
        }
        assert_eq!(std::fs::canonicalize(&path).unwrap(), path);
        assert_eq!(
            hex::encode(Sha256::digest(std::fs::read(&path).unwrap())),
            std::env::var("MYSYNC_CONTROL_FILE_PROBE_SHA").unwrap()
        );
        let library = PathBuf::from(std::env::var_os("MYSYNC_ABI_LIBRARY_DIR").unwrap());
        let loaded = std::fs::canonicalize(library.join("libmysync.so.1")).unwrap();
        assert!(loaded.starts_with(std::fs::canonicalize(&library).unwrap()));
        assert_eq!(
            hex::encode(Sha256::digest(std::fs::read(&loaded).unwrap())),
            std::env::var("MYSYNC_ABI_LIBRARY_SHA").unwrap()
        );
        let bytes: Vec<u8> = (0..70_001).map(|n| (n % 251) as u8).collect();
        let probe = Probe {
            path,
            library,
            loaded,
            runtime: runtime.clone(),
            account: account.clone(),
            local: local.clone(),
            peer: remote.clone(),
            digest: hex::encode(Sha256::digest(&bytes)),
        };
        let endpoint = runtime.join("centeral/endpoint.json");
        let mut original = Provider::start(&endpoint, sender.clone()).await?;
        let (mut peer_result, mut child_result) = (None, None);
        let result = AssertUnwindSafe(async {
            let receiver_task = {
                let receiver = pair.pair().client(1, APP).await?;
                let destination = destination.clone();
                let account = account.clone();
                let local = local.clone();
                let bytes = bytes.clone();
                tokio::spawn(async move {
                    tokio::time::timeout(
                        Duration::from_secs(100),
                        crate::direct_file_sender::tests::receive_one(
                            &receiver,
                            destination,
                            account,
                            local,
                            bytes,
                        ),
                    )
                    .await
                    .map_err(|_| "actual receiver deadline".to_string())?
                })
            };
            peer_result = Some(receiver_task);
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let (advance, next) = std::sync::mpsc::channel::<()>();
            let worker_probe = probe.clone();
            let child = tokio::task::spawn_blocking(move || -> Result<(), String> {
                let mut child = OwnedChild(
                    worker_probe
                        .command()
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::inherit())
                        .spawn()
                        .map_err(|e| e.to_string())?,
                );
                worker_probe.verify_child(&child.0)?;
                let mut stdout =
                    BufReader::new(child.0.stdout.take().ok_or("probe stdout absent")?);
                let mut stdin = child.0.stdin.take().ok_or("probe stdin absent")?;
                loop {
                    let mut line = String::new();
                    if stdout.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
                        break;
                    }
                    let pause =
                        matches!(line.trim(), "second_retained" | "original_cancel_durable");
                    tx.send(line).map_err(|_| "original probe parent retired")?;
                    if pause {
                        next.recv_timeout(Duration::from_secs(100))
                            .map_err(|_| "original probe wait deadline")?;
                        stdin
                            .write_all(b"x")
                            .and_then(|_| stdin.flush())
                            .map_err(|e| e.to_string())?;
                    }
                }
                if !child.0.wait().map_err(|e| e.to_string())?.success() {
                    return Err("actual Control file probe failed".into());
                }
                Ok(())
            });
            child_result = Some(child);
            marker(&mut rx, "first_admitted").await?;
            marker(&mut rx, "first_durable_completed").await?;
            peer_result
                .as_mut()
                .unwrap()
                .await
                .map_err(|e| e.to_string())??;
            peer_result.take();
            assert_eq!(
                std::fs::read(destination.join("received.bin")).map_err(|e| e.to_string())?,
                bytes
            );
            marker(&mut rx, "second_retained").await?;
            // A different real kernel-authenticated Control process may
            // inspect exact status, but cannot cancel the original actor.
            let other = probe.clone();
            let other_result = tokio::task::spawn_blocking(move || -> Result<(), String> {
                let mut child = OwnedChild(
                    other
                        .command()
                        .arg("other")
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::inherit())
                        .spawn()
                        .map_err(|e| e.to_string())?,
                );
                other.verify_child(&child.0)?;
                let mut stdout =
                    BufReader::new(child.0.stdout.take().ok_or("other stdout absent")?);
                let mut line = String::new();
                stdout.read_line(&mut line).map_err(|e| e.to_string())?;
                if line.trim() != "other_ready" {
                    return Err("other process readiness missing".into());
                }
                let mut stdin = child.0.stdin.take().ok_or("other stdin absent")?;
                stdin
                    .write_all(b"x")
                    .and_then(|_| stdin.flush())
                    .map_err(|e| e.to_string())?;
                line.clear();
                stdout.read_line(&mut line).map_err(|e| e.to_string())?;
                if line.trim() != "other_status_allowed_cancel_refused"
                    || !child.0.wait().map_err(|e| e.to_string())?.success()
                {
                    return Err("other process original cancel admission invalid".into());
                }
                Ok(())
            })
            .await
            .map_err(|e| e.to_string())?;
            other_result?;
            advance.send(()).map_err(|_| "original command retired")?;
            marker(&mut rx, "original_cancel_durable").await?;
            // The real peer's event ledger must contain exactly one first
            // offer despite the duplicate Start; no fabricated receipt.
            let events = receiver
                .poll_events(0, 64)
                .await
                .map_err(|e| e.to_string())?;
            let first = events
                .iter()
                .filter(|row| match &row.event {
                    Event::SessionRequested(session)
                        if session.protocol == PROTOCOL && session.owner_app == APP =>
                    {
                        TransferOffer::from_metadata(&session.metadata)
                            .is_ok_and(|offer| offer.id == "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee")
                    }
                    _ => false,
                })
                .count();
            assert_eq!(first, 1);
            original.close().await?;
            let mut successor = Provider::start(&endpoint, sender.clone()).await?;
            let successor_result = async {
                advance.send(()).map_err(|_| "original command retired")?;
                marker(&mut rx, "old_provider_generation_refused").await?;
                marker(&mut rx, "successor_exact_durable_status_only").await?;
                child_result
                    .as_mut()
                    .unwrap()
                    .await
                    .map_err(|e| e.to_string())??;
                child_result.take();
                Ok::<(), String>(())
            }
            .await;
            successor.close().await?;
            successor_result?;
            println!(
                "ACTUAL_CONTROL_FILE_MODE6_7_ORIGINAL_FD_ENCRYPTED_PAIR_CANCEL_AND_SUCCESSOR_PASS"
            );
            Ok::<(), String>(())
        })
        .catch_unwind()
        .await;
        if let Some(mut task) = peer_result {
            task.abort();
            let _ = (&mut task).await;
        }
        // Dropping the parent signal sender above releases the original
        // blocking child's bounded wait; join before cleaning the pair.
        if let Some(mut task) = child_result {
            let _ = tokio::time::timeout(Duration::from_secs(110), &mut task).await;
        }
        original.close().await?;
        match result {
            Ok(r) => r,
            Err(_) => Err("actual Control file paired fixture panicked".into()),
        }
    }
    let mut pair = OwnedMeshPair::new().unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(350),
        AssertUnwindSafe(exercise(&mut pair)).catch_unwind(),
    )
    .await;
    let cleanup = tokio::time::timeout(Duration::from_secs(60), pair.cleanup()).await;
    assert!(matches!(cleanup, Ok(Ok(()))) && pair.owned_remaining().is_empty());
    match result {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(error))) => panic!("actual Control file fixture: {error}"),
        Ok(Err(_)) => panic!("actual Control file fixture panicked"),
        Err(_) => panic!("actual Control file fixture deadline"),
    }
}

// Actual private loopback encrypted account pairing plus exact public C ABI.
// No injected pairing rows, user endpoints, host status or synthetic publish.
#[cfg(feature = "desktop-native-control")]
#[tokio::test(flavor="multi_thread",worker_threads=4)]
#[ignore="requires exact owned C probe, DSO and native peer pair"]
async fn actual_control_head_watch_native_paired_debt_burst() {
    use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
    use std::os::unix::fs::MetadataExt;
    const APP:&str="app.smallthingz.control";
    const RESOURCE:&str="account-only-v1:control.browser-sync.v1";
    struct Probe {
        child:Child,
        input:std::process::ChildStdin,
        replies:std::sync::mpsc::Receiver<String>,
        reader:Option<std::thread::JoinHandle<()>>,
    }
    impl Probe {
        fn start(role:&str,runtime:&Path,library:&Path,loaded:&Path,account:&str,local:&str,peer:&str)->Result<Self,String>{
            let mut child=Command::new("/usr/bin/control").env_clear()
                .env("XDG_RUNTIME_DIR",runtime).env("LD_LIBRARY_PATH",library)
                .env("MYSYNC_EXPECTED_LIBRARY",loaded).env("MYSYNC_EXPECTED_ACCOUNT",account)
                .env("MYSYNC_EXPECTED_LOCAL",local).env("MYSYNC_EXPECTED_OTHER",peer)
                .env("MYSYNC_HEAD_PROBE_MODE",role).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit())
                .spawn().map_err(|e|e.to_string())?;
            let result=std::fs::read_link(format!("/proc/{}/exe",child.id()));
            if !result.is_ok_and(|actual|actual==PathBuf::from("/usr/bin/control")){
                let _=child.kill();let _=child.wait();return Err("actual native Control principal differs".into())
            }
            let input=child.stdin.take().expect("piped original child");
            let stdout=child.stdout.take().expect("piped original child");
            let (tx,replies)=std::sync::mpsc::channel();
            let reader=std::thread::spawn(move||{
                for row in BufReader::new(stdout).lines(){
                    let Ok(row)=row else{break};if tx.send(row).is_err(){break}
                }
            });
            Ok(Self{child,input,replies,reader:Some(reader)})
        }
        fn send(&mut self,command:&str)->Result<(),String>{
            writeln!(self.input,"{command}").and_then(|_|self.input.flush()).map_err(|e|e.to_string())
        }
        fn expect(&self,expected:&str)->Result<(),String>{
            let row=tokio::task::block_in_place(||self.replies.recv_timeout(Duration::from_secs(12))).map_err(|e|format!("native {expected} unavailable: {e}"))?;
            if row!=expected{return Err(format!("native expected {expected}, got {row}"))}Ok(())
        }
        fn silent(&self)->Result<(),String>{
            match tokio::task::block_in_place(||self.replies.recv_timeout(Duration::from_millis(500))){
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)=>Ok(()),
                Ok(row)=>Err(format!("unexpected native head receipt: {row}")),
                Err(_)=>Err("original native probe exited during idle wait".into()),
            }
        }
        fn finish(&mut self)->Result<(),String>{
            self.send("q")?;self.expect("done")?;
            let status=tokio::task::block_in_place(||self.child.wait()).map_err(|e|e.to_string())?;
            if !status.success(){return Err("original native probe failed".into())}
            if let Some(reader)=self.reader.take(){reader.join().map_err(|_|"native probe reader panicked")?;}
            Ok(())
        }
    }
    impl Drop for Probe {
        fn drop(&mut self){
            let _=self.child.kill();let _=self.child.wait();
            if let Some(reader)=self.reader.take(){let _=reader.join();}
        }
    }
    async fn resource(service:&CenteralService)->Result<ResourceRecord,String>{
        tokio::time::timeout(Duration::from_secs(15),async{
            loop{
                let found={let state=service.state.lock().await;state.resources.iter()
                    .find(|r|r.key.app_id==APP&&r.key.resource_id==RESOURCE&&scoped_local_owner(&state,r)).cloned()};
                if let Some(resource)=found{return resource}
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.map_err(|_|"real replicated Control resource unavailable".into())
    }
    async fn winner(sender:&CenteralService,resource:&ResourceRecord,key:&str)->Result<(centeral_core::kv::KvOp,String,Vec<u8>),String>{
        let op=sender.materialize_kv_entry_with_backend(resource,key,&sender.backends).await
            .map_err(|_|"actual original backend winner failed")?.ok_or("actual original winner absent")?;
        let blocks=sender.backends.blocks(sender.resource_path(&resource.key),0,32).await?;
        for (index,block) in blocks.into_iter().enumerate(){
            let(id,payload)=decode_core_entry_ref(&resource.key,index as u64,&block);
            if centeral_core::kv::KvOp::decode(payload).ok().as_ref()==Some(&op){return Ok((op,id.into_owned(),payload.to_vec()))}
        }
        Err("exact original core body absent".into())
    }
    async fn durable(receiver:&CenteralService,resource:&ResourceRecord,op:&centeral_core::kv::KvOp,id:&str)->Result<(),String>{
        let storage=storage_id(&resource.key);
        tokio::time::timeout(Duration::from_secs(15),async{
            loop{
                {
                    let _lifecycle=receiver.resource_lifecycle_lock(&storage).lock_owned().await;
                    let current=receiver.materialize_kv_entry_with_backend(resource,&op.key,&receiver.backends).await.ok().flatten();
                    let state=receiver.state.lock().await;
                    if current.as_ref()==Some(op)&&receiver.resource_inventory_durability.covers(&state,&storage,mutation_sequence(id),Some(op.revision.counter)){return;}
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.map_err(|_|"actual encrypted replica durability/bytes unavailable".into())
    }
    async fn exercise(pair:&mut OwnedMeshPair)->Result<(),String>{
        pair.setup().await?;
        let sender=pair.service(0)?;let receiver=pair.service(1)?;
        let(account,sender_id)={let state=sender.state.lock().await;(state.local_public_key.clone(),state.current_device_id.clone())};
        let receiver_id={let state=receiver.state.lock().await;assert_eq!(state.local_public_key,account);state.current_device_id.clone()};
        assert_ne!(sender_id,receiver_id);
        let sender_key=decode_public_key(&sender_id)?;
        let receiver_key=decode_public_key(&receiver_id)?;
        let root=tempfile::tempdir().map_err(|e|e.to_string())?;
        let runtime=root.path().join("writer");let peer_runtime=root.path().join("watcher");
        std::fs::create_dir(&runtime).map_err(|e|e.to_string())?;
        std::fs::create_dir(&peer_runtime).map_err(|e|e.to_string())?;
        for path in ["/","/usr","/usr/bin","/usr/bin/control"]{
            let metadata=std::fs::symlink_metadata(path).map_err(|e|e.to_string())?;
            assert_eq!(metadata.uid(),0);assert_eq!(metadata.mode()&0o022,0);assert!(!metadata.file_type().is_symlink());
        }
        assert_eq!(hex::encode(Sha256::digest(std::fs::read("/usr/bin/control").unwrap())),std::env::var("MYSYNC_CONTROL_HEAD_PROBE_SHA").unwrap());
        let library=PathBuf::from(std::env::var_os("MYSYNC_ABI_LIBRARY_DIR").unwrap());
        let loaded=std::fs::canonicalize(library.join("libmysync.so.1")).unwrap();
        assert!(loaded.starts_with(std::fs::canonicalize(&library).unwrap()));
        assert_eq!(hex::encode(Sha256::digest(std::fs::read(&loaded).unwrap())),std::env::var("MYSYNC_ABI_LIBRARY_SHA").unwrap());
        let a=centeral_sdk::Server::bind(&runtime.join("centeral/endpoint.json"),sender.clone()).await.map_err(|e|e.to_string())?;
        let b=centeral_sdk::Server::bind(&peer_runtime.join("centeral/endpoint.json"),receiver.clone()).await.map_err(|e|e.to_string())?;
        let (stop_a,stopped_a)=tokio::sync::oneshot::channel::<()>();
        let (stop_b,stopped_b)=tokio::sync::oneshot::channel::<()>();
        let a=tokio::spawn(a.run_until(async{let _=stopped_a.await;}));
        let b=tokio::spawn(b.run_until(async{let _=stopped_b.await;}));
        let mut stop_b=Some(stop_b);let mut b=Some(b);
        let checked=AssertUnwindSafe(async{
            let mut writer=Probe::start("writer",&runtime,&library,&loaded,&account,&sender_id,&receiver_id)?;
            writer.expect("writer-ready")?;
            let source=resource(&sender).await?;let remote=resource(&receiver).await?;assert_eq!(source,remote);
            let head=format!("writer/{sender_id}/index");let blob=format!("writer/{sender_id}/blob/{}/0","e".repeat(64));
            let(initial,id,block)=winner(&sender,&source,&head).await?;
            durable(&receiver,&remote,&initial,&id).await?;
            let mut watch=Probe::start("watcher",&peer_runtime,&library,&loaded,&account,&receiver_id,&sender_id)?;
            watch.expect("initial-head0")?;
            watch.send("w")?;watch.expect("waiting")?;
            // Send the exact already stored body via the existing authenticated
            // replay path. The following real blob establishes ordered receipt,
            // not merely a local send success. Neither may wake a head waiter.
            let target={let state=sender.state.lock().await;sender.own_device_route(&state,receiver_key).ok_or("actual replay route unavailable")?};
            let mut replay=sender.clone();replay.peer_replay_target=Some(target);
            replay.send_resource_mutation_frame(&[receiver_key],&[],"",&source,&id,ResourceMutationRef::CoreBlock{block:&block}).await?;
            writer.send("b")?;writer.expect("blob-written")?;
            let(op,blob_id,_)=winner(&sender,&source,&blob).await?;
            durable(&receiver,&remote,&op,&blob_id).await?;
            watch.silent()?;
            writer.send("1")?;writer.expect("head-written")?;
            let(op,id,_)=winner(&sender,&source,&head).await?;
            durable(&receiver,&remote,&op,&id).await?;
            watch.expect("event 0 2")?;
            watch.send("r1")?;watch.expect("head-read")?;
            watch.send("b")?;watch.expect("blob-read")?;
            // Let legitimate initial receipt/reconciliation retire before
            // introducing one deliberate fixture recovery debt. No authority
            // is fabricated, and this is the actual encrypted peer's route.
            tokio::time::timeout(Duration::from_secs(20),async{
                loop{let c=receiver.live_receipt_tracker.owned_compact_counts();if c.0==0&&c.1==0&&c.2==0&&!c.4{return;}tokio::time::sleep(Duration::from_millis(20)).await;}
            }).await.map_err(|_|"prior receipt work did not retire")?;
            let debt=resource_recovery_debt::Peer::new(&account,&account,sender_key,resource_recovery_debt::Direction::Outbound).unwrap();
            {
                let mut state=receiver.state.lock().await;
                assert!(receiver.own_device_route(&state,sender_key).is_some());
                state.resource_recovery_debt.record_peer_inventory(&debt,resource_recovery_debt::Reason::InventoryNeeded)?;
                receiver.persist(&state)?;
            }
            let before=receiver.live_receipt_tracker.owned_folded_counters();
            for digit in ["2","3","4"]{writer.send(digit)?;writer.expect("head-written")?;}
            let(op,id,_)=winner(&sender,&source,&head).await?;
            durable(&receiver,&remote,&op,&id).await?;
            let after=receiver.live_receipt_tracker.owned_folded_counters();
            assert_eq!(after.0-before.0,3,"three actual accepted incoming bodies");
            assert_eq!(after.1,before.1,"no premature additional inventory pass");
            assert_eq!(receiver.live_receipt_tracker.owned_compact_counts().2,1,"one exact pending peer recovery");
            watch.send("w")?;watch.expect("waiting")?;watch.expect("event 0 2")?;
            watch.send("r4")?;watch.expect("head-read")?;
            watch.send("a")?;watch.expect("cancel-waiting")?;watch.silent()?;
            watch.send("x")?;watch.expect("cancel-retired")?;
            tokio::time::timeout(Duration::from_secs(15),async{
                loop{if receiver.live_receipt_tracker.owned_folded_counters().1>before.1{return;}tokio::time::sleep(Duration::from_millis(20)).await;}
            }).await.map_err(|_|"folded recovery did not become eligible")?;
            assert_eq!(receiver.live_receipt_tracker.owned_folded_counters().1,before.1+1,"one real inventory pass admitted");
            watch.send("n")?;watch.expect("rebind-initial")?;
            watch.send("r4")?;watch.expect("head-read")?;
            watch.send("w")?;watch.expect("waiting")?;watch.silent()?;
            stop_b.take().ok_or("original peer server already stopped")?.send(()).map_err(|_|"peer stop unavailable")?;
            let peer_server=b.take().ok_or("peer server absent")?;
            tokio::time::timeout(Duration::from_secs(10),peer_server).await.map_err(|_|"peer server not joined")?.map_err(|e|e.to_string())?.map_err(|e|e.to_string())?;
            watch.expect("event 3 0")?;
            watch.send("w")?;watch.expect("waiting")?;watch.expect("event 4 0")?;
            watch.finish()?;writer.finish()?;
            println!("actual paired Control head: initial, duplicate+blob silent, durable changed, three-to-one debt, coalesced final, canceled, rebind, provider retired");
            Ok::<(),String>(())
        }).catch_unwind().await;
        if let Some(stop)=stop_b{let _=stop.send(());}
        if let Some(peer_server)=b{
            tokio::time::timeout(Duration::from_secs(10),peer_server).await.map_err(|_|"peer server cleanup not joined")?.map_err(|e|e.to_string())?.map_err(|e|e.to_string())?;
        }
        let _=stop_a.send(());
        tokio::time::timeout(Duration::from_secs(10),a).await.map_err(|_|"writer server cleanup not joined")?.map_err(|e|e.to_string())?.map_err(|e|e.to_string())?;
        match checked{Ok(result)=>result,Err(error)=>std::panic::resume_unwind(error)}
    }
    let mut pair=OwnedMeshPair::new().expect("owned fixture");
    let result=tokio::time::timeout(Duration::from_secs(180),AssertUnwindSafe(exercise(&mut pair)).catch_unwind()).await;
    let cleanup=tokio::time::timeout(Duration::from_secs(60),pair.cleanup()).await;
    assert!(matches!(cleanup,Ok(Ok(())))&&pair.owned_remaining().is_empty(),"owned head peer cleanup incomplete");
    match result{
        Ok(Ok(Ok(())))=>{},Ok(Ok(Err(error)))=>panic!("Control head pair: {error}"),
        Ok(Err(error))=>std::panic::resume_unwind(error),Err(_)=>panic!("Control head pair deadline")
    }
}
