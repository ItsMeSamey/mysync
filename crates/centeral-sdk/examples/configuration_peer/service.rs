//! Finite, explicit service publication in the same SDK caller namespace.
//! No receiver launch, payload I/O, pairing, app registration or group mutation.
use super::{APP, Result, create_json, hex, now_ms, read_json, require};
use centeral_sdk::protocol::{
    DeviceRecord, ResourceRecord, Target, TunnelEndpointProtocol, TunnelRecord, TunnelTransport,
};
use centeral_sdk::{Client, app_unregister::AppRegistrationBinding};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::{
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
    time::Duration,
};

const ACTIONS: [&str; 4] = ["publish", "grant", "revoke", "remove"];
const NAME: &str = "Owned bounded TCP application-stream sample";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Selection {
    version: u32,
    selected: bool,
    endpoint: PathBuf,
    expected_app: AppRegistrationBinding,
    local_device: String,
    remote_account: String,
    remote_device: String,
    service_id: String,
    tunnel_id: String,
    receiver_port: u16,
    group_id: Option<String>,
}
impl Selection {
    fn validate(&self) -> Result<()> {
        require(
            self.version == 1 && self.selected && self.endpoint.is_absolute(),
            "Explicit service selection required",
        )?;
        self.expected_app.validate_for(APP)?;
        require(
            hex(&self.local_device, 64)
                && hex(&self.remote_account, 64)
                && hex(&self.remote_device, 64)
                && self.remote_account != self.expected_app.account_public_key
                && self.remote_device != self.local_device,
            "Exact separate account/device identities required",
        )?;
        require(
            self.service_id
                .strip_prefix("goodput-")
                .is_some_and(|id| hex(id, 32))
                && self.tunnel_id == self.service_id
                && self.group_id.is_none()
                && self.receiver_port >= 1024,
            "Select one generated service/tunnel ID, high loopback port and no group",
        )
    }
    fn peer(&self) -> Target {
        Target::AccountDevice {
            public_key: self.remote_account.clone(),
            device_id: self.remote_device.clone(),
        }
    }
    fn tunnel(&self, granted: bool) -> TunnelRecord {
        TunnelRecord {
            endpoint_protocol: TunnelEndpointProtocol::Raw,
            owner_app: APP.into(),
            id: self.tunnel_id.clone(),
            display_name: NAME.into(),
            transport: TunnelTransport::Tcp,
            host: "127.0.0.1".into(),
            port: self.receiver_port,
            allowed: if granted { vec![self.peer()] } else { vec![] },
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    app: AppRegistrationBinding,
    resources: Vec<ResourceRecord>,
    tunnels: Vec<TunnelRecord>,
}
fn current_device(rows: &[DeviceRecord], expected: &str) -> Result<()> {
    let current: Vec<_> = rows.iter().filter(|row| row.current).collect();
    require(
        current.len() == 1
            && current[0].id == expected
            && !current[0].revoked
            && rows.iter().filter(|row| row.id == expected).count() == 1,
        "Current device is missing, ambiguous, revoked or changed",
    )
}
fn unique(snapshot: &Snapshot) -> Result<()> {
    require(
        snapshot
            .tunnels
            .windows(2)
            .all(|pair| pair[0].id != pair[1].id)
            && snapshot
                .resources
                .windows(2)
                .all(|pair| pair[0].key != pair[1].key),
        "Duplicate owned records",
    )
}
fn preserved(before: &Snapshot, now: &Snapshot, s: &Selection) -> Result<()> {
    unique(before)?;
    unique(now)?;
    require(
        before.app == s.expected_app && now.app == before.app && now.resources == before.resources,
        "Registration or other resources changed",
    )?;
    let outside = |snapshot: &Snapshot| {
        snapshot
            .tunnels
            .iter()
            .filter(|row| row.id != s.tunnel_id)
            .cloned()
            .collect::<Vec<_>>()
    };
    require(
        outside(now) == outside(before),
        "Other owned tunnel records changed",
    )
}
fn target(snapshot: &Snapshot, s: &Selection) -> Option<TunnelRecord> {
    snapshot
        .tunnels
        .iter()
        .find(|row| row.id == s.tunnel_id)
        .cloned()
}
fn postcondition(action: &str, snapshot: &Snapshot, s: &Selection) -> Result<()> {
    let expected = match action {
        "publish" | "revoke" => Some(s.tunnel(false)),
        "grant" => Some(s.tunnel(true)),
        "remove" => None,
        _ => return Err("Unknown service action".into()),
    };
    require(
        target(snapshot, s) == expected,
        "Exact service postcondition not observed",
    )
}

struct Bound<'a> {
    selection: &'a Selection,
    client: Client,
}
impl Bound<'_> {
    async fn owner(&self) -> Result<()> {
        let s = self.selection;
        let fresh = Client::connect_to(APP, &s.endpoint)
            .await?
            .pin_provider_generation()
            .await?;
        require(
            self.client.shares_pinned_provider_generation(&fresh),
            "Provider endpoint generation changed",
        )?;
        require(
            self.client.identity().await?.0 == s.expected_app.account_public_key,
            "Account changed",
        )?;
        current_device(&self.client.devices().await?, &s.local_device)?;
        require(
            self.client.app_registration_binding().await?.as_ref() == Some(&s.expected_app),
            "Exact selected registration/Provider instance changed",
        )
    }
    async fn snapshot(&self) -> Result<Snapshot> {
        self.owner().await?;
        let mut resources = self.client.list_resources().await?;
        resources.sort_by(|left, right| {
            (&left.key.app_id, &left.key.resource_id)
                .cmp(&(&right.key.app_id, &right.key.resource_id))
        });
        let mut tunnels = self.client.tunnels().await?;
        tunnels.sort_by(|left, right| left.id.cmp(&right.id));
        self.owner().await?;
        let snapshot = Snapshot {
            app: self.selection.expected_app.clone(),
            resources,
            tunnels,
        };
        unique(&snapshot)?;
        Ok(snapshot)
    }
}

fn exists(root: &Path, name: &str) -> Result<bool> {
    match fs::symlink_metadata(root.join(name)) {
        Ok(meta) => {
            require(
                meta.file_type().is_file(),
                "Journal entry must be a regular file",
            )?;
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}
fn intent(root: &Path, action: &str) -> Result<Option<Value>> {
    if exists(root, &format!("{action}.intent.json"))? {
        Ok(Some(read_json(
            &root.join(format!("{action}.intent.json")),
        )?))
    } else {
        Ok(None)
    }
}
fn confirmed(root: &Path, action: &str) -> Result<bool> {
    let Some(original) = intent(root, action)? else {
        return Ok(false);
    };
    for suffix in ["result", "reconciled"] {
        let name = format!("{action}.{suffix}.json");
        if exists(root, &name)? {
            let receipt = read_json(&root.join(name))?;
            require(
                receipt.get("intent") == Some(&original),
                "Receipt does not match the original intent",
            )?;
            if receipt.get("qualified") == Some(&Value::Bool(true)) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}
fn prerequisite(root: &Path, action: &str) -> Result<()> {
    // Every mutating slot is consumed even if its response or local result is lost.
    require(
        intent(root, action)?.is_none(),
        "Action already attempted; reconcile without replay",
    )?;
    match action {
        "publish" => {
            for earlier in ACTIONS {
                require(
                    intent(root, earlier)?.is_none(),
                    "Publication is not the first action",
                )?;
            }
            Ok(())
        }
        "grant" => require(
            confirmed(root, "publish")?
                && intent(root, "revoke")?.is_none()
                && intent(root, "remove")?.is_none(),
            "Publication unresolved or cleanup already started",
        ),
        "revoke" => require(
            confirmed(root, "publish")?
                && (intent(root, "grant")?.is_none() || confirmed(root, "grant")?)
                && intent(root, "remove")?.is_none(),
            "Prior publication/grant unresolved or removal started",
        ),
        "remove" => require(
            confirmed(root, "revoke")?,
            "Exact revocation must be confirmed first",
        ),
        _ => Err("Unknown mutation".into()),
    }
}
fn before_action(root: &Path, action: &str, snapshot: &Snapshot, s: &Selection) -> Result<()> {
    prerequisite(root, action)?;
    match action {
        "publish" => require(
            target(snapshot, s).is_none(),
            "Selected service already exists; preserve it",
        ),
        "grant" | "remove" => postcondition("revoke", snapshot, s),
        "revoke" => {
            let expected = if intent(root, "grant")?.is_some() {
                "grant"
            } else {
                "publish"
            };
            postcondition(expected, snapshot, s)
        }
        _ => Err("Unknown mutation".into()),
    }
}

pub(super) async fn run(args: &[String]) -> Result<()> {
    require(
        args.len() == 5,
        "usage: configuration_peer service-v1 RECEIPT_DIR SELECTION SHA256 ACTION SLOT",
    )?;
    let root = PathBuf::from(&args[0]);
    let selected = PathBuf::from(&args[1]);
    require(
        root.is_absolute()
            && selected.is_absolute()
            && fs::symlink_metadata(&root)?.file_type().is_dir(),
        "Explicit existing receipt directory/selection required",
    )?;
    require(
        fs::symlink_metadata(&selected)?.file_type().is_file(),
        "Selection must be a regular file",
    )?;
    let mut raw = Vec::new();
    fs::File::open(&selected)?
        .take(65537)
        .read_to_end(&mut raw)?;
    require(
        raw.len() <= 65536 && hex(&args[2], 64) && format!("{:x}", Sha256::digest(&raw)) == args[2],
        "Selection pin differs",
    )?;
    let s: Selection = serde_json::from_slice(&raw)?;
    s.validate()?;
    let action = args[3].as_str();
    let slot = args[4].as_str();
    require(
        (ACTIONS.contains(&action) && slot == action)
            || (action == "observe" && hex(slot, 32))
            || (action == "reconcile" && ACTIONS.contains(&slot)),
        "Unknown finite service action/slot",
    )?;
    if exists(&root, "receipt.lock")? { /* The existing regular-file lock is reused. */ }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("receipt.lock"))?;
    lock.try_lock_exclusive()?;
    let binding = json!({"version":1,"mode":"service-v1","selection":s,"selection_sha256":args[2],"group_id":null});
    if exists(&root, "binding.json")? {
        require(
            read_json(&root.join("binding.json"))? == binding,
            "Service journal binding differs",
        )?;
    } else {
        require(
            fs::read_dir(&root)?
                .all(|row| row.is_ok_and(|entry| entry.file_name() == "receipt.lock")),
            "Use a separate empty service journal",
        )?;
        create_json(&root, "binding.json", &binding)?;
    }
    let client = Client::connect_to(APP, &s.endpoint)
        .await?
        .pin_provider_generation()
        .await?;
    let bound = Bound {
        selection: &s,
        client,
    };
    let before = tokio::time::timeout(Duration::from_secs(45), bound.snapshot()).await??;
    let baseline: Snapshot = if exists(&root, "baseline.json")? {
        serde_json::from_value(read_json(&root.join("baseline.json"))?)?
    } else {
        require(
            action == "observe" && target(&before, &s).is_none(),
            "First action must observe an absent generated service",
        )?;
        create_json(&root, "baseline.json", &serde_json::to_value(&before)?)?;
        before.clone()
    };
    preserved(&baseline, &before, &s)?;
    require(
        target(&baseline, &s).is_none(),
        "Baseline service must be absent",
    )?;
    if action == "observe" {
        let receipt = json!({"binding":binding,"observed_ms":now_ms()?,"snapshot":before,"physical_closure_proven":false});
        create_json(&root, &format!("observe-{slot}.json"), &receipt)?;
        println!("{}", serde_json::to_string_pretty(&receipt)?);
        return Ok(());
    }
    if action == "reconcile" {
        let original = intent(&root, slot)?.ok_or("No attempted action to reconcile")?;
        require(
            original.get("binding") == Some(&binding),
            "Original intent binding differs",
        )?;
        // Do not interpret a later state as an earlier action's completion.
        let position = ACTIONS
            .iter()
            .position(|a| *a == slot)
            .ok_or("Unknown slot")?;
        for later in &ACTIONS[position + 1..] {
            require(
                intent(&root, later)?.is_none(),
                "Later action already started",
            )?;
        }
        postcondition(slot, &before, &s)?;
        let receipt = json!({"intent":original,"qualified":true,"snapshot":before,"reconciled_ms":now_ms()?,"read_only":true,"physical_closure_proven":false});
        create_json(&root, &format!("{slot}.reconciled.json"), &receipt)?;
        println!("{}", serde_json::to_string_pretty(&receipt)?);
        return Ok(());
    }
    before_action(&root, action, &before, &s)?;
    let original = json!({"binding":binding,"action":action,"before":before,"intent_ms":now_ms()?,
        "warning":"Public raw tunnel mutations have no operation fence. This slot is never replayed; reads are not atomic leases or physical cleanup proof."});
    create_json(&root, &format!("{action}.intent.json"), &original)?;
    let outcome = tokio::time::timeout(Duration::from_secs(45), async {
        let current = bound.snapshot().await?;
        preserved(&baseline, &current, &s)?;
        require(current == before, "Owned records changed after intent")?;
        bound.owner().await?;
        match action {
            "publish" => {
                let record = bound
                    .client
                    .register_tunnel(
                        &s.tunnel_id,
                        NAME,
                        TunnelTransport::Tcp,
                        "127.0.0.1",
                        s.receiver_port,
                    )
                    .await?;
                require(record == s.tunnel(false), "Publication response differs")?;
            }
            "grant" | "revoke" => {
                bound
                    .client
                    .set_tunnel_access(&s.tunnel_id, s.peer(), action == "grant")
                    .await?
            }
            "remove" => bound.client.remove_tunnel(&s.tunnel_id).await?,
            _ => unreachable!(),
        }
        let after = bound.snapshot().await?;
        preserved(&baseline, &after, &s)?;
        postcondition(action, &after, &s)?;
        Ok::<Snapshot, Box<dyn std::error::Error>>(after)
    })
    .await;
    let (qualified, detail) = match outcome {
        Ok(Ok(snapshot)) => (true, json!({"snapshot":snapshot})),
        Ok(Err(error)) => (
            false,
            json!({"error":error.to_string().chars().take(512).collect::<String>()}),
        ),
        Err(_) => (
            false,
            json!({"error":"Deadline expired; original request may have reached Provider. No replay."}),
        ),
    };
    let receipt = json!({"intent":original,"qualified":qualified,"detail":detail,"finished_ms":now_ms()?,"physical_closure_proven":false});
    create_json(&root, &format!("{action}.result.json"), &receipt)?;
    println!("{}", serde_json::to_string_pretty(&receipt)?);
    require(
        qualified,
        "Unqualified action retained; use read-only reconciliation",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::protocol::AppRecord;
    fn selection() -> Selection {
        Selection {
            version: 1,
            selected: true,
            endpoint: "/selected/endpoint".into(),
            expected_app: AppRegistrationBinding {
                account_public_key: "a".repeat(64),
                provider_instance: "b".repeat(32),
                app: AppRecord {
                    id: APP.into(),
                    display_name: "Existing integration".into(),
                    protocols: vec![],
                },
                registration_revision: "r1".into(),
            },
            local_device: "c".repeat(64),
            remote_account: "d".repeat(64),
            remote_device: "e".repeat(64),
            service_id: format!("goodput-{}", "f".repeat(32)),
            tunnel_id: format!("goodput-{}", "f".repeat(32)),
            receiver_port: 30001,
            group_id: None,
        }
    }
    fn snapshot(s: &Selection) -> Snapshot {
        Snapshot {
            app: s.expected_app.clone(),
            resources: vec![],
            tunnels: vec![],
        }
    }
    fn completion(root: &Path, action: &str) {
        let original = json!({"action":action});
        create_json(root, &format!("{action}.intent.json"), &original).unwrap();
        create_json(
            root,
            &format!("{action}.result.json"),
            &json!({"intent":original,"qualified":true}),
        )
        .unwrap();
    }
    #[test]
    fn service_selection_is_exact_and_does_not_use_builtin_or_group_namespace() {
        let mut s = selection();
        s.validate().unwrap();
        s.expected_app.app.id = "com.smallthingz.centeral.tunnels.qa".into();
        assert!(s.validate().is_err());
        s = selection();
        s.group_id = Some("group".into());
        assert!(s.validate().is_err());
        s = selection();
        s.remote_account = s.expected_app.account_public_key.clone();
        assert!(s.validate().is_err());
        s = selection();
        s.tunnel_id.push('x');
        assert!(s.validate().is_err());
        s = selection();
        s.receiver_port = 80;
        assert!(s.validate().is_err());
    }
    #[test]
    fn service_records_reject_wrong_endpoint_extra_acl_and_replaced_registration() {
        let s = selection();
        let base = snapshot(&s);
        let mut now = base.clone();
        now.tunnels.push(s.tunnel(true));
        preserved(&base, &now, &s).unwrap();
        postcondition("grant", &now, &s).unwrap();
        now.tunnels[0].allowed.push(Target::Account {
            public_key: s.remote_account.clone(),
        });
        assert!(postcondition("grant", &now, &s).is_err());
        now.tunnels[0] = s.tunnel(false);
        now.tunnels[0].host = "0.0.0.0".into();
        assert!(postcondition("publish", &now, &s).is_err());
        now = base.clone();
        now.app.registration_revision = "r2".into();
        assert!(preserved(&base, &now, &s).is_err());
        now = base.clone();
        let mut other = s.tunnel(false);
        other.id = "other".into();
        now.tunnels.push(other);
        assert!(preserved(&base, &now, &s).is_err());
    }
    #[test]
    fn consumed_uncertain_slots_cannot_replay_or_advance_to_grant() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        create_json(root, "publish.intent.json", &json!({"action":"publish"})).unwrap();
        assert!(prerequisite(root, "publish").is_err());
        assert!(prerequisite(root, "grant").is_err());
        create_json(
            root,
            "publish.result.json",
            &json!({"intent":{"action":"publish"},"qualified":false}),
        )
        .unwrap();
        assert!(!confirmed(root, "publish").unwrap());
        create_json(
            root,
            "publish.reconciled.json",
            &json!({"intent":{"action":"publish"},"qualified":true}),
        )
        .unwrap();
        prerequisite(root, "grant").unwrap();
        assert!(prerequisite(root, "publish").is_err());
    }
    #[test]
    fn cleanup_can_follow_ungranted_publication_but_blocks_late_grant_and_remove_replay() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        completion(root, "publish");
        prerequisite(root, "revoke").unwrap();
        completion(root, "revoke");
        assert!(prerequisite(root, "grant").is_err());
        prerequisite(root, "remove").unwrap();
        completion(root, "remove");
        assert!(prerequisite(root, "remove").is_err());
    }
    #[test]
    fn ambiguous_current_device_and_forged_receipt_fail_closed() {
        let s = selection();
        let row = DeviceRecord {
            id: s.local_device,
            name: "desktop".into(),
            platform: "linux".into(),
            added_at: 0,
            last_seen_at: 0,
            current: true,
            revoked: false,
        };
        current_device(std::slice::from_ref(&row), &row.id).unwrap();
        assert!(current_device(&[row.clone(), row.clone()], &row.id).is_err());
        let mut revoked = row.clone();
        revoked.revoked = true;
        assert!(current_device(&[revoked], &row.id).is_err());
        let dir = tempfile::tempdir().unwrap();
        create_json(
            dir.path(),
            "publish.intent.json",
            &json!({"action":"publish"}),
        )
        .unwrap();
        create_json(
            dir.path(),
            "publish.result.json",
            &json!({"intent":{"action":"grant"},"qualified":true}),
        )
        .unwrap();
        assert!(confirmed(dir.path(), "publish").is_err());
    }
}
