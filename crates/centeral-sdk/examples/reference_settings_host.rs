#![forbid(unsafe_code)]

use centeral_sdk::conditional_kv::{KvMutation, KvMutationOutcome, KvMutationTarget};
use centeral_sdk::protocol::{ResourceKey, ResourceKind, ResourceRecord};
use centeral_sdk::sync_point::{SyncPointDescriptor, SyncPointKind};
use centeral_sdk::{Client, app_unregister::AppRegistrationBinding};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    time::Duration,
};

const APP: &str = "com.smallthingz.centeral.settings-reference";
const RESOURCE: &str = "extension/reference/settings";
const APP_NAME: &str = "Extension settings example";
const RESOURCE_NAME: &str = "Extension settings";
const KEYS: [&str; 3] = ["theme", "density", "note"];
const MAX_FRAME: usize = 8192;
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Cell {
    Absent {},
    Value { value: Value },
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Attach {
        account: String,
        expected_resource: Option<String>,
    },
    Snapshot {},
    Change {
        key: String,
        cell: Cell,
    },
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    id: u64,
    command: Command,
}

fn valid_cell(key: &str, cell: &Cell) -> bool {
    if !KEYS.contains(&key) {
        return false;
    }
    match cell {
        Cell::Absent {} => true,
        Cell::Value { value } => match key {
            "theme" => matches!(value.as_str(), Some("system" | "light" | "dark")),
            "density" => matches!(value.as_str(), Some("comfortable" | "compact")),
            "note" => value.is_null() || value.as_str().is_some_and(|s| s.chars().count() <= 256),
            _ => false,
        },
    }
}
fn read_message(reader: &mut impl Read) -> Result<Option<Message>> {
    let mut header = [0u8; 4];
    match reader.read(&mut header[..1]).map_err(|_| "input_failed")? {
        0 => return Ok(None),
        1 => {}
        _ => unreachable!(),
    }
    reader
        .read_exact(&mut header[1..])
        .map_err(|_| "truncated_frame")?;
    let size = u32::from_ne_bytes(header) as usize;
    if size == 0 || size > MAX_FRAME {
        return Err("frame_limit");
    }
    let mut body = vec![0; size];
    reader
        .read_exact(&mut body)
        .map_err(|_| "truncated_frame")?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|_| "invalid_command")
}
fn emit(writer: &mut impl Write, value: &Value) -> Result<()> {
    let bytes = serde_json::to_vec(value).map_err(|_| "encoding_failed")?;
    if bytes.len() > MAX_FRAME {
        return Err("frame_limit");
    }
    writer
        .write_all(&(bytes.len() as u32).to_ne_bytes())
        .map_err(|_| "output_failed")?;
    writer.write_all(&bytes).map_err(|_| "output_failed")?;
    writer.flush().map_err(|_| "output_failed")
}

struct Session {
    client: Client,
    account: String,
    binding: AppRegistrationBinding,
    resource: ResourceRecord,
}
impl Session {
    async fn attach(account: String, expected: Option<String>) -> Result<Self> {
        if !AppRegistrationBinding::valid_account(&account) {
            return Err("invalid_account");
        }
        if expected
            .as_ref()
            .is_some_and(|s| !AppRegistrationBinding::valid_account(s))
        {
            return Err("invalid_resource_identity");
        }
        let client = Client::connect(APP)
            .await
            .map_err(|_| "provider_unavailable")?
            .pin_provider_generation()
            .await
            .map_err(|_| "provider_unavailable")?;
        if client
            .identity()
            .await
            .map_err(|_| "provider_unavailable")?
            .0
            != account
        {
            return Err("account_changed");
        }
        let registration = client
            .app_registration_binding()
            .await
            .map_err(|_| "registration_unavailable")?
            .ok_or("preprovisioned_registration_required")?;
        if registration.account_public_key != account
            || registration.app.display_name != APP_NAME
            || !registration.app.protocols.is_empty()
        {
            return Err("registration_changed");
        }
        let descriptor = SyncPointDescriptor {
            id: RESOURCE.into(),
            display_name: RESOURCE_NAME.into(),
            kind: SyncPointKind::Configuration,
            schema_version: 1,
            resources: vec![ResourceKey {
                app_id: APP.into(),
                resource_id: RESOURCE.into(),
            }],
        };
        let rows = client
            .list_resources()
            .await
            .map_err(|_| "resource_unavailable")?;
        let mut matches = rows
            .into_iter()
            .filter(|r| r.key.app_id == APP && r.key.resource_id == RESOURCE);
        let found = matches.next();
        if matches.next().is_some() {
            return Err("resource_ambiguous");
        }
        let resource = found.ok_or("preprovisioned_resource_required")?;
        if resource.kind != ResourceKind::KeyValue
            || expected
                .as_ref()
                .is_some_and(|key| *key != resource.public_key)
            || SyncPointDescriptor::from_resource(&resource)
                .map_err(|_| "descriptor_invalid")?
                .as_ref()
                != Some(&descriptor)
        {
            return Err("resource_changed");
        }
        let binding = client
            .app_registration_binding()
            .await
            .map_err(|_| "registration_unavailable")?
            .ok_or("registration_changed")?;
        if binding != registration {
            return Err("registration_changed");
        }
        let session = Self {
            client,
            account,
            binding,
            resource,
        };
        session.check().await?;
        Ok(session)
    }
    async fn check(&self) -> Result<bool> {
        if self
            .client
            .identity()
            .await
            .map_err(|_| "provider_changed")?
            .0
            != self.account
            || self
                .client
                .app_registration_binding()
                .await
                .map_err(|_| "registration_changed")?
                .as_ref()
                != Some(&self.binding)
        {
            return Err("owner_changed");
        }
        let access = self
            .client
            .resource_access(RESOURCE, &self.resource.public_key)
            .await
            .map_err(|_| "resource_changed")?;
        if !access.can_read {
            return Err("read_denied");
        }
        Ok(access.can_write)
    }
    async fn snapshot(&self) -> Result<Value> {
        let writable = self.check().await?;
        let mut cells = BTreeMap::new();
        let expected = KvMutationTarget {
            registration: self.binding.clone(),
            resource: self.resource.clone(),
        };
        for key in KEYS {
            // Bounded range rejects values larger than the reference schema before JSON parsing.
            let page = self
                .client
                .kv_get_snapshot_range_if_current(&expected, key, 0, 4096, None)
                .await
                .map_err(|_| "read_failed")?;
            let cell = match page.value {
                None if page.total_size == 0 && page.content_hash.is_none() => Cell::Absent {},
                Some(bytes)
                    if page.total_size <= 4096
                        && page.total_size == bytes.len() as u64
                        && page.content_hash.is_some() =>
                {
                    Cell::Value {
                        value: serde_json::from_slice(&bytes)
                            .map_err(|_| "remote_schema_invalid")?,
                    }
                }
                _ => return Err("remote_schema_invalid"),
            };
            if !valid_cell(key, &cell) {
                return Err("remote_schema_invalid");
            }
            cells.insert(key, cell);
        }
        self.check().await?;
        // Per-key reads are not a multi-key transaction. Only these three schema keys are exposed.
        Ok(
            json!({"account":self.account,"resource":self.resource.public_key,"writable":writable,"cells":cells}),
        )
    }
    async fn change(&self, key: &str, cell: Cell) -> Result<Value> {
        if !valid_cell(key, &cell) {
            return Err("invalid_setting");
        }
        if !self.check().await? {
            return Err("write_denied");
        }
        let mutation = match cell {
            Cell::Absent {} => KvMutation::Delete { key: key.into() },
            Cell::Value { value } => KvMutation::Put {
                key: key.into(),
                value: serde_json::to_vec(&value).map_err(|_| "encoding_failed")?,
            },
        };
        let expected = KvMutationTarget {
            registration: self.binding.clone(),
            resource: self.resource.clone(),
        };
        // This private API performs comparison and mutation admission atomically in the Provider.
        // There is deliberately no fallback to legacy kv_put/kv_delete.
        match self
            .client
            .kv_mutate_if_current(&expected, mutation)
            .await
            .map_err(|_| "write_not_dispatched")?
        {
            KvMutationOutcome::Applied { .. } => {}
            KvMutationOutcome::Rejected { .. } => return Err("write_rejected_before_append"),
            KvMutationOutcome::Unknown => return Err("write_outcome_unconfirmed"),
        }
        // A lost reply or failed readback is never replayed. A later writer can legitimately win LWW.
        self.snapshot().await
    }
}

async fn handle(session: &mut Option<Session>, command: Command) -> Result<Value> {
    match command {
        Command::Attach {
            account,
            expected_resource,
        } => {
            if session.is_some() {
                return Err("already_attached");
            }
            let next = Session::attach(account, expected_resource).await?;
            let snapshot = next.snapshot().await?;
            *session = Some(next);
            Ok(snapshot)
        }
        Command::Snapshot {} => session.as_ref().ok_or("not_attached")?.snapshot().await,
        Command::Change { key, cell } => {
            session
                .as_ref()
                .ok_or("not_attached")?
                .change(&key, cell)
                .await
        }
    }
}
fn run() -> Result<()> {
    // The manifest and this second exact-origin check both restrict this host to the owned extension.
    let id =
        std::env::var("CENTERAL_REFERENCE_EXTENSION_ID").map_err(|_| "origin_not_configured")?;
    if id.len() != 32 || !id.bytes().all(|b| (b'a'..=b'p').contains(&b)) {
        return Err("invalid_origin");
    }
    let origin = std::env::args().nth(1).ok_or("origin_missing")?;
    if origin != format!("chrome-extension://{id}/") {
        return Err("origin_denied");
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "runtime_failed")?;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut session = None;
    let mut last_id = 0;
    while let Some(message) = read_message(&mut input)? {
        if message.id == 0 || message.id > 9_007_199_254_740_991 || message.id <= last_id {
            return Err("request_order");
        }
        last_id = message.id;
        let result = runtime.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(15),
                handle(&mut session, message.command),
            )
            .await
            .unwrap_or(Err("outcome_unconfirmed"))
        });
        match result {
            Ok(snapshot) => emit(
                &mut output,
                &json!({"id":message.id,"ok":true,"snapshot":snapshot}),
            )?,
            Err(code) => {
                emit(
                    &mut output,
                    &json!({"id":message.id,"ok":false,"code":code}),
                )?;
                return Ok(()); // No rediscovery, retry or subsequent write after any error.
            }
        }
    }
    Ok(())
}
fn main() {
    if let Err(code) = run() {
        eprintln!("reference-settings: {code}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_contract_distinguishes_delete_null_and_rejects_escape() {
        assert!(valid_cell("note", &Cell::Value { value: Value::Null }));
        assert!(valid_cell("note", &Cell::Absent {}));
        assert_ne!(Cell::Absent {}, Cell::Value { value: Value::Null });
        assert!(!valid_cell("theme", &Cell::Value { value: Value::Null }));
        assert!(!valid_cell("../other", &Cell::Absent {}));
        assert!(!valid_cell(
            "note",
            &Cell::Value {
                value: json!("x".repeat(257))
            }
        ));
        assert!(matches!(
            serde_json::from_value::<Command>(json!({"op":"snapshot"})).unwrap(),
            Command::Snapshot {}
        ));
        assert_eq!(
            serde_json::to_value(Cell::Absent {}).unwrap(),
            json!({"kind":"absent"})
        );
        assert!(matches!(
            serde_json::from_value::<Cell>(json!({"kind":"absent"})).unwrap(),
            Cell::Absent {}
        ));
        for command in [
            json!({"op":"request","request":{"operation":"kv_put"}}),
            json!({"op":"snapshot","app_id":"other"}),
            json!({"op":"change","key":"note","cell":{"kind":"absent","value":null}}),
            json!({"op":"attach","account":"a".repeat(64),"expected_resource":null,"create":true}),
        ] {
            assert!(
                serde_json::from_value::<Command>(command.clone()).is_err(),
                "accepted: {command}"
            );
        }
    }
    #[test]
    fn framing_bounds_truncation_and_eof() {
        assert!(read_message(&mut &[][..]).unwrap().is_none());
        assert!(read_message(&mut &[1u8, 0][..]).is_err());
        assert!(read_message(&mut &(MAX_FRAME as u32 + 1).to_ne_bytes()[..]).is_err());
        let mut frame = Vec::new();
        emit(&mut frame, &json!({"id":1,"command":{"op":"snapshot"}})).unwrap();
        assert_eq!(read_message(&mut frame.as_slice()).unwrap().unwrap().id, 1);
        frame.pop();
        assert!(read_message(&mut frame.as_slice()).is_err());
    }
}
