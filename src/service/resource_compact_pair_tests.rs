// Included only in service::tests, actual current owned two-device network harness.
#[derive(Debug,Default)]
struct CompactWireStats {
    tags:BTreeMap<(String,String),(u64,u64,u64)>,
    body_ids:BTreeMap<(String,Option<u32>),u64>,
    live_queries:BTreeMap<u64,(String,String,String)>,
    body_digests:BTreeMap<(String,Option<u32>),String>,
    body_parts:BTreeMap<(String,Option<u32>),(usize,Option<u32>)>,
    recovery_queries:BTreeMap<u64,(String,Vec<(String,String)>)>,
    inventory_replies:BTreeMap<u64,(String,Vec<resource_inventory::Proof>)>,

}
impl CompactWireStats{
    fn observe(&mut self,event:&crate::net::NetworkEvent)->Result<(),String>{
        let crate::net::NetworkEvent::Frame{bytes,..}=event else{return Ok(())};
        #[derive(Deserialize)] struct Tag{frame:String}
        let (encoding,tag,body)=if super::resource_compact_wire::recognized(bytes){
            let (tag,id,n,index)=super::resource_compact_wire::observed_tag(bytes)?;
            ("compact",tag.to_owned(),Some((id,n,index,super::resource_compact_wire::observed_body_digest(bytes)?,super::resource_compact_wire::observed_chunk_total(bytes)?)))
        }else if let Ok(Tag{frame:tag})=serde_json::from_slice::<Tag>(bytes){
            let body=match tag.as_str(){
                "resource_mutation"=>match serde_json::from_slice::<PeerFrame>(bytes).map_err(|e|e.to_string())?{
                    PeerFrame::ResourceMutation{mutation_id,mutation,..}=>{
                        let (n,digest)=match mutation{
                            ResourceMutation::CoreBlock{block}=>(block.len(),hex::encode(Sha256::digest(&block))),
                            ResourceMutation::FilePut{bytes,..}=>(bytes.len(),hex::encode(Sha256::digest(&bytes))),
                            ResourceMutation::FileDelete{..}=>(0,hex::encode(Sha256::digest([]))),
                        };Some((mutation_id,n,None,digest,None))
                    },_=>return Err("resource mutation tag mismatch".into()),
                },
                "resource_mutation_chunk"=>match serde_json::from_slice::<PeerFrame>(bytes).map_err(|e|e.to_string())?{
                    PeerFrame::ResourceMutationChunk{mutation_id,index,total,bytes,..}=>Some((mutation_id,bytes.len(),Some(index),hex::encode(Sha256::digest(&bytes)),Some(total))),_=>return Err("resource chunk tag mismatch".into()),
                },
                _=>None,
            };("json",tag,body)
        }else{("other","binary".to_owned(),None)};
        // Exact live receipt query digest and response token; diagnose on
        // real received wire frames, not an invented test success marker.
        match tag.as_str(){
             "resource_inventory_query_v1"=>if let PeerFrame::ResourceInventoryQueryV1{token,entries,live_receipt,..}=serde_json::from_slice(bytes).map_err(|e|e.to_string())?{
                let query=hex::encode(Sha256::digest(bytes));
                if live_receipt{
                    let [resource_inventory::Entry::Core{id,digest,kv:Some(_)}]=entries.as_slice()else{return Err("fixture live query did not describe exactly one KV entry".into());};
                    let identity=(query,hex::encode(Sha256::digest(id.as_bytes())),digest.clone());
                    if self.live_queries.insert(token,identity).is_some(){return Err("duplicate live receipt query".into());}
                }else{
                    let rows=entries.iter().map(|entry|match entry{
                        resource_inventory::Entry::Core{id,digest,kv:Some(_)}=>(hex::encode(Sha256::digest(id.as_bytes())),digest.clone()),
                        _=>(String::new(),String::new()),
                    }).collect::<Vec<_>>();
                    if self.recovery_queries.insert(token,(query,rows)).is_some(){return Err("duplicate recovery inventory query".into());}
                }
            },
            "resource_inventory_reply_v1"=>if let PeerFrame::ResourceInventoryReplyV1{token,query_digest,present}=serde_json::from_slice(bytes).map_err(|e|e.to_string())?{
                if self.inventory_replies.insert(token,(query_digest,present)).is_some(){return Err("duplicate inventory reply token".into());}
            },
            _=>{},
        }
        let row=self.tags.entry((encoding.to_owned(),tag)).or_default();
        row.0=row.0.checked_add(1).ok_or("frame count overflow")?;
        row.1=row.1.checked_add(bytes.len() as u64).ok_or("wire byte count overflow")?;
        if let Some((id,n,index,digest,total))=body{
            row.2=row.2.checked_add(n as u64).ok_or("raw body byte count overflow")?;
            // Count exact logical mutation/chunk identity; do not retain/print raw payload or id.
            let id=hex::encode(Sha256::digest(id.as_bytes()));
            if self.body_digests.insert((id.clone(),index),digest.clone()).is_some_and(|previous|previous!=digest){return Err("same mutation id observed conflicting body digest".into());}
            if self.body_parts.insert((id.clone(),index),(n,total)).is_some_and(|previous|previous!=(n,total)){return Err("same mutation/chunk observed conflicting size/total".into());}
            *self.body_ids.entry((id,index)).or_default()+=1;
        }
        Ok(())
    }
    fn body_count(&self,encoding:&str)->u64{
        self.tags.iter().filter(|((e,t),_)|e==encoding&&(t=="resource_mutation"||t=="resource_mutation_chunk")).map(|(_,v)|v.0).sum()
    }
    fn duplicate_count(&self)->u64{self.body_ids.values().map(|v|v.saturating_sub(1)).sum()}
}

#[cfg(target_os="linux")]
mod resource_compact_pair {
    use super::*;
    const MAP:&str="account-only-v1:compact-wire-fixture";
    fn require_capability_halves(f:&SharingHistoryPair,advertised:[bool;2])->Result<(),String>{
        for i in 0..2{
            let peer=f.peer(i);let node=&f.nodes[i];let generation=f.swarms[i+1].connection_generation(&peer).ok_or("actual capability transport missing")?;
            if node.generations.get(&peer)!=Some(&generation)
                ||node.service.resource_compact_sent_hello.observed(&peer)!=Some((generation,advertised[i]))
                ||node.service.resource_compact_received_hello.observed(&peer)!=Some((generation,advertised[1-i]))
                ||node.service.resource_compact_negotiated(&peer,generation)!=(advertised[0]&&advertised[1]){
                return Err(format!("mutual actual Hello representation mismatch receiver {i}"));
            }
        }Ok(())
    }
    fn raw(f:&SharingHistoryPair)->[[u64;6];2]{
        std::array::from_fn(|index|{
            let swarm=&f.swarms[index+1];
            let raw=swarm.owned_fixture_handle().dht().shared_runtime().stats();
            let (sent,received)=swarm.owned_fixture_handle().dht().wire_stats();
            [raw.bytes_transmitted,raw.packets_transmitted,raw.bytes_received,raw.packets_received,sent,received]
        })
    }
    fn reset(f:&mut SharingHistoryPair){f.compact_wire_stats=Some(std::array::from_fn(|_|CompactWireStats::default()));}
    fn report(f:&mut SharingHistoryPair,phase:&str,before:[[u64;6];2],want:&str,expected:[u64;2])->Result<(),String>{
        let after=raw(f);let rows=f.compact_wire_stats.take().ok_or("no compact frame observations")?;
        for i in 0..2{
            let delta:Vec<u64>=before[i].iter().zip(after[i]).map(|(a,b)|b.checked_sub(*a).ok_or("wire counter reset")).collect::<Result<_,_>>().map_err(str::to_owned)?;
            eprintln!("RESOURCE_COMPACT_PAIR phase={phase} receiver={i} encoding_expected={want} tags={:?} unique_body_ids={} duplicate_frames={} udp_tx_bytes_tx_packets_rx_bytes_rx_packets_dht_tx_rx={delta:?}",rows[i].tags,rows[i].body_ids.len(),rows[i].duplicate_count());
        }
        for i in 0..2{
            let queries=&rows[i].live_queries;let replies=&rows[1-i].inventory_replies;
            let mut have=0usize;
            for (token,(query_digest,id,body_digest)) in queries{
                if rows[i].body_digests.get(&(id.clone(),None))==Some(body_digest)
                    && replies.get(token).is_some_and(|(got,proofs)|got==query_digest&&proofs.as_slice()==[resource_inventory::Proof::Have]){have+=1;}
            }
            eprintln!("RESOURCE_COMPACT_RECEIPT phase={phase} receiver={i} queries={} correlated_have={have} expected={}",queries.len(),expected[i]);
            // Current-to-current pairs must complete exact one Have per
            // delivered body. No unrelated generic inventory reply suffices.
            if queries.len() as u64!=expected[i]||have!=queries.len(){return Err(format!("phase {phase} receiver {i}: exact live receipt count mismatch"));}
        }
        for (i,row) in rows.iter().enumerate(){
            let count=row.body_count("compact")+row.body_count("json");
            if row.body_count(want)!=expected[i]||count!=expected[i]||row.duplicate_count()!=0{
                return Err(format!("actual phase {phase} receiver {i}: expected {} unique {want} bodies, observed json {} compact {} duplicates {}",expected[i],row.body_count("json"),row.body_count("compact"),row.duplicate_count()));
            }
        }
        Ok(())
    }
    async fn ready(f:&SharingHistoryPair,account:&str)->bool{
        for index in 0..2{
            let peer=f.peer(index);let node=&f.nodes[index];
            if !node.service.peer_has_account_proof(peer)
                || node.service.peer_account_id(peer)!=account
                || !node.service.peer_is_trusted(peer).await
                || node.observed_replays.is_empty()
                || !f.swarms[index+1].connection_generation(&peer).is_some_and(|g|node.generations.get(&peer)==Some(&g)){return false;}
        }f.replays_idle()
    }
    async fn settle(f:&mut SharingHistoryPair,account:&str)->Result<(),String>{
        loop{f.start_replays();if ready(f,account).await{return f.check_generations();}f.drive().await?;}
    }
    fn pin(f:&mut SharingHistoryPair)->Result<[u64;2],String>{
        let gens=[f.swarms[1].connection_generation(&f.peer(0)).ok_or("owner generation missing")?,f.swarms[2].connection_generation(&f.peer(1)).ok_or("reader generation missing")?];
        f.fixed_generations=Some(gens);f.check_generations()?;Ok(gens)
    }
    async fn fifo(f:&mut SharingHistoryPair,account:&str)->Result<(),String>{
        settle(f,account).await?;f.barrier+=1;let marker=format!("owned-compact-resource-fence-{}",f.barrier).into_bytes();
        for i in 0..2{sharing_history_applied(&f.nodes[i].service,Request::SendMessage{target:Target::Device{device_id:hex::encode(f.peer(i))},protocol:SHARING_HISTORY_PROTOCOL.into(),payload:marker.clone()},"owned compact FIFO barrier").await?;}
        loop{
            let mut received=true;
            for n in &f.nodes{let state=n.service.state.lock().await;
                received &= state.events.get(SHARING_HISTORY_APP).is_some_and(|events|events.iter().any(|record|matches!(record.event.as_ref(),Event::Message{from,protocol,payload,..}if from==account&&protocol==SHARING_HISTORY_PROTOCOL&&payload==&marker)));
            }
            f.start_replays();if received&&ready(f,account).await{return f.check_generations();}f.drive().await?;
        }
    }
    async fn debt_counts(f:&SharingHistoryPair,verify_disk:bool)->Result<[(usize,usize,usize,usize,usize,usize,usize,usize,bool);2],String>{
        let mut rows=[(0,0,0,0,0,0,0,0,false);2];
        for (i,n) in f.nodes.iter().enumerate(){
            let s=&n.service;let state=s.state.lock().await;let live=&state.resource_recovery_debt;
            if !live.valid()||s.resource_debt_dirty.load(std::sync::atomic::Ordering::Acquire){return Err("current resource debt invalid or dirty".into());}
            if verify_disk{
                let path=super::super::state_path(&s.base_path);
                if !path.is_file()||s.state_key.is_none(){return Err("owned encrypted registry absent".into());}
                let disk=super::super::load_state(&s.base_path,s.state_key.as_ref())?;
                let saved=&disk.resource_recovery_debt;
                let live_counts=live.owned_compact_counts();let disk_counts=saved.owned_compact_counts();
                let live_revision=live.owned_compact_revision();let disk_revision=saved.owned_compact_revision();
                // ServiceState serializes no debt field at all when the
                // ledger contains zero active rows. The default on actual
                // decode is revision zero, even after live ticket clearing.
                // Never project revisions of any active scoped/broad row.
                let exact=live==saved;
                let empty_projection=live.is_empty()&&saved==&resource_recovery_debt::Ledger::default();
                if !saved.valid()||(!exact&&!empty_projection){
                    return Err(format!("actual durable/current debt mismatch receiver={i} live_counts={live_counts:?} disk_counts={disk_counts:?} live_revision={live_revision} disk_revision={disk_revision} live_valid={} disk_valid={} exact={exact} empty_projection={empty_projection}",live.valid(),saved.valid()));
                }
                if !exact{
                    eprintln!("RESOURCE_COMPACT_EMPTY_LEDGER_PROJECTION receiver={i} live_revision={live_revision} disk_revision={disk_revision} live_counts={live_counts:?} disk_counts={disk_counts:?} disk_default=1");
                }
            }
            let (scoped,peer,broad,pending)=live.owned_compact_counts();
            let (jobs,active,folded,bytes,running)=s.live_receipt_tracker.owned_compact_counts();
            rows[i]=(scoped,peer,broad,pending,jobs,active,folded,bytes,running);
        }Ok(rows)
    }
    async fn drain_debt(f:&mut SharingHistoryPair,account:&str)->Result<(),String>{
        loop{
            let counts=debt_counts(f,false).await?;
            if counts==[(0,0,0,0,0,0,0,0,false);2]&&ready(f,account).await{
                if debt_counts(f,true).await?!=counts{return Err("durable ledger changed at terminal check".into());}
                return f.check_generations();
            }
            f.drive().await?;
        }
    }
    async fn require_pending(f:&SharingHistoryPair,sender:usize)->Result<String,String>{
        let counts=debt_counts(f,true).await?;
        let row=counts[sender];
        // The receiving event pump has not run after the write. The exact
        // committed pending ticket must already exist (not inferred later).
        if (row.0,row.1,row.2,row.3)!=(1,0,0,1)||counts[1-sender]!=(0,0,0,0,0,0,0,0,false){
            return Err(format!("expected one durable live pending mutation before peer receipt; exact counts={counts:?}"));
        }
        let s=&f.nodes[sender].service;let state=s.state.lock().await;
        state.resource_recovery_debt.owned_compact_pending_hash().ok_or("exact pending mutation identity absent".into())
    }
    fn require_causal(f:&SharingHistoryPair,sender:usize,id:&str)->Result<(),String>{
        let stats=f.compact_wire_stats.as_ref().ok_or("missing actual observations")?;
        let receiver=&stats[1-sender];let replies=&stats[sender].inventory_replies;
        let key=(id.to_owned(),None);
        if receiver.body_ids.get(&key)!=Some(&1){return Err("durable pending id does not match one actual body".into());}
        let digest=receiver.body_digests.get(&key).ok_or("actual body digest missing")?;
        let mut joined=0usize;
        for (token,(query_digest,query_id,query_body)) in &receiver.live_queries{
            if query_id==id&&query_body==digest&&replies.get(token).is_some_and(|(got,proofs)|got==query_digest&&proofs.as_slice()==[resource_inventory::Proof::Have]){
                joined+=1;
            }
        }
        if joined!=1{return Err(format!("exact pending/body/query/digest/Have join count {joined}"));}
        eprintln!("RESOURCE_COMPACT_CAUSAL sender={sender} pending_body_query_digest_have_exact=1 durable_cleared=1");
        Ok(())
    }
    fn opaque(index:usize,n:usize)->Vec<u8>{
        // Same opaque sealed shape as current normal mode5, but use generic
        // account-scoped resource request in this exact real transport fixture.
        let key=format!("writer/{}/blob/{}/0","ab".repeat(32),format!("{index:064x}"));
        let mut envelope=b"CCS1".to_vec();envelope.extend_from_slice(&(key.len() as u16).to_be_bytes());envelope.extend_from_slice(key.as_bytes());
        for j in 0..n.div_ceil(32){let chunk=Sha256::digest(format!("compact-pair:{index}:{j}").as_bytes());envelope.extend_from_slice(&chunk[..(n-j*32).min(32)]);}
        seal_app_data(&[7;32],envelope).expect("synthetic sealed value")
    }
    fn opaque_large(index:usize)->Vec<u8>{
        // Generic KV accepts application-owned opaque bytes up to 3 MiB;
        // each independent application envelope must still honor the 256 KiB
        // single-SealAppData plaintext cap. Five exact valid sealed pieces
        // are stored as one opaque application value; no cap is bypassed.
        const PART:usize=220_000;
        let mut value=Vec::new();
        for part in 0..5 {
            let sealed=opaque(index*5+part,PART);
            let plain=super::super::open_app_data(&[7;32],sealed.clone()).expect("individual lawful synthetic sealed envelope");
            assert!(plain.len()>=PART && plain.len()<=super::super::MAX_APP_SEALED_PLAINTEXT_BYTES);
            assert!(plain.starts_with(b"CCS1"));
            value.extend_from_slice(&sealed);
        }
        assert!(value.len()>1_100_000 && value.len()<=MAX_LOCAL_BINARY_PAYLOAD_BYTES);
        value
    }
    async fn write(f:&SharingHistoryPair,node:usize,key:&str,value:&[u8])->Result<(),String>{
        sharing_history_applied(&f.nodes[node].service,Request::KvPut{resource_id:MAP.into(),key:key.into(),value:value.to_vec()},"one owned compact mutation").await
    }
    async fn verify(f:&SharingHistoryPair,rows:&[(String,Vec<u8>)])->Result<(),String>{
        for n in &f.nodes{for (key,value) in rows{
            if n.service.handle(SHARING_HISTORY_APP,Request::KvGet{resource_id:MAP.into(),key:key.clone()}).await!=Response::Value(Some(value.clone())){
                return Err("exact synthetic sealed value mismatch".into());
            }
        }}Ok(())
    }
    async fn absent_change(f:&SharingHistoryPair)->Result<(),String>{
        for n in &f.nodes{if n.service.handle(SHARING_HISTORY_APP,Request::KvGet{resource_id:MAP.into(),key:"changed".into()}).await!=Response::Value(None){
            return Err("changed synthetic item unexpectedly present".into());
        }}Ok(())
    }
    #[test]
    fn actual_compact_debt_persisted_empty_projection_contract(){
        use resource_recovery_debt::{Direction,Peer,Scope,Ledger};
        let temp=tempfile::tempdir().unwrap();let key=[7u8;32];
        let local=hex::encode([1u8;32]);let target=Peer::new(&local,&local,[2u8;32],Direction::Outbound).unwrap();
        let resource=storage_id(&ResourceKey{app_id:SHARING_HISTORY_APP.into(),resource_id:MAP.into()});
        let scope=Scope::new(&resource,&local,&"03".repeat(32),"").unwrap();
        let id=format!("0000000000000001{}{}0000000000000002",hex::encode([1u8;32]),resource);
        let mut original=ServiceState::default();
        let ledger=&mut original.resource_recovery_debt;
        assert_eq!(ledger.record_live_pending(&target,&scope,&id),Ok(true));
        assert!(ledger.valid());assert_eq!(ledger.owned_compact_counts(),(1,0,0,1));
        assert_eq!(ledger.owned_compact_revision(),1);
        let ticket=ledger.exclusive_live_ticket(&target,&scope,&id).unwrap();
        assert!(super::super::persist_state_with_durability(temp.path(),&original,Some(&key)).unwrap());
        let saved=super::super::load_state(temp.path(),Some(&key)).unwrap();
        assert!(saved.resource_recovery_debt.valid());
        assert_eq!(saved.resource_recovery_debt,original.resource_recovery_debt);
        assert_eq!(saved.resource_recovery_debt.owned_compact_pending_hash(),Some(hex::encode(Sha256::digest(id.as_bytes()))));
        assert!(serde_json::to_value(&original).unwrap().get("resource_recovery_debt").is_some());
        assert!(original.resource_recovery_debt.clear_verified_live(&ticket,&id));
        assert_eq!(original.resource_recovery_debt.owned_compact_revision(),1);
        assert_eq!(original.resource_recovery_debt.owned_compact_counts(),(0,0,0,0));
        assert!(original.resource_recovery_debt.valid());
        assert!(serde_json::to_value(&original).unwrap().get("resource_recovery_debt").is_none());
        assert!(super::super::persist_state_with_durability(temp.path(),&original,Some(&key)).unwrap());
        let saved=super::super::load_state(temp.path(),Some(&key)).unwrap();
        assert!(saved.resource_recovery_debt.valid());
        assert_eq!(saved.resource_recovery_debt,Ledger::default());
        assert_ne!(saved.resource_recovery_debt,original.resource_recovery_debt);
        assert_eq!(saved.resource_recovery_debt.owned_compact_counts(),(0,0,0,0));
        assert_eq!(saved.resource_recovery_debt.owned_compact_revision(),0);
        eprintln!("RESOURCE_COMPACT_LEDGER_CONTRACT active_full_equality=1 pending_id_exact=1 empty_field_omitted=1 live_revision=1 disk_revision=0 disk_default=1 old_whole_eq_false=1");
    }
    #[tokio::test(flavor="current_thread")]
    async fn real_linked_compact_outer_wire_initial_reconnect_changed_and_idle(){
        let want=std::env::var("MYSYNC_COMPACT_TEST_EXPECT").expect("explicit baseline json or candidate compact");assert!(want=="json"||want=="compact");
        let mut f=SharingHistoryPair::new();let seed=rand::random();let account_key=peeroxide::KeyPair::from_seed(seed).public_key;let account=hex::encode(account_key);
        let result=tokio::time::timeout(std::time::Duration::from_secs(240),async{
            linked_device_setup(&mut f,seed).await?;settle(&mut f,&account).await?;let first=pin(&mut f)?;require_capability_halves(&f,[true,true])?;fifo(&mut f,&account).await?;
            let mut registration=resource(MAP,ResourceKind::KeyValue);
            registration.metadata.insert(ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(),ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into());
            if !matches!(f.nodes[0].service.handle(SHARING_HISTORY_APP,Request::RegisterResource(registration)).await,Response::Resource(_)){
                return Err("register owned compact fixture resource".into());
            }
            fifo(&mut f,&account).await?;drain_debt(&mut f,&account).await?;let mut rows=Vec::new();let before=raw(&f);reset(&mut f);
            for i in 0..16{let key=format!("owned-{i:02}");let value=opaque(i,32768);write(&f,i/8,&key,&value).await?;let pending=require_pending(&f,i/8).await?;rows.push((key,value));fifo(&mut f,&account).await?;drain_debt(&mut f,&account).await?;require_causal(&f,i/8,&pending)?;}
            verify(&f,&rows).await?;absent_change(&f).await?;eprintln!("RESOURCE_COMPACT_DEBT phase=initial durable_pending_seen=16 exact_final={:?}",debt_counts(&f,true).await?);report(&mut f,"initial",before,&want,[8,8])?;
            let before=raw(&f);reset(&mut f);let until=tokio::time::Instant::now()+std::time::Duration::from_secs(3);
            while tokio::time::Instant::now()<until{f.drive().await?;}drain_debt(&mut f,&account).await?;report(&mut f,"idle",before,&want,[0,0])?;
            let old_reader=f.swarms[2].local_public_key();let setting=linked_device_retire_reader(&mut f).await?;
            let bootstrap=vec![format!("127.0.0.1:{}",f.swarm_settings[0].1)];
            let port=linked_device_start_swarm(&mut f,bootstrap,setting.0,account_key).await?;
            let reader=linked_device_open_node(&f,1,seed).await?;f.nodes.push(reader);
            if f.swarms[2].local_public_key()!=old_reader{return Err("reader stable identity changed".into());}
            for n in &mut f.nodes{n.observed_replays.clear();}
            let before=raw(&f);reset(&mut f);
            f.swarms[1].connect_peer_at(old_reader,&[format!("127.0.0.1:{port}")]).await?;
            settle(&mut f,&account).await?;let next=pin(&mut f)?;require_capability_halves(&f,[true,true])?;if next[0]==first[0]{return Err("owner actual connection generation unchanged".into());}
            fifo(&mut f,&account).await?;drain_debt(&mut f,&account).await?;verify(&f,&rows).await?;absent_change(&f).await?;eprintln!("RESOURCE_COMPACT_DEBT phase=unchanged-reconnect exact_final={:?}",debt_counts(&f,true).await?);report(&mut f,"unchanged-reconnect",before,&want,[0,0])?;
            let before=raw(&f);reset(&mut f);let value=opaque(16,32);write(&f,0,"changed",&value).await?;let pending=require_pending(&f,0).await?;rows.push(("changed".into(),value));fifo(&mut f,&account).await?;drain_debt(&mut f,&account).await?;require_causal(&f,0,&pending)?;
            verify(&f,&rows).await?;eprintln!("RESOURCE_COMPACT_DEBT phase=changed durable_pending_seen=1 exact_final={:?}",debt_counts(&f,true).await?);report(&mut f,"changed",before,&want,[0,1])?;
            let before=raw(&f);reset(&mut f);let until=tokio::time::Instant::now()+std::time::Duration::from_secs(3);
            while tokio::time::Instant::now()<until{f.drive().await?;}drain_debt(&mut f,&account).await?;report(&mut f,"final-idle",before,&want,[0,0])?;
            Ok::<(),String>(())
        }).await;
        let cleanup=tokio::time::timeout(std::time::Duration::from_secs(30),async{
            let mut errors=Vec::new();for node in &mut f.nodes{
                node.service.pairing_invite_tasks.shutdown().await;node.service.relay_tasks.shutdown().await;node.replays.tasks.shutdown().await;node.replays.active.clear();
                if let Err(e)=node.service.backends.shutdown().await{errors.push(e);}
            }if let Err(e)=f.shutdown().await{errors.push(e);}
            if errors.is_empty(){Ok(())}else{Err(errors.join("; "))}
        }).await;
        assert!(matches!(cleanup,Ok(Ok(()))),"owned compact cleanup {cleanup:?}; test {result:?}");
        assert!(matches!(result,Ok(Ok(()))),"owned compact wire real linked test {result:?}");
    }
    // Explicit runtime qualification only: a genuinely enrolled, stable
    // synthetic pair over a private loopback namespace, not a phone sample.
    #[tokio::test(flavor="current_thread")]
    #[ignore = "owned encrypted idle wire qualification; run in isolated loopback namespace"]
    async fn actual_linked_idle_wire65_fixed_generation_and_no_change_inventory(){
        let mut f=SharingHistoryPair::new();
        f.idle_fixture_watch_interfaces=true; // same default as production
        let seed=[0x5a;32];let account=hex::encode(peeroxide::KeyPair::from_seed(seed).public_key);
        let result=tokio::time::timeout(std::time::Duration::from_secs(240),async{
            linked_device_setup(&mut f,seed).await?;
            settle(&mut f,&account).await?;let gens=pin(&mut f)?;
            require_capability_halves(&f,[true,true])?;fifo(&mut f,&account).await?;
            let mut registration=resource(MAP,ResourceKind::KeyValue);
            registration.metadata.insert(ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(),ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into());
            if !matches!(f.nodes[0].service.handle(SHARING_HISTORY_APP,Request::RegisterResource(registration)).await,Response::Resource(_)){
                return Err("register owned idle fixture resource".into());
            }
            fifo(&mut f,&account).await?;drain_debt(&mut f,&account).await?;
            let value=opaque(0,32);reset(&mut f);write(&f,0,"owned-idle",&value).await?;
            let pending=require_pending(&f,0).await?;
            fifo(&mut f,&account).await?;drain_debt(&mut f,&account).await?;require_causal(&f,0,&pending)?;
            let rows=[("owned-idle".to_owned(),value)];verify(&f,&rows).await?;
            let resource0=selected_resource(&f.nodes[0].service).await?;
            let resource1=selected_resource(&f.nodes[1].service).await?;
            let before_resource=[
                snapshot_resource(&f.nodes[0].service,&resource0).await?,
                snapshot_resource(&f.nodes[1].service,&resource1).await?,
            ];
            let before_debt=debt_counts(&f,true).await?;
            if before_debt!=[(0,0,0,0,0,0,0,0,false);2]||!ready(&f,&account).await{
                return Err("idle baseline not converged".into());
            }
            let mut controls=Vec::new();
            let mut network_changes=Vec::new();
            for i in 0..2{
                let swarm=&f.swarms[i+1];let peer=f.peer(i);
                let connections=swarm.owned_fixture_handle().connections().snapshot().await.map_err(|e|e.to_string())?;
                if connections.len()!=1||connections[0].public_key!=peer||!connections[0].connected(){
                    return Err("idle fixture does not own exactly one live peer connection".into());
                }
                controls.push(connections[0].transport_control());
                network_changes.push(swarm.network_changes());
            }
            let stream_stats=|i:usize|{
                let s=controls[i].stats();
                [s.bytes_transmitted,s.packets_transmitted,s.bytes_received,s.packets_received,
                 s.retransmits,s.raw_bytes_written,s.raw_bytes_read]
            };
            let before_stream=[stream_stats(0),stream_stats(1)];
            let before_udp=raw(&f);
            let before_bootstrap={
                let dht=f.swarms[0].owned_fixture_handle().dht();
                let s=dht.shared_runtime().stats();let (tx,rx)=dht.wire_stats();
                [s.bytes_transmitted,s.packets_transmitted,s.bytes_received,s.packets_received,tx,rx]
            };
            reset(&mut f);let started=std::time::Instant::now();
            let until=tokio::time::Instant::now()+std::time::Duration::from_secs(65);
            // Existing receive pump handles all real provider frames; no app
            // writes, FIFO probes, reconnects, or test network changes here.
            while tokio::time::Instant::now()<until {f.drive().await?;}
            let elapsed=started.elapsed();
            let after_udp=raw(&f);
            let after_stream=[stream_stats(0),stream_stats(1)];
            let after_bootstrap={
                let dht=f.swarms[0].owned_fixture_handle().dht();
                let s=dht.shared_runtime().stats();let (tx,rx)=dht.wire_stats();
                [s.bytes_transmitted,s.packets_transmitted,s.bytes_received,s.packets_received,tx,rx]
            };
            if elapsed<std::time::Duration::from_secs(65){return Err("idle wall clock measurement too short".into());}
            // Preserve the exact measured counter boundary. A final admitted
            // frame may still be queued at the event pump; the real paired FIFO
            // fence is deliberately OUTSIDE the 65s byte/packet counters.
            // Keep the observer active across this bounded drain and reject
            // resource traffic conservatively even if observed only afterward.
            let measured_tags={
                let rows=f.compact_wire_stats.as_ref().ok_or("idle observations missing")?;
                [rows[0].tags.clone(),rows[1].tags.clone()]
            };
            tokio::time::timeout(std::time::Duration::from_secs(15),fifo(&mut f,&account))
                .await.map_err(|_|"post-window actual paired FIFO deadline")??;
            let observed=f.compact_wire_stats.take().ok_or("idle observations missing after fence")?;
            let delta=|before:&[u64],after:&[u64]|->Result<Vec<u64>,String>{
                before.iter().zip(after).map(|(a,b)|b.checked_sub(*a).ok_or_else(||"idle wire counter reset".into())).collect()
            };
            eprintln!("IDLE_WIRE65 bootstrap_runtime_udp_tx_bytes_tx_packets_rx_bytes_rx_packets_dht_tx_rx={:?}",delta(&before_bootstrap,&after_bootstrap)?);
            for i in 0..2{
                let mut changes=0usize;
                loop{match network_changes[i].try_recv(){
                    Ok(_)=>changes+=1,
                    Err(tokio::sync::broadcast::error::TryRecvError::Empty)=>break,
                    Err(err)=>return Err(format!("idle network generation observation lost: {err}")),
                }}
                let row=&observed[i];
                let inventory_tag=row.tags.keys().any(|(_,tag)|tag.starts_with("resource_inventory_"));
                eprintln!("IDLE_WIRE65 peer={i} elapsed_ms={} runtime_udp_tx_bytes_tx_packets_rx_bytes_rx_packets_dht_tx_rx={:?} stream_udx_tx_bytes_tx_packets_rx_bytes_rx_packets_retransmits_ordered_tx_rx={:?} network_generations_window_and_post_fence={changes} app_tags_at_boundary={:?} app_tags_through_post_fence={:?} live_queries={} recovery_queries={} inventory_replies={} unique_bodies={} duplicate_frames={}",
                    elapsed.as_millis(),delta(&before_udp[i],&after_udp[i])?,delta(&before_stream[i],&after_stream[i])?,measured_tags[i],row.tags,
                    row.live_queries.len(),row.recovery_queries.len(),row.inventory_replies.len(),row.body_ids.len(),row.duplicate_count());
                if changes!=0||!controls[i].is_connected()||!row.body_ids.is_empty()||row.duplicate_count()!=0||inventory_tag
                    ||!row.live_queries.is_empty()||!row.recovery_queries.is_empty()||!row.inventory_replies.is_empty(){
                    return Err(format!("unexpected idle network change or resource traffic on peer {i}"));
                }
            }
            f.check_generations()?;require_capability_halves(&f,[true,true])?;
            if !ready(&f,&account).await||debt_counts(&f,true).await?!=before_debt{
                return Err("idle relay/recovery state changed".into());
            }
            let after_resource=[
                snapshot_resource(&f.nodes[0].service,&resource0).await?,
                snapshot_resource(&f.nodes[1].service,&resource1).await?,
            ];
            if before_resource!=after_resource{return Err("idle durable resource inventory changed".into());}
            verify(&f,&rows).await?;
            eprintln!("IDLE_WIRE65 stable_generations={} unchanged_resources=2 debt_empty=1 no_inventory_or_body=1",gens.len());
            Ok::<(),String>(())
        }).await;
        let cleanup=tokio::time::timeout(std::time::Duration::from_secs(30),async{
            let mut errors=Vec::new();for node in &mut f.nodes{
                node.service.pairing_invite_tasks.shutdown().await;node.service.relay_tasks.shutdown().await;node.replays.tasks.shutdown().await;node.replays.active.clear();
                if let Err(e)=node.service.backends.shutdown().await{errors.push(e);}
            }if let Err(e)=f.shutdown().await{errors.push(e);}
            if errors.is_empty(){Ok(())}else{Err(errors.join("; "))}
        }).await;
        assert!(matches!(cleanup,Ok(Ok(()))),"owned idle cleanup {cleanup:?}; test {result:?}");
        assert!(matches!(result,Ok(Ok(()))),"owned idle wire qualification {result:?}");
    }

    async fn selected_resource(service:&CenteralService)->Result<ResourceRecord,String>{
        let s=service.state.lock().await;
        s.resources.iter().find(|r|r.key.app_id==SHARING_HISTORY_APP&&r.key.resource_id==MAP).cloned().ok_or("owned compact test resource absent".into())
    }
    async fn snapshot_resource(service:&CenteralService,r:&ResourceRecord)->Result<(Vec<u8>,Vec<Vec<u8>>),String>{
        let s=service.state.lock().await;
        let key=storage_id(&r.key);
        let changed=s.events.get(SHARING_HISTORY_APP).map(|rows|rows.iter().filter(|row|matches!(row.event.as_ref(),Event::ResourceChanged(resource) if resource.key==r.key)).count()).unwrap_or(0);
        let meta=serde_json::to_vec(&(s.resources.iter().find(|v|v.key==r.key),s.resource_owners.get(&resource_entity_id(&r.key)),
            s.resource_mutation_sequences.get(&key),s.kv_revision_sequences.get(&key),&s.resource_recovery_debt,changed)).map_err(|e|e.to_string())?;
        drop(s);
        let blocks=service.backends.blocks(service.resource_path(&r.key),0,32).await?;
        if blocks.len()>=32{return Err("synthetic negative snapshot exceeds exact block inventory".into())}
        Ok((meta,blocks))
    }
    fn manual_probe(r:&ResourceRecord,key:&str,sender:[u8;32],counter:u64)->Result<(Vec<u8>,Vec<u8>,Vec<u8>),String>{
        use centeral_core::kv::{KvOp,Revision};
        let value=opaque(counter as usize,32);
        let block=KvOp::put(key,value.clone(),Revision{counter,writer:sender}).map_err(|e|e.to_string())?.encode().map_err(|e|e.to_string())?;
        let id=format!("{counter:016x}{}{}0000000000000001",hex::encode(sender),storage_id(&r.key));
        let frame=super::super::resource_compact_wire::FrameRef{group_id:"",resource:r,mutation_id:&id,kind:super::super::resource_compact_wire::KindRef::CoreBlock,payload:&block};
        let compact=frame.encode(frame.layout()?)?;
        let json=serialize_with_limit(&ResourceMutationFrameRef{frame:"resource_mutation",group_id:"",resource:r,mutation_id:&id,mutation:ResourceMutationRef::CoreBlock{block:&block}},crate::net::MAX_PEER_FRAME_SIZE)?;
        Ok((compact,json,value))
    }
    async fn admitted_probe(peer:[u8;32],generation:u64,bytes:Vec<u8>)->crate::net::NetworkEvent{
        let permit=Arc::new(tokio::sync::Semaphore::new(bytes.len())).acquire_many_owned(bytes.len().try_into().unwrap()).await.unwrap();
        crate::net::NetworkEvent::Frame{peer,generation,bytes,_byte_permit:permit}
    }
    async fn apply_probe(node:&mut SharingHistoryNode,peer:[u8;32],generation:u64,bytes:Vec<u8>){
        let event=admitted_probe(peer,generation,bytes).await;
        node.service.handle_peer_event(event,&mut node.generations,&mut node.replays).await;
    }
    async fn actual_probe(f:&mut SharingHistoryPair,sender:usize,bytes:Vec<u8>,encoding:&str)->Result<(),String>{
        reset(f);let remote=f.peer(sender);
        f.swarms[sender+1].send(remote,bytes).await?;
        loop{
            let row=&f.compact_wire_stats.as_ref().ok_or("actual probe observation missing")?[1-sender];
            let count=row.body_count(encoding);
            if count>1{return Err("actual probe duplicated".into())}
            if count==1{f.compact_wire_stats=None;return f.check_generations()}
            f.drive().await?;
        }
    }
    #[tokio::test(flavor="current_thread")]
    async fn real_mixed_hello_json_and_compact_negative_then_current_replacement(){
        let mut f=SharingHistoryPair::new();let seed=rand::random();let account_key=peeroxide::KeyPair::from_seed(seed).public_key;let account=hex::encode(account_key);
        let result=tokio::time::timeout(std::time::Duration::from_secs(180),async{
            linked_device_setup(&mut f,seed).await?;
            // linked_device_setup ends before the real final Hello is consumed.
            // Emulates old optional-field absence, not an actual old binary.
            f.nodes[1].service.resource_compact_test_advertise.store(false,std::sync::atomic::Ordering::Release);
            settle(&mut f,&account).await?;let old=pin(&mut f)?;require_capability_halves(&f,[true,false])?;
            let mut registration=resource(MAP,ResourceKind::KeyValue);
            registration.metadata.insert(ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(),ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into());
            if !matches!(f.nodes[0].service.handle(SHARING_HISTORY_APP,Request::RegisterResource(registration)).await,Response::Resource(_)){return Err("mixed fixture resource register".into());}
            fifo(&mut f,&account).await?;drain_debt(&mut f,&account).await?;
            let before=raw(&f);reset(&mut f);let mut expected=Vec::new();
            for i in 0..2{
                let key=format!("mixed-{i}");let value=opaque(i,32);write(&f,i,&key,&value).await?;
                let pending=require_pending(&f,i).await?;expected.push((key,value));fifo(&mut f,&account).await?;drain_debt(&mut f,&account).await?;require_causal(&f,i,&pending)?;
            }
            verify(&f,&expected).await?;report(&mut f,"mixed-json",before,"json",[1,1])?;
            let r=selected_resource(&f.nodes[1].service).await?;
            let sender=f.swarms[1].local_public_key();
            let (probe,json,value)=manual_probe(&r,"mixed-probe",sender,1000)?;
            let prior=snapshot_resource(&f.nodes[1].service,&r).await?;
            actual_probe(&mut f,0,probe,"compact").await?;
            if snapshot_resource(&f.nodes[1].service,&r).await?!=prior{return Err("unnegotiated real compact input changed resource".into())}
            if f.nodes[1].service.handle(SHARING_HISTORY_APP,Request::KvGet{resource_id:MAP.into(),key:"mixed-probe".into()}).await!=Response::Value(None){return Err("unnegotiated compact input visible".into())}
            // Same exact legitimate decoded data over existing JSON is an
            // independent positive on the same real authenticated transport.
            actual_probe(&mut f,0,json,"json").await?;
            if f.nodes[1].service.handle(SHARING_HISTORY_APP,Request::KvGet{resource_id:MAP.into(),key:"mixed-probe".into()}).await!=Response::Value(Some(value)){return Err("same legitimate JSON body did not apply".into())}
            eprintln!("RESOURCE_COMPACT_MIXED authenticated_legacy_both_directions=1 unnegotiated_binary_refused=1 same_json_positive=1");
            let reader=f.swarms[2].local_public_key();let setting=linked_device_retire_reader(&mut f).await?;
            if f.nodes[0].service.resource_compact_received_hello.observed(&reader).is_some()||f.nodes[0].service.resource_compact_sent_hello.observed(&reader).is_some(){return Err("retired capability observations survived".into())}
            let bootstrap=vec![format!("127.0.0.1:{}",f.swarm_settings[0].1)];
            let port=linked_device_start_swarm(&mut f,bootstrap,setting.0,account_key).await?;
            let node=linked_device_open_node(&f,1,seed).await?;f.nodes.push(node);
            if f.swarms[2].local_public_key()!=reader{return Err("replacement reader identity changed".into())}
            for n in &mut f.nodes{n.observed_replays.clear();}
            f.swarms[1].connect_peer_at(reader,&[format!("127.0.0.1:{port}")]).await?;
            settle(&mut f,&account).await?;let next=pin(&mut f)?;require_capability_halves(&f,[true,true])?;
            if old[0]==next[0]{return Err("actual replacement owner generation unchanged".into());}
            fifo(&mut f,&account).await?;drain_debt(&mut f,&account).await?;
            let r=selected_resource(&f.nodes[0].service).await?;
            let (probe,_,value)=manual_probe(&r,"stale-probe",reader,2000)?;
            let prior=snapshot_resource(&f.nodes[0].service,&r).await?;
            apply_probe(&mut f.nodes[0],reader,old[0],probe.clone()).await;
            if snapshot_resource(&f.nodes[0].service,&r).await?!=prior{return Err("stale consumed generation changed exact resource".into())}
            if f.nodes[0].service.resource_compact_negotiated(&reader,old[0]){return Err("stale generation still negotiated".into());}
            actual_probe(&mut f,1,probe,"compact").await?;
            if f.nodes[0].service.handle(SHARING_HISTORY_APP,Request::KvGet{resource_id:MAP.into(),key:"stale-probe".into()}).await!=Response::Value(Some(value)){return Err("current actual compact positive missing".into());}
            eprintln!("RESOURCE_COMPACT_REPLACEMENT retired_capability=1 stale_event_refused=1 actual_current_positive=1");
            // Foreign/invalid signatures are synthetic admitted event controls,
            // not a second physical network. Normal signature handler is used.
            let foreign_seed=[89;32];let foreign=peeroxide::KeyPair::from_seed([90;32]).public_key;let foreign_gen=1;
            let foreign_account=hex::encode(peeroxide::KeyPair::from_seed(foreign_seed).public_key);
            let prior=snapshot_resource(&f.nodes[0].service,&r).await?;
            let foreign_conn=crate::net::NetworkEvent::Connected{peer:foreign,generation:foreign_gen};
            {
                let n=&mut f.nodes[0];n.service.handle_peer_event(foreign_conn,&mut n.generations,&mut n.replays).await;
            }
            let hello=signed_route_hello(foreign,foreign_gen,foreign_seed).await;
            let crate::net::NetworkEvent::Frame{bytes,..}=hello else{return Err("foreign hello fixture wrong shape".into())};
            let mut value:serde_json::Value=serde_json::from_slice(&bytes).map_err(|e|e.to_string())?;
            value["resource_compact_v1"]=serde_json::Value::Bool(true);
            let mut invalid=value.clone();invalid["signature"]=serde_json::Value::String("00".repeat(64));
            apply_probe(&mut f.nodes[0],foreign,foreign_gen,serde_json::to_vec(&invalid).map_err(|e|e.to_string())?).await;
            if f.nodes[0].service.peer_has_account_proof(foreign)||f.nodes[0].service.resource_compact_received_hello.observed(&foreign).is_some(){return Err("invalid signature admitted compact authority".into())}
            apply_probe(&mut f.nodes[0],foreign,foreign_gen,serde_json::to_vec(&value).map_err(|e|e.to_string())?).await;
            if !f.nodes[0].service.peer_has_account_proof(foreign)||f.nodes[0].service.peer_account_id(foreign)!=foreign_account
                ||f.nodes[0].service.resource_compact_received_hello.observed(&foreign)!=Some((foreign_gen,false)){
                return Err("foreign signed account binding or denied capability mismatch".into());
            }
            let (foreign_probe,_,_)=manual_probe(&r,"foreign-probe",foreign,3000)?;
            apply_probe(&mut f.nodes[0],foreign,foreign_gen,foreign_probe).await;
            if snapshot_resource(&f.nodes[0].service,&r).await?!=prior{return Err("foreign signed account changed owned resource".into())}
            eprintln!("RESOURCE_COMPACT_FOREIGN immutable_owner_state=1 invalid_signature_refused=1 valid_foreign_binding_compact_refused=1");
            // Real owner revocation while earlier generation was mutually
            // negotiated; a queued synthetic current-generation body cannot
            // bypass the changed roster. No live socket requirement at receive.
            sharing_history_applied(&f.nodes[0].service,Request::RevokeDevice{device_id:hex::encode(reader)},"owned compact peer revoke").await?;
            if f.nodes[0].service.resource_compact_receive_allowed(reader,next[0]).await{return Err("revoked linked peer still compact-authorized".into())}
            let prior=snapshot_resource(&f.nodes[0].service,&r).await?;
            let (revoked,_,_)=manual_probe(&r,"revoked-probe",reader,4000)?;
            apply_probe(&mut f.nodes[0],reader,next[0],revoked).await;
            if snapshot_resource(&f.nodes[0].service,&r).await?!=prior{return Err("revoked compact peer changed resource".into())}
            eprintln!("RESOURCE_COMPACT_REVOKED actual_owner_revocation=1 previously_negotiated_generation_refused=1");
            Ok::<(),String>(())
        }).await;
        let cleanup=tokio::time::timeout(std::time::Duration::from_secs(30),async{
            for n in &mut f.nodes{n.service.pairing_invite_tasks.shutdown().await;n.service.relay_tasks.shutdown().await;}
            f.shutdown().await
        }).await;
        assert!(matches!(cleanup,Ok(Ok(()))),"owned mixed cleanup {cleanup:?}; test {result:?}");
        assert!(matches!(result,Ok(Ok(()))),"owned compact mixed generation test {result:?}");
    }

    async fn create_current_pair(f:&mut SharingHistoryPair,seed:[u8;32],account:&str)->Result<[u64;2],String>{
        linked_device_setup(f,seed).await?;settle(f,account).await?;let gens=pin(f)?;require_capability_halves(f,[true,true])?;
        let mut registration=resource(MAP,ResourceKind::KeyValue);
        registration.metadata.insert(ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(),ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into());
        if !matches!(f.nodes[0].service.handle(SHARING_HISTORY_APP,Request::RegisterResource(registration)).await,Response::Resource(_)){return Err("owned compact extended resource register".into())}
        fifo(f,account).await?;drain_debt(f,account).await?;Ok(gens)
    }
    async fn exact_hello_sequence(f:&mut SharingHistoryPair,account:&str,advertised:[bool;2],repeats:usize)->Result<(),String>{
        let before=[f.nodes[0].observed_replays.len(),f.nodes[1].observed_replays.len()];let wire=raw(f);reset(f);
        for i in 0..2{f.nodes[i].service.resource_compact_test_advertise.store(advertised[i],std::sync::atomic::Ordering::Release);}
        for _ in 0..repeats{
            for i in 0..2{
                let peer=f.peer(i);let generation=f.swarms[i+1].connection_generation(&peer).ok_or("actual Hello generation unavailable")?;
                let mut sender=f.nodes[i].service.clone();sender.peer_event_generation=Some((peer,generation));sender.handle_peer_connected(peer).await;
            }
        }
        fifo(f,account).await?;drain_debt(f,account).await?;require_capability_halves(f,advertised)?;
        for i in 0..2{
            let n=&f.nodes[i];let peer=f.peer(i);let ledger=n.service.peer_replays.hello.lock().unwrap();
            if ledger.get(&peer).is_none_or(|entry|entry.phase!=super::super::HelloReplayPhase::Completed)||n.observed_replays.len()!=before[i]{
                return Err(format!("duplicate/representation-only authenticated Hello scheduled replay receiver {i}"));
            }
            let observed=f.compact_wire_stats.as_ref().ok_or("Hello wire stats absent")?[i].tags.get(&("json".into(),"account_hello".into())).map(|r|r.0).unwrap_or(0);
            if observed!=repeats as u64{return Err(format!("actual signed Hello count mismatch receiver {i}: {observed} expected {repeats}"));}
        }
        report(f,"duplicate-or-feature-hello",wire,"compact",[0,0])?;
        eprintln!("RESOURCE_COMPACT_HELLO repeats_each={repeats} advertised={advertised:?} actual_replays_added=0 body_frames=0");
        Ok(())
    }
    async fn stored_body(service:&CenteralService,r:&ResourceRecord,id_hash:&str)->Result<Vec<u8>,String>{
        let mut found=None;let path=service.resource_path(&r.key);
        for i in 0..16u64{
            let rows=service.backends.blocks(path.clone(),i,1).await?;
            if rows.is_empty(){return found.ok_or("actual stored mutation body absent".into());}
            if rows.len()!=1{return Err("unexpected exact backend row inventory".into())}
            let (id,body)=decode_core_entry_ref(&r.key,i,&rows[0]);
            if hex::encode(Sha256::digest(id.as_bytes()))==id_hash{
                if found.is_some(){return Err("duplicate physical mutation row".into())}
                found=Some(body.to_vec());
            }
        }Err("owned backend row inventory exceeds fixture bound".into())
    }
    fn verify_chunk_wire(rows:&[CompactWireStats;2],sender:usize,id_hash:&str,body:&[u8],encoding:&str)->Result<(),String>{
        let receiver=&rows[1-sender];let other=&rows[sender];
        if body.len()<=MAX_RELIABLE_PAYLOAD_CHUNK||body.len()>2*MAX_RELIABLE_PAYLOAD_CHUNK{return Err("actual encoded fixture is not exactly two chunks".into())}
        if receiver.body_count(encoding)!=2||receiver.body_count("json")+receiver.body_count("compact")!=2||receiver.duplicate_count()!=0
            ||other.body_count("json")+other.body_count("compact")!=0{return Err("actual two-chunk wire count/duplicate mismatch".into())}
        for (i,part) in body.chunks(MAX_RELIABLE_PAYLOAD_CHUNK).enumerate(){
            let key=(id_hash.to_owned(),Some(i as u32));
            if receiver.body_ids.get(&key)!=Some(&1)||receiver.body_parts.get(&key)!=Some(&(part.len(),Some(2)))||
                receiver.body_digests.get(&key)!=Some(&hex::encode(Sha256::digest(part))){
                return Err(format!("actual chunk index {i} length/total/digest not exact original raw block"));
            }
        }Ok(())
    }
    async fn large_live(f:&mut SharingHistoryPair,account:&str,sender:usize,encoding:&str,key:&str,index:usize)->Result<(),String>{
        let before=raw(f);reset(f);let value=opaque_large(index);write(f,sender,key,&value).await?;
        let id=require_pending(f,sender).await?;let r=selected_resource(&f.nodes[sender].service).await?;
        let body=stored_body(&f.nodes[sender].service,&r,&id).await?;
        let op=centeral_core::kv::KvOp::decode(&body).map_err(|e|e.to_string())?;if op.key!=key||op.value.as_ref()!=Some(&value){return Err("actual original stored large KV value mismatch".into())}
        fifo(f,account).await?;drain_debt(f,account).await?;
        if stored_body(&f.nodes[1-sender].service,&r,&id).await?!=body{return Err("actual assembled receiver raw block mismatch".into())}
        for n in &f.nodes{if n.service.handle(SHARING_HISTORY_APP,Request::KvGet{resource_id:MAP.into(),key:key.into()}).await!=Response::Value(Some(value.clone())){return Err("actual large value not exact".into())}}
        let stats=f.compact_wire_stats.take().ok_or("missing actual chunk observations")?;verify_chunk_wire(&stats,sender,&id,&body,encoding)?;
        let receiver=&stats[1-sender];let replies=&stats[sender].inventory_replies;let digest=hex::encode(Sha256::digest(&body));let mut have=0;
        for (token,(query,id_hash,raw_digest)) in &receiver.live_queries{
            if id_hash==&id&&raw_digest==&digest&&replies.get(token).is_some_and(|(got,p)|got==query&&p.as_slice()==[resource_inventory::Proof::Have]){have+=1}
        }
        if receiver.live_queries.len()!=1||have!=1||!stats[sender].live_queries.is_empty(){return Err("large exact pending/whole digest/query/Have not joined".into())}
        let row=receiver.tags.get(&(encoding.into(),"resource_mutation_chunk".into())).ok_or("actual chunk per-tag totals absent")?;
        if row.0!=2||row.2!=body.len() as u64{return Err("actual raw chunk total mismatch".into())}
        let after=raw(f);let delta:Vec<Vec<u64>>=(0..2).map(|i|before[i].iter().zip(after[i]).map(|(x,y)|y.checked_sub(*x).ok_or("wire counter reset")).collect::<Result<Vec<_>,_>>()).collect::<Result<_,_>>().map_err(str::to_owned)?;
        eprintln!("RESOURCE_COMPACT_LARGE encoding={encoding} logical_bytes=1100000 sealed_value_bytes={} raw_block_bytes={} wire_chunk_bytes={} chunks=2 whole_digest_have=1 durable_clear=1 udp_deltas={delta:?}",value.len(),body.len(),row.1);
        Ok(())
    }
    #[tokio::test(flavor="current_thread")]
    async fn real_compact_duplicate_hello_and_large_json_compact(){
        let mut f=SharingHistoryPair::new();let seed:[u8;32]=rand::random();let account=hex::encode(peeroxide::KeyPair::from_seed(seed).public_key);
        let result=tokio::time::timeout(std::time::Duration::from_secs(240),async{
            create_current_pair(&mut f,seed,&account).await?;
            exact_hello_sequence(&mut f,&account,[true,true],10).await?;
            large_live(&mut f,&account,0,"compact","large-compact",31).await?;
            exact_hello_sequence(&mut f,&account,[true,false],1).await?;
            large_live(&mut f,&account,1,"json","large-json",32).await?;
            exact_hello_sequence(&mut f,&account,[true,true],1).await?;
            let before=raw(&f);reset(&mut f);let value=opaque(33,32);write(&f,0,"upgraded-small",&value).await?;
            let id=require_pending(&f,0).await?;fifo(&mut f,&account).await?;drain_debt(&mut f,&account).await?;require_causal(&f,0,&id)?;
            verify(&f,&[("upgraded-small".into(),value)]).await?;report(&mut f,"after-feature-upgrade",before,"compact",[0,1])?;
            Ok::<(),String>(())
        }).await;
        let cleanup=tokio::time::timeout(std::time::Duration::from_secs(30),async{for n in &mut f.nodes{n.service.pairing_invite_tasks.shutdown().await;n.service.relay_tasks.shutdown().await;}f.shutdown().await}).await;
        assert!(matches!(cleanup,Ok(Ok(()))),"owned large/Hello cleanup {cleanup:?}, result {result:?}");
        assert!(matches!(result,Ok(Ok(()))),"owned large/Hello actual {result:?}");
    }

    async fn consume_exact_disconnect(f:&mut SharingHistoryPair,node:usize,peer:[u8;32],generation:u64)->Result<(),String>{
        loop{
            let incoming=f.swarms[node+1].receive_admitted().await.ok_or("owned disconnect event channel closed")?;
            let retired=match &incoming.event{
                crate::net::NetworkEvent::Disconnected{peer:p,generation:g} if *p==peer&&*g==generation=>true,
                crate::net::NetworkEvent::Connected{..}=>return Err("unexpected replacement before exact original cancellation observation".into()),
                _=>false,
            };
            if let Some(stats)=&mut f.compact_wire_stats{stats[node].observe(&incoming.event)?;}
            let n=&mut f.nodes[node];n.service.handle_peer_event(incoming.event,&mut n.generations,&mut n.replays).await;drop(incoming.admission);
            if retired{
                if n.generations.contains_key(&peer){return Err("exact consumed disconnected generation remained".into())}
                return Ok(())
            }
        }
    }
    fn require_recovery_need_have(rows:&[CompactWireStats;2],sender:usize,id:&str,whole:&[u8])->Result<(),String>{
        let receiver=&rows[1-sender];let replies=&rows[sender].inventory_replies;
        let expected=(id.to_owned(),hex::encode(Sha256::digest(whole)));let(mut need,mut have)=(0,0);
        for (token,(query,entries)) in &receiver.recovery_queries{
            let Some((digest,proofs))=replies.get(token)else{continue};if digest!=query||proofs.len()!=entries.len(){return Err("actual recovery query/reply mismatch".into())}
            for (entry,proof) in entries.iter().zip(proofs){
                if entry==&expected{match proof{
                    resource_inventory::Proof::Need=>need+=1,
                    resource_inventory::Proof::Have=>have+=1,
                    _=>return Err("actual original row recovery conflict/deferred".into()),
                }}
            }
        }
        if need==0||have==0{return Err(format!("ordinary exact recovery Need/Have missing {need}/{have}"));}
        eprintln!("RESOURCE_COMPACT_RECOVERY matching_need={need} matching_have={have} exact_whole_digest=1 durable_clear=1");
        Ok(())
    }
    #[tokio::test(flavor="current_thread")]
    async fn real_compact_chunk_cancel_no_fallback_and_new_generation_repair(){
        let mut f=SharingHistoryPair::new();let seed:[u8;32]=rand::random();let account=hex::encode(peeroxide::KeyPair::from_seed(seed).public_key);
        let mut writer:Option<tokio::task::JoinHandle<Response>>=None;
        let result=tokio::time::timeout(std::time::Duration::from_secs(240),async{
            let old=create_current_pair(&mut f,seed,&account).await?;
            let r=selected_resource(&f.nodes[0].service).await?;
            let owner=f.swarms[1].local_public_key();let reader=f.swarms[2].local_public_key();
            let (ready_tx,mut ready_rx)=tokio::sync::oneshot::channel();let (release_tx,release_rx)=tokio::sync::oneshot::channel();
            {
                let mut gate=f.nodes[0].service.resource_compact_test_chunk_gate.lock().unwrap();
                if gate.is_some(){return Err("owned test gate already present".into())}
                *gate=Some(super::super::resource_compact_wire::ChunkGate{resource:r.key.clone(),ready:ready_tx,release:release_rx});
            }
            reset(&mut f);let value=opaque_large(41);let send_value=value.clone();let service=f.nodes[0].service.clone();
            writer=Some(tokio::spawn(async move{service.handle(SHARING_HISTORY_APP,Request::KvPut{resource_id:MAP.into(),key:"cancelled-chunk".into(),value:send_value}).await}));
            let (original_id,total)=loop{tokio::select!{
                ready=&mut ready_rx=>break ready.map_err(|_|"owned actual first-chunk gate not reached")?,
                result=f.drive()=>result?,
            }};
            if total!=2{return Err("actual cancel fixture expected two chunks".into())}
            let id=hex::encode(Sha256::digest(original_id.as_bytes()));
            let pending=require_pending(&f,0).await?;if pending!=id{return Err("original durable pending and first-chunk gate id differ".into())}
            let body=stored_body(&f.nodes[0].service,&r,&id).await?;
            if body.len()<=MAX_RELIABLE_PAYLOAD_CHUNK||body.len()>2*MAX_RELIABLE_PAYLOAD_CHUNK{return Err("actual cancel block not two chunks".into())}
            loop{
                let accepted={
                    let map=f.nodes[1].service.pending_resource_mutations.lock().await;
                    if let Some(row)=map.get(&(owner,original_id.clone())){
                        if row.total!=2||row.chunks.len()!=2||row.chunks[1].is_some()||row.received_bytes!=MAX_RELIABLE_PAYLOAD_CHUNK{
                            return Err("actual pending receiver chunk shape not exactly partial".into());
                        }
                        row.chunks[0].as_deref()==Some(&body[..MAX_RELIABLE_PAYLOAD_CHUNK])
                    }else{false}
                };
                if accepted{break}f.drive().await?;
            }
            let stats=f.compact_wire_stats.as_ref().ok_or("actual partial wire observation absent")?;
            let first=(id.clone(),Some(0));
            if stats[1].body_ids.get(&first)!=Some(&1)||stats[1].body_count("compact")!=1||stats[1].body_count("json")!=0
                ||stats[1].body_parts.get(&first)!=Some(&(MAX_RELIABLE_PAYLOAD_CHUNK,Some(2)))
                ||stats[1].body_digests.get(&first)!=Some(&hex::encode(Sha256::digest(&body[..MAX_RELIABLE_PAYLOAD_CHUNK]))){
                return Err("actual first native chunk not exact once".into());
            }
            if f.nodes[1].service.handle(SHARING_HISTORY_APP,Request::KvGet{resource_id:MAP.into(),key:"cancelled-chunk".into()}).await!=Response::Value(None){return Err("partial chunk became visible".into())}
            // Retire actual original generation before releasing the next
            // chunk sender. No replay pump is run before original terminal.
            f.fixed_generations=None;
            if !f.swarms[1].disconnect_generation(reader,old[0]){return Err("exact native old-generation stop refused".into())}
            consume_exact_disconnect(&mut f,0,reader,old[0]).await?;
            consume_exact_disconnect(&mut f,1,owner,old[1]).await?;
            if f.swarms[1].connection_generation(&reader).is_some()||f.swarms[2].connection_generation(&owner).is_some()
                ||f.nodes[1].service.pending_resource_mutations.lock().await.contains_key(&(owner,original_id.clone())){
                return Err("original generation/partial assembly not retired before write resumes".into());
            }
            release_tx.send(()).map_err(|_|"owned first chunk release refused".to_owned())?;
            let task=writer.take().ok_or("original writer task absent")?;
            if task.await.map_err(|_|"original writer join failed")?!=Response::Applied{return Err("original locally durable mutation no longer Applied".into())}
            let counts=debt_counts(&f,true).await?;let expected_uncertain={
                let state=f.nodes[0].service.state.lock().await;
                state.resource_recovery_debt.owned_compact_one_uncertain(reader,&storage_id(&r.key))
            };
            if !expected_uncertain||(counts[0].0,counts[0].1,counts[0].2,counts[0].3)!=(1,0,0,0){return Err("actual exact original failed route durable debt not CommitUncertain".into())}
            let stats=f.compact_wire_stats.take().ok_or("actual original partial counts absent")?;
            if stats[1].body_count("compact")!=1||stats[1].body_count("json")!=0||stats[0].body_count("compact")+stats[0].body_count("json")!=0{
                return Err("original failed operation emitted second/fallback body".into());
            }
            if f.nodes[1].service.handle(SHARING_HISTORY_APP,Request::KvGet{resource_id:MAP.into(),key:"cancelled-chunk".into()}).await!=Response::Value(None){return Err("cancelled original assembly unexpectedly visible".into())}
            eprintln!("RESOURCE_COMPACT_CANCEL first_chunk_exact=1 original_generation_retired=1 pending_assembly_gone=1 local_applied=1 original_no_fallback=1 durable_commit_uncertain=1");
            // Genuine separately admitted generation may reconcile the debt;
            // no manual original body retry and no hidden format fallback.
            for n in &mut f.nodes{n.observed_replays.clear();}
            reset(&mut f);let port=f.swarm_settings[2].1;
            f.swarms[1].connect_peer_at(reader,&[format!("127.0.0.1:{port}")]).await?;
            settle(&mut f,&account).await?;let next=pin(&mut f)?;require_capability_halves(&f,[true,true])?;
            if next[0]==old[0]||next[1]==old[1]{return Err("exact new same-reader generation did not change".into())}
            fifo(&mut f,&account).await?;drain_debt(&mut f,&account).await?;
            if stored_body(&f.nodes[1].service,&r,&id).await?!=body{return Err("actual recovery receiver raw original body differs".into())}
            verify(&f,&[("cancelled-chunk".into(),value)]).await?;
            let rows=f.compact_wire_stats.take().ok_or("actual recovery observations absent")?;
            verify_chunk_wire(&rows,0,&id,&body,"compact")?;
            require_recovery_need_have(&rows,0,&id,&body)?;
            Ok::<(),String>(())
        }).await;
        if let Some(task)=writer.take(){task.abort();let _=task.await;}
        let cleanup=tokio::time::timeout(std::time::Duration::from_secs(30),async{
            for n in &mut f.nodes{n.service.pairing_invite_tasks.shutdown().await;n.service.relay_tasks.shutdown().await;}
            f.shutdown().await
        }).await;
        assert!(matches!(cleanup,Ok(Ok(()))),"owned cancel cleanup {cleanup:?}, result {result:?}");
        assert!(matches!(result,Ok(Ok(()))),"owned compact cancel actual {result:?}");
    }

}
