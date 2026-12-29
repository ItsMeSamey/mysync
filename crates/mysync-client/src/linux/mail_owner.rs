// SPDX-License-Identifier: MIT
//! Exact typed historic MyMail capability over the same authenticated
//! DSO client, cancellation and deadline as generic owned resources.
use super::*;
use centeral_sdk::mail_owner_exchange::{MailOperationRef as Op, ValidatedMailOperation, MailResource, PLAIN_MAX, SEALED_MAX};

fn resource_selector(value:u32)->Result<MailResource,Status>{
    let byte=u8::try_from(value).map_err(|_|Status::Invalid)?;
    MailResource::from_selector(byte).map_err(|_|Status::Invalid)
}

fn mail_call(client:&MysyncClient, call:&Call<'_>, op:ValidatedMailOperation<'_>)->Result<Reply,Status>{
    let mut stream=confirmed_session(client,call,wire::MAIL_OWNER)?;
    // Same original DSO client pins socket generation/account/device. Only
    // this bounded typed operation can cross the effect boundary.
    op.write(&mut stream).map_err(|_|Status::Unknown)?;
    let mut reply=wire::read_reply_bounded(&mut stream,op.max_reply_bytes());
    if reply!=Reply::Unknown {
        let mut trailing=[0];
        if !matches!(stream.read(&mut trailing),Ok(0)){reply=Reply::Unknown;}
    }
    if call.check().is_err(){return Ok(Reply::Unknown);}
    Ok(op.validate_reply(reply))
}

fn mutation(client:&MysyncClient,cancel:*mut MysyncCancel,op:Op<'_>)->Status{
    let op=get_or_return!(op.prepare().map_err(|_|Status::Invalid));
    let call=get_or_return!(Call::new(unsafe{cancel.as_ref()}));
    mutation_result(get_or_return!(mail_call(client,&call,op)))
}

unsafe fn value(client:&MysyncClient,cancel:*mut MysyncCancel,op:Op<'_>,
    out:*mut *mut MysyncBuffer,allow_absent:bool)->Status
{
    let op=get_or_return!(op.prepare().map_err(|_|Status::Invalid));
    let call=get_or_return!(Call::new(unsafe{cancel.as_ref()}));
    unsafe{value_result(get_or_return!(mail_call(client,&call,op)),out,allow_absent)}
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_mail_register_app(client:*const MysyncClient,cancel:*mut MysyncCancel)->i32{
    ffi(||mutation(require_client!(client),cancel,Op::RegisterApp))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_mail_register_resource(client:*const MysyncClient,cancel:*mut MysyncCancel,selector:u32)->i32{
    ffi(||{
        let client=require_client!(client);
        let resource=get_or_return!(resource_selector(selector));
        mutation(client,cancel,Op::RegisterResource(resource))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_mail_get(client:*const MysyncClient,cancel:*mut MysyncCancel,selector:u32,key:MysyncSlice,
    out:*mut *mut MysyncBuffer)->i32{
    ffi(||{
        if out.is_null(){return Status::Invalid;}
        unsafe{*out=ptr::null_mut();}
        let client=require_client!(client);
        let resource=get_or_return!(resource_selector(selector));
        let key=get_or_return!(unsafe{text(key,1040)});
        unsafe{value(client,cancel,Op::Get(resource,key),out,true)}
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_mail_put(client:*const MysyncClient,cancel:*mut MysyncCancel,selector:u32,key:MysyncSlice,
    bytes:MysyncSlice)->i32{
    ffi(||{
        let client=require_client!(client);
        let resource=get_or_return!(resource_selector(selector));
        let key=get_or_return!(unsafe{text(key,1040)});
        if resource==MailResource::Credentials && key.strip_prefix("vault-device-v2:")!=Some(client.identity.local_device.as_str()){
            return Status::Invalid;
        }
        let bytes=get_or_return!(unsafe{slice(bytes,if resource==MailResource::Credentials{SEALED_MAX}else{PLAIN_MAX})});
        mutation(client,cancel,Op::Put(resource,key,bytes))
    })
}

/// Explicit reviewed first seed only; no arbitrary resource or key
/// selector. Original provider performs atomic all-historical-key absence.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_mail_seed_credentials(client:*const MysyncClient,cancel:*mut MysyncCancel,key:MysyncSlice,
    bytes:MysyncSlice)->i32{
    ffi(||{
        let client=require_client!(client);
        let key=get_or_return!(unsafe{text(key,1040)});
        if key.strip_prefix("vault-device-v2:")!=Some(client.identity.local_device.as_str()){return Status::Invalid;}
        let bytes=get_or_return!(unsafe{slice(bytes,SEALED_MAX)});
        mutation(client,cancel,Op::SeedCredentials(key,bytes))
    })
}

unsafe fn seal_open(client:*const MysyncClient,cancel:*mut MysyncCancel,input:MysyncSlice,out:*mut *mut MysyncBuffer,seal:bool)->i32{
    ffi(||{
        if out.is_null(){return Status::Invalid;}
        unsafe{*out=ptr::null_mut();}
        let client=require_client!(client);
        let input=get_or_return!(unsafe{slice(input,if seal{PLAIN_MAX}else{SEALED_MAX})});
        let op=if seal{Op::Seal(input)}else{Op::Open(input)};
        unsafe{value(client,cancel,op,out,false)}
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_mail_seal(client:*const MysyncClient,cancel:*mut MysyncCancel,input:MysyncSlice,out:*mut *mut MysyncBuffer)->i32{
    unsafe{seal_open(client,cancel,input,out,true)}
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_mail_open(client:*const MysyncClient,cancel:*mut MysyncCancel,input:MysyncSlice,out:*mut *mut MysyncBuffer)->i32{
    unsafe{seal_open(client,cancel,input,out,false)}
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_mail_devices(client:*const MysyncClient,cancel:*mut MysyncCancel,kind:u32,out:*mut *mut MysyncBuffer)->i32{
    ffi(||{
        if out.is_null(){return Status::Invalid;}
        unsafe{*out=ptr::null_mut();}
        let client=require_client!(client);
        let op=match kind{7=>Op::Devices,8=>Op::AppDataDevices,_=>return Status::Invalid};
        unsafe{value(client,cancel,op,out,false)}
    })
}

unsafe fn session(client:*const MysyncClient,cancel:*mut MysyncCancel,id:MysyncSlice,out:*mut *mut MysyncBuffer,peer:bool)->i32{
    ffi(||{
        if out.is_null(){return Status::Invalid;}
        unsafe{*out=ptr::null_mut();}
        let client=require_client!(client);
        let id=get_or_return!(unsafe{text(id,1024)});
        let op=if peer{Op::SessionPeer(id)}else{Op::Session(id)};
        unsafe{value(client,cancel,op,out,false)}
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_mail_session(client:*const MysyncClient,cancel:*mut MysyncCancel,id:MysyncSlice,out:*mut *mut MysyncBuffer)->i32{
    unsafe{session(client,cancel,id,out,false)}
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_mail_session_peer(client:*const MysyncClient,cancel:*mut MysyncCancel,id:MysyncSlice,out:*mut *mut MysyncBuffer)->i32{
    unsafe{session(client,cancel,id,out,true)}
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_mail_enrollment(client:*const MysyncClient,cancel:*mut MysyncCancel,opcode:u32,
    encoded_control:MysyncSlice,out:*mut *mut MysyncBuffer)->i32{
    ffi(||{
        if out.is_null(){return Status::Invalid;}
        unsafe{*out=ptr::null_mut();}
        let client=require_client!(client);
        let opcode=match u8::try_from(opcode){Ok(v @ 16..=27)=>v,_=>return Status::Invalid};
        let control=get_or_return!(unsafe{slice(encoded_control,32768)});
        // The shared SDK parses the exact existing enrollment enum and
        // rejects any alternate command/app-id before claiming cancellation.
        unsafe{value(client,cancel,Op::Enrollment{opcode,control},out,false)}
    })
}
