// SPDX-License-Identifier: MIT
#![forbid(unsafe_code)]
//! One original account-bound app-data session for Control. No folder or peer IPC.
use centeral_sdk::{
    Client,
    conditional_kv::{KvMutation, KvMutationOutcome, KvMutationTarget},
    protocol::*,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    io::{self, Read, Write},
};

const APP: &str = "app.smallthingz.control";
const RESOURCE: &str = "account-only-v1:control.browser-sync.v1";
const MAX_HEADER: usize = 4096;
const MAX_RAW: usize = 49_152;
// Exact CCS1 key envelope + current provider's authenticated sealed framing.
const MAX_SEALED: usize = MAX_RAW + 512;
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Bind {
        #[serde(deserialize_with = "required_account")]
        expected_account: Option<String>,
    },
    Read {
        key: String,
    },
    Write {
        key: String,
    },
    Close(Empty),
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}
fn required_account<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<String>, D::Error> {
    Option::<String>::deserialize(d)
}

fn lower_hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn writer(key: &str) -> Result<&str> {
    let mut parts = key.split('/');
    if parts.next() != Some("writer") {
        return Err("invalid_key");
    }
    let id = parts
        .next()
        .filter(|s| lower_hex(s, 64))
        .ok_or("invalid_key")?;
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some("index"), None, None, None) => Ok(id),
        (Some("blob"), Some(hash), Some(index), None)
            if lower_hex(hash, 64)
                && index
                    .parse::<u32>()
                    .ok()
                    .is_some_and(|n| n.to_string() == index) =>
        {
            Ok(id)
        }
        _ => Err("invalid_key"),
    }
}
fn envelope(key: &str, raw: &[u8]) -> Result<Vec<u8>> {
    writer(key)?;
    if raw.len() > MAX_RAW {
        return Err("invalid_value");
    }
    let mut out = b"CCS1".to_vec();
    out.extend_from_slice(&(key.len() as u16).to_be_bytes());
    out.extend_from_slice(key.as_bytes());
    out.extend_from_slice(raw);
    Ok(out)
}
fn unwrap_envelope(key: &str, bytes: Vec<u8>) -> Result<Vec<u8>> {
    writer(key)?;
    if bytes.len() < 6 || !bytes.starts_with(b"CCS1") {
        return Err("invalid_value");
    }
    let n = u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
    if n != key.len()
        || bytes.get(6..6 + n) != Some(key.as_bytes())
        || bytes.len() - 6 - n > MAX_RAW
    {
        return Err("invalid_value");
    }
    Ok(bytes[6 + n..].to_vec())
}
fn read_frame(r: &mut impl Read) -> Result<Option<(Command, Vec<u8>)>> {
    let mut size = [0; 4];
    match r.read(&mut size[..1]).map_err(|_| "input")? {
        0 => return Ok(None),
        1 => {}
        _ => return Err("input"),
    }
    r.read_exact(&mut size[1..]).map_err(|_| "input")?;
    let length = u32::from_be_bytes(size) as usize;
    if length == 0 || length > MAX_HEADER {
        return Err("invalid_frame");
    }
    let mut header = vec![0; length];
    r.read_exact(&mut header).map_err(|_| "input")?;
    let cmd = serde_json::from_slice(&header).map_err(|_| "invalid_frame")?;
    r.read_exact(&mut size).map_err(|_| "input")?;
    let n = u32::from_be_bytes(size) as usize;
    if n > MAX_RAW || (!matches!(cmd, Command::Write { .. }) && n != 0) {
        return Err("invalid_frame");
    }
    let mut raw = vec![0; n];
    r.read_exact(&mut raw).map_err(|_| "input")?;
    Ok(Some((cmd, raw)))
}
fn send(w: &mut impl Write, header: Value, raw: &[u8]) -> Result<()> {
    let h = serde_json::to_vec(&header).map_err(|_| "output")?;
    // Roster response may be larger than command header; bounded below.
    if h.len() > 12 * 1024 || raw.len() > MAX_RAW {
        return Err("output");
    }
    w.write_all(&(h.len() as u32).to_be_bytes())
        .and_then(|_| w.write_all(&h))
        .and_then(|_| w.write_all(&(raw.len() as u32).to_be_bytes()))
        .and_then(|_| w.write_all(raw))
        .and_then(|_| w.flush())
        .map_err(|_| "output")
}
struct Roster {
    account: String,
    local: String,
    active: BTreeSet<String>,
}
async fn roster(c: &Client) -> Result<Roster> {
    let (account, _) = c.identity().await.map_err(|_| "provider_unavailable")?;
    if !lower_hex(&account, 64) {
        return Err("invalid_roster");
    }
    let Response::Devices(devices) = c
        .request(Request::ListAppDataDevices)
        .await
        .map_err(|_| "provider_unavailable")?
    else {
        return Err("invalid_roster");
    };
    let mut seen = BTreeSet::new();
    let mut active = BTreeSet::new();
    let mut local = None;
    for d in devices {
        if !lower_hex(&d.id, 64) || !seen.insert(d.id.clone()) {
            return Err("invalid_roster");
        }
        if d.current && (d.revoked || local.replace(d.id.clone()).is_some()) {
            return Err("invalid_roster");
        }
        if !d.revoked {
            active.insert(d.id);
        }
    }
    if active.len() > 128 {
        return Err("invalid_roster");
    }
    Ok(Roster {
        account,
        local: local.ok_or("invalid_roster")?,
        active,
    })
}
struct Bound {
    client: Client,
    roster: Roster,
    target: KvMutationTarget,
}
impl Bound {
    async fn bind(expected: Option<String>) -> Result<Self> {
        if expected.as_ref().is_some_and(|s| !lower_hex(s, 64)) {
            return Err("invalid_account");
        }
        let client = Client::connect(APP)
            .await
            .map_err(|_| "provider_unavailable")?
            .pin_provider_generation()
            .await
            .map_err(|_| "provider_unavailable")?;
        let roster = roster(&client).await?;
        if expected.as_ref().is_some_and(|s| s != &roster.account) {
            return Err("account_changed");
        }
        let registration = match client
            .app_registration_binding()
            .await
            .map_err(|_| "provider_unavailable")?
        {
            Some(r) => r,
            None => {
                client
                    .register_app("Control", vec![])
                    .await
                    .map_err(|_| "registration_unavailable")?;
                client
                    .app_registration_binding()
                    .await
                    .map_err(|_| "provider_unavailable")?
                    .ok_or("registration_unavailable")?
            }
        };
        registration
            .validate_for(APP)
            .map_err(|_| "registration_changed")?;
        if registration.account_public_key != roster.account {
            return Err("account_changed");
        }
        let mut existing = client
            .list_resources()
            .await
            .map_err(|_| "resource_unavailable")?
            .into_iter()
            .filter(|r| r.key.resource_id == RESOURCE);
        let resource = match existing.next() {
            Some(r) => {
                if existing.next().is_some() {
                    return Err("resource_changed");
                }
                r
            }
            None => client
                .register_resource(
                    RESOURCE,
                    "Control settings and scripts",
                    ResourceKind::KeyValue,
                    [(
                        ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(),
                        ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into(),
                    )]
                    .into(),
                )
                .await
                .map_err(|_| "resource_unavailable")?,
        };
        if resource.key.resource_id != RESOURCE
            || resource
                .metadata
                .get(ACCOUNT_ONLY_RESOURCE_SCOPE_KEY)
                .map(String::as_str)
                != Some(ACCOUNT_ONLY_RESOURCE_SCOPE_V1)
        {
            return Err("resource_changed");
        }
        let target = KvMutationTarget {
            registration,
            resource,
        };
        target.validate_for(APP).map_err(|_| "resource_changed")?;
        if client
            .app_registration_binding()
            .await
            .map_err(|_| "provider_unavailable")?
            .as_ref()
            != Some(&target.registration)
        {
            return Err("registration_changed");
        }
        Ok(Self {
            client,
            roster,
            target,
        })
    }
    async fn read(&self, key: &str) -> Result<Option<Vec<u8>>> {
        if !self.roster.active.contains(writer(key)?) {
            return Err("invalid_writer");
        }
        let mut data = Vec::new();
        let mut hash = None;
        let mut total = None;
        loop {
            let page = self
                .client
                .kv_get_snapshot_range_if_current(
                    &self.target,
                    key,
                    data.len() as u64,
                    MAX_KV_GET_RANGE_BYTES,
                    hash.as_deref(),
                )
                .await
                .map_err(|_| "read_unavailable")?;
            let Some(bytes) = page.value else {
                return if total.is_none() && page.content_hash.is_none() && page.total_size == 0 {
                    Ok(None)
                } else {
                    Err("invalid_value")
                };
            };
            if page.total_size == 0
                || page.total_size > MAX_SEALED as u64
                || total.is_some_and(|n| n != page.total_size)
                || page.content_hash.as_ref().is_none_or(|h| !lower_hex(h, 64))
                || hash
                    .as_ref()
                    .is_some_and(|h| Some(h) != page.content_hash.as_ref())
                || bytes.is_empty()
                || bytes.len() > MAX_KV_GET_RANGE_BYTES as usize
                || data.len() + bytes.len() > page.total_size as usize
            {
                return Err("invalid_value");
            }
            hash = page.content_hash;
            total = Some(page.total_size);
            data.extend_from_slice(&bytes);
            if data.len() == page.total_size as usize {
                break;
            }
        }
        if hash.as_deref() != Some(hex::encode(Sha256::digest(&data)).as_str()) {
            return Err("invalid_value");
        }
        let Response::Value(Some(plain)) = self
            .client
            .request(Request::OpenAppData {
                resource_id: RESOURCE.into(),
                value: data,
            })
            .await
            .map_err(|_| "read_unavailable")?
        else {
            return Err("read_unavailable");
        };
        // Seal/open keys are account-and-resource-ID scoped; require the same
        // retained resource identity even if it was replaced while unsealing.
        let current = self
            .client
            .kv_get_snapshot_range_if_current(&self.target, key, 0, 0, hash.as_deref())
            .await
            .map_err(|_| "read_unavailable")?;
        if current.content_hash != hash
            || Some(current.total_size) != total
            || current.value.as_ref().is_none_or(|v| !v.is_empty())
        {
            return Err("read_changed");
        }
        Ok(Some(unwrap_envelope(key, plain)?))
    }
    async fn write(&self, key: String, raw: &[u8]) -> Result<&'static str> {
        if writer(&key)? != self.roster.local {
            return Err("invalid_writer");
        }
        let Response::Value(Some(value)) = self
            .client
            .request(Request::SealAppData {
                resource_id: RESOURCE.into(),
                value: envelope(&key, raw)?,
            })
            .await
            .map_err(|_| "seal_unavailable")?
        else {
            return Err("seal_unavailable");
        };
        if value.len() > MAX_SEALED {
            return Err("invalid_value");
        }
        match self
            .client
            .kv_mutate_if_current(&self.target, KvMutation::Put { key, value })
            .await
            .map_err(|_| "invalid_value")?
        {
            KvMutationOutcome::Applied { .. } => Ok("applied"),
            KvMutationOutcome::Rejected { .. } => Ok("rejected"),
            KvMutationOutcome::Unknown => Ok("unknown"),
        }
    }
}
async fn serve(r: &mut impl Read, w: &mut impl Write) -> Result<()> {
    let Some((Command::Bind { expected_account }, _)) = read_frame(r)? else {
        return Err("bind_required");
    };
    let b = Bound::bind(expected_account).await?;
    send(
        w,
        json!({"kind":"bound","account":b.roster.account,"local_device":b.roster.local,"active_devices":b.roster.active}),
        &[],
    )?;
    while let Some((cmd, raw)) = read_frame(r)? {
        match cmd {
            Command::Read { key } => match b.read(&key).await? {
                Some(raw) => send(w, json!({"kind":"value","found":true}), &raw)?,
                None => send(w, json!({"kind":"value","found":false}), &[])?,
            },
            Command::Write { key } => {
                let status = b.write(key, &raw).await?;
                send(w, json!({"kind":"written","status":status}), &[])?;
                if status == "unknown" {
                    return Err("write_unknown");
                }
            }
            Command::Close(_) => {
                send(w, json!({"kind":"closed"}), &[])?;
                return Ok(());
            }
            Command::Bind { .. } => return Err("already_bound"),
        }
    }
    Err("input_closed")
}
#[tokio::main(flavor = "current_thread")]
pub(crate) async fn run_cli(args: Vec<std::ffi::OsString>) {
    if !args.is_empty() {
        std::process::exit(2);
    }
    let mut r = io::stdin().lock();
    let mut w = io::stdout().lock();
    if let Err(code) = serve(&mut r, &mut w).await {
        if code != "write_unknown" && code != "output" {
            let _ = send(&mut w, json!({"kind":"error","code":code}), &[]);
        }
        std::process::exit(1);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_keys_and_envelope() {
        let id = "a".repeat(64);
        let hash = "b".repeat(64);
        let key = format!("writer/{id}/index");
        assert_eq!(writer(&key), Ok(id.as_str()));
        assert_eq!(
            writer(&format!("writer/{id}/blob/{hash}/4294967295")),
            Ok(id.as_str())
        );
        for bad in [
            format!("writer/{id}/blob/{hash}/01"),
            format!("writer/{id}/blob/{hash}/4294967296"),
            format!("writer/{id}/index/"),
            format!("writer/{}/index", id.to_uppercase()),
        ] {
            assert!(writer(&bad).is_err());
        }
        let sealed = envelope(&key, b"").unwrap();
        assert_eq!(unwrap_envelope(&key, sealed.clone()).unwrap(), b"");
        assert!(unwrap_envelope(&format!("writer/{}/index", "c".repeat(64)), sealed).is_err());
    }
    #[test]
    fn exact_frames() {
        for bad in [
            r#"{"kind":"close","junk":1}"#,
            r#"{"kind":"read","key":"a","key":"b"}"#,
            r#"{"kind":"bind","expected_account":null,"extra":false}"#,
            r#"{"kind":"bind"}"#,
        ] {
            assert!(serde_json::from_str::<Command>(bad).is_err());
        }
        assert!(serde_json::from_str::<Command>(r#"{"kind":"close"}"#).is_ok());
        let h = b"{\"kind\":\"read\",\"key\":\"a\"}";
        let mut f = (h.len() as u32).to_be_bytes().to_vec();
        f.extend(h);
        f.extend(1u32.to_be_bytes());
        f.push(0);
        assert!(read_frame(&mut f.as_slice()).is_err());
    }
}

#[allow(dead_code)]
fn main() { run_cli(std::env::args_os().skip(1).collect()); }
