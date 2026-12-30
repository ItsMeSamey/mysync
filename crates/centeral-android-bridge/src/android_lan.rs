//! Exact original Android foreground LAN owner; no exported Binder or app namespace.
#![deny(unsafe_code)]
use centeral::service::{AndroidLanAck, AndroidLanAddress, AndroidLanHandle, AndroidLanScope};
use jni::{Env, EnvUnowned, JValue, jni_sig, jni_str};
use jni::objects::{JClass, JObject, JString};
use jni::sys::{jlong,jstring};
use jni::refs::Reference;
use serde::Deserialize;
use std::{net::Ipv4Addr, sync::{Arc, Mutex, OnceLock}};
use tokio::sync::watch;

struct Original {
    generation: u64,
    handle: AndroidLanHandle,
    runtime: Arc<tokio::runtime::Runtime>,
    epoch: Arc<super::resource_epoch::ResourceEpochLease>,
    finished: watch::Sender<bool>,
}
#[derive(Default)]
struct Registry { current: Option<Arc<Original>>, watermark: u64, retired: Option<u64> }
fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Registry::default()))
}
fn generation(raw: jlong) -> Result<u64,String> {
    u64::try_from(raw).ok().filter(|g| *g != 0).ok_or_else(|| "Invalid LAN platform generation".into())
}
fn current(generation:u64) -> Result<Arc<Original>,String> {
    registry().lock().map_err(|_| "LAN original registry unavailable".to_string())?.current.as_ref()
        .filter(|x| x.generation == generation).cloned().ok_or_else(|| "LAN original generation unavailable".into())
}
fn receipt(value:AndroidLanAck,g:u64) -> Result<String,String> {
    Ok(match value {
        AndroidLanAck::Active{generation} if generation==g => "active",
        AndroidLanAck::Pending{generation} if generation==g => "pending",
        AndroidLanAck::Retired{generation} if generation==g => "retired",
        AndroidLanAck::Stale => "stale",
        _ => return Err("LAN acknowledgment belongs to a different generation".into()),
    }.into())
}
fn acknowledge(original:&Arc<Original>, value:AndroidLanAck) -> Result<String,String> {
    let result=receipt(value,original.generation)?;
    if result=="retired" {
        let mut state=registry().lock().map_err(|_| "LAN original registry unavailable".to_string())?;
        if state.current.as_ref().is_some_and(|o| Arc::ptr_eq(o,original)) {
            original.finished.send_replace(true);
            state.current=None;
            state.retired=Some(original.generation);
        } else if state.retired!=Some(original.generation) {
            return Err("LAN original registry changed before retirement receipt".into());
        }
    }
    Ok(result)
}

#[expect(unsafe_code, reason="Required JNI export; safe JNI APIs")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_AndroidLanNative_prepare<'local>(
    mut env:EnvUnowned<'local>, _:JClass<'local>, account:JString<'local>,
    provider:JString<'local>, raw_generation:jlong, callback:JObject<'local>,
)->jstring {
    let operation=|env:&mut Env<'local>| {
        let result=(|| {
            let generation=generation(raw_generation)?;
            let account=super::rust_string(env,&account)?;
            let provider=super::rust_string(env,&provider)?;
            if callback.is_null(){return Err("LAN retirement callback unavailable".into());}
            let vm=env.get_java_vm().map_err(|e| e.to_string())?;
            let callback=env.new_global_ref(callback).map_err(|e| e.to_string())?;
            let original=Arc::new(super::with_mobile(|mobile| {
                let context=mobile.request_context_for_account(&account)?.ok_or("LAN account owner changed")?;
                if context.provider_generation != provider || !context.resource_epoch_is_live() {
                    return Err("LAN original provider owner changed".into());
                }
                let handle=mobile.provider.as_ref().ok_or("LAN original provider unavailable")?.android_lan_handle();
                let epoch=context.resource_epoch_live.ok_or("LAN original epoch unavailable")?;
                Ok(Original { generation, handle, runtime:context.runtime, epoch, finished:watch::channel(false).0 })
            })?);
            {
                let mut state=registry().lock().map_err(|_| "LAN original registry unavailable".to_string())?;
                if state.current.is_some() || generation<=state.watermark {return Err("LAN original generation still owned or stale".into());}
                state.current=Some(original.clone()); state.watermark=generation;
            }
            let mut done=original.finished.subscribe();
            let epoch=original.epoch.clone();
            let handle=original.handle.clone();
            // Existing native executor; no additional idle Java or native thread.
            original.runtime.spawn(async move {
                if *done.borrow(){return;}
                let notify=tokio::select! {
                    biased;
                    _=done.changed()=>false,
                    _=epoch.wait_retired()=>{handle.fence(generation);true},
                    result=handle.wait_retired(generation)=>matches!(result,Ok(AndroidLanAck::Retired{generation:actual}) if actual==generation),
                };
                if notify {
                    // A passive wake alone does not release the platform lease.
                    // Java still obtains the exact original native retire receipt.
                    let _=vm.attach_current_thread(|env| -> jni::errors::Result<()> {
                        let callback:&JObject=callback.as_ref();
                        env.call_method(callback,jni_str!("ownerRetired"),jni_sig!("(J)V"), &[JValue::Long(generation as jlong)])?;
                        Ok(())
                    });
                }
            });
            Ok("prepared".into())
        })();
        super::java_string(env,result)
    }; super::jni_entry(&mut env,operation)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope { interface:String, addresses:Vec<Address> }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Address { address:Ipv4Addr,prefix:u8 }

#[expect(unsafe_code,reason="Required JNI export; safe JNI APIs")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_AndroidLanNative_activate<'local>(
    mut env:EnvUnowned<'local>, _:JClass<'local>, raw_generation:jlong, raw:JString<'local>
)->jstring {
    let operation=|env:&mut Env<'local>| {
        let result=(|| {
            let g=generation(raw_generation)?;
            let original=current(g)?;
            let raw=super::rust_string(env,&raw)?;
            let scope:Scope=super::package_policy::parse(&raw,1024)?;
            let scope=AndroidLanScope{generation:g,interface:scope.interface,addresses:scope.addresses.into_iter().map(|a| AndroidLanAddress{address:a.address,prefix:a.prefix}).collect()};
            let value=if !original.epoch.is_live() {
                original.handle.fence(g);
                original.runtime.block_on(original.handle.retire(g))?
            }else{
                let value=original.runtime.block_on(original.handle.activate(scope))?;
                if !original.epoch.is_live() {
                    original.handle.fence(g);
                    original.runtime.block_on(original.handle.retire(g))?
                }else{value}
            };
            acknowledge(&original,value)
        })(); super::java_string(env,result)
    }; super::jni_entry(&mut env,operation)
}

#[expect(unsafe_code,reason="Required JNI export; safe JNI APIs")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_AndroidLanNative_fence<'local>(
    mut env:EnvUnowned<'local>, _:JClass<'local>, raw_generation:jlong,
)->jstring {
    let operation=|env:&mut Env<'local>| {
        let result=(|| {
            let g=generation(raw_generation)?;
            let original=current(g)?;
            if !original.handle.fence(g){return Err("LAN original fence unavailable".into());}
            Ok("fenced".into())
        })(); super::java_string(env,result)
    }; super::jni_entry(&mut env,operation)
}

#[expect(unsafe_code,reason="Required JNI export; safe JNI APIs")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_AndroidLanNative_retire<'local>(
    mut env:EnvUnowned<'local>, _:JClass<'local>, raw_generation:jlong,
)->jstring {
    let operation=|env:&mut Env<'local>| {
        let result=(|| {
            let g=generation(raw_generation)?;
            let original={
                let mut state=registry().lock().map_err(|_| "LAN original registry unavailable".to_string())?;
                if state.retired==Some(g){return Ok("retired".into());}
                // No handle was registered and no activation can occur for this
                // generation. Record an exact fence before a delayed prepare.
                if state.current.is_none() && g>state.watermark { state.watermark=g; state.retired=Some(g); return Ok("retired".into()); }
                state.current.as_ref().filter(|o|o.generation==g).cloned().ok_or("LAN original retirement unavailable")?
            };
            original.handle.fence(g);
            let value=original.runtime.block_on(original.handle.retire(g))?;
            acknowledge(&original,value)
        })(); super::java_string(env,result)
    }; super::jni_entry(&mut env,operation)
}
