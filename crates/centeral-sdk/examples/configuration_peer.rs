//! Private, unselected example candidate. No default endpoint or automatic mutation.
//! Args: RECEIPT_DIR ENDPOINT EXPECTED_ACCOUNT RESOURCE_ID EXPECTED_KEY ACTION SLOT
//! ACTION/SLOT: register-app/register-app, create-owner/create-owner,
//! put/{appearance-initial,shared-desktop,shared-recreate,toolbar-after-reconnect},
//! read/<32 lowercase hex>. EXPECTED_KEY is '-' only before resource creation.
use centeral_sdk::Client;
use centeral_sdk::protocol::{
    ResourceKey, ResourceKind, ResourceRecord, ResourceRegistration, ValueRange,
};
use centeral_sdk::sync_point::{SyncPointDescriptor, SyncPointKind};
use fs2::FileExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::error::Error;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
#[path = "configuration_peer/service.rs"]
mod service_mode;
const APP: &str = "org.example.centeral.managedfolderqa01";
const NAME: &str = "Owned physical settings peer";
const KEYS: [&str; 3] = [
    "extensions/qa-peer/appearance",
    "extensions/qa-peer/toolbar",
    "extensions/qa-peer/shared",
];
const MUTATIONS: [&str; 6] = [
    "register-app",
    "create-owner",
    "appearance-initial",
    "shared-desktop",
    "shared-recreate",
    "toolbar-after-reconnect",
];
const MAX_VALUE: usize = 256;

fn require(ok: bool, message: &str) -> Result<()> {
    if ok { Ok(()) } else { Err(message.into()) }
}
fn hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|x| x.is_ascii_digit() || (b'a'..=b'f').contains(&x))
}
fn now_ms() -> Result<u128> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())
}
fn read_json(path: &Path) -> Result<Value> {
    require(
        fs::symlink_metadata(path)?.file_type().is_file(),
        "Receipt must be a regular file",
    )?;
    let mut bytes = Vec::new();
    File::open(path)?.take(65537).read_to_end(&mut bytes)?;
    require(bytes.len() <= 65536, "Receipt exceeds bounded size")?;
    Ok(serde_json::from_slice(&bytes)?)
}
// Exclusive creation and both file/directory sync. Failure leaves the fragment intact;
// nothing deletes or rewrites an intent, including errors after file sync.
fn create_json(root: &Path, name: &str, value: &Value) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(root.join(name))?;
    file.write_all(&serde_json::to_vec_pretty(value)?)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    File::open(root)?.sync_all()?;
    require(
        read_json(&root.join(name))? == *value,
        "Saved receipt differs",
    )
}
fn descriptor(id: &str) -> SyncPointDescriptor {
    SyncPointDescriptor {
        id: id.into(),
        display_name: NAME.into(),
        kind: SyncPointKind::Configuration,
        schema_version: 1,
        resources: vec![ResourceKey {
            app_id: APP.into(),
            resource_id: id.into(),
        }],
    }
}
fn registration(id: &str) -> Result<ResourceRegistration> {
    let mut value = ResourceRegistration {
        id: id.into(),
        display_name: NAME.into(),
        kind: ResourceKind::KeyValue,
        metadata: BTreeMap::new(),
    };
    descriptor(id).attach_to_registration(APP, &mut value)?;
    Ok(value)
}
fn check_record(row: &ResourceRecord, id: &str, expected_key: Option<&str>) -> Result<()> {
    require(
        row.key
            == (ResourceKey {
                app_id: APP.into(),
                resource_id: id.into(),
            })
            && row.kind == ResourceKind::KeyValue
            && row.display_name == NAME
            && hex(&row.public_key, 64),
        "Resource identity differs",
    )?;
    require(
        expected_key.is_none_or(|x| row.public_key == x),
        "Resource public key differs",
    )?;
    require(
        row.metadata == registration(id)?.metadata
            && SyncPointDescriptor::from_resource(row)?.as_ref() == Some(&descriptor(id)),
        "Resource descriptor differs",
    )
}
fn checked_value(value: ValueRange) -> Result<Value> {
    match value.value {
        None => {
            require(
                value.total_size == 0 && value.content_hash.is_none(),
                "Malformed absent value",
            )?;
            Ok(json!({"present":false}))
        }
        Some(bytes) => {
            require(
                bytes.len() <= MAX_VALUE && value.total_size == bytes.len() as u64,
                "Value is oversized or incomplete",
            )?;
            let hash = format!("{:x}", Sha256::digest(&bytes));
            require(
                value.content_hash.as_deref() == Some(hash.as_str()),
                "Value content hash differs",
            )?;
            let parsed: Value = serde_json::from_slice(&bytes)?;
            Ok(json!({"present":true,"bytes":bytes,"sha256":hash,"json":parsed}))
        }
    }
}
fn slot_value(slot: &str) -> Result<(usize, Vec<u8>)> {
    match slot {
        "appearance-initial" => Ok((0, b"\"dark\"".to_vec())),
        "shared-desktop" => Ok((2, b"\"compact\"".to_vec())),
        "shared-recreate" => Ok((2, b"\"restored\"".to_vec())),
        "toolbar-after-reconnect" => Ok((1, b"{\"position\":\"bottom\"}".to_vec())),
        _ => Err("Unknown finite write slot".into()),
    }
}
fn is_bytes(observation: &Value, bytes: &[u8]) -> bool {
    observation.get("present") == Some(&Value::Bool(true))
        && observation.get("bytes") == Some(&json!(bytes))
}
fn write_precondition(slot: &str, values: &[Value]) -> Result<()> {
    require(values.len() == 3, "Missing three-key snapshot")?;
    let dark_top =
        is_bytes(&values[0], b"\"dark\"") && is_bytes(&values[1], b"{\"position\":\"top\"}");
    match slot {
        "appearance-initial" => require(
            values
                .iter()
                .all(|x| x.get("present") == Some(&Value::Bool(false))),
            "Initial keys must all be absent",
        ),
        "shared-desktop" => require(
            dark_top
                && (values[2].get("present") == Some(&Value::Bool(false))
                    || is_bytes(&values[2], b"\"comfortable\"")),
            "Independent keys or shared baseline differ",
        ),
        "shared-recreate" => require(
            dark_top && values[2].get("present") == Some(&Value::Bool(false)),
            "Deletion/independent-key baseline not observed",
        ),
        "toolbar-after-reconnect" => require(
            is_bytes(&values[0], b"\"light\"")
                && is_bytes(&values[1], b"{\"position\":\"top\"}")
                && is_bytes(&values[2], b"\"restored\""),
            "Offline catch-up baseline not observed",
        ),
        _ => Err("Unknown write slot".into()),
    }
}
fn completed(root: &Path, slot: &str) -> Result<bool> {
    let intent = root.join(format!("{slot}.intent.json"));
    let result = root.join(format!("{slot}.result.json"));
    if !intent.try_exists()? && !result.try_exists()? {
        return Ok(false);
    }
    require(
        intent.try_exists()? && result.try_exists()?,
        "Unresolved mutation intent; use read-only reconciliation",
    )?;
    let i = read_json(&intent)?;
    let r = read_json(&result)?;
    require(
        i.get("slot").and_then(Value::as_str) == Some(slot)
            && r.get("intent") == Some(&i)
            && r.get("qualified").and_then(Value::as_bool) == Some(true),
        "Unqualified mutation receipt; do not repeat",
    )?;
    Ok(true)
}

struct Bound {
    endpoint: PathBuf,
    account: String,
    resource: String,
    key: Option<String>,
    client: Client,
}
impl Bound {
    async fn account(&self) -> Result<()> {
        let (account, _) = self.client.identity().await?;
        require(account == self.account, "Account changed")?;
        let current = Client::connect_to(APP, &self.endpoint)
            .await?
            .pin_provider_generation()
            .await?;
        require(
            self.client.shares_pinned_provider_generation(&current),
            "Provider generation changed",
        )
    }
    async fn resource(&self, expected: &ResourceRecord, write: bool) -> Result<()> {
        self.account().await?;
        let rows = self.client.list_resources().await?;
        require(
            rows.len() == 1 && &rows[0] == expected,
            "Exact one-resource bundle changed",
        )?;
        check_record(expected, &self.resource, self.key.as_deref())?;
        let access = self
            .client
            .resource_access(&self.resource, &expected.public_key)
            .await?;
        require(
            access.key == expected.key
                && access.public_key == expected.public_key
                && access.can_read
                && (!write || access.can_write),
            "Exact resource access unavailable",
        )
    }
    async fn values(&self) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        for key in KEYS {
            out.push(checked_value(
                self.client
                    .kv_get_snapshot_range(&self.resource, key, 0, MAX_VALUE as u32, None)
                    .await?,
            )?);
        }
        Ok(out)
    }
    async fn empty(&self) -> Result<()> {
        self.account().await?;
        require(
            self.client.list_resources().await?.is_empty(),
            "Caller namespace is not empty",
        )
    }
}

async fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "service-v1") {
        return service_mode::run(&args[1..]).await;
    }
    require(
        args.len() == 7,
        "usage: configuration_peer RECEIPT_DIR ENDPOINT ACCOUNT RESOURCE EXPECTED_KEY ACTION SLOT",
    )?;
    let root = PathBuf::from(&args[0]);
    let endpoint = PathBuf::from(&args[1]);
    require(
        root.is_absolute() && endpoint.is_absolute(),
        "Receipt directory and endpoint must be explicit absolute paths",
    )?;
    require(
        fs::symlink_metadata(&root)?.file_type().is_dir(),
        "Use an existing owned receipt directory, not a symlink",
    )?;
    require(
        hex(&args[2], 64)
            && args[3]
                .strip_prefix("configuration/qa-peer-")
                .is_some_and(|x| hex(x, 32)),
        "Invalid exact account/resource",
    )?;
    let action = args[5].as_str();
    let slot = args[6].as_str();
    let mutation = match action {
        "register-app" | "create-owner" => {
            require(
                slot == action && args[4] == "-",
                "Creation uses its fixed slot and '-' key",
            )?;
            true
        }
        "put" => {
            slot_value(slot)?;
            require(hex(&args[4], 64), "Expected resource key required")?;
            true
        }
        "read" => {
            require(
                hex(slot, 32) && hex(&args[4], 64),
                "Read needs unique32hex receipt ID and expected resource key",
            )?;
            false
        }
        _ => return Err(
            "Only explicit register-app/create-owner/read/put are supported; Android owns deletion"
                .into(),
        ),
    };
    let lock_path = root.join("receipt.lock");
    if lock_path.try_exists()? {
        require(
            fs::symlink_metadata(&lock_path)?.file_type().is_file(),
            "Invalid receipt lock",
        )?;
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    lock.try_lock_exclusive()?;
    let binding =
        json!({"version":1,"app":APP,"account":args[2],"resource":args[3],"endpoint":args[1]});
    if root.join("binding.json").try_exists()? {
        require(
            read_json(&root.join("binding.json"))? == binding,
            "Receipt namespace binding differs",
        )?;
    } else {
        require(
            fs::read_dir(&root)?.all(|x| x.is_ok_and(|entry| entry.file_name() == "receipt.lock")),
            "Unbound receipt directory is not empty",
        )?;
        create_json(&root, "binding.json", &binding)?;
    }
    if mutation {
        for existing in MUTATIONS {
            completed(&root, existing)?;
        }
        require(
            !root.join(format!("{slot}.intent.json")).try_exists()?
                && !root.join(format!("{slot}.result.json")).try_exists()?,
            "This mutation slot was already consumed",
        )?;
        if slot != "register-app" {
            require(
                completed(&root, "register-app")?,
                "Register-app receipt required",
            )?;
        }
        if action == "put" {
            require(
                completed(&root, "create-owner")?,
                "Creation receipt required",
            )?;
        }
        if slot == "shared-desktop" {
            require(
                completed(&root, "appearance-initial")?,
                "Initial write receipt required",
            )?;
        }
        if slot == "shared-recreate" {
            require(
                completed(&root, "shared-desktop")?,
                "First shared write receipt required",
            )?;
        }
        if slot == "toolbar-after-reconnect" {
            require(
                completed(&root, "shared-recreate")?,
                "Recreation receipt required",
            )?;
        }
    }
    let client = Client::connect_to(APP, &endpoint)
        .await?
        .pin_provider_generation()
        .await?;
    let bound = Bound {
        endpoint,
        account: args[2].clone(),
        resource: args[3].clone(),
        key: (args[4] != "-").then(|| args[4].clone()),
        client,
    };
    let expected: Option<ResourceRecord> = if action == "read" || action == "put" {
        let row: ResourceRecord = if action == "put" {
            require(
                completed(&root, "create-owner")?,
                "Qualified creation receipt required for writes",
            )?;
            let saved = read_json(&root.join("create-owner.result.json"))?;
            serde_json::from_value(saved["observation"]["resource"].clone())?
        } else {
            // An explicit key copied from ordinary owned UI/receipts permits read-only
            // reconciliation after unknown creation; it never clears that intent.
            let rows = tokio::time::timeout(Duration::from_secs(15), bound.client.list_resources())
                .await??;
            require(
                rows.len() == 1,
                "Expected exactly one caller resource for observation",
            )?;
            rows.into_iter().next().ok_or("Missing caller resource")?
        };
        check_record(&row, &bound.resource, bound.key.as_deref())?;
        Some(row)
    } else {
        None
    };
    let before = tokio::time::timeout(Duration::from_secs(45), async {
        if let Some(row) = &expected {
            bound.resource(row, mutation).await?;
            let values = bound.values().await?;
            if mutation {
                write_precondition(slot, &values)?;
            }
            bound.resource(row, mutation).await?;
            Ok::<Value, Box<dyn Error>>(json!({"resource":row,"values":values}))
        } else {
            bound.empty().await?;
            Ok(json!({"resources":[]}))
        }
    })
    .await??;
    let name = if mutation {
        slot.to_string()
    } else {
        format!("read-{slot}")
    };
    let intent = json!({"binding":binding,"action":action,"slot":slot,"expected_key":bound.key,"before":before,"intent_ms":now_ms()?,"warning":"Identity/access observations are not leases; this intent is consumed even if completion is unknown."});
    create_json(&root, &format!("{name}.intent.json"), &intent)?;
    let started = now_ms()?;
    let observation = tokio::time::timeout(Duration::from_secs(45), async {
        match action {
            "register-app" => {
                bound.empty().await?;
                let app = bound.client.register_app(NAME, Vec::new()).await?;
                require(app.id == APP && app.display_name == NAME && app.protocols.is_empty(), "Application registration differs")?;
                bound.empty().await?;
                Ok::<Value, Box<dyn Error>>(json!({"app":app}))
            }
            "create-owner" => {
                bound.empty().await?;
                let request = registration(&bound.resource)?;
                let row = bound.client.register_resource(request.id, request.display_name, request.kind, request.metadata).await?;
                check_record(&row, &bound.resource, None)?;
                bound.resource(&row, true).await?;
                Ok(json!({"resource":row}))
            }
            "put" => {
                let row = expected.as_ref().ok_or("Missing original resource")?;
                bound.resource(row, true).await?;
                let (index, bytes) = slot_value(slot)?;
                bound.client.kv_put(&bound.resource, KEYS[index], bytes.clone()).await?;
                let values = bound.values().await?;
                bound.resource(row, true).await?;
                // A remote permitted writer can win immediately; record actual values,
                // never label successful dispatch as a particular convergence winner.
                Ok(json!({"applied":true,"key":KEYS[index],"submitted_bytes":bytes,"observed_values":values,"resource":row}))
            }
            "read" => {
                let row = expected.as_ref().ok_or("Missing original resource")?;
                bound.resource(row, false).await?;
                let values = bound.values().await?;
                bound.resource(row, false).await?;
                Ok(json!({"resource":row,"values":values,"cross_key_snapshot_atomic":false}))
            }
            _ => unreachable!(),
        }
    }).await;
    let finished = now_ms()?;
    let (qualified, detail) = match observation {
        Ok(Ok(value)) => (true, value),
        Ok(Err(error)) => (
            false,
            json!({"status":"unknown_or_unqualified","error":error.to_string().chars().take(512).collect::<String>()}),
        ),
        Err(_) => (
            false,
            json!({"status":"unknown_or_unqualified","error":"Operation deadline expired; mutation may have reached Provider. No replay."}),
        ),
    };
    let receipt = json!({"intent":intent,"started_ms":started,"finished_ms":finished,"qualified":qualified,"observation":detail});
    create_json(&root, &format!("{name}.result.json"), &receipt)?;
    println!("{}", serde_json::to_string_pretty(&receipt)?);
    require(
        qualified,
        "Unqualified outcome retained; no mutation replay",
    )
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("configuration_peer: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn typed_absence_and_full_content_are_required() {
        assert!(
            checked_value(ValueRange {
                value: None,
                content_hash: Some("bad".into()),
                total_size: 0
            })
            .is_err()
        );
        assert!(
            checked_value(ValueRange {
                value: Some(b"null".to_vec()),
                content_hash: None,
                total_size: 4
            })
            .is_err()
        );
        let bytes = b"\"dark\"".to_vec();
        let hash = format!("{:x}", Sha256::digest(&bytes));
        assert!(
            checked_value(ValueRange {
                value: Some(bytes.clone()),
                content_hash: Some(hash.clone()),
                total_size: 1000
            })
            .is_err()
        );
        let value = checked_value(ValueRange {
            value: Some(bytes.clone()),
            content_hash: Some(hash),
            total_size: bytes.len() as u64,
        })
        .unwrap();
        assert!(is_bytes(&value, &bytes));
        assert!(
            checked_value(ValueRange {
                value: None,
                content_hash: None,
                total_size: 0
            })
            .unwrap()["present"]
                == false
        );
    }
    #[test]
    fn unresolved_and_unqualified_mutations_cannot_be_completed_or_replaced() {
        let temp = tempfile::tempdir().unwrap();
        let intent = json!({"slot":"shared-desktop"});
        create_json(temp.path(), "shared-desktop.intent.json", &intent).unwrap();
        assert!(completed(temp.path(), "shared-desktop").is_err());
        assert!(create_json(temp.path(), "shared-desktop.intent.json", &intent).is_err());
        create_json(
            temp.path(),
            "shared-desktop.result.json",
            &json!({"intent":intent,"qualified":false}),
        )
        .unwrap();
        assert!(completed(temp.path(), "shared-desktop").is_err());
        assert_eq!(
            read_json(&temp.path().join("shared-desktop.intent.json")).unwrap(),
            intent
        );
    }
    #[test]
    fn recreation_requires_absence_without_losing_the_independent_values() {
        let observe = |bytes: &[u8]| {
            checked_value(ValueRange {
                value: Some(bytes.to_vec()),
                total_size: bytes.len() as u64,
                content_hash: Some(format!("{:x}", Sha256::digest(bytes))),
            })
            .unwrap()
        };
        let mut rows = vec![
            observe(b"\"dark\""),
            observe(b"{\"position\":\"top\"}"),
            json!({"present":false}),
        ];
        assert!(write_precondition("shared-recreate", &rows).is_ok());
        rows[2] = observe(b"null");
        assert!(write_precondition("shared-recreate", &rows).is_err());
        rows[2] = json!({"present":false});
        rows[0] = observe(b"\"light\"");
        assert!(write_precondition("shared-recreate", &rows).is_err());
    }
}
