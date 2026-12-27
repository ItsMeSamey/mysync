// SPDX-License-Identifier: GPL-3.0-only
#![forbid(unsafe_code)]
//! Explicit independent Provider owner. No GUI, no user-facing credentials,
//! no socket/lock alternatives. Only the actual existing Provider lifecycle.
//! This executable must never be implicitly spawned by the Qt attachment.
#[cfg(unix)]
use centeral::{account,net,service};
#[cfg(unix)]
use std::{path::PathBuf,time::Duration};
#[cfg(unix)]
async fn start_owned(reservation:centeral_sdk::EndpointReservation,key:peeroxide::KeyPair,root:PathBuf) -> Result<service::ServiceRuntime, &'static str> {
    let expected=account::public_key_hex(&key);
    let base=root.join("accounts").join(&expected);
    let device = &base;
    #[cfg(target_os = "android")]
    let bridge_home = account::android_bridge_home()?;
    #[cfg(target_os = "android")]
    let device = bridge_home.as_ref().unwrap_or(device);
    let transport=account::load_device_identity(device).map_err(|_|"Device identity unavailable")?;
    let account_key=key.public_key;
    // Existing authenticated P2P path, not a fabricated local-only ready
    // fallback. Cancellation is confined to pre-state network startup.
    let swarm=tokio::time::timeout(Duration::from_secs(30),net::start_for_account(transport,account_key))
        .await.map_err(|_|"Peer network startup timed out")?
        .map_err(|_|"Peer network startup failed")?;
    if swarm.local_public_key()!=account_key {
        // Exact existing TUI transport rendezvous behavior; this is own
        // device discovery, NOT an external-account connection request.
        tokio::time::timeout(Duration::from_secs(15),swarm.connect_account(account_key))
            .await.map_err(|_|"Own account rendezvous timed out")?
            .map_err(|_|"Own account rendezvous unavailable")?;
    }
    // No timeout/cancel of admitted state recovery. The core validates
    // the actual current account again under the exact pre-open lock.
    service::start_for_account_reserved(base,Some(swarm),expected,reservation)
        .await.map_err(|_|"Provider startup failed; original cleanup retained")
}
#[cfg(unix)]
async fn drain_failed_startup() {
    // This dedicated process never owns unrelated runtimes; the only
    // retained records are those created by its own one startup attempt.
    // Await each exact owner; no global kill, force, or polling snapshot
    // while a real cleanup is outstanding. Debt deliberately keeps service
    // stopping and its original lock held rather than guessing completion.
    loop {
        let records=service::runtime_retirements();
        if records.is_empty(){return}
        eprintln!("Centeral startup cleanup pending; waiting for the original owner.");
        for record in records{
            let _=service::wait_runtime_retirement(record.id).await;
        }
    }
}
#[cfg(unix)]
async fn run(retention:&mut Option<centeral_sdk::EndpointRetention>)->std::process::ExitCode {
    use tokio::signal::unix::{signal,SignalKind};
    if std::env::args_os().len()!=1 {
        eprintln!("Centeral Provider accepts no arguments.");
        return std::process::ExitCode::from(2)
    }
    // Register shutdown signals BEFORE the first state or transport action.
    // A stop during admitted startup is observed immediately after startup
    // completes; it does not abort recovery or drop an unjoined owner.
    let Ok(mut term)=signal(SignalKind::terminate())else{return std::process::ExitCode::from(1)};
    let Ok(mut interrupt)=signal(SignalKind::interrupt())else{return std::process::ExitCode::from(1)};
    if !service::runtime_retirements().is_empty(){
        eprintln!("Centeral Provider ownership is unresolved.");
        return std::process::ExitCode::from(1)
    }
    // Same SDK/legacy lock BEFORE device creation or network startup.
    // The process-level retention additionally outlives the Tokio runtime,
    // including pre-core Swarm startup cancellation/abort and its tasks.
    let reservation=match centeral_sdk::EndpointReservation::reserve(centeral_sdk::default_endpoint_path()).await {
        Ok(reservation)=>reservation,
        Err(_)=>{
            eprintln!("Provider endpoint is unavailable or already owned.");
            return std::process::ExitCode::from(1)
        }
    };
    *retention=Some(reservation.retain());
    let Some(dirs)=directories::BaseDirs::new()else{return std::process::ExitCode::from(1)};
    let root=dirs.data_dir().join("centeral");
    #[cfg(target_os = "android")]
    let bridge = match account::android_bridge_home() {
        Ok(home) => home,
        Err(_) => return std::process::ExitCode::from(1),
    };
    #[cfg(target_os = "android")]
    let root = bridge.as_ref().map(|home| home.join("data")).unwrap_or(root);
    #[cfg(target_os = "android")]
    let loaded = if bridge.is_some() { account::load_keypair() } else { account::load_keypair_at(&root) };
    #[cfg(not(target_os = "android"))]
    let loaded = account::load_keypair_at(&root);
    // Existing account entry point recovers only a previously approved
    // enrollment and ensures the current device under the enrollment lock.
    let (reservation,key)=match loaded {
        Ok(Some(key))=>(reservation,key),
        Err(_)=>{eprintln!("Local account unavailable.");return std::process::ExitCode::from(1)},
        Ok(None)=>{
            // This qualification product intentionally includes no setup,
            // enrollment or pairing UI implementation. Explicit start is
            // unavailable until an independently configured account exists.
            eprintln!("No local account configured; setup unavailable.");
            return std::process::ExitCode::from(1)
        }
    };
    let runtime=match start_owned(reservation,key,root).await {
        Ok(runtime)=>runtime,
        Err(public_message)=>{
            eprintln!("{public_message}");
            drain_failed_startup().await;
            return std::process::ExitCode::from(1)
        }
    };
    eprintln!("Centeral Provider ready.");
    tokio::select!{
        _=term.recv()=>{},
        _=interrupt.recv()=>{},
    }
    eprintln!("Centeral Provider stopping; waiting for original runtime.");
    runtime.shutdown().await;
    eprintln!("Centeral Provider retired.");
    std::process::ExitCode::SUCCESS
}
#[cfg(unix)]
fn main()->std::process::ExitCode{
    let Ok(runtime)=tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()
        else{return std::process::ExitCode::from(1)};
    let mut retention=None;
    let result=runtime.block_on(run(&mut retention));
    // SwarmStartupTask and Swarm Drop request task abortion, but Tokio
    // must actually retire those owners before another process may acquire
    // this same endpoint lock. Never call shutdown_background/timeout.
    drop(runtime);
    drop(retention);
    result
}
#[cfg(not(unix))]
fn main()->std::process::ExitCode{
    eprintln!("Independent Provider service is not yet qualified on this platform.");
    std::process::ExitCode::from(2)
}
