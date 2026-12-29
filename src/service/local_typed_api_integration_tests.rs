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
