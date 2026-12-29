//! Owned synthetic test fixture, linked against the actual normal release
//! library. Execute only in an isolated temporary HOME/XDG namespace. No
//! provider binary or external peer is needed for this helper/layout proof.
use centeral::{account,service};
use centeral_sdk::{Client,protocol::{ResourceKind,ACCOUNT_ONLY_RESOURCE_SCOPE_KEY,ACCOUNT_ONLY_RESOURCE_SCOPE_V1}};
use serde_json::{Value,json};
use std::{collections::BTreeMap,io::Write,path::{Path,PathBuf},process::{Command,Stdio}};

fn call(helper:&Path,request:Value)->Result<Value,String>{
    let mut child=Command::new(helper).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e|e.to_string())?;
    child.stdin.take().ok_or("fixture helper input")?.write_all(&serde_json::to_vec(&request).map_err(|e|e.to_string())?).map_err(|e|e.to_string())?;
    let reply=child.wait_with_output().map_err(|e|e.to_string())?;
    if !reply.status.success(){return Err("actual helper failed".into());}
    serde_json::from_slice(&reply.stdout).map_err(|e|e.to_string())
}
async fn exercise(helper:&Path,base:&Path,public:&str)->Result<(),String>{
    let status=call(helper,json!({"op":"status"}))?;
    if status["account"]!=public || status["owner"].as_str().unwrap_or("").is_empty(){return Err("actual account owner missing".into());}
    let owner=status["owner"].clone();
    if call(helper,json!({"op":"apps","owner":owner}))?["personal_apps"]!=json!([]){return Err("actual new account inventory must be empty".into());}
    let client=Client::connect("org.smallthingz.synthetic.android-only").await.map_err(|e|e.to_string())?;
    client.register_app("Owned Android-only fixture",vec![]).await.map_err(|e|e.to_string())?;
    client.register_resource("account-only-v1:settings","Owned database",ResourceKind::KeyValue,
        BTreeMap::from([(ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(),ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into())])).await.map_err(|e|e.to_string())?;
    client.kv_put("account-only-v1:settings","owned",vec![1,2,3]).await.map_err(|e|e.to_string())?;
    let expected=json!([{"id":"org.smallthingz.synthetic.android-only","display_name":"Owned Android-only fixture","resources":[{"display_name":"Owned database","kind":"key_value"}]}]);
    let current=call(helper,json!({"op":"status"}))?;let owner=current["owner"].clone();
    let actual=call(helper,json!({"op":"apps","owner":owner}))?;
    if actual["personal_apps"]!=expected{return Err("actual Apps helper metadata mismatch".into());}
    let wrong=call(helper,json!({"op":"apps","owner":"not-the-current-owner"}))?;
    if !wrong["error"].is_string()||wrong.get("personal_apps").is_some(){return Err("wrong owner produced app metadata".into());}
    // Temporarily remove only this fixture's genuine persisted account
    // registry, not a user registry. Restore before independent runtime stop.
    let registry=base.join("service/registry.json");let held=registry.with_extension("owned-test-held");
    std::fs::rename(&registry,&held).map_err(|e|e.to_string())?;
    let missing=call(helper,json!({"op":"apps","owner":owner}));
    std::fs::rename(&held,&registry).map_err(|e|e.to_string())?;
    let missing=missing?;
    if !missing["error"].is_string()||missing.get("personal_apps").is_some(){return Err("missing actual account registry produced fake empty inventory".into());}
    let id="org.smallthingz.synthetic.no-resources";
    let second=Client::connect(id).await.map_err(|e|e.to_string())?;
    second.register_app("Owned Android-only fixture",vec![]).await.map_err(|e|e.to_string())?;
    let owner=call(helper,json!({"op":"status"}))?["owner"].clone();
    let listed=call(helper,json!({"op":"registrations","owner":owner}))?;
    let apps=listed["registered_apps"].as_array().ok_or("missing registrations")?;
    let registration=apps.iter().find(|app|app["id"]==id).ok_or("resource-free app missing")?["registration"].clone();
    if registration.as_str().map(str::len)!=Some(64) {return Err("registration binding missing".into())}
    let mut remove=json!({"op":"removeapp","id":id,"owner":owner,"registration":"stale"});
    if !call(helper,remove.clone())?["error"].is_string(){return Err("stale binding accepted".into())}
    remove["registration"]=registration;
    if call(helper,remove.clone())?!=json!({}){return Err("reviewed removal rejected".into())}
    let owner=call(helper,json!({"op":"status"}))?["owner"].clone();
    if call(helper,json!({"op":"apps","owner":owner}))?["personal_apps"]!=expected{return Err("unrelated application changed".into())}
    let listed=call(helper,json!({"op":"registrations","owner":owner}))?;
    if listed["registered_apps"].as_array().ok_or("post-removal inventory missing")?.iter().any(|app|app["id"]==id){return Err("removed app still listed".into())}
    second.register_app("Owned Android-only fixture",vec![]).await.map_err(|e|e.to_string())?;
    remove["owner"]=call(helper,json!({"op":"status"}))?["owner"].clone();
    if !call(helper,remove)?["error"].is_string(){return Err("old review removed successor".into())}
    println!("ACTUAL_ACCOUNT_HELPER_LAYOUT metadata, empty, ownership, registry, exact app removal and replay PASS");
    Ok(())
}
#[tokio::main(flavor="multi_thread",worker_threads=2)]
async fn main(){
    let result=async {
        let helper=PathBuf::from(std::env::var_os("OWNED_ACCOUNT_HELPER").ok_or("owned helper required")?);
        for name in ["HOME","XDG_CONFIG_HOME","XDG_DATA_HOME","XDG_RUNTIME_DIR"]{
            let path=std::env::var_os(name).ok_or("owned fixture environment required")?;
            if !Path::new(&path).starts_with("/fixture"){return Err("refusing non-fixture account directory".into());}
        }
        let key=account::create_account()?;let public=account::public_key_hex(&key);
        let base=PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap()).join("centeral/accounts").join(&public);
        let runtime=service::start_for_account(base.clone(),None,public.clone()).await?;
        let result=exercise(&helper,&base,&public).await;
        runtime.shutdown().await;result
    }.await;
    if let Err(error)=result{eprintln!("OWNED_FIXTURE_FAILED {error}");std::process::exit(1)}
}
