// Real optimized centeral-account executable, process-owned descriptor and
// SIGINT, actual enrolled encrypted same-account Provider pair. Synthetic only.
mod direct_sender_cli_tests {
    use super::*;
    use centeral_sdk::{Client, Endpoint};
    use centeral_sdk::file_transfer::{PROTOCOL, TransferOffer, TransferDigest};
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use std::{fs::File, path::{Path,PathBuf}, process::{Child,Command,Output,Stdio}, time::Duration};
    const FILES: &str = "com.smallthingz.centeral.files";

    #[derive(Clone)]
    struct Cli {
        helper: PathBuf,
        home: PathBuf,
        runtime: PathBuf,
        config: PathBuf,
    }
    impl Cli {
        fn command(&self, op:&str, body:&Value) -> Command {
            let mut cmd=Command::new(&self.helper);
            cmd.env_clear().env("HOME",&self.home)
                .env("XDG_RUNTIME_DIR",&self.runtime)
                .env("XDG_CONFIG_HOME",&self.config)
                .env("XDG_DATA_HOME",self.home.join("data"))
                .env("TMPDIR",&self.home).env("PATH","/usr/bin")
                .arg(op).arg(body.to_string())
                .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
            cmd
        }
        async fn metadata(&self, op:&str, body:Value) -> Result<Value,String> {
            let mut cmd=self.command(op,&body);
            let output=tokio::task::spawn_blocking(move||cmd.output()).await.map_err(|e|e.to_string())?
                .map_err(|e|e.to_string())?;
            if !output.status.success() || !output.stderr.is_empty() { return Err(format!("actual {op} failed")); }
            serde_json::from_slice(&output.stdout).map_err(|_| "actual native metadata response malformed".into())
        }
        fn send(&self, body:&Value, descriptor: Option<File>) -> Result<OwnedChild,String> {
            let mut command=self.command("send-file",body);
            if let Some(file)=descriptor { command.stdin(Stdio::from(file)); }
            let mut child=command.spawn().map_err(|e|e.to_string())?;
            let pid=rustix::process::Pid::from_raw(child.id() as i32).ok_or("invalid child id")?;
            // Exact retained child process only, no status-derived PID.
            let pidfd=match rustix::process::pidfd_open(pid,rustix::process::PidfdFlags::empty()) {
                Ok(fd)=>fd,
                Err(e)=>{ let _=child.kill(); let _=child.wait(); return Err(e.to_string()); }
            };
            Ok(OwnedChild { child,pidfd })
        }
    }
    struct OwnedChild { child:Child,pidfd:std::os::fd::OwnedFd }
    impl OwnedChild {
        fn stop(&self)->Result<(),String>{
            rustix::process::pidfd_send_signal(&self.pidfd,rustix::process::Signal::INT).map_err(|e|e.to_string())
        }
        async fn join(self)->Result<Output,String>{
            tokio::task::spawn_blocking(move||self.child.wait_with_output()).await.map_err(|e|e.to_string())?
                .map_err(|e|e.to_string())
        }
    }
    fn receipts(output:&Output)->Result<Vec<Value>,String>{
        let mut rows=Vec::new();
        for line in std::str::from_utf8(&output.stdout).map_err(|_|"invalid CLI output")?.lines(){
            let row:Value=serde_json::from_str(line).map_err(|_|"invalid CLI receipt")?;
            if let Some(value)=row.get("transfer"){rows.push(value.clone())}
            else if row.get("error").is_none(){return Err("unexpected CLI output".into())}
        }
        Ok(rows)
    }
    fn original_id()->String{hex::encode(rand::random::<[u8;16]>())}
    fn send_body(owner:&Value,review:&Value,account:&str,peer:&str,id:&str,bytes:&[u8])->Value{
        json!({"owner":owner,"review":review,"account":account,"device":peer,"offer_id":id,
            "name":"synthetic.bin","size":bytes.len() as u64,"sha256":hex::encode(Sha256::digest(bytes))})
    }
    fn assert_terminal(output:&Output,id:&str,terminal:&str,success:bool)->Result<(),String>{
        assert_eq!(output.status.success(),success);
        let rows=receipts(output)?;
        assert_eq!(rows.first().and_then(|v|v["offer_id"].as_str()),Some(id));
        assert_eq!(rows.first().and_then(|v|v["status"].as_str()),Some("prepared"));
        assert_eq!(rows.last().and_then(|v|v["status"].as_str()),Some(terminal));
        assert!(rows.iter().all(|v|v["offer_id"]==id));
        Ok(())
    }
    async fn status(cli:&Cli,owner:&Value,account:&str,peer:&str,id:&str)->Result<Value,String>{
        cli.metadata("file-status",json!({"owner":owner,"account":account,"device":peer,"offer_id":id})).await
    }
    async fn wait_requested(receiver:&Client,id:&str)->Result<String,String>{
        tokio::time::timeout(Duration::from_secs(30),async{
            let mut after=0;
            loop{
                for row in receiver.wait_events(after,64,Duration::from_millis(250)).await.map_err(|e|e.to_string())?{
                    after=row.sequence;
                    if let Event::SessionRequested(session)=row.event{
                        if TransferOffer::from_metadata(&session.metadata).is_ok_and(|o|o.id==id){
                            assert_eq!(session.status,SessionStatus::Requested);
                            for row in receiver.wait_events(after,64,Duration::from_millis(150)).await.map_err(|e|e.to_string())?{
                                assert!(!matches!(row.event,Event::SessionData{session_id,..} if session_id==session.id));
                            }
                            return Ok(session.id);
                        }
                    }
                }
            }
        }).await.map_err(|_|"cancel fixture request deadline".to_string())?
    }

    async fn exercise(cli:Cli,root:PathBuf,account:String,local:String,peer:String,sender:Client,receiver:Client)->Result<(),String>{
        for c in [&receiver,&sender]{
            c.register_app("Centeral file transfers",vec![PROTOCOL.into()]).await.map_err(|e|e.to_string())?;
        }
        // Actual optimized CLI metadata wrapper, no pairing request/resource query.
        let roster=cli.metadata("file-roster",json!({})).await?;
        let roster=&roster["file_roster"];
        let owner=roster["owner"].clone();
        assert_eq!(roster.as_object().ok_or("invalid roster envelope")?.len(),3);
        assert!(roster["devices"].as_array().ok_or("invalid roster devices")?.iter()
            .all(|row|row.as_object().is_some_and(|v|v.len()==4&&v.contains_key("id")&&
                v.contains_key("name")&&v.contains_key("platform")&&v.contains_key("local"))));
        assert_eq!(roster["account"],account);
        assert_eq!(roster["devices"].as_array().ok_or("missing roster")?.iter()
            .filter(|d|d["local"]==true&&d["id"]==local).count(),1);
        assert_eq!(roster["devices"].as_array().unwrap().iter()
            .filter(|d|d["local"]==false&&d["id"]==peer).count(),1);
        let review=cli.metadata("file-review",json!({"owner":owner,"account":account,"device":peer})).await?;
        assert_eq!(review["file_review"]["account"],account);
        assert_eq!(review["file_review"]["device"],peer);
        let review=review["file_review"]["review"].clone();
        let bytes=(0..70_001).map(|n|(n%247)as u8).collect::<Vec<_>>();
        let source=root.join("synthetic-cli-source.bin");
        std::fs::write(&source,&bytes).map_err(|e|e.to_string())?;
        let dst=root.join("synthetic-cli-destination");
        std::fs::create_dir(&dst).map_err(|e|e.to_string())?;
        let id=original_id();
        let body=send_body(&owner,&review,&account,&peer,&id,&bytes);
        // Real CLI rejects wrong reviewed owner and arbitrary source path field.
        let mut wrong=body.clone(); wrong["owner"]=json!("0".repeat(64));
        assert!(!cli.send(&wrong,Some(File::open(&source).map_err(|e|e.to_string())?))?.join().await?.status.success());
        let mut arbitrary=body.clone(); arbitrary["path"]=json!("/not-a-granted-source");
        assert!(!cli.send(&arbitrary,Some(File::open(&source).map_err(|e|e.to_string())?))?.join().await?.status.success());
        let mut unreviewed=body.clone(); unreviewed["review"]=json!("0".repeat(64));
        assert!(!cli.send(&unreviewed,Some(File::open(&source).map_err(|e|e.to_string())?))?.join().await?.status.success());
        let invalid_id=original_id();
        let invalid=send_body(&owner,&review,&account,&peer,&invalid_id,&bytes);
        assert!(!cli.send(&invalid,None)?.join().await?.status.success()); // null is not a regular FD
        let before=receiver.poll_events(0,64).await.map_err(|e|e.to_string())?;
        assert!(!before.iter().any(|row|matches!(&row.event,Event::SessionRequested(_) | Event::SessionData{..})));
        let child=cli.send(&body,Some(File::open(&source).map_err(|e|e.to_string())?))?;
        let recv=tokio::time::timeout(Duration::from_secs(45),
            crate::direct_file_sender::tests::receive_one(&receiver,dst,account.clone(),local,bytes.clone()))
            .await.map_err(|_|"CLI receiver deadline".to_string()).and_then(|result|result);
        if recv.is_err(){let _=child.stop();}
        let output=child.join().await?;
        recv?;
        assert_terminal(&output,&id,"completed",true)?;
        let completed=status(&cli,&owner,&account,&peer,&id).await?;
        assert_eq!(completed["transfer"]["status"],"completed");
        assert_eq!(completed["transfer"]["size"],bytes.len() as u64);
        assert_eq!(completed["transfer"]["acknowledged"],bytes.len() as u64);
        assert_eq!(completed["transfer"]["sha256"],hex::encode(Sha256::digest(&bytes)));
        // Known before spawn; ignoring startup stdout cannot make a duplicate
        // legal. The actual sender rejects and status remains exact prior receipt.
        assert!(!cli.send(&body,Some(File::open(&source).map_err(|e|e.to_string())?))?.join().await?.status.success());
        assert_eq!(status(&cli,&owner,&account,&peer,&id).await?["transfer"]["status"],"completed");

        let cancel_id=original_id();
        let cancel=send_body(&owner,&review,&account,&peer,&cancel_id,&bytes);
        let child=cli.send(&cancel,Some(File::open(&source).map_err(|e|e.to_string())?))?;
        let incoming=wait_requested(&receiver,&cancel_id).await;
        let stopped=child.stop();
        let output=child.join().await?;
        let incoming=incoming?;
        stopped?;
        assert_terminal(&output,&cancel_id,"local_stopped_remote_unconfirmed",false)?;
        assert_eq!(status(&cli,&owner,&account,&peer,&cancel_id).await?["transfer"]["status"],"local_stopped_remote_unconfirmed");
        tokio::time::timeout(Duration::from_secs(10),async{
            loop{
                if receiver.current_session(&incoming).await.map_err(|e|e.to_string())?
                    .is_some_and(|s|s.status==SessionStatus::Closed){return Ok::<(),String>(())}
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }).await.map_err(|_|"CLI original close deadline")??;
        assert!(!cli.send(&cancel,Some(File::open(&source).map_err(|e|e.to_string())?))?.join().await?.status.success());
        Ok(())
    }

    #[tokio::test(flavor="current_thread")]
    #[ignore="actual optimized account CLI with privately enrolled encrypted pair"]
    async fn actual_optimized_sender_cli_descriptor_review_and_cancel(){
        let helper=PathBuf::from(std::env::var("CENTERAL_OWNED_ACCOUNT_HELPER").expect("exact helper path"));
        let expected=std::env::var("CENTERAL_OWNED_ACCOUNT_HELPER_SHA").expect("exact helper SHA");
        assert_eq!(hex::encode(Sha256::digest(std::fs::read(&helper).unwrap())),expected);
        let mut pair=SharingHistoryPair::new();
        let mut servers=Vec::new();
        let result=async{
            let seed:[u8;32]=rand::random();
            let account=hex::encode(peeroxide::KeyPair::from_seed(seed).public_key);
            tokio::time::timeout(Duration::from_secs(90),Box::pin(linked_device_setup(&mut pair,seed)))
                .await.map_err(|_|"linked setup deadline")??;
            tokio::time::timeout(Duration::from_secs(30),Box::pin(bm_frame_ready(&mut pair,&account)))
                .await.map_err(|_|"linked proof deadline")??;
            let root=pair.temp.path().join("direct-cli");
            std::fs::create_dir(&root).map_err(|e|e.to_string())?;
            let cli=Cli{helper,home:root.join("home"),runtime:root.join("run"),config:root.join("config")};
            for path in [&cli.home,&cli.runtime,&cli.config]{
                std::fs::create_dir(path).map_err(|e|e.to_string())?;
            }
            let mut clients=Vec::new();
            for index in 0..2 {
                let endpoint_path=if index==0{cli.runtime.join("centeral/endpoint.json")}else{root.join("peer/endpoint.json")};
                let server=Server::bind(endpoint_path.clone(),pair.nodes[index].service.clone())
                    .await.map_err(|e|e.to_string())?;
                let(stop,stopped)=tokio::sync::oneshot::channel();
                let task=tokio::spawn(async move{server.run_until(async{let _=stopped.await;}).await.map_err(|e|e.to_string())});
                servers.push((stop,task));
                let endpoint:Endpoint=serde_json::from_slice(&std::fs::read(endpoint_path).map_err(|e|e.to_string())?)
                    .map_err(|_|"malformed private SDK endpoint")?;
                clients.push(Client::connect_to_endpoint(FILES,endpoint).await.map_err(|e|e.to_string())?);
            }
            let peer=hex::encode(pair.swarms[2].local_public_key());
            let local=hex::encode(pair.swarms[1].local_public_key());
            let receiver=clients.pop().unwrap();
            let sender=clients.pop().unwrap();
            let actor=tokio::spawn(exercise(cli,root,account,local,peer,sender,receiver));
            let mut drive_error=None;
            while !actor.is_finished(){
                if let Err(e)=pair.drive().await{drive_error.get_or_insert(e);tokio::time::sleep(Duration::from_millis(100)).await;}
            }
            let outcome=actor.await.map_err(|e|e.to_string())?;
            if let Some(e)=drive_error{return Err(e);}
            outcome
        }.await;
        let mut cleanup=Vec::new();
        for(stop,task)in servers{
            let _=stop.send(());
            match task.await{Ok(Ok(()))=>{},Ok(Err(e))=>cleanup.push(e),Err(e)=>cleanup.push(e.to_string())}
        }
        let stopped=pair.shutdown().await;
        result.unwrap();
        stopped.unwrap();
        assert!(cleanup.is_empty(),"{cleanup:?}");
    }
}
