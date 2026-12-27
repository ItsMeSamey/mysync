// SPDX-License-Identifier: GPL-3.0-only
#![forbid(unsafe_code)]
// One private IPC session per explicit sync. Only opaque login envelopes cross it.
use centeral_sdk::{
    Client,
    conditional_kv::{KvMutation, KvMutationOutcome, KvMutationTarget, MAX_VALUE_BYTES as MAX},
    default_endpoint_path,
    protocol::*,
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, Read, Write},
    time::Duration,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const APP: &str = "org.smallthingz.mypass";
const RESOURCE: &str = "account-only-v1:mypass.logins.v1";

fn valid(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

#[derive(PartialEq)]
struct Roster {
    account: String,
    local: String,
    active: BTreeSet<String>,
}

async fn roster(client: &Client) -> Result<Roster> {
    let (account, _) = client.identity().await?;
    let devices = client.devices().await?;
    let mut seen = BTreeSet::new();
    let mut local = None;
    let mut active = BTreeSet::new();
    for d in devices {
        if !valid(&d.id) || !seen.insert(d.id.clone()) {
            return Err("invalid device".into());
        }
        if d.current && (d.revoked || local.replace(d.id.clone()).is_some()) {
            return Err("invalid owner".into());
        }
        if !d.revoked {
            active.insert(d.id);
        }
    }
    if !valid(&account) || active.len() > 128 {
        return Err("invalid roster".into());
    }
    Ok(Roster {
        account,
        local: local.ok_or("no owner")?,
        active,
    })
}

async fn target(client: &Client, account: &str) -> Result<KvMutationTarget> {
    // Existing registrations can carry other protocols. Never overwrite them.
    let registration = match client.app_registration_binding().await? {
        Some(binding) => binding,
        None => {
            client.register_app("MyPass", vec![]).await?;
            client
                .app_registration_binding()
                .await?
                .ok_or("missing app")?
        }
    };
    registration.validate_for(APP)?;
    if registration.account_public_key != account {
        return Err("account changed".into());
    }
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
    if resource.key.resource_id != RESOURCE
        || resource
            .metadata
            .get(ACCOUNT_ONLY_RESOURCE_SCOPE_KEY)
            .map(String::as_str)
            != Some(ACCOUNT_ONLY_RESOURCE_SCOPE_V1)
    {
        return Err("resource scope changed".into());
    }
    let target = KvMutationTarget {
        registration,
        resource,
    };
    target.validate_for(APP)?;
    Ok(target)
}

// A zero-length conditional read checks the full value and exact resource
// without retransmitting a multi-MiB envelope.
async fn verify(
    client: &Client,
    target: &KvMutationTarget,
    id: &str,
    hash: Option<&str>,
) -> Result<()> {
    let snapshot = client
        .kv_get_snapshot_range_if_current(target, id, 0, 0, hash)
        .await?;
    if snapshot.content_hash.as_deref() != hash || snapshot.value.is_some() != hash.is_some() {
        return Err("snapshot changed".into());
    }
    Ok(())
}

async fn run() -> Result<()> {
    let arg = std::env::args().nth(1).ok_or("missing account")?;
    let source = Client::connect(APP).await?;
    let client = source.pin_provider_generation().await?;
    let original = roster(&client).await?;
    let current = async || -> Result<()> {
        if roster(&client).await? != original
            || !client.shares_pinned_provider_generation(&source.pin_provider_generation().await?)
        {
            return Err("provider changed".into());
        }
        Ok(())
    };
    if arg == "--identity" {
        current().await?;
        println!("{}", original.account);
        return Ok(());
    }
    if arg != original.account {
        return Err("account changed".into());
    }

    // Conditional KV guards resource identity, not the previous value. Serialize
    // local read/merge/write sessions, including the first empty writer slot.
    let lock = File::options()
        .create(true)
        .append(true)
        .open(default_endpoint_path().with_file_name("mypass-sync.lock"))?;
    lock.try_lock()?;
    current().await?;
    let target = target(&client, &arg).await?;
    let mut out = io::stdout().lock();
    out.write_all(original.local.as_bytes())?;
    let mut total = 0;
    let mut local = None;
    for id in &original.active {
        let value = client.kv_get(RESOURCE, id).await?;
        let hash = value
            .as_ref()
            .map(|bytes| hex::encode(Sha256::digest(bytes)));
        verify(&client, &target, id, hash.as_deref()).await?;
        if let Some(bytes) = value {
            total += bytes.len();
            if bytes.is_empty() || bytes.len() > MAX || total > 32 * 1024 * 1024 {
                return Err("size".into());
            }
            out.write_all(&(bytes.len() as u32).to_be_bytes())?;
            out.write_all(id.as_bytes())?;
            out.write_all(&bytes)?;
        }
        if id == &original.local {
            local = hash;
        }
    }
    // MyPass can apply the merge only after receiving this terminator.
    current().await?;
    out.write_all(&0u32.to_be_bytes())?;
    out.flush()?;
    drop(out);
    let mut input = io::stdin().lock();
    let mut size = [0; 4];
    input.read_exact(&mut size)?;
    let size = u32::from_be_bytes(size) as usize;
    if !(1..=MAX).contains(&size) {
        return Err("size".into());
    }
    let mut next = vec![0; size];
    input.read_exact(&mut next)?;
    if input.read(&mut [0])? != 0 {
        return Err("trailing data".into());
    }
    drop(input);
    let hash = hex::encode(Sha256::digest(&next));
    current().await?;
    verify(&client, &target, &original.local, local.as_deref()).await?;
    if local.as_ref() != Some(&hash) {
        let mutation = KvMutation::Put {
            key: original.local.clone(),
            value: next,
        };
        if !matches!(
            client.kv_mutate_if_current(&target, mutation).await?,
            KvMutationOutcome::Applied { .. }
        ) {
            return Err("unconfirmed write".into());
        }
        verify(&client, &target, &original.local, Some(&hash)).await?;
    }
    current().await
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    // A Tokio timer alone cannot interrupt a blocked stdin or stdout pipe.
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(60));
        std::process::exit(1)
    });
    if run().await.is_err() {
        std::process::exit(1)
    }
}
