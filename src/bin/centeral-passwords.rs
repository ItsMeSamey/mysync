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

// Keep the wire protocol separate from the MyPass registration. Target::Device
// checks own-account membership and the authenticated live generation on both ends.
const CHANNEL: &str = "org.smallthingz.centeral.notifications";
const SYNC: &str = "centeral.sync.v1";

async fn notify(account: &str, to: &str) -> Result<()> {
    let client = Client::connect(CHANNEL)
        .await?
        .pin_provider_generation()
        .await?;
    let peers = roster(&client).await?;
    if account != peers.account || (to != "all" && !valid(to)) {
        return Err("invalid destination".into());
    }
    let mut sent = 0;
    let mut eligible = 0;
    for id in &peers.active {
        if id == &peers.local || (to != "all" && id != to) {
            continue;
        }
        eligible += 1;
        let destination = Target::Device {
            device_id: id.clone(),
        };
        if client.send_message(destination, SYNC, vec![]).await.is_ok() {
            sent += 1;
        }
    }
    println!("{sent} {eligible}");
    if sent == 0 || sent != eligible {
        return Err("peer unavailable".into());
    }
    Ok(())
}

fn sync_event(event: &Event, peers: &Roster) -> bool {
    matches!(event, Event::Message {
        from, target: Target::Device {device_id}, protocol, payload
    } if from == &peers.account && device_id == &peers.local && protocol == SYNC && payload.is_empty())
}

// Only read the existing own-account resource. Never register MyPass on its
// behalf, and never copy ciphertext or local writer changes into a notification.
async fn remote_digest(client: &Client, peers: &Roster) -> Result<String> {
    let Some(registration) = client.app_registration_binding().await? else {
        return Ok(String::new());
    };
    let Some(resource) = client
        .list_resources()
        .await?
        .into_iter()
        .find(|r| r.key.resource_id == RESOURCE)
    else {
        return Ok(String::new());
    };
    if registration.account_public_key != peers.account
        || resource
            .metadata
            .get(ACCOUNT_ONLY_RESOURCE_SCOPE_KEY)
            .map(String::as_str)
            != Some(ACCOUNT_ONLY_RESOURCE_SCOPE_V1)
    {
        return Err("scope".into());
    }
    let target = KvMutationTarget {
        registration,
        resource,
    };
    target.validate_for(APP)?;
    let mut digest = Sha256::new();
    let mut present = false;
    for id in peers.active.iter().filter(|id| **id != peers.local) {
        let snapshot = client
            .kv_get_snapshot_range_if_current(&target, id, 0, 0, None)
            .await?;
        if let Some(hash) = snapshot.content_hash {
            if !valid(&hash) || !(1..=MAX as u64).contains(&snapshot.total_size) {
                return Err("snapshot".into());
            }
            digest.update(id.as_bytes());
            digest.update(hash.as_bytes());
            present = true;
        }
    }
    Ok(if present {
        hex::encode(digest.finalize())
    } else {
        String::new()
    })
}

async fn watch() -> Result<()> {
    let source = Client::connect(CHANNEL).await?;
    let events = source.pin_provider_generation().await?;
    let passwords = Client::connect(APP)
        .await?
        .pin_provider_generation()
        .await?;
    if !events.shares_pinned_provider_generation(&passwords) {
        return Err("provider changed".into());
    }
    let initial = roster(&events).await?;
    match events.app_registration_binding().await? {
        None => {
            events
                .register_app("Centeral notifications", vec![SYNC.into()])
                .await?;
        }
        Some(binding)
            if binding.app.protocols == [SYNC] && binding.account_public_key == initial.account => {
        }
        _ => return Err("channel changed".into()),
    }
    let lock = File::options()
        .create(true)
        .append(true)
        .open(default_endpoint_path().with_file_name("centeral-watch.lock"))?;
    lock.try_lock()?;
    let dir = directories::BaseDirs::new()
        .ok_or("no home")?
        .data_dir()
        .join("centeral");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("wake-{}-{}", initial.account, initial.local));
    let (mut cursor, mut digest): (u64, String) = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Default::default(),
        Err(e) => return Err(e.into()),
    };
    let mut first = true;
    loop {
        let batch = if first {
            events.poll_events(cursor, 64).await?
        } else {
            events
                .wait_events(cursor, 64, Duration::from_secs(25))
                .await?
        };
        let sync = batch.iter().any(|r| sync_event(&r.event, &initial));
        let check = first
            || batch.iter().any(|r| match &r.event {
                Event::ResourceChanged(res) => {
                    res.key.app_id == APP && res.key.resource_id == RESOURCE
                }
                Event::DeviceChanged(_) => true,
                _ => false,
            });
        first = false;
        let next = batch.last().map_or(cursor, |r| r.sequence);
        if !check && !sync {
            cursor = next;
            continue;
        }
        let current = roster(&events).await?;
        if current.account != initial.account || current.local != initial.local {
            return Err("identity changed".into());
        }
        let updated = if check {
            remote_digest(&passwords, &current).await?
        } else {
            digest.clone()
        };
        if !events.shares_pinned_provider_generation(&source.pin_provider_generation().await?)
            || roster(&events).await? != current
        {
            return Err("provider changed".into());
        }
        if sync {
            println!("sync");
        }
        if !updated.is_empty() && updated != digest {
            println!("passwords");
        }
        io::stdout().flush()?;
        if sync || digest != updated {
            let temp = path.with_extension("tmp");
            std::fs::write(&temp, serde_json::to_vec(&(next, &updated))?)?;
            std::fs::rename(temp, &path)?;
        }
        cursor = next;
        digest = updated;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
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
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args == ["--watch"] {
        if watch().await.is_err() {
            std::process::exit(1)
        }
        return;
    }
    // A Tokio timer alone cannot interrupt a blocked stdin or stdout pipe.
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(60));
        std::process::exit(1)
    });
    let result = match args.as_slice() {
        [cmd, account, to] if cmd == "--notify" => notify(account, to).await,
        [_] => run().await,
        _ => Err("arguments".into()),
    };
    if result.is_err() {
        std::process::exit(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_payload_free_own_device_hints_are_accepted() {
        let peers = Roster {
            account: "01".repeat(32),
            local: "02".repeat(32),
            active: BTreeSet::new(),
        };
        let device = Target::Device {
            device_id: peers.local.clone(),
        };
        let event = |from: &str, target: Target, protocol: &str, payload: Vec<u8>| Event::Message {
            from: from.to_owned(),
            target,
            protocol: protocol.to_owned(),
            payload,
        };
        let accepted = |e| sync_event(&e, &peers);
        assert!(accepted(event(
            &peers.account,
            device.clone(),
            SYNC,
            vec![]
        )));
        assert!(!accepted(event(
            &"03".repeat(32),
            device.clone(),
            SYNC,
            vec![]
        )));
        assert!(!accepted(event(
            &peers.account,
            device.clone(),
            "other",
            vec![]
        )));
        assert!(!accepted(event(&peers.account, device, SYNC, vec![1])));
        assert!(!accepted(event(
            &peers.account,
            Target::Device {
                device_id: "04".repeat(32)
            },
            SYNC,
            vec![]
        )));
        assert!(!accepted(event(
            &peers.account,
            Target::Account {
                public_key: peers.account.clone()
            },
            SYNC,
            vec![]
        )));
    }
}
