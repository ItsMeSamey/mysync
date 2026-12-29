//! Actual private MyMail executable + public DSO + real service/owned
//! backend. Run only inside an isolated root-owned mount namespace.
use super::*;
use futures::FutureExt;
use std::{fs,io::{BufRead,BufReader,Write},os::unix::fs::{MetadataExt,OpenOptionsExt},panic::AssertUnwindSafe,
    path::{Path,PathBuf},process::{Child,Command,Stdio},time::Duration};

struct OwnedChild(Child);
impl Drop for OwnedChild{fn drop(&mut self){let _=self.0.kill();let _=self.0.wait();}}
fn exact_artifact(path:&Path,digest_var:&str){
    assert!(path.is_absolute()&&fs::canonicalize(path).unwrap()==path);
    assert_eq!(hex::encode(Sha256::digest(fs::read(path).unwrap())),std::env::var(digest_var).unwrap());
}
fn check_artifacts()->(PathBuf,PathBuf){
    assert_eq!(std::env::var("MYMAIL_OWNED_FIXTURE").as_deref(),Ok("1"));
    let executable=PathBuf::from("/usr/bin/mymail");
    for path in [Path::new("/"),Path::new("/usr"),Path::new("/usr/bin"),&executable]{
        let meta=fs::symlink_metadata(path).unwrap();
        assert!(meta.uid()==0&&meta.mode()&0o022==0);
    }
    exact_artifact(&executable,"MYMAIL_FIXTURE_EXEC_SHA");
    let library=PathBuf::from(std::env::var_os("MYMAIL_FIXTURE_LIB_DIR").expect("exact private DSO directory"));
    let loaded=fs::canonicalize(library.join("libmysync.so.1")).unwrap();
    assert!(loaded.starts_with(&library));
    exact_artifact(&loaded,"MYMAIL_FIXTURE_LIB_SHA");
    (executable,library)
}
fn exact_loaded(child:&OwnedChild,library:&Path){
    let expected=fs::canonicalize(library.join("libmysync.so.1")).unwrap();
    let deadline=std::time::Instant::now()+Duration::from_secs(2);
    loop{
        let maps=fs::read_to_string(format!("/proc/{}/maps",child.0.id())).unwrap();
        if maps.lines().any(|line|line.split_whitespace().last()==expected.to_str()){break;}
        assert!(std::time::Instant::now()<deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
}
fn run_child(executable:&Path,library:&Path,root:&Path,kind:&str)->OwnedChild{
    let mut command=Command::new(executable);
    command.env_clear().env("MYMAIL_OWNED_FIXTURE","1").env("MYMAIL_FIXTURE_ROOT",root).env("MYMAIL_FIXTURE_KIND",kind)
        .env("XDG_RUNTIME_DIR",root.join("runtime")).env("XDG_STATE_HOME",root.join("state-home"))
        .env("XDG_CONFIG_HOME",root.join("config")).env("HOME",root.join("home"))
        .env("LD_LIBRARY_PATH",library)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
    if kind!="product"{
        command.stdout(Stdio::inherit());
        let test=if kind.starts_with("initial"){
            "mysync_direct_provider_fixture::real_mymail_reviewed_initial_seed_is_one_use"
        }else{"mysync_direct_provider_fixture::real_mymail_worker_historical_owner_and_no_replay"};
        command.args(["--ignored","--exact",test,"--nocapture"]);
    }else{command.arg("--core");}
    OwnedChild(command.spawn().unwrap())
}
fn req(child:&mut OwnedChild,out:&mut BufReader<std::process::ChildStdout>,value:serde_json::Value)->serde_json::Value{
    child.0.stdin.as_mut().unwrap().write_all(format!("{value}\n").as_bytes()).unwrap();
    child.0.stdin.as_mut().unwrap().flush().unwrap();
    let mut line=String::new();
    assert!(out.read_line(&mut line).unwrap()>0);
    serde_json::from_str(&line).expect("real MyMail core reply")
}

struct Live;
impl Read for Live{fn read(&mut self,_:&mut[u8])->std::io::Result<usize>{unreachable!("fixture seed only")}}
impl Write for Live{
    fn write(&mut self,_:&[u8])->std::io::Result<usize>{unreachable!("fixture seed only")}
    fn flush(&mut self)->std::io::Result<()>{unreachable!("fixture seed only")}
}
impl PasswordsTransport for Live{fn check_live(&mut self)->std::io::Result<()>{Ok(())}}

fn original()->serde_json::Value{
    serde_json::json!({"host":"imap.fixture.invalid","user":"owned-fixture@example.invalid","password":"original-test-only"})
}

async fn seed(service:&CenteralService,account:&str,local:&str,kind:&str){
    service.set_local_public_key(account.into()).await.unwrap();
    {
        let mut state=service.state.lock().await;
        state.current_device_id=local.into();
        state.devices=vec![DeviceRecord{id:local.into(),name:"Owned fixture".into(),platform:"test".into(),
            added_at:1,last_seen_at:1,current:true,revoked:false}];
        if kind=="initial-paired"{state.devices.push(DeviceRecord{id:"c".repeat(64),name:"Fixture peer".into(),platform:"test".into(),
            added_at:1,last_seen_at:1,current:false,revoked:false});}
        service.persist(&state).unwrap();
    }
    if matches!(kind,"initial"|"initial-paired"){return;}
    // Test-only original installed-app descriptor. The real external
    // consumer still passes the kernel executable principal, never this
    // in-process test constructor.
    let actor=open_descriptor(service.clone(),account.into(),OwnDataDescriptor::mail(),None).await.unwrap();
    assert!(matches!(actor.mail_execute(MailOperation::RegisterApp,&mut Live).await.unwrap(),OwnDataReply::Applied));
    for resource in [MailResource::Credentials,MailResource::Settings]{
        assert!(matches!(actor.mail_execute(MailOperation::RegisterResource(resource),&mut Live).await.unwrap(),OwnDataReply::Applied));
    }
    let previous=serde_json::to_vec(&serde_json::json!({"format":"bettermail-credentials","version":1,"accounts":[original()]})).unwrap();
    let OwnDataReply::Value(cipher)=actor.mail_execute(MailOperation::Seal(previous),&mut Live).await.unwrap()else{panic!()};
    // Seed the historical legacy key directly through the actual backend,
    // before the external new client starts. No external mode11 caller can
    // write this old key; the new writer is always vault-device-v2:local.
    assert!(matches!(actor.mutate(MailResource::Credentials.id(),KvMutation::Put{
        key:"vault-v1".into(),value:cipher},&mut Live).await.unwrap(),OwnDataReply::Applied));
    assert!(matches!(actor.mail_execute(MailOperation::Put(MailResource::Settings,"theme".into(),b"1".to_vec()),&mut Live).await.unwrap(),OwnDataReply::Applied));
}

#[tokio::test(flavor="multi_thread",worker_threads=4)]
#[ignore="exact root-owned MyMail fixture and DSO in isolated namespace; never live login"]
async fn actual_mail_public_consumer_real_provider(){
    let (binary,library)=check_artifacts();
    let fixture_dir=PathBuf::from(std::env::var_os("MYMAIL_PRIVATE_FIXTURE_DIR").expect("durable private test root"));
    let fixture=tempfile::Builder::new().prefix("owned-mymail-").tempdir_in(fixture_dir).unwrap();
    let root=fixture.path().to_path_buf();
    for name in ["provider-state","runtime","state-home","config","home"]{fs::create_dir(root.join(name)).unwrap();}
    let service=CenteralService::open_with_state_key(root.join("provider-state"),Some([7;32])).unwrap();
    let checked=AssertUnwindSafe(async{
        let account="a".repeat(64);let local="b".repeat(64);
        let kind=std::env::var("MYMAIL_FIXTURE_KIND").unwrap_or_else(|_|"product".into());
        assert!(matches!(kind.as_str(),"product"|"worker"|"initial"|"initial-paired"|"initial-existing"));
        seed(&service,&account,&local,&kind).await;
        let endpoint=root.join("runtime/centeral/endpoint.json");
        let server=centeral_sdk::Server::bind(&endpoint,service.clone()).await.unwrap();
        let (stop,stopped)=tokio::sync::oneshot::channel::<()>();
        let running=tokio::spawn(server.run_until(async{let _=stopped.await;}));
        if kind.starts_with("initial"){
            let result=tokio::task::spawn_blocking(move||{
                let mut child=run_child(&binary,&library,&root,&kind);
                exact_loaded(&child,&library);
                child.0.wait().unwrap().success()
            });
            assert!(tokio::time::timeout(Duration::from_secs(30),result).await.unwrap().unwrap());
            stop.send(()).unwrap();
            assert!(tokio::time::timeout(Duration::from_secs(10),running).await.unwrap().unwrap().is_ok());
        }else if kind=="worker"{
            let mut child=run_child(&binary,&library,&root,&kind);
            let deadline=tokio::time::Instant::now()+Duration::from_secs(45);
            while !root.join("consumer-published").is_file(){
                assert!(child.0.try_wait().unwrap().is_none());
                assert!(tokio::time::Instant::now()<deadline);
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            let actor=open_descriptor(service.clone(),account.clone(),OwnDataDescriptor::mail(),None).await.unwrap();
            let own_key=format!("vault-device-v2:{local}");
            let OwnDataReply::Value(cipher)=actor.mail_execute(MailOperation::Get(MailResource::Credentials,own_key.clone()),&mut Live).await.unwrap()else{panic!()};
            let actual=hex::encode(Sha256::digest(&cipher));
            let receipt=root.join("state-home/mymail/pending-sync-credential.json");
            let write_receipt=|digest:&str|{
                let mut f=fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&receipt).unwrap();
                f.write_all(serde_json::json!({"account":account,"local":local,"key":own_key,"digest":digest}).to_string().as_bytes()).unwrap();
                f.sync_all().unwrap();
            };
            let wrong=if actual=="f".repeat(64){"e".repeat(64)}else{"f".repeat(64)};
            write_receipt(&wrong);
            fs::write(root.join("receipt-mismatched"),b"ready").unwrap();
            while !root.join("consumer-mismatch-observed").is_file(){
                assert!(child.0.try_wait().unwrap().is_none());
                assert!(tokio::time::Instant::now()<deadline);
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            assert!(receipt.is_file());
            let OwnDataReply::Value(still)=actor.mail_execute(MailOperation::Get(MailResource::Credentials,own_key.clone()),&mut Live).await.unwrap()else{panic!()};
            assert_eq!(still,cipher);
            // Explicit isolated negative fixture replacement; no production
            // code can erase a mismatched durable receipt this way.
            fs::remove_file(&receipt).unwrap();write_receipt(&actual);
            fs::write(root.join("receipt-exact"),b"ready").unwrap();
            drop(actor);
            while !root.join("consumer-ready").is_file(){
                assert!(child.0.try_wait().unwrap().is_none());
                assert!(tokio::time::Instant::now()<deadline);
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            exact_loaded(&child,&library);
            stop.send(()).unwrap();
            assert!(tokio::time::timeout(Duration::from_secs(10),running).await.unwrap().unwrap().is_ok());
            let successor=centeral_sdk::Server::bind(&endpoint,service.clone()).await.unwrap();
            let (stop_next,stopped_next)=tokio::sync::oneshot::channel::<()>();
            let running_next=tokio::spawn(successor.run_until(async{let _=stopped_next.await;}));
            fs::write(root.join("provider-replaced"),b"ready").unwrap();
            let result=tokio::task::spawn_blocking(move||child.0.wait().map(|status|status.success()));
            assert!(tokio::time::timeout(Duration::from_secs(40),result).await.unwrap().unwrap().unwrap());
            stop_next.send(()).unwrap();
            assert!(tokio::time::timeout(Duration::from_secs(10),running_next).await.unwrap().unwrap().is_ok());
        }else{
            let result=tokio::task::spawn_blocking(move||{
                let mut child=run_child(&binary,&library,&root,&kind);
                let mut out=BufReader::new(child.0.stdout.take().unwrap());
                let discover=req(&mut child,&mut out,serde_json::json!({"action":"centeral-discover"}));
                exact_loaded(&child,&library);
                let mut owner=discover["centeralOwner"].clone();
                assert_eq!(owner["account"],account);assert_eq!(owner["local"],local);
                owner["action"]=serde_json::json!("centeral-bind-owner");
                assert_eq!(req(&mut child,&mut out,owner)["bound"],true);
                assert_eq!(req(&mut child,&mut out,serde_json::json!({"action":"centeral-credential-import","account":account,"local":local}))["accounts"],
                    serde_json::json!([original()]));
                let settings=serde_json::json!({"action":"centeral-settings","account":account,"localDevice":local,"keys":["theme"],"local":{"theme":2},"previous":{"theme":1}});
                assert_eq!(req(&mut child,&mut out,settings)["preferences"]["theme"],2);
                drop(child.0.stdin.take());
                child.0.wait().unwrap().success()
            });
            assert!(tokio::time::timeout(Duration::from_secs(30),result).await.unwrap().unwrap());
            stop.send(()).unwrap();
            assert!(tokio::time::timeout(Duration::from_secs(10),running).await.unwrap().unwrap().is_ok());
        }
    }).catch_unwind().await;
    service.local_integrations.shutdown().await.unwrap();
    service.controlled.stop();service.relay_tasks.close();service.pairing_invite_tasks.close();
    service.controlled.join().await;service.relay_tasks.shutdown().await;service.pairing_invite_tasks.shutdown().await;
    service.backends.shutdown().await.unwrap();
    if let Err(error)=checked{std::panic::resume_unwind(error);}
}
