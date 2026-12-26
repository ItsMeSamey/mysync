// SPDX-License-Identifier: GPL-3.0-only
//! Opt-in native test: actual SDK Provider + exact prebuilt readonly adapter,
//! only synthetic state in a private loopback namespace. No real account,
//! mesh, device, setup or external connection.
use super::{CenteralService,state_path};
use centeral_sdk::{Client,Server};
use rustix::process::{Pid,PidfdFlags,Signal,WaitId,WaitIdOptions,pidfd_open,pidfd_send_signal,waitid};
use serde_json::{Value,json};
use std::{fs,io::{BufRead,BufReader,Read,Write},os::{fd::{AsFd,OwnedFd},unix::fs::{MetadataExt,PermissionsExt}},path::{Path,PathBuf},process::{Child,ChildStdin,Command,Stdio},thread::JoinHandle,time::Duration};
use tokio::sync::mpsc;
const CAP:usize=1024*1024;
const DEADLINE:Duration=Duration::from_secs(10);

fn make_private(path:&Path){
    fs::create_dir(path).unwrap();
    fs::set_permissions(path,fs::Permissions::from_mode(0o700)).unwrap();
}
struct Host{
    child:Child,input:Option<ChildStdin>,frames:mpsc::Receiver<Value>,
    reader:Option<JoinHandle<()>>,pidfd:OwnedFd,
}
impl Host{
    fn start(binary:&Path,private:&Path)->Self{
        let mut child=Command::new(binary).arg("--desktop-stdio-v1")
            .env_clear().env("LANG","C").env("HOME",private.join("home"))
            .env("XDG_CONFIG_HOME",private.join("config"))
            .env("XDG_RUNTIME_DIR",private.join("runtime"))
            .env("TMPDIR",private.join("tmp"))
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
            .spawn().expect("exact prebuilt native adapter failed to launch");
        let pid=Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
        let pidfd=match pidfd_open(pid,PidfdFlags::empty()){
            Ok(fd)=>fd,
            Err(error)=>{let _=child.kill();let _=child.wait();panic!("owned fixture child pidfd unavailable: {error}")}
        };
        let input=child.stdin.take().unwrap();let stdout=child.stdout.take().unwrap();
        let (tx,frames)=mpsc::channel(16);
        let reader=std::thread::spawn(move||{
            let mut stdout=BufReader::new(stdout);
            loop{
                let mut line=Vec::new();
                let read=stdout.by_ref().take((CAP+2) as u64).read_until(b'\n',&mut line);
                let Ok(n)=read else{return};
                if n==0{return}
                if n>CAP+1||line.pop()!=Some(b'\n'){return}
                let Ok(value)=serde_json::from_slice::<Value>(&line)else{return};
                if tx.blocking_send(value).is_err(){return}
            }
        });
        Self{child,input:Some(input),frames,reader:Some(reader),pidfd}
    }
    async fn frame(&mut self)->Value{
        tokio::time::timeout(DEADLINE,self.frames.recv()).await
            .expect("bounded native adapter frame deadline").expect("native adapter EOF")
    }
    fn send(&mut self,id:&str,op:&str,generation:&str){
        let input=self.input.as_mut().unwrap();
        serde_json::to_writer(&mut *input,&json!({"v":1,"id":id,"op":op,"generation":generation})).unwrap();
        input.write_all(b"\n").unwrap();input.flush().unwrap();
    }
    async fn event(&mut self,status:&str)->Value{
        let frame=self.frame().await;
        assert_eq!(frame["v"],1);assert_eq!(frame["event"],"snapshot");
        let snapshot=frame["snapshot"].clone();assert_eq!(snapshot["status"],status);
        for flag in ["can_pair","can_sync","can_create_account","can_join"]{assert_eq!(snapshot[flag],false)}
        assert_eq!(snapshot["pairing"],json!([]));assert_eq!(snapshot["mail"],"unavailable");
        snapshot
    }
    async fn stop_exact(&self){
        // Signal only the pidfd of the exact child created by this fixture.
        // Wait for the actual kernel stopped notification before owner ABA.
        pidfd_send_signal(&self.pidfd,Signal::STOP).unwrap();
        tokio::time::timeout(Duration::from_secs(2),async{
            loop{
                if let Some(status)=waitid(WaitId::PidFd(self.pidfd.as_fd()),WaitIdOptions::STOPPED|WaitIdOptions::NOHANG).unwrap(){
                    assert!(status.stopped());break
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.expect("exact synthetic adapter did not stop");
    }
    fn resume_exact(&self){pidfd_send_signal(&self.pidfd,Signal::CONT).unwrap();}
    async fn close(mut self){
        self.input.take();
        let status=tokio::time::timeout(Duration::from_secs(3),async{
            loop{
                if let Some(status)=self.child.try_wait().unwrap(){break status}
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.expect("adapter EOF did not retire exact child");
        assert!(status.success());
    }
}
impl Drop for Host{
    fn drop(&mut self){
        self.input.take();
        if self.child.try_wait().ok().flatten().is_none(){
            let _=pidfd_send_signal(&self.pidfd,Signal::KILL);let _=self.child.wait();
        }
        self.frames.close();
        if let Some(reader)=self.reader.take(){let _=reader.join();}
    }
}
fn revision(snapshot:&Value)->u64{snapshot["snapshot_revision"].as_str().unwrap().parse().unwrap()}
fn generation(snapshot:&Value)->String{snapshot["generation"].as_str().unwrap().to_owned()}
fn name(snapshot:&Value,id:&str)->String{
    let rows=snapshot["devices"].as_array().unwrap();
    let matching:Vec<_>=rows.iter().filter(|row|row["id"]==id).collect();
    assert_eq!(matching.len(),1);assert_eq!(matching[0]["current"],true);assert_eq!(matching[0]["revoked"],false);
    matching[0]["name"].as_str().unwrap().to_owned()
}
fn stamp(base:&Path)->(u64,u64,i64,i64,u64,Vec<u8>){
    let path=state_path(base);let meta=fs::metadata(&path).unwrap();
    (meta.dev(),meta.ino(),meta.mtime(),meta.mtime_nsec(),meta.len(),fs::read(path).unwrap())
}
async fn no_registration(service:&CenteralService){
    let state=service.state.lock().await;assert!(state.apps.is_empty());assert!(state.events.is_empty());
}
#[tokio::test]
#[ignore="explicit private native product fixture; exact prebuilt host and private loopback required"]
async fn actual_readonly_host_observes_owned_provider_without_registration_or_owner_aba(){
    assert_eq!(std::env::var("CENTERAL_PRIVATE_DESKTOP_HOST_FIXTURE").ok().as_deref(),Some("1"));
    let binary=PathBuf::from(std::env::var_os("CENTERAL_PRIVATE_DESKTOP_HOST_BINARY").expect("exact prebuilt adapter"));
    let product=PathBuf::from(std::env::var_os("CENTERAL_PRIVATE_DESKTOP_PRODUCT_ROOT").expect("private product mount"));
    let fixture=PathBuf::from(std::env::var_os("CENTERAL_PRIVATE_DESKTOP_FIXTURE_ROOT").expect("private fixture root"));
    assert!(product.is_absolute()&&product.canonicalize().unwrap()==product);
    assert!(fixture.is_absolute()&&fixture.canonicalize().unwrap()==fixture&&fixture!=product);
    assert!(binary.is_absolute()&&binary.parent()==Some(product.as_path())&&binary.file_name().unwrap()=="centeral-ui-host"
        &&binary.canonicalize().unwrap()==binary&&binary.is_file());
    // Root runner independently pins exact artifact SHA and isolated fixture
    // roots, never derives them from real HOME/account/device.
    let root=tempfile::tempdir_in(&fixture).unwrap();let private=root.path();
    for leaf in ["home","config","runtime","tmp"]{make_private(&private.join(leaf));}
    let base=private.join("synthetic-provider");
    let owner_a="a".repeat(64);let owner_b="b".repeat(64);
    let service=CenteralService::open(base.clone()).unwrap();
    service.set_local_public_key(owner_a.clone()).await.unwrap();
    let device=service.state.lock().await.current_device_id.clone();assert_eq!(device.len(),64);
    no_registration(&service).await;let registry_before=stamp(&base);
    let endpoint=private.join("runtime/centeral/endpoint.json");
    let server=Server::bind(&endpoint,service.clone()).await.unwrap();
    let (shutdown,retire)=tokio::sync::oneshot::channel::<()>();
    let task=tokio::spawn(server.run_until(async move{let _=retire.await;}));
    let admin=Client::connect_to("centeral.synthetic.fixture",&endpoint).await.unwrap();
    let mut host=Host::start(&binary,private);
    let first=host.event("ready").await;assert!(!name(&first,&device).is_empty());
    let first_owner=generation(&first);
    host.send("1","snapshot",&first_owner);
    let reply=host.frame().await;
    assert_eq!(reply["id"],"1");assert_eq!(reply["ok"],true);assert_eq!(reply["snapshot"],first);
    // Actual readonly SDK queries and observer admission cause no registry write.
    no_registration(&service).await;assert!(stamp(&base)==registry_before,"readonly registry changed");
    // Actual authenticated durable rename, unsolicited native snapshot.
    admin.rename_device(&device,"Synthetic renamed device").await.unwrap();
    let renamed=host.event("ready").await;
    assert_eq!(name(&renamed,&device),"Synthetic renamed device");
    assert_eq!(generation(&renamed),first_owner);assert!(revision(&renamed)>revision(&first));
    no_registration(&service).await;
    // Actual Provider commits coalesced A->B->A before exact adapter resumes.
    host.stop_exact().await;
    service.set_local_public_key(owner_b).await.unwrap();
    service.set_local_public_key(owner_a.clone()).await.unwrap();
    host.resume_exact();
    let aba=host.event("ready").await;
    assert_eq!(name(&aba,&device),"Synthetic renamed device");assert_ne!(generation(&aba),first_owner);
    assert!(revision(&aba)>revision(&renamed));let after_aba=generation(&aba);
    let registry_after=stamp(&base);
    host.send("2","create_account",&first_owner);
    let stale=host.frame().await;
    assert_eq!(stale["id"],"2");assert_eq!(stale["ok"],false);assert_eq!(stale["error"],"owner_changed");
    host.send("3","create_account",&after_aba);
    let disabled=host.frame().await;
    assert_eq!(disabled["id"],"3");assert_eq!(disabled["ok"],false);assert_eq!(disabled["error"],"unavailable");
    no_registration(&service).await;assert!(stamp(&base)==registry_after,"readonly registry changed after owner transition");
    // Adapter EOF cannot retire independently owned Provider.
    host.close().await;assert_eq!(admin.identity().await.unwrap().0,owner_a);
    let mut successor=Host::start(&binary,private);
    let attached=successor.event("ready").await;assert_eq!(name(&attached,&device),"Synthetic renamed device");
    // Actual Server retirement must clear ready without inventing unconfigured.
    // Await the real joined retirement barrier: run_until closes and joins
    // accepted handlers before removing its endpoint and lock. Aborting the
    // outer accept future alone would prove only a cancellation request.
    shutdown.send(()).unwrap();
    tokio::time::timeout(DEADLINE,task).await.expect("bounded Provider retirement")
        .expect("Provider task joined").expect("Provider retirement successful");
    assert!(!endpoint.exists());
    let offline=successor.event("offline").await;
    assert_eq!(offline["devices"],json!([]));assert_ne!(generation(&offline),generation(&attached));
    successor.close().await;
    no_registration(&service).await;assert!(stamp(&base)==registry_after,"readonly registry changed after owner transition");
    println!("CENTERAL_NATIVE_READONLY_HOST_ACTUAL_OWNER_ABA_AND_RETIREMENT_PASS");
}
