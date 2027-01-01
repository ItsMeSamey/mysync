//! Same installed provider and single native-owned PFD for selected local
//! MyFM, Control and MyMail. These JNI entries are private to the verified FGS
//! endpoint, never an exported raw file descriptor or arbitrary Request.
#![deny(unsafe_code)]
use centeral::service::{LocalPackagePrincipal,MobileSpecializedKind};
use jni::{Env,EnvUnowned,objects::{JClass,JObject,JString},sys::{jstring,jlong,jboolean}};
use super::typed_resource_fd::{TypedResourceFd,retire_token};
// Specialized installed owner carries no policy/grant. The exact shared
// Kotlin envelope explicitly contains null and only the bounded principal.
const MAX_PRINCIPAL:usize=4096;
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TypedAuthorization{
    principal:LocalPackagePrincipal,
    #[serde(rename="policy")]
    _policy:(),
}
fn typed_principal(raw:&str)->Result<LocalPackagePrincipal,String>{
    let auth:TypedAuthorization=super::package_policy::parse(raw,MAX_PRINCIPAL)?;
    Ok(auth.principal)
}

fn exchange<'local>(env:&mut Env<'local>,kind:MobileSpecializedKind,account:&JString<'local>,
    generation:&JString<'local>,raw:&JString<'local>,token:&JString<'local>,socket:&JObject<'local>)->Result<String,String>{
    let account=super::rust_string(env,account)?;
    let generation=super::rust_string(env,generation)?;
    let token=super::rust_string(env,token)?;
    let principal=typed_principal(&super::rust_string(env,raw)?)?;
    let(context,controller)=super::package_policy::owner(&account,&generation)?;
    if !context.resource_epoch_is_live(){return Err("Original installed mobile resource owner retired".into());}
    let owner=context.runtime.block_on(controller.open_mobile_specialized(account,principal,generation,kind))?;
    let mut io=TypedResourceFd::capture(env,socket,&context,token)?;
    context.runtime.block_on(owner.serve(&mut io))?;
    Ok(String::new())
}
#[expect(unsafe_code,reason="Required JNI export; only safe exact typed callback APIs")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmFolderNativeBridge_exchange<'local>(
    mut env:EnvUnowned<'local>,_:JClass<'local>,account:JString<'local>,generation:JString<'local>,
    raw:JString<'local>,token:JString<'local>,socket:JObject<'local>)->jstring{
    #[forbid(unsafe_code)]
    let operation=|env:&mut Env<'local>|{
        let result=exchange(env,MobileSpecializedKind::MyFm,&account,&generation,&raw,&token,&socket);
        super::java_string(env,result)
    };
    super::jni_entry(&mut env,operation)
}
#[expect(unsafe_code,reason="Required JNI export; only safe exact typed callback APIs")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_ControlPortableNativeBridge_exchange<'local>(
    mut env:EnvUnowned<'local>,_:JClass<'local>,account:JString<'local>,generation:JString<'local>,
    raw:JString<'local>,token:JString<'local>,socket:JObject<'local>)->jstring{
    #[forbid(unsafe_code)]
    let operation=|env:&mut Env<'local>|{
        let result=exchange(env,MobileSpecializedKind::Control,&account,&generation,&raw,&token,&socket);
        super::java_string(env,result)
    };
    super::jni_entry(&mut env,operation)
}
#[expect(unsafe_code,reason="Required JNI export; only safe exact typed callback APIs")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_MailOwnerNativeBridge_exchange<'local>(
    mut env:EnvUnowned<'local>,_:JClass<'local>,account:JString<'local>,generation:JString<'local>,
    raw:JString<'local>,token:JString<'local>,socket:JObject<'local>)->jstring{
    #[forbid(unsafe_code)]
    let operation=|env:&mut Env<'local>|{
        let result=exchange(env,MobileSpecializedKind::Mail,&account,&generation,&raw,&token,&socket);
        super::java_string(env,result)
    };
    super::jni_entry(&mut env,operation)
}
#[expect(unsafe_code,reason="Required JNI export; exact owned cancellation only")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmFolderNativeBridge_retire<'local>(
    mut env:EnvUnowned<'local>,_:JClass<'local>,token:JString<'local>)->jstring{
    #[forbid(unsafe_code)]
    let operation=|env:&mut Env<'local>|{
        if let Ok(token)=super::rust_string(env,&token){retire_token(&token);}
        super::java_string(env,Ok(String::new()))
    };
    super::jni_entry(&mut env,operation)
}
#[expect(unsafe_code,reason="Required JNI export; exact owned cancellation only")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_ControlPortableNativeBridge_retire<'local>(
    mut env:EnvUnowned<'local>,_:JClass<'local>,token:JString<'local>)->jstring{
    #[forbid(unsafe_code)]
    let operation=|env:&mut Env<'local>|{
        if let Ok(token)=super::rust_string(env,&token){retire_token(&token);}
        super::java_string(env,Ok(String::new()))
    };
    super::jni_entry(&mut env,operation)
}


#[expect(unsafe_code,reason="Required JNI export; exact owned cancellation only")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_MailOwnerNativeBridge_retire<'local>(
    mut env:EnvUnowned<'local>,_:JClass<'local>,token:JString<'local>)->jstring{
    #[forbid(unsafe_code)]
    let operation=|env:&mut Env<'local>|{
        if let Ok(token)=super::rust_string(env,&token){retire_token(&token);}
        super::java_string(env,Ok(String::new()))
    };
    super::jni_entry(&mut env,operation)
}


fn positive_keyboard(value:jlong)->Result<u64,String>{
    u64::try_from(value).ok().filter(|n|*n!=0).ok_or_else(||"Original installed keyboard owner invalid".into())
}
#[expect(unsafe_code,reason="Required JNI export; exact verified selected keyboard owner and shared owned FD")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_KeyboardDescriptorNativeBridge_exchange<'local>(
    mut env:EnvUnowned<'local>,_:JClass<'local>,account:JString<'local>,generation:JString<'local>,
    raw:JString<'local>,token:JString<'local>,revision:jlong,lease:jlong,selection_epoch:jlong,
    socket:JObject<'local>)->jstring{
    #[forbid(unsafe_code)]
    let operation=|env:&mut Env<'local>|{
        let result=(||{
            let account=super::rust_string(env,&account)?;
            let generation=super::rust_string(env,&generation)?;
            let token=super::rust_string(env,&token)?;
            let principal=typed_principal(&super::rust_string(env,&raw)?)?;
            let(context,controller)=super::package_policy::owner(&account,&generation)?;
            if !context.resource_epoch_is_live(){return Err("Original installed mobile resource owner retired".into());}
            let owner=context.runtime.block_on(controller.open_mobile_keyboard(account,principal,generation,
                positive_keyboard(revision)?,positive_keyboard(lease)?,positive_keyboard(selection_epoch)?))?;
            let mut io=TypedResourceFd::capture(env,&socket,&context,token)?;
            // Slot remains alive throughout raw payload handoff+joined native
            // actor. No proof or app data returned in generic JNI result.
            context.runtime.block_on(owner.serve(&mut io))?;
            Ok(String::new())
        })().map_err(|_:String|"Original installed keyboard exchange unavailable".to_owned());
        super::java_string(env,result)
    };
    super::jni_entry(&mut env,operation)
}
#[expect(unsafe_code,reason="Required JNI export; exact original descriptor retirement only")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_KeyboardDescriptorNativeBridge_retire<'local>(
    mut env:EnvUnowned<'local>,_:JClass<'local>,token:JString<'local>)->jstring{
    #[forbid(unsafe_code)]
    let operation=|env:&mut Env<'local>|{
        if let Ok(token)=super::rust_string(env,&token){retire_token(&token);}
        super::java_string(env,Ok(String::new()))
    };
    super::jni_entry(&mut env,operation)
}

// Original trusted FGS observer callbacks. No caller app, peer, root path
// or request ID enters this JNI endpoint, only the native demand token.
fn demand_owner(account:&str,generation:&str)->Result<(super::MobileRequest,centeral::service::MobileFolderDemandOwner),String>{
    let(context,controller)=super::package_policy::owner(account,generation)?;
    if !context.resource_epoch_is_live(){return Err("Original folder demand owner retired".into());}
    let owner=context.runtime.block_on(controller.open_mobile_folder_demand(account.into(),generation.into()))?;
    Ok((context,owner))
}
fn demand_boolean<'local>(env:&mut EnvUnowned<'local>,operation:impl FnOnce(&mut Env<'local>)->Result<bool,String>)->jboolean{
    env.with_env(|env| -> jni::errors::Result<jboolean>{Ok(operation(env).unwrap_or(false))})
        .resolve::<super::ThrowRuntimeExAndDefault>()
}
#[expect(unsafe_code,reason="Required JNI export; trusted original FGS observer only")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmDemandNativeBridge_attach<'local>(
    mut env:EnvUnowned<'local>,_:JClass<'local>,account:JString<'local>,generation:JString<'local>,observer:JString<'local>)->jboolean{
    #[forbid(unsafe_code)]
    let operation=|env:&mut Env<'local>|{
        let observer=super::rust_string(env,&observer)?;
        let(context,owner)=demand_owner(&super::rust_string(env,&account)?,&super::rust_string(env,&generation)?)?;
        let attached=context.runtime.block_on(owner.attach(&observer));
        if attached&&!context.resource_epoch_is_live(){owner.retire(&observer);return Ok(false);}
        Ok(attached)
    };
    demand_boolean(&mut env,operation)
}
#[expect(unsafe_code,reason="Required JNI export; one bounded original FGS observer wait")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmDemandNativeBridge_next<'local>(
    mut env:EnvUnowned<'local>,_:JClass<'local>,account:JString<'local>,generation:JString<'local>,observer:JString<'local>)->jstring{
    #[forbid(unsafe_code)]
    let operation=|env:&mut Env<'local>|{
        let result=(||{
            let observer=super::rust_string(env,&observer)?;
            let(context,owner)=demand_owner(&super::rust_string(env,&account)?,&super::rust_string(env,&generation)?)?;
            let epoch=context.resource_epoch_live.as_ref().ok_or("Original folder demand owner retired")?;
            let result=context.runtime.block_on(async{
                tokio::select!{biased;
                    _=epoch.wait_retired()=>Ok(String::new()),
                    result=owner.next_json(&observer)=>result,
                }
            });
            if !context.resource_epoch_is_live(){owner.retire(&observer);return Ok(String::new());}
            result
        })().map_err(|_:String|"Original installed folder demand unavailable".to_owned());
        super::java_string(env,result)
    };
    super::jni_entry(&mut env,operation)
}
#[expect(unsafe_code,reason="Required JNI export; original demand current check only")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmDemandNativeBridge_current<'local>(
    mut env:EnvUnowned<'local>,_:JClass<'local>,account:JString<'local>,generation:JString<'local>,
    observer:JString<'local>,token:JString<'local>)->jboolean{
    #[forbid(unsafe_code)]
    let operation=|env:&mut Env<'local>|{
        let observer=super::rust_string(env,&observer)?;let token=super::rust_string(env,&token)?;
        let(context,owner)=demand_owner(&super::rust_string(env,&account)?,&super::rust_string(env,&generation)?)?;
        Ok(context.runtime.block_on(owner.current(&observer,&token))&&context.resource_epoch_is_live())
    };
    demand_boolean(&mut env,operation)
}
#[expect(unsafe_code,reason="Required JNI export; original claimed or terminal demand acknowledgement")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmDemandNativeBridge_finish<'local>(
    mut env:EnvUnowned<'local>,_:JClass<'local>,account:JString<'local>,generation:JString<'local>,
    observer:JString<'local>,token:JString<'local>,result:JString<'local>)->jboolean{
    #[forbid(unsafe_code)]
    let operation=|env:&mut Env<'local>|{
        let observer=super::rust_string(env,&observer)?;let token=super::rust_string(env,&token)?;
        let result=super::rust_string(env,&result)?;
        let(context,owner)=demand_owner(&super::rust_string(env,&account)?,&super::rust_string(env,&generation)?)?;
        let epoch=context.resource_epoch_live.as_ref().ok_or("Original folder demand owner retired")?;
        let finished=context.runtime.block_on(async{
            tokio::select!{biased;
                _=epoch.wait_retired()=>false,
                result=owner.finish(&observer,&token,&result)=>result,
            }
        });
        if !context.resource_epoch_is_live(){owner.retire(&observer);return Ok(false);}
        Ok(finished)
    };
    demand_boolean(&mut env,operation)
}
#[expect(unsafe_code,reason="Required JNI export; exact original FGS observer cancellation")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmDemandNativeBridge_retireObserver<'local>(
    mut env:EnvUnowned<'local>,_:JClass<'local>,account:JString<'local>,generation:JString<'local>,observer:JString<'local>)->jboolean{
    #[forbid(unsafe_code)]
    let operation=|env:&mut Env<'local>|{
        let observer=super::rust_string(env,&observer)?;
        let(_context,owner)=demand_owner(&super::rust_string(env,&account)?,&super::rust_string(env,&generation)?)?;
        Ok(owner.retire(&observer))
    };
    demand_boolean(&mut env,operation)
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn exact_kotlin_typed_authorization_wrapper_no_policy(){
        let raw=include_str!("../../../tests/protocol/android-typed-authorization.json");
        let actual=typed_principal(raw).unwrap();
        assert_eq!(actual.package_name,"app.itsmesamey.myfm");
        assert_eq!(actual.uid,12345);
        assert_eq!(actual.signer_sha256,["3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe"]);
        let mut object:serde_json::Value=serde_json::from_str(raw).unwrap();
        assert!(typed_principal(&object["principal"].to_string()).is_err());
        object["policy"]=serde_json::json!({"scope":"resource"});
        assert!(typed_principal(&object.to_string()).is_err());
        object.as_object_mut().unwrap().remove("policy");
        assert!(typed_principal(&object.to_string()).is_err());
        object["policy"]=serde_json::Value::Null;
        object["principal"]["uid"]=serde_json::json!(-1);
        assert!(typed_principal(&object.to_string()).is_err());
        object["principal"]["uid"]=serde_json::json!(12345);
        object["extra"]=serde_json::json!(true);
        assert!(typed_principal(&object.to_string()).is_err());
    }
}
