// SPDX-License-Identifier: GPL-3.0-only
#![forbid(unsafe_code)]
// One private IPC session per explicit sync. Only opaque login envelopes cross it.
use centeral_sdk::{Client, protocol::*};
use std::{
    io::{self, Read, Write},
    time::Duration,
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const RESOURCE: &str = "account-only-v1:mypass.logins.v1";
const MAX: usize = 3 * 1024 * 1024;
fn valid(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}
async fn run() -> Result<()> {
    let client = Client::connect("org.smallthingz.mypass")
        .await?
        .pin_provider_generation()
        .await?;
    let (account, _) = client.identity().await?;
    let devices = client.devices().await?;
    let mut owners = devices.iter().filter(|d| d.current);
    let owner = owners.next().ok_or("offline")?;
    if owner.revoked
        || owners.next().is_some()
        || !valid(&account)
        || devices.len() > 128
        || devices.iter().any(|d| !valid(&d.id))
    {
        return Err("invalid roster".into());
    }
    let arg = std::env::args().nth(1).ok_or("missing account")?;
    if arg == "--identity" {
        println!("{account}");
        return Ok(());
    }
    if arg != account {
        return Err("account changed".into());
    }
    client.register_app("MyPass", vec![]).await?;
    let resource = client
        .register_resource(
            RESOURCE,
            "MyPass passwords",
            ResourceKind::KeyValue,
            [(
                ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(),
                ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into(),
            )]
            .into(),
        )
        .await?;
    if resource
        .metadata
        .get(ACCOUNT_ONLY_RESOURCE_SCOPE_KEY)
        .map(String::as_str)
        != Some(ACCOUNT_ONLY_RESOURCE_SCOPE_V1)
    {
        return Err("scope".into());
    }
    let mut out = io::stdout();
    out.write_all(owner.id.as_bytes())?;
    let mut total = 0;
    let mut local = None;
    for device in devices.iter().filter(|d| !d.revoked) {
        if let Some(bytes) = client.kv_get(RESOURCE, &device.id).await? {
            total += bytes.len();
            if bytes.is_empty() || bytes.len() > MAX || total > 32 * 1024 * 1024 {
                return Err("size".into());
            }
            out.write_all(&(bytes.len() as u32).to_be_bytes())?;
            out.write_all(device.id.as_bytes())?;
            out.write_all(&bytes)?;
            if device.current {
                local = Some(bytes)
            }
        }
    }
    out.write_all(&0u32.to_be_bytes())?;
    out.flush()?;
    let mut size = [0; 4];
    io::stdin().read_exact(&mut size)?;
    let mut next = Vec::new();
    io::stdin().take(MAX as u64 + 1).read_to_end(&mut next)?;
    if next.len() != u32::from_be_bytes(size) as usize
        || next.is_empty()
        || next.len() > MAX
        || client.identity().await?.0 != account
        || !client
            .devices()
            .await?
            .iter()
            .map(|d| (&d.id, d.current, d.revoked))
            .eq(devices.iter().map(|d| (&d.id, d.current, d.revoked)))
        || client.kv_get(RESOURCE, &owner.id).await? != local
    {
        return Err("retry".into());
    }
    if Some(&next) != local.as_ref() {
        client.kv_put(RESOURCE, &owner.id, next).await?
    }
    Ok(())
}
#[tokio::main(flavor = "current_thread")]
async fn main() {
    if !matches!(
        tokio::time::timeout(Duration::from_secs(60), run()).await,
        Ok(Ok(()))
    ) {
        std::process::exit(1)
    }
}
