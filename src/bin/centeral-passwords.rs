// SPDX-License-Identifier: MIT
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

const PROBE_APP: &str = "org.smallthingz.mypass.probe";
const PROBE_RESOURCE: &str = "account-only-v1:mypass.probe.v1";
const PROBE_TTL: u64 = 300;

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

async fn target(
    client: &Client,
    account: &str,
    app: &str,
    resource_id: &str,
) -> Result<KvMutationTarget> {
    // Existing registrations can carry other protocols. Never overwrite them.
    let registration = match client.app_registration_binding().await? {
        Some(binding) => binding,
        None => {
            client
                .register_app(if app == APP { "MyPass" } else { "MyPass probe" }, vec![])
                .await?;
            client
                .app_registration_binding()
                .await?
                .ok_or("missing app")?
        }
    };
    registration.validate_for(app)?;
    if registration.account_public_key != account {
        return Err("account changed".into());
    }
    let resource = client
        .register_resource(
            resource_id,
            if app == APP {
                "MyPass passwords"
            } else {
                "Synthetic round trip"
            },
            ResourceKind::KeyValue,
            [(
                ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(),
                ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into(),
            )]
            .into(),
        )
        .await?;
    if resource.key.resource_id != resource_id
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
    target.validate_for(app)?;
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
async fn remote_digest(
    client: &Client,
    peers: &Roster,
    app: &str,
    resource_id: &str,
) -> Result<String> {
    let Some(registration) = client.app_registration_binding().await? else {
        return Ok(String::new());
    };
    let Some(resource) = client
        .list_resources()
        .await?
        .into_iter()
        .find(|r| r.key.resource_id == resource_id)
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
    target.validate_for(app)?;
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

fn probe_path(account: &str) -> Result<std::path::PathBuf> {
    if !valid(account) {
        return Err("account".into());
    }
    Ok(directories::BaseDirs::new()
        .ok_or("no home")?
        .data_dir()
        .join("centeral")
        .join(format!("mypass-probe-{account}")))
}
fn now() -> Result<u64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs())
}

// Only the installed watcher records a delivery. Status never performs a sync.
async fn probe_wake(events: &Client, peers: &Roster) -> Result<()> {
    let path = probe_path(&peers.account)?;
    let Ok(bytes) = std::fs::read(&path) else {
        return Ok(());
    };
    let (start, local, baseline): (u64, String, String) = serde_json::from_slice(&bytes)?;
    if local != peers.local || !matches!(now()?.checked_sub(start), Some(0..=PROBE_TTL)) {
        let _ = std::fs::remove_file(path);
        return Ok(());
    }
    let probe = Client::connect(PROBE_APP)
        .await?
        .pin_provider_generation()
        .await?;
    if !probe.shares_pinned_provider_generation(events) || roster(&probe).await? != *peers {
        return Err("provider changed".into());
    }
    let digest = remote_digest(&probe, peers, PROBE_APP, PROBE_RESOURCE).await?;
    if !digest.is_empty() && digest != baseline && std::fs::read(&path)? == bytes {
        std::fs::rename(&path, path.with_extension("fired"))?;
        println!("password-probe");
        io::stdout().flush()?;
    }
    Ok(())
}

async fn watch(mut emit: impl AsyncFnMut(&str) -> Result<()>) -> Result<()> {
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
        if first || batch.iter().any(|r| matches!(&r.event,
            Event::ResourceChanged(res) if res.key.app_id == PROBE_APP && res.key.resource_id == PROBE_RESOURCE)) {
            // Probe failure must not interrupt the production notification loop.
            let _ = probe_wake(&events, &initial).await;
        }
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
            remote_digest(&passwords, &current, APP, RESOURCE).await?
        } else {
            digest.clone()
        };
        if !events.shares_pinned_provider_generation(&source.pin_provider_generation().await?)
            || roster(&events).await? != current
        {
            return Err("provider changed".into());
        }
        if sync {
            emit("sync").await?;
        }
        if !updated.is_empty() && updated != digest {
            emit("passwords").await?;
        }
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

async fn run(mode: &str, arg: &str) -> Result<()> {
    let probe = mode != "live";
    let (app, resource) = if probe {
        (PROBE_APP, PROBE_RESOURCE)
    } else {
        (APP, RESOURCE)
    };
    let source = Client::connect(app).await?;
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
    let lock =
        File::options()
            .create(true)
            .append(true)
            .open(default_endpoint_path().with_file_name(if probe {
                "mypass-probe.lock"
            } else {
                "mypass-sync.lock"
            }))?;
    lock.try_lock()?;
    current().await?;
    let target = target(&client, arg, app, resource).await?;
    if probe {
        let path = probe_path(arg)?;
        let fired = path.with_extension("fired");
        if mode == "--probe-clear" {
            for marker in [&path, &fired] {
                let _ = std::fs::remove_file(marker);
            }
            if client.kv_get(resource, &original.local).await?.is_some() {
                let mutation = KvMutation::Delete {
                    key: original.local.clone(),
                };
                if !matches!(
                    client.kv_mutate_if_current(&target, mutation).await?,
                    KvMutationOutcome::Applied { .. }
                ) {
                    return Err("probe cleanup".into());
                }
                verify(&client, &target, &original.local, None).await?;
            }
            return current().await;
        }
        if mode == "--probe-arm" {
            let baseline = remote_digest(&client, &original, app, resource).await?;
            current().await?;
            let _ = std::fs::remove_file(&fired);
            let temp = path.with_extension("new");
            std::fs::write(
                &temp,
                serde_json::to_vec(&(now()?, &original.local, baseline))?,
            )?;
            std::fs::rename(temp, path)?;
            return Ok(());
        }
        let marker = if mode == "--probe-send" { path } else { fired };
        let (start, local, _): (u64, String, String) =
            serde_json::from_slice(&std::fs::read(marker)?)?;
        if local != original.local || !matches!(now()?.checked_sub(start), Some(0..=PROBE_TTL)) {
            return Err("probe expired".into());
        }
    }
    let mut out = io::stdout().lock();
    out.write_all(original.local.as_bytes())?;
    let mut total = 0;
    let mut local = None;
    for id in &original.active {
        let value = client.kv_get(resource, id).await?;
        let hash = value
            .as_ref()
            .map(|bytes| hex::encode(Sha256::digest(bytes)));
        verify(&client, &target, id, hash.as_deref()).await?;
        if let Some(bytes) =
            value.filter(|_| !probe || (id != &original.local && mode != "--probe-send"))
        {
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
    if mode == "--probe-read" {
        return Ok(());
    }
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
pub(crate) async fn run_cli(args: Vec<String>) {
    if args == ["--watch"] {
        if watch(async |topic| {
            println!("{topic}");
            io::stdout().flush()?;
            Ok(())
        })
        .await
        .is_err()
        {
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
        [account] => run("live", account).await,
        [cmd, account]
            if matches!(
                cmd.as_str(),
                "--probe-arm" | "--probe-send" | "--probe-reply" | "--probe-read" | "--probe-clear"
            ) && valid(account) =>
        {
            run(cmd, account).await
        }
        [cmd, account] if cmd == "--probe-fired" && valid(account) => {
            probe_path(account).and_then(|p| {
                let (start, _, _): (u64, String, String) =
                    serde_json::from_slice(&std::fs::read(p.with_extension("fired"))?)?;
                if matches!(now()?.checked_sub(start), Some(0..=PROBE_TTL)) {
                    Ok(())
                } else {
                    Err("expired".into())
                }
            })
        }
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

#[allow(dead_code)]
fn main() {
    run_cli(std::env::args().skip(1).collect());
}

#[cfg(target_os = "linux")]
#[tokio::main(flavor = "current_thread")]
pub(crate) async fn wake() -> Result<()> {
    let folder = std::path::PathBuf::from(
        std::env::var_os("XDG_RUNTIME_DIR").ok_or("no runtime directory")?,
    )
    .join("centeral");
    std::fs::create_dir_all(&folder)?;
    watch(async |topic| {
        let name = match topic {
            "passwords" => "passwords-changed",
            "sync" => "sync",
            _ => return Ok(()),
        };
        let file = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(folder.join(name))?;
        file.set_modified(std::time::SystemTime::now())?;
        if topic == "sync" {
            let _ = tokio::task::spawn_blocking(|| {
                let _ = notify_rust::Notification::new()
                    .appname("Centeral")
                    .icon("centeral")
                    .summary("Centeral")
                    .body("A linked device requested a sync.")
                    .timeout(5000)
                    .show();
            })
            .await;
        }
        Ok(())
    })
    .await
}
