// SPDX-License-Identifier: MIT
//! Folder request DTO and original mysync.files.v1 peer-frame validation.
//! Existing first-party helper rules extracted from 8b728bf, not a new
//! filesystem implementation. Only the typed provider actor may dispatch.
use serde::{Deserialize, Serialize};
use serde_json::{Value as V, json};
use std::io::{Read, Write};
type R<T> = Result<T, String>;
pub(super) const MAX: usize = 600_000;
pub(super) const DIR: &str = "vnd.android.document/directory";
pub(super) const BLOCK: u64 = 262144;
pub(super) const DIGEST_MAX: u64 = 256 * 1024 * 1024;
const THUMBNAIL_EDGE: u64 = 128;
pub(super) const THUMBNAIL_MAX: usize = 96 * 1024;
fn thumbnail_version(v: &V) -> bool {
    v.as_str().is_some_and(|s| {
        s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}
pub(super) fn digest_reply(result: &V, q: &V, remote_id: &str) -> R<V> {
    if result.as_object().is_some_and(|o| o.len() == 4)
        && result["id"] == q["id"]
        && result["size"] == q["size"]
        && result["version"] == q["version"]
        && thumbnail_version(&result["sha256"])
    {
        Ok(
            json!({"id":remote_id,"size":result["size"],"version":result["version"],
            "sha256":result["sha256"]}),
        )
    } else {
        Err("invalid digest receipt".into())
    }
}
pub(super) fn thumbnail_reply(result: &V, q: &V) -> Result<Vec<u8>, &'static str> {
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
    let png = result["png"]
        .as_str()
        .ok_or("thumbnail_host_unclassified")?;
    if result["version"] != q["version"]
        || png.len() > THUMBNAIL_MAX.div_ceil(3) * 4
        || png.len() % 4 != 0
    {
        return Err("thumbnail_response_version_or_encoding");
    }
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(png)
        .map_err(|_| "thumbnail_response_encoding")?;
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
pub(super) fn valid(q: &V) -> bool {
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
pub(super) struct Frame(Vec<u8>);
impl Frame {
    pub(super) fn push(&mut self, data: &[u8]) -> R<Option<V>> {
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
        Ok(Some(
            serde_json::from_slice(&self.0[4..]).map_err(|e| e.to_string())?,
        ))
    }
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

pub(super) fn mount_reply(value: &V, prefix: &str) -> R<V> {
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

pub(super) fn item(v: &V, prefix: &str, root: bool) -> R<V> {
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
pub(super) fn stat_item(v: &V, prefix: &str) -> R<V> {
    let mut out = item(v, prefix, true)?;
    if let Some(version) = v.get("digestVersion") {
        if v["mime"] == DIR
            || v["trashed"] == true
            || !thumbnail_version(version)
            || !v["size"].as_u64().is_some_and(|s| s <= DIGEST_MAX)
        {
            return Err("invalid digest capability".into());
        }
        out["digestVersion"] = version.clone();
    }
    Ok(out)
}
pub(super) fn localize(q: &mut V, prefix: &str) -> R<()> {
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

// Exact local DTO. The local typed mode carries write bytes separately;
// only the existing peer frame uses hex. Unknown or duplicate fields fail
// serde before any route or filesystem effect can be admitted.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Query {
    Roots,
    List {
        id: String,
    },
    Stat {
        id: String,
    },
    Read {
        id: String,
        offset: u64,
        length: u64,
    },
    Create {
        id: String,
        name: String,
        mime: String,
    },
    Rename {
        id: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent: Option<String>,
    },
    Truncate {
        id: String,
        size: u64,
    },
    Write {
        id: String,
        offset: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hex: Option<String>,
    },
    Delete {
        id: String,
    },
    Trash {
        id: String,
    },
    Restore {
        id: String,
    },
    Mount {
        id: String,
    },
    Unmount {
        id: String,
    },
    Thumbnail {
        id: String,
        edge: u64,
        version: String,
    },
    Digest {
        id: String,
        size: u64,
        version: String,
    },
}

fn decode_query(bytes: &[u8]) -> R<Query> {
    serde_json::from_slice(bytes).map_err(|_| "Invalid typed folder request".into())
}

/// Framing for the local typed API only. Metadata and raw data have separate
/// bounds. An incomplete frame never admits an operation.
pub(super) struct LocalFrame {
    pub(super) metadata: Vec<u8>,
    pub(super) raw: Vec<u8>,
}
fn read_count(input: &mut impl Read, first: bool) -> R<Option<u32>> {
    let mut prefix = [0u8; 4];
    let mut first_byte = [0u8; 1];
    loop {
        match input.read(&mut first_byte) {
            Ok(0) if first => return Ok(None),
            Ok(0) => return Err("Incomplete typed folder frame".into()),
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err("Incomplete typed folder frame".into()),
        }
    }
    prefix[0] = first_byte[0];
    input
        .read_exact(&mut prefix[1..])
        .map_err(|_| "Incomplete typed folder frame")?;
    Ok(Some(u32::from_be_bytes(prefix)))
}
pub(super) fn read_local(input: &mut impl Read) -> R<Option<LocalFrame>> {
    let Some(count) = read_count(input, true)? else {
        return Ok(None);
    };
    if count == 0 || count as usize > MAX {
        return Err("Folder metadata bound".into());
    }
    let mut metadata = vec![0; count as usize];
    input
        .read_exact(&mut metadata)
        .map_err(|_| "Incomplete typed folder metadata")?;
    let raw_count = read_count(input, false)?.ok_or("Incomplete typed folder payload")?;
    if raw_count as u64 > BLOCK {
        return Err("Folder raw payload bound".into());
    }
    let mut raw = vec![0; raw_count as usize];
    input
        .read_exact(&mut raw)
        .map_err(|_| "Incomplete typed folder payload")?;
    Ok(Some(LocalFrame { metadata, raw }))
}
pub(super) fn write_local(output: &mut impl Write, metadata: &V, raw: &[u8]) -> R<()> {
    let bytes = serde_json::to_vec(metadata).map_err(|_| "Invalid typed folder response")?;
    if bytes.is_empty() || bytes.len() > MAX || raw.len() as u64 > BLOCK {
        return Err("Folder reply bound".into());
    }
    output
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .and_then(|_| output.write_all(&bytes))
        .and_then(|_| output.write_all(&(raw.len() as u32).to_be_bytes()))
        .and_then(|_| output.write_all(raw))
        .and_then(|_| output.flush())
        .map_err(|_| "Typed folder response unavailable".into())
}
pub(super) fn peer_frame(value: &V) -> R<Vec<u8>> {
    let mut bytes = vec![0; 4];
    serde_json::to_writer(&mut bytes, value).map_err(|_| "Invalid folder peer frame")?;
    let len = bytes.len() - 4;
    if !(1..=MAX).contains(&len) {
        return Err("Folder peer frame bound".into());
    }
    bytes[..4].copy_from_slice(&(len as u32).to_be_bytes());
    Ok(bytes)
}

/// Admit only a full typed local frame. Caller-supplied hex is never
/// accepted locally; opaque raw bytes are converted exactly once for the
/// currently supported peer format.
pub(super) fn local_query(frame: LocalFrame) -> R<V> {
    let mut q = decode_query(&frame.metadata)?;
    match &mut q {
        Query::Write { hex, .. } => {
            // Option's null and absent forms deserialize identically; local
            // raw writes must reject even an explicitly null hex member.
            let has_hex = serde_json::from_slice::<V>(&frame.metadata)
                .map_err(|_| "Invalid typed folder request")?
                .get("hex")
                .is_some();
            if has_hex || hex.is_some() || frame.raw.is_empty() || frame.raw.len() as u64 > BLOCK {
                return Err("Invalid typed raw folder write".into());
            }
            *hex = Some(::hex::encode(frame.raw));
        }
        _ if !frame.raw.is_empty() => return Err("Unexpected folder raw payload".into()),
        _ => {}
    }
    serde_json::to_value(q).map_err(|_| "Invalid typed folder request".into())
}

/// Original host frame needs strict DTO shape as well as the original
/// localized peer query validation. No raw path or extra operation accepted.
pub(super) fn host_query(value: V) -> R<(V, Vec<u8>)> {
    if !valid(&value) {
        return Err("Invalid folder peer request".into());
    }
    let mut q: Query = serde_json::from_value(value).map_err(|_| "Invalid folder peer request")?;
    let raw = match &mut q {
        Query::Write { hex, .. } => ::hex::decode(hex.take().ok_or("Missing write payload")?)
            .map_err(|_| "Invalid write payload")?,
        _ => Vec::new(),
    };
    let q = serde_json::to_value(q).map_err(|_| "Invalid folder host request")?;
    Ok((q, raw))
}
pub(super) struct Routed {
    pub(super) device: String,
    pub(super) prefix: String,
    pub(super) peer_query: V,
    pub(super) outer_id: String,
}
pub(super) enum Selection {
    Reply(V),
    Request(Routed),
}
/// The selector is a presentation receipt, never a grant. The authenticated
/// live roster is supplied by Provider under the original account lock.
pub(super) fn select(mut q: V, account: &str, devices: &[V]) -> R<Selection> {
    if q["op"] == "roots" && valid(&q) {
        return Ok(Selection::Reply(V::Array(devices.to_vec())));
    }
    let outer_id = q["id"]
        .as_str()
        .ok_or("Missing folder identity")?
        .to_owned();
    let prefix = outer_id
        .split_once('.')
        .map_or(outer_id.as_str(), |p| p.0)
        .to_owned();
    let peer = devices
        .iter()
        .find(|d| d["id"] == prefix)
        .ok_or("Original linked device unavailable")?;
    let device = prefix
        .strip_prefix(account)
        .and_then(|s| s.strip_prefix('_'))
        .filter(|s| {
            s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
        .ok_or("Original linked device identity changed")?
        .to_owned();
    if prefix == outer_id && q.as_object().is_some_and(|o| o.len() == 2) {
        match q["op"].as_str() {
            Some("stat") => return Ok(Selection::Reply(peer.clone())),
            Some("list") => q = json!({"op":"roots"}),
            _ => return Err("Linked device selector is not a writable item".into()),
        }
    } else {
        localize(&mut q, &prefix)?;
    }
    Ok(Selection::Request(Routed {
        device,
        prefix,
        peer_query: q,
        outer_id,
    }))
}

pub(super) fn precise_error(value: &V) -> Option<String> {
    value["error"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control))
        .map(str::to_owned)
}
/// Check both the authenticated response and requested operation before
/// exposing a local result. A bad or truncated response is not success.
pub(super) fn checked_reply(result: V, request: &Routed) -> R<(V, Vec<u8>)> {
    let q = &request.peer_query;
    let op = q["op"].as_str().ok_or("Missing folder operation")?;
    if let Some(reason) = precise_error(&result) {
        if result["ok"] == false {
            return Ok((json!({"ok":false,"error":reason}), Vec::new()));
        }
        // The original host returns bounded errors without ok=false for
        // denied operations. Never report a mutation as successful.
        if result.as_object().is_some_and(|o| o.len() == 1) {
            return Err(reason);
        }
        if op != "thumbnail" {
            return Err("Invalid folder error receipt".into());
        }
    }
    let mut raw = Vec::new();
    let metadata = match op {
        "digest" => digest_reply(&result, q, &request.outer_id)?,
        "read" => {
            raw = ::hex::decode(result["hex"].as_str().ok_or("Missing read receipt")?)
                .map_err(|_| "Invalid read receipt")?;
            if raw.len() as u64 > q["length"].as_u64().ok_or("Missing read bound")? {
                return Err("Read receipt exceeds bound".into());
            }
            json!({"length":raw.len()})
        }
        "thumbnail" => {
            raw = thumbnail_reply(&result, q)?;
            json!({"version":q["version"],"length":raw.len()})
        }
        "list" | "roots" => {
            let rows = result.as_array().ok_or("Invalid folder listing")?;
            if rows.len() > 1024 {
                return Err("Folder listing exceeds bound".into());
            }
            V::Array(
                rows.iter()
                    .map(|r| item(r, &request.prefix, op == "roots"))
                    .collect::<R<_>>()?,
            )
        }
        "write"
            if result["written"].as_u64() == q["hex"].as_str().map(|s| (s.len() / 2) as u64) =>
        {
            json!({"written":result["written"]})
        }
        "delete" | "truncate" | "trash" | "restore" if result["ok"] == true => json!({"ok":true}),
        "mount" | "unmount" => mount_reply(&result, &request.prefix)?,
        "create" | "rename" => item(&result, &request.prefix, false)?,
        "stat" if result["id"] == q["id"] => stat_item(&result, &request.prefix)?,
        _ => return Err("Invalid folder operation receipt".into()),
    };
    Ok((metadata, raw))
}
/// The host reports raw bytes for read/thumbnail; only the original peer
/// wire uses hex/base64. Other replies must not carry arbitrary raw data.
pub(super) fn host_reply(q: &V, mut reply: V, raw: Vec<u8>) -> R<V> {
    if precise_error(&reply).is_some() {
        if !raw.is_empty() {
            return Err("Unexpected raw folder error".into());
        }
        return Ok(reply);
    }
    match q["op"].as_str() {
        Some("read") => {
            if reply.as_object().is_none_or(|o| o.len() != 1)
                || reply["length"].as_u64() != Some(raw.len() as u64)
                || raw.len() as u64 > q["length"].as_u64().ok_or("Missing read bound")?
            {
                return Err("Invalid local read receipt".into());
            }
            reply = json!({"hex": ::hex::encode(raw)});
        }
        Some("thumbnail") => {
            use base64::Engine;
            if reply.as_object().is_none_or(|o| o.len() != 2)
                || reply["version"] != q["version"]
                || reply["length"].as_u64() != Some(raw.len() as u64)
                || raw.len() > THUMBNAIL_MAX
            {
                return Err("Invalid local thumbnail receipt".into());
            }
            reply = json!({"version":q["version"],"png":base64::engine::general_purpose::STANDARD.encode(raw)});
            thumbnail_reply(&reply, q)?;
        }
        _ if !raw.is_empty() => return Err("Unexpected local folder raw payload".into()),
        _ => {}
    }
    // Reuse original peer response validation against this exact host
    // request, including write count, digest and bounded row shapes.
    let request = Routed {
        device: String::new(),
        prefix: "local".into(),
        peer_query: q.clone(),
        outer_id: q["id"].as_str().unwrap_or("").into(),
    };
    checked_reply(reply.clone(), &request)?;
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn local(meta: &str, raw: Vec<u8>) -> LocalFrame {
        LocalFrame {
            metadata: meta.as_bytes().to_vec(),
            raw,
        }
    }
    #[test]
    fn typed_frames_reject_raw_mismatch_extra_fields_and_partial() {
        let q = local_query(local(
            r#"{"op":"write","id":"a_b.x","offset":4}"#,
            vec![0, 255, 42],
        ))
        .unwrap();
        assert_eq!(q["hex"], "00ff2a");
        for input in [
            local(r#"{"op":"write","id":"x","offset":0,"hex":"ff"}"#, vec![1]),
            local(r#"{"op":"write","id":"x","offset":0,"hex":null}"#, vec![1]),
            local(
                r#"{"op":"read","id":"x","offset":0,"length":1,"extra":true}"#,
                vec![],
            ),
            local(
                r#"{"op":"read","id":"x","id":"y","offset":0,"length":1}"#,
                vec![],
            ),
            local(r#"{"op":"roots"}"#, vec![1]),
        ] {
            assert!(local_query(input).is_err());
        }
        let mut frame = Vec::new();
        write_local(&mut frame, &json!({"op":"roots"}), &[]).unwrap();
        assert!(read_local(&mut &frame[..frame.len() - 1]).is_err());
        assert_eq!(
            local_query(read_local(&mut frame.as_slice()).unwrap().unwrap()).unwrap(),
            json!({"op":"roots"})
        );
    }
    #[test]
    fn exact_peer_route_parent_write_and_digest() {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let prefix = format!("{a}_{b}");
        let roster = vec![json!({"id":prefix,"name":"duplicate"})];
        let Selection::Request(r) = select(
            json!({"op":"write","id":format!("{prefix}.file"),"offset":0,"hex":"00ff"}),
            &a,
            &roster,
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(r.device, b);
        assert_eq!(r.peer_query["id"], "file");
        assert!(checked_reply(json!({"written":1}), &r).is_err());
        assert_eq!(
            checked_reply(json!({"written":2}), &r).unwrap().0["written"],
            2
        );
        let (q, raw) = host_query(r.peer_query.clone()).unwrap();
        assert!(q.get("hex").is_none());
        assert_eq!(raw, [0, 255]);
        assert!(select(json!({"op":"rename","id":format!("{prefix}.file"),"name":"new","parent":format!("{a}_{}.p","c".repeat(64))}),&a,&roster).is_err());
        let v = "d".repeat(64);
        let Selection::Request(r) = select(
            json!({"op":"digest","id":format!("{prefix}.file"),"size":2,"version":v}),
            &a,
            &roster,
        )
        .unwrap() else {
            panic!()
        };
        assert!(
            checked_reply(
                json!({"id":"wrong","size":2,"version":v,"sha256":"e".repeat(64)}),
                &r
            )
            .is_err()
        );
    }
    #[test]
    fn raw_read_and_bounded_peer_frame() {
        let q = json!({"op":"read","id":"file","offset":0,"length":2});
        let r = Routed {
            device: "".into(),
            prefix: "x".into(),
            peer_query: q.clone(),
            outer_id: "".into(),
        };
        let p = host_reply(&q, json!({"length":2}), vec![0, 255]).unwrap();
        let (_, raw) = checked_reply(p, &r).unwrap();
        assert_eq!(raw, [0, 255]);
        assert!(host_reply(&q, json!({"length":3}), vec![1, 2, 3]).is_err());
        let frame = peer_frame(&q).unwrap();
        let mut accumulator = Frame::default();
        assert_eq!(accumulator.push(&frame[..3]).unwrap(), None);
        assert_eq!(accumulator.push(&frame[3..]).unwrap(), Some(q));
        assert!(accumulator.push(&[0]).is_err());
    }
}
