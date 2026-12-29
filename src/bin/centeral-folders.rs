// SPDX-License-Identifier: MIT
#![forbid(unsafe_code)]
use centeral_sdk::{Client, protocol::*};
use serde_json::{Value as V, json};
use std::{
    collections::HashMap,
    io::{self, BufRead, Read, Write},
    time::Duration as D,
};
type R<T> = Result<T, Box<dyn std::error::Error>>;
const APP: &str = "dev.itsmesamey.mysync";
const PROTO: &str = "mysync.files.v1";
const MAX: usize = 600_000;
const DIR: &str = "vnd.android.document/directory";
fn line() -> R<V> {
    let mut data = vec![];
    io::stdin()
        .lock()
        .take(MAX as u64 + 1)
        .read_until(b'\n', &mut data)?;
    if data.len() > MAX {
        return Err("too large".into());
    }
    Ok(serde_json::from_slice(&data)?)
}
const BLOCK: u64 = 262144;
const DIGEST_MAX: u64 = 256 * 1024 * 1024;
const THUMBNAIL_EDGE: u64 = 128;
const THUMBNAIL_MAX: usize = 96 * 1024;
fn thumbnail_version(v: &V) -> bool {
    v.as_str().is_some_and(|s| {
        s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}
fn digest_reply(result: &V, q: &V, remote_id: &str) -> R<V> {
    if result.as_object().is_some_and(|o| o.len() == 4)
        && result["id"] == q["id"] && result["size"] == q["size"]
        && result["version"] == q["version"] && thumbnail_version(&result["sha256"])
    {
        Ok(json!({"id":remote_id,"size":result["size"],"version":result["version"],
            "sha256":result["sha256"]}))
    } else {
        Err("invalid digest receipt".into())
    }
}
fn thumbnail_reply(result: &V, q: &V) -> Result<Vec<u8>, &'static str> {
    if let Some(code) = result["error"].as_str() {
        // Only a finite protocol code from an authenticated host is reported.
        return Err(match code {
            "thumbnail_host_admission" => "thumbnail_host_admission",
            "thumbnail_host_broker_pin" => "thumbnail_host_broker_pin",
            "thumbnail_host_broker_handoff" => "thumbnail_host_broker_handoff",
            "thumbnail_host_decode" => "thumbnail_host_decode",
            "thumbnail_host_version" => "thumbnail_host_version",
            "thumbnail_host_png" => "thumbnail_host_png",
            "thumbnail_host_busy" => "thumbnail_host_busy",
            "thumbnail_host_timeout" => "thumbnail_host_timeout",
            _ => "thumbnail_host_unclassified",
        });
    }
    let png = result["png"].as_str().ok_or("thumbnail_host_unclassified")?;
    if result["version"] != q["version"]
        || png.len() > THUMBNAIL_MAX.div_ceil(3) * 4
        || png.len() % 4 != 0
    {
        return Err("thumbnail_response_version_or_encoding");
    }
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD.decode(png).map_err(|_| "thumbnail_response_encoding")?;
    if bytes.len() > THUMBNAIL_MAX {
        return Err("thumbnail_response_size");
    }
    if bytes.len() < 33
        || &bytes[..8] != b"\x89PNG\r\n\x1a\n"
        || &bytes[8..16] != b"\0\0\0\rIHDR"
        || [16, 20].iter().any(|&i| {
            !(1..=THUMBNAIL_EDGE as u32)
                .contains(&u32::from_be_bytes(bytes[i..i + 4].try_into().unwrap()))
        })
    {
        return Err("thumbnail_response_dimensions");
    }
    // Reject metadata-bearing/compressed ancillary chunks and unknown
    // decoders before a client sees a PNG from its linked peer.
    let (mut offset, mut count, mut image_data) = (8usize, 0usize, false);
    loop {
        if offset + 12 > bytes.len() || count >= 64 {
            return Err("thumbnail_response_chunk");
        }
        let size = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        let end = offset
            .checked_add(12)
            .and_then(|n| n.checked_add(size))
            .filter(|n| *n <= bytes.len())
            .ok_or("thumbnail_response_chunk_length")?;
        let tag = &bytes[offset + 4..offset + 8];
        match tag {
            b"IHDR" if count == 0 && size == 13 => {}
            b"IDAT" if count > 0 => image_data = true,
            b"IEND" if image_data && size == 0 && end == bytes.len() => break,
            b"PLTE" if !image_data && size <= 768 => {}
            b"tRNS" if !image_data && size <= 256 => {}
            b"sRGB" if size == 1 => {}
            b"gAMA" if size == 4 => {}
            b"pHYs" if size == 9 => {}
            b"cHRM" if size == 32 => {}
            b"sBIT" if (1..=4).contains(&size) => {}
            _ => return Err("thumbnail_response_chunk_type"),
        }
        count += 1;
        offset = end;
    }
    Ok(bytes)
}
fn name(s: &str) -> bool {
    !matches!(s, "" | "." | "..")
        && s.len() <= 255
        && !s.contains(['/', '\\'])
        && !s.chars().any(char::is_control)
}
fn mime(s: &str) -> bool {
    s.len() <= 255
        && s.split_once('/')
            .is_some_and(|(a, b)| !a.is_empty() && !b.is_empty() && !b.contains('/'))
        && s.bytes().all(|b| b.is_ascii_graphic())
}
fn handle(v: &V) -> bool {
    v.as_str().is_some_and(centeral_sdk::live_folder::valid_id)
}
fn valid(q: &V) -> bool {
    let Some(fields) = q.as_object() else {
        return false;
    };
    let n = fields.len();
    if q["op"] == "roots" {
        return n == 1;
    }
    if !handle(&q["id"]) {
        return false;
    }
    let range = |len: u64| {
        (1..=BLOCK).contains(&len)
            && q["offset"]
                .as_u64()
                .is_some_and(|o| o <= i64::MAX as u64 - len)
    };
    match q["op"].as_str() {
        Some("list" | "stat" | "delete" | "mount" | "unmount" | "trash" | "restore") => n == 2,
        Some("read") => n == 4 && q["length"].as_u64().is_some_and(range),
        Some("digest") => {
            n == 4
                && thumbnail_version(&q["version"])
                && q["size"].as_u64().is_some_and(|s| s <= DIGEST_MAX)
        }
        Some("thumbnail") => {
            n == 4 && q["edge"].as_u64() == Some(THUMBNAIL_EDGE) && thumbnail_version(&q["version"])
        }
        Some("create") => {
            n == 4 && q["name"].as_str().is_some_and(name) && q["mime"].as_str().is_some_and(mime)
        }
        Some("rename") => {
            q["name"].as_str().is_some_and(name) && (n == 3 || (n == 4 && handle(&q["parent"])))
        }
        Some("truncate") => n == 3 && q["size"].as_u64().is_some_and(|s| s <= i64::MAX as u64),
        Some("write") => {
            n == 4
                && q["hex"].as_str().is_some_and(|h| {
                    h.len() % 2 == 0
                        && range((h.len() / 2) as u64)
                        && h.bytes().all(|b| b.is_ascii_hexdigit())
                })
        }
        _ => false,
    }
}
// One bounded frame in each direction. The provider can split a write into
// several events. Never apply a prefix, a partial write, or a second request.
#[derive(Default)]
struct Frame(Vec<u8>);
impl Frame {
    fn push(&mut self, data: &[u8]) -> R<Option<V>> {
        if data.is_empty() || data.len() > MAX + 4 - self.0.len() {
            return Err("size".into());
        }
        self.0.extend_from_slice(data);
        let Some(header) = self.0.first_chunk::<4>() else {
            return Ok(None);
        };
        let len = u32::from_be_bytes(*header) as usize;
        if !(1..=MAX).contains(&len) || self.0.len() > len + 4 {
            return Err("frame".into());
        }
        if self.0.len() < len + 4 {
            return Ok(None);
        }
        Ok(Some(serde_json::from_slice(&self.0[4..])?))
    }
}
async fn send(c: &Client, ctx: &SessionWriteContext, value: &V) -> R<()> {
    let mut data = vec![0; 4];
    serde_json::to_writer(&mut data, value)?;
    let len = data.len() - 4;
    if len > MAX {
        return Err("size".into());
    }
    data[..4].copy_from_slice(&(len as u32).to_be_bytes());
    c.session_write_if_current(ctx.clone(), data).await?;
    Ok(())
}
async fn check(c: &Client, id: &str, account: &str) -> R<String> {
    let peer = c.session_peer(id).await?;
    if peer.session_id != id
        || peer.account_public_key != account
        || peer.initiated_by_local
        || !c
            .devices()
            .await?
            .iter()
            .any(|d| !d.revoked && !d.current && d.id == peer.device_id)
    {
        return Err("peer".into());
    }
    Ok(peer.device_id)
}
async fn route(
    c: &Client,
    id: &str,
    account: &str,
    device: &str,
    out: bool,
) -> R<SessionWriteContext> {
    // The pinned provider checks the original linked-device route,
    // transport generation and open reliable stream for this application.
    let ctx = c.session_write_context(id).await?;
    if ctx.session_id != id
        || ctx.expected_account != account
        || ctx.expected_peer_device != device
        || ctx.expected_initiated_by_local != out
        || ctx.expected_protocol != PROTO
    {
        return Err("route".into());
    }
    Ok(ctx)
}
async fn serve(c: &Client, account: &str) -> R<()> {
    use std::time::Instant;
    let lock = std::fs::File::options()
        .create(true)
        .append(true)
        .open(centeral_sdk::default_endpoint_path().with_file_name("mysync-folders.lock"))?;
    lock.try_lock()?;
    let mut cursor = 0;
    let mut pending: HashMap<String, (Instant, SessionWriteContext, Frame)> = HashMap::new();
    loop {
        let batch = c.wait_events_compact(cursor, 64, D::from_secs(4)).await?;
        let expired: Vec<_> = pending
            .iter()
            .filter(|(_, v)| v.0.elapsed() > D::from_secs(15))
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            pending.remove(&id);
            let _ = c.close_session(&id).await;
        }
        for e in batch {
            cursor = e.sequence;
            match e.event {
                Event::SessionRequested(s)
                    if s.protocol == PROTO
                        && s.owner_app == APP
                        && s.transport == SessionTransport::ReliableStream
                        && !pending.contains_key(&s.id) =>
                {
                    if !c
                        .current_session(&s.id)
                        .await?
                        .is_some_and(|now| now == s && now.status == SessionStatus::Requested)
                    {
                        continue;
                    }
                    let Ok(device) = check(c, &s.id, account).await else {
                        let _ = c.reject_session(&s.id).await;
                        continue;
                    };
                    if pending.len() >= 16 || c.accept_session(&s.id).await.is_err() {
                        let _ = c.reject_session(&s.id).await;
                        continue;
                    }
                    if let Ok(ctx) = route(c, &s.id, account, &device, false).await {
                        pending.insert(s.id, (Instant::now(), ctx, Frame::default()));
                    } else {
                        let _ = c.close_session(&s.id).await;
                    }
                }
                Event::SessionChanged(s)
                    if s.status != SessionStatus::Open && s.status != SessionStatus::Requested =>
                {
                    pending.remove(&s.id);
                }
                Event::SessionData {
                    session_id: id,
                    payload,
                } => {
                    let Some((started, _, frame)) = pending.get_mut(&id) else {
                        continue;
                    };
                    let read = if started.elapsed() > D::from_secs(15) {
                        Err("timeout".into())
                    } else {
                        frame.push(&payload)
                    };
                    if matches!(read, Ok(None)) {
                        continue;
                    }
                    let (_, ctx, _) = pending.remove(&id).unwrap();
                    if let Ok(Some(q)) = read
                        && valid(&q)
                        && c.session_write_context(&id).await.as_ref().ok() == Some(&ctx)
                    {
                        // The host resolves opaque handles and checks write grants.
                        println!("{}", q);
                        io::stdout().flush()?;
                        let result = line()?;
                        if send(c, &ctx, &result).await.is_ok() {
                            continue;
                        }
                    }
                    let _ = c.close_session(&id).await;
                }
                _ => {}
            }
        }
    }
}
async fn request(c: &Client, account: &str, device: &str, q: &V) -> R<V> {
    let s = c
        .open_session(
            Target::Device {
                device_id: device.into(),
            },
            PROTO,
            SessionTransport::ReliableStream,
            Default::default(),
        )
        .await?;
    let result = tokio::time::timeout(D::from_secs(15), async {
        loop {
            let state = c.current_session(&s.id).await?.ok_or("gone")?;
            match state.status {
                SessionStatus::Requested => tokio::time::sleep(D::from_millis(40)).await,
                SessionStatus::Open => break,
                _ => return Err("closed".into()),
            }
        }
        let ctx = route(c, &s.id, account, device, true).await?;
        send(c, &ctx, q).await?;
        let mut frame = Frame::default();
        let mut cursor = 0;
        loop {
            for e in c.wait_events_compact(cursor, 64, D::from_secs(3)).await? {
                cursor = e.sequence;
                match e.event {
                    Event::SessionData {
                        session_id,
                        payload,
                    } if session_id == s.id => {
                        if let Some(value) = frame.push(&payload)? {
                            if c.session_write_context(&s.id).await? != ctx {
                                return Err("changed".into());
                            }
                            return Ok(value);
                        }
                    }
                    Event::SessionChanged(state)
                        if state.id == s.id
                            && state.status != SessionStatus::Open
                            && state.status != SessionStatus::Requested =>
                    {
                        return Err("closed".into());
                    }
                    _ => {}
                }
            }
        }
    })
    .await;
    let _ = c.close_session(&s.id).await;
    result?
}

fn partition(p: &V) -> Option<V> {
    let label = |s: &str| {
        !s.is_empty()
            && s.len() <= 128
            && s.as_bytes()[0].is_ascii_alphanumeric()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
    };
    let device = p["device"].as_str().filter(|s| label(s))?;
    let filesystem = p["filesystem"].as_str().filter(|s| label(s))?;
    let bytes = p["bytes"].as_u64().filter(|n| *n <= i64::MAX as u64)?;
    let mounted = p["mounted"].as_bool()?;
    let can_unmount = mounted && p["canUnmount"].as_bool()?;
    Some(
        json!({"device":device, "filesystem":filesystem, "bytes":bytes, "mounted":mounted, "canUnmount":can_unmount}),
    )
}

fn mount_reply(value: &V, prefix: &str) -> R<V> {
    match value["ok"].as_bool() {
        Some(true) if handle(&value["id"]) => {
            let id = value["id"].as_str().ok_or("handle")?;
            Ok(json!({"ok":true, "id":format!("{prefix}.{id}")}))
        }
        Some(false) => {
            let reason = value["error"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control))
                .unwrap_or("Partition operation failed");
            Ok(json!({"ok":false,"error":reason}))
        }
        _ => Err("invalid partition reply".into()),
    }
}

fn item(v: &V, prefix: &str, root: bool) -> R<V> {
    if !handle(&v["id"])
        || !v["name"].as_str().is_some_and(name)
        || !v["mime"].as_str().is_some_and(mime)
    {
        return Err("entry".into());
    }
    let mut out = json!({"id":format!("{prefix}.{}",v["id"].as_str().unwrap()),"name":v["name"],"mime":v["mime"],"writable":v["writable"].as_bool().unwrap_or(false)});
    if root
        && v["mime"] == DIR
        && let Some(info) = partition(&v["partition"])
    {
        out["partition"] = info;
    }
    if v["trashed"] == true {
        out["trashed"] = json!(true);
        if let Some(original) = v["originalName"].as_str().filter(|s| name(s)) {
            out["originalName"] = json!(original);
        }
        if let Some(time) = v["trashedAt"].as_u64().filter(|n| *n <= i64::MAX as u64) {
            out["trashedAt"] = json!(time);
        }
    }
    for flag in ["rename", "delete", "move", "trash"] {
        if let Some(enabled) = v[flag].as_bool() {
            out[flag] = json!(enabled && out["writable"] == true);
        }
    }
    // Missing capability is intentional for old hosts and unsupported files.
    if v["mime"] != DIR && v["trashed"] != true && thumbnail_version(&v["thumbnailVersion"]) {
        out["thumbnailVersion"] = v["thumbnailVersion"].clone();
    }
    if let Some(size) = v["size"].as_u64().filter(|n| *n <= i64::MAX as u64) {
        out["size"] = json!(size)
    }
    Ok(out)
}
// This helper implements both the stat advertisement and matching digest
// request. Old hosts omit the capability; list/create never expose it.
fn stat_item(v: &V, prefix: &str) -> R<V> {
    let mut out = item(v, prefix, true)?;
    if let Some(version) = v.get("digestVersion") {
        if v["mime"] == DIR || v["trashed"] == true || !thumbnail_version(version)
            || !v["size"].as_u64().is_some_and(|s| s <= DIGEST_MAX)
        {
            return Err("invalid digest capability".into());
        }
        out["digestVersion"] = version.clone();
    }
    Ok(out)
}
fn localize(q: &mut V, prefix: &str) -> R<()> {
    for key in ["id", "parent"] {
        if let Some(v) = q.get_mut(key) {
            let (peer, id) = v.as_str().and_then(|s| s.split_once('.')).ok_or("handle")?;
            if peer != prefix {
                return Err("device".into());
            }
            *v = json!(id);
        }
    }
    if !valid(q) {
        return Err("request".into());
    }
    Ok(())
}
#[cfg(all(feature = "mesh-core", any(target_os = "android", test)))]
#[path = "folders/volume.rs"]
mod volume;

#[cfg(target_os = "linux")]
#[path = "folders/linked_upload_v1.rs"]
mod linked_upload_v1;
#[cfg(target_os = "linux")]
#[path = "folders/linked_devices_v1.rs"]
mod linked_devices_v1;
#[cfg(target_os = "linux")]
#[path = "folders/linked_browse_v1.rs"]
mod linked_browse_v1;

async fn run(args: Vec<String>) -> R<()> {
    #[cfg(target_os = "linux")]
    if args.iter().map(String::as_str).eq(["--linked-browse-v1"]) {
        return linked_browse_v1::run().await.map_err(Into::into);
    }
    #[cfg(target_os = "linux")]
    if args.iter().map(String::as_str).eq(["--linked-devices-v1"]) {
        return linked_devices_v1::run().await.map_err(Into::into);
    }
    #[cfg(target_os = "linux")]
    if args.iter().map(String::as_str).eq(["--linked-upload-v1"]) {
        return linked_upload_v1::run(false).await.map_err(Into::into);
    }
    #[cfg(target_os = "linux")]
    if args.iter().map(String::as_str).eq(["--linked-upload-v1-status"]) {
        return linked_upload_v1::run(true).await.map_err(Into::into);
    }
    #[cfg(all(feature = "mesh-core", target_os = "android"))]
    if args.iter().map(String::as_str).eq(["--volume-thumbnail"]) {
        volume::thumbnail_descriptor(&line()?)?;
        return Ok(());
    }
    #[cfg(all(feature = "mesh-core", target_os = "android"))]
    if args.iter().map(String::as_str).eq(["--volume"]) {
        println!("{}", volume::dispatch(&line()?)?);
        return Ok(());
    }
    #[cfg(all(feature = "mesh-core", target_os = "android"))]
    if args.first().map(String::as_str) == Some("--root-volume") {
        let user = args.get(1).ok_or("user")?.parse::<u32>()?;
        println!("{}", volume::android_files(user, line()?)?);
        return Ok(());
    }
    let c = Client::connect(APP)
        .await?
        .pin_provider_generation()
        .await?;
    let (account, _) = c.identity().await?;
    if !args.is_empty() && args != ["--serve", &account] {
        return Err("account".into());
    }
    if let Some(binding) = c.app_registration_binding().await? {
        binding.validate_for(APP)?;
        if binding.account_public_key != account {
            return Err("registration".into());
        }
    }
    // Idempotent registration also publishes the current protocol after an app update.
    c.register_app("MySync", vec![PROTO.into()]).await?;
    if !args.is_empty() {
        return serve(&c, &account).await;
    }
    let mut q = line()?;
    let devices=c.devices().await?.into_iter().filter(|d|!d.current && !d.revoked)
        .map(|d|json!({"name":d.name,"id":format!("{}_{}",account,d.id),"mime":DIR,"size":0,"writable":false})).collect::<Vec<_>>();
    if q["op"] == "roots" && valid(&q) {
        println!("{}", json!(devices));
        return Ok(());
    }
    let id = q["id"].as_str().ok_or("id")?.to_owned();
    let prefix = id.split_once('.').map_or(id.as_str(), |p| p.0);
    let device = devices.iter().find(|d| d["id"] == prefix).ok_or("peer")?;
    let op = q["op"].as_str().ok_or("op")?.to_owned();
    if prefix == id && q.as_object().unwrap().len() == 2 {
        match op.as_str() {
            "stat" => {
                println!("{}", device);
                return Ok(());
            }
            "list" => q = json!({"op":"roots"}),
            _ => return Err("virtual root".into()),
        }
    } else {
        localize(&mut q, prefix)?;
    }
    let result = request(&c, &account, prefix.split_once('_').ok_or("prefix")?.1, &q).await;
    if op == "thumbnail" {
        let result = result.map_err(|_| {
            eprintln!("thumbnail_transport");
            "thumbnail_transport"
        })?;
        let bytes = thumbnail_reply(&result, &q).map_err(|code| {
            eprintln!("{code}");
            code
        })?;
        io::stdout().write_all(&bytes)?;
        return Ok(());
    }
    let result = result?;
    let reply = match op.as_str() {
        "digest" => digest_reply(&result, &q, &id)?,
        "read" => {
            let bytes = hex::decode(result["hex"].as_str().ok_or("data")?)?;
            if bytes.len() as u64 > q["length"].as_u64().unwrap() {
                return Err("length".into());
            }
            io::stdout().write_all(&bytes)?;
            return Ok(());
        }
        "list" => {
            let list = result.as_array().ok_or("list")?;
            if list.len() > 1024 {
                return Err("entries".into());
            }
            V::Array(
                list.iter()
                    .map(|entry| item(entry, prefix, q["op"] == "roots"))
                    .collect::<R<_>>()?,
            )
        }
        "write"
            if result["written"].as_u64()
                == Some((q["hex"].as_str().unwrap().len() / 2) as u64) =>
        {
            json!({"written":result["written"]})
        }
        "delete" | "truncate" | "trash" | "restore" if result["ok"] == true => json!({"ok":true}),
        "trash" | "restore" => {
            let error = result["error"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control))
                .unwrap_or("Trash operation failed");
            json!({"ok":false, "error":error})
        }
        "mount" | "unmount" => mount_reply(&result, prefix)?,
        "create" | "rename" => item(&result, prefix, false)?,
        "stat" if result["id"] == q["id"] => stat_item(&result, prefix)?,
        _ => return Err("operation failed".into()),
    };
    println!("{}", reply);
    Ok(())
}
#[tokio::main(flavor = "current_thread")]
pub(crate) async fn run_cli(args: Vec<String>) {
    if run(args).await.is_err() {
        std::process::exit(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn partition_actions_are_peer_scoped() {
        for op in ["mount", "unmount"] {
            let mut q = json!({"op":op,"id":"peer.part-1"});
            localize(&mut q, "peer").unwrap();
            assert_eq!(q["id"], "part-1");
            q["path"] = json!("/dev/sda");
            assert!(!valid(&q));
        }
        assert_eq!(
            mount_reply(&json!({"ok":true,"id":"next"}), "peer").unwrap()["id"],
            "peer.next"
        );
        assert!(mount_reply(&json!({"ok":true,"id":"other.next"}), "peer").is_err());
        let denied = json!({"ok":false,"error":"Drive busy"});
        assert_eq!(mount_reply(&denied, "peer").unwrap(), denied);
        let mut row = json!({"id":"part","name":"Disk","mime":DIR,"partition":{
            "device":"nvme0n1p6","filesystem":"xfs","bytes":123,"mounted":true,"canUnmount":false}});
        assert_eq!(
            item(&row, "peer", true).unwrap()["partition"],
            row["partition"]
        );
        assert!(item(&row, "peer", false).unwrap()["partition"].is_null());
        row["partition"]["device"] = json!("../dev");
        assert!(item(&row, "peer", true).unwrap()["partition"].is_null());
    }

    #[test]
    fn trash_uses_opaque_ids() {
        for op in ["trash", "restore"] {
            let mut q = json!({"op":op,"id":"peer.trash_123"});
            localize(&mut q, "peer").unwrap();
            assert_eq!(q["id"], "trash_123");
            q["path"] = json!("/storage");
            assert!(!valid(&q));
        }
        let row = json!({"id":"trash_123","name":"Notes","mime":DIR,"trashed":true,"originalName":"Notes","trashedAt":145,"writable":true,"delete":true});
        let listed = item(&row, "peer", false).unwrap();
        assert_eq!(listed["id"], "peer.trash_123");
        assert_eq!(listed["trashed"], true);
        assert_eq!(listed["trashedAt"], 145);
        assert_eq!(listed["originalName"], "Notes");
    }

    #[test]
    fn digest_bounds_and_exact_receipt() {
        let v = "a".repeat(64);
        let mut req = json!({"op":"digest","id":"file","size":DIGEST_MAX,"version":v});
        assert!(valid(&req));
        req["size"] = json!(DIGEST_MAX + 1);
        assert!(!valid(&req));
        req["size"] = json!(0);
        assert!(valid(&req));
        req["version"] = json!("../file");
        assert!(!valid(&req));
        req["version"] = json!(v);
        let mut result = json!({"id":"file","size":0,"version":v,"sha256":"b".repeat(64)});
        assert_eq!(digest_reply(&result, &req, "peer.file").unwrap()["id"], "peer.file");
        for (field, value) in [("id",json!("other")),("size",json!(1)),("version",json!("c".repeat(64))),
            ("sha256",json!("not a hash")),("extra",json!(true))] {
            let mut changed=result.clone(); changed[field]=value;
            assert!(digest_reply(&changed,&req,"peer.file").is_err());
        }
        result.as_object_mut().unwrap().remove("id");
        assert!(digest_reply(&result,&req,"peer.file").is_err());
        let mut file = json!({"id":"file","name":"note.txt","mime":"text/plain","size":10,
            "digestVersion":v});
        assert!(item(&file,"peer",false).unwrap().get("digestVersion").is_none());
        assert_eq!(stat_item(&file,"peer").unwrap()["digestVersion"], v);
        file["size"] = json!(DIGEST_MAX+1);
        assert!(stat_item(&file,"peer").is_err());
        file["size"] = json!(10);file["mime"] = json!(DIR);
        assert!(stat_item(&file,"peer").is_err());
        file["mime"] = json!("text/plain");file["trashed"] = json!(true);
        assert!(stat_item(&file,"peer").is_err());
        file["trashed"]=json!(false);file["digestVersion"]=json!("bad");
        assert!(stat_item(&file,"peer").is_err());
        file.as_object_mut().unwrap().remove("digestVersion");
        assert!(stat_item(&file,"peer").unwrap().get("digestVersion").is_none());
    }

    #[test]
    fn thumbnail_bounds_and_capability() {
        let req = json!({"op":"thumbnail","id":"file","edge":128,"version":"a".repeat(64)});
        assert!(valid(&req));
        for edge in [0, 129, 1024] {
            let mut wrong = req.clone();
            wrong["edge"] = json!(edge);
            assert!(!valid(&wrong));
        }
        let mut wrong = req.clone();
        wrong["version"] = json!("../file");
        assert!(!valid(&wrong));
        assert!(thumbnail_reply(&json!({"version":req["version"],"png":"00"}), &req).is_err());
        assert!(thumbnail_reply(&json!({"version":"b".repeat(64),"png":"00"}), &req).is_err());
        let png=thumbnail_reply(&json!({"version":req["version"],"png":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC"}), &req).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert!(thumbnail_reply(&json!({"version":req["version"],"png":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAAAXpUWHR4Rg2tcgAAAAxJREFUeJxj+M/AAAADAQEAyf6S7wAAAABJRU5ErkJggg=="}), &req).is_err());
        assert_eq!(thumbnail_reply(&json!({"error":"thumbnail_host_broker_pin"}), &req), Err("thumbnail_host_broker_pin"));
        assert_eq!(thumbnail_reply(&json!({"error":"untrusted/path/or/id"}), &req), Err("thumbnail_host_unclassified"));
        assert_eq!(thumbnail_reply(&V::Null, &req), Err("thumbnail_host_unclassified"));
        assert_eq!(thumbnail_reply(&json!({"version":req["version"],"png":"0000"}), &req), Err("thumbnail_response_dimensions"));
        let file = json!({"id":"file","name":"image.png","mime":"image/png","size":10,
            "thumbnailVersion":"a".repeat(64)});
        assert_eq!(
            item(&file, "peer", false).unwrap()["thumbnailVersion"],
            req["version"]
        );
        let mut legacy = file;
        legacy.as_object_mut().unwrap().remove("thumbnailVersion");
        assert!(
            item(&legacy, "peer", false)
                .unwrap()
                .get("thumbnailVersion")
                .is_none()
        );
    }

    #[test]
    fn write_bounds() {
        let mut q = json!({"op":"write","id":"f","offset":0,"hex":"ab".repeat(BLOCK as usize)});
        assert!(valid(&q));
        for h in ["", "a", "zz", &"ab".repeat(BLOCK as usize + 1)] {
            q["hex"] = json!(h);
            assert!(!valid(&q));
        }
        q["hex"] = json!("00");
        q["offset"] = json!(i64::MAX);
        assert!(!valid(&q));
        assert!(!valid(&json!({"op":"truncate","id":"f","size":-1})));
    }

    #[test]
    fn handles_and_names() {
        for bad in ["", "..", "a/b", "a\\b", "a\n"] {
            assert!(!name(bad))
        }
        let mut q = json!({"op":"rename","id":"one.f","parent":"two.p","name":"ok"});
        assert!(localize(&mut q, "one").is_err());
        assert!(!valid(&json!({"op":"delete","id":"f","path":"other"})));
        assert!(!valid(
            &json!({"op":"create","id":"f","name":"a","mime":"bad"})
        ));
    }

    #[test]
    fn incomplete_frames_never_dispatch() {
        let mut f = Frame::default();
        assert!(f.push(&[0, 0, 0, 2, b'{']).unwrap().is_none());
        assert_eq!(f.push(b"}").unwrap(), Some(json!({})));
        assert!(Frame::default().push(&[0xff; 4]).is_err());
        assert!(Frame::default().push(&[0, 0, 0, 2, b'{', b'}', 0]).is_err());
    }
}

#[allow(dead_code)]
fn main() { run_cli(std::env::args().skip(1).collect()); }
