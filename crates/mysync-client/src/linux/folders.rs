// SPDX-License-Identifier: MIT
//! Fixed MyFM typed provider operations. No public role mode, app id,
//! endpoint URI, arbitrary Request or helper subprocess. Local raw buffers
//! are borrowed for writes and owned once by the reply.
use super::*;
use centeral_sdk::{
    live_folder as folder,
    live_folder_catalog::ReadSelection,
    live_folder_request::RequestOperation,
    protocol::{OwnAccountFolderContext, SessionOperationId},
    read_wake as wake,
};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::ops::Range;

const MODE_REQUEST: u8 = wire::FOLDER_REQUEST;
const MODE_HOST: u8 = wire::FOLDER_HOST;
const MODE_BROWSE: u8 = wire::REVIEWED_FOLDER;
const BLOCK: usize = 262144;
const META: usize = 600000;
const BROWSE_META: usize = 65536;
const FRAME_TIME: Duration = Duration::from_secs(20);

// Stable local API operation discriminants, not provider role modes.
#[repr(C)]
pub struct MysyncFolderQuery {
    pub kind: u32,
    pub id: MysyncSlice,
    pub name: MysyncSlice,
    pub mime: MysyncSlice,
    pub parent: MysyncSlice,
    pub version: MysyncSlice,
    pub offset: u64,
    pub length: u64,
    pub size: u64,
}
const ROOTS: u32 = 1;
const LIST: u32 = 2;
const STAT: u32 = 3;
const READ: u32 = 4;
const CREATE: u32 = 5;
const RENAME: u32 = 6;
const TRUNCATE: u32 = 7;
const WRITE: u32 = 8;
const DELETE: u32 = 9;
const TRASH: u32 = 10;
const RESTORE: u32 = 11;
const MOUNT: u32 = 12;
const UNMOUNT: u32 = 13;
const THUMBNAIL: u32 = 14;
const DIGEST: u32 = 15;
#[repr(C)]
pub struct MysyncFolderBrowseQuery {
    pub kind: u32,
    pub handle: MysyncSlice,
    pub cursor: MysyncSlice,
    pub offset: u64,
    pub length: u32,
}
const B_LIST: u32 = 1;
const B_STAT: u32 = 2;
const B_OPEN_COPY: u32 = 3;
const B_READ_COPY: u32 = 4;
const B_FINISH_COPY: u32 = 5;
const B_CLOSE_COPY: u32 = 6;

/// Exact typed response metadata, or result JSON range for mode8. Do not
/// decode+reserialize entire lists; raw data owns one received block.
pub struct MysyncFolderFrame {
    header: Vec<u8>,
    raw: Vec<u8>,
    body: Range<usize>,
}
impl MysyncFolderFrame {
    fn body(&self) -> &[u8] {
        &self.header[self.body.clone()]
    }
}
enum Header<'a> {
    Result {
        result: &'a RawValue,
    },
    Error {
        state: &'a str,
        error: String,
    },
    Claimed,
    Request {
        request_id: u64,
        operation: &'a RawValue,
    },
    Settled {
        request_id: u64,
        state: &'a str,
        error: Option<String>,
    },
    CatalogBegin {
        version: u16,
        account: &'a str,
        local_device: &'a str,
    },
    CatalogConnections {
        peers: &'a RawValue,
    },
    CatalogPage {
        roots: &'a RawValue,
    },
    CatalogEnd,
    WakeResult {request_id: &'a str, device_id: &'a str, state: wake::State, reason: wake::Reason},
    Opened {
        selection: &'a RawValue,
        operation: &'a RawValue,
        session: &'a str,
        guard: &'a RawValue,
    },
    Reply {
        request_id: u64,
        results: &'a RawValue,
    },
    Acknowledged {
        request_id: u64,
    },
    Closed {
        local_closed: bool,
        remote_settlement: &'a str,
    },
}
// serde's internally tagged enum buffers a generic Content value; that
// loses the JSON RawValue token and would allocate an entire listing.
// Read the exact known fields once directly from the original JSON map,
// borrowing each value token. Fixed field slots reject unknown, duplicate
// and extra fields (including explicit null), without a second tree or copy.
const FIELDS: [&str; 16] = [
    "kind",
    "result",
    "state",
    "error",
    "request_id",
    "operation",
    "version",
    "account",
    "local_device",
    "peers",
    "roots",
    "selection",
    "session",
    "guard",
    "results",
    "local_closed",
];
// Terminal settlement and explicit wake correlation fields have fixed slots.
struct Envelope<'a> {
    fields: [Option<&'a RawValue>; 19],
    count: usize,
}
impl<'de> Deserialize<'de> for Envelope<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct ReadFields;
        impl<'de> serde::de::Visitor<'de> for ReadFields {
            type Value = Envelope<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("exact MySync folder reply object")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                let mut fields = [None; 19];
                let mut count = 0;
                while let Some(key) = map.next_key::<&str>()? {
                    let i = if key == "remote_settlement" {
                        16
                    } else if key == "device_id" {
                        17
                    } else if key == "reason" {
                        18
                    } else {
                        FIELDS
                            .iter()
                            .position(|name| *name == key)
                            .ok_or_else(|| serde::de::Error::custom("unknown folder reply field"))?
                    };
                    if fields[i].is_some() {
                        return Err(serde::de::Error::custom("duplicate folder reply field"));
                    }
                    fields[i] = Some(map.next_value::<&RawValue>()?);
                    count += 1;
                }
                Ok(Envelope { fields, count })
            }
        }
        deserializer.deserialize_map(ReadFields)
    }
}
impl<'a> Envelope<'a> {
    fn raw(&self, index: usize) -> Result<&'a RawValue, Status> {
        self.fields[index].ok_or(Status::Unknown)
    }
    fn read<T: Deserialize<'a>>(&self, index: usize) -> Result<T, Status> {
        serde_json::from_str(self.raw(index)?.get()).map_err(|_| Status::Unknown)
    }
}
fn parse(frame: &MysyncFolderFrame) -> Result<Header<'_>, Status> {
    let f: Envelope<'_> = serde_json::from_slice(&frame.header).map_err(|_| Status::Unknown)?;
    let kind: &str = f.read(0)?;
    Ok(match (kind, f.count) {
        ("result", 2) => Header::Result { result: f.raw(1)? },
        ("error", 3) => Header::Error {
            state: f.read(2)?,
            error: f.read(3)?,
        },
        ("claimed", 1) => Header::Claimed,
        ("request", 3) => Header::Request {
            request_id: f.read(4)?,
            operation: f.raw(5)?,
        },
        ("settled", 3) => Header::Settled {
            request_id: f.read(4)?,
            state: f.read(2)?,
            error: None,
        },
        ("settled", 4) => Header::Settled {
            request_id: f.read(4)?,
            state: f.read(2)?,
            error: Some(f.read(3)?),
        },
        ("catalog_begin", 4) => Header::CatalogBegin {
            version: f.read(6)?,
            account: f.read(7)?,
            local_device: f.read(8)?,
        },
        ("catalog_connections", 2) => Header::CatalogConnections { peers: f.raw(9)? },
        ("catalog_page", 2) => Header::CatalogPage { roots: f.raw(10)? },
        ("catalog_end", 1) => Header::CatalogEnd,
        ("wake_result",5)=>Header::WakeResult{request_id:f.read(4)?,device_id:f.read(17)?,state:f.read(2)?,reason:f.read(18)?},
        ("opened", 5) => Header::Opened {
            selection: f.raw(11)?,
            operation: f.raw(5)?,
            session: f.read(12)?,
            guard: f.raw(13)?,
        },
        ("reply", 3) => Header::Reply {
            request_id: f.read(4)?,
            results: f.raw(14)?,
        },
        ("acknowledged", 2) => Header::Acknowledged {
            request_id: f.read(4)?,
        },
        ("closed", 3) => Header::Closed {
            local_closed: f.read(15)?,
            remote_settlement: f.read(16)?,
        },
        _ => return Err(Status::Unknown),
    })
}
fn bounded_error(s: &str) -> bool {
    !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control)
}
fn status_error(state: &str, error: &str) -> Result<Status, Status> {
    if !bounded_error(error) {
        return Err(Status::Unknown);
    }
    match state {
        "refused" => Ok(Status::Rejected),
        "unknown" => Ok(Status::Unknown),
        _ => Err(Status::Unknown),
    }
}
fn write_frame(
    stream: &mut DeadlineStream,
    meta: &[u8],
    raw: &[u8],
    limit: usize,
) -> Result<(), Status> {
    if meta.is_empty() || meta.len() > limit || raw.len() > BLOCK {
        return Err(Status::Invalid);
    }
    stream
        .write_all(&(meta.len() as u32).to_be_bytes())
        .and_then(|_| stream.write_all(meta))
        .and_then(|_| stream.write_all(&(raw.len() as u32).to_be_bytes()))
        .and_then(|_| stream.write_all(raw))
        .and_then(|_| stream.flush())
        .map_err(|_| Status::Unknown)
}
fn read_frame(
    stream: &mut DeadlineStream,
    limit: usize,
    idle: bool,
) -> Result<MysyncFolderFrame, Status> {
    let mut prefix = [0u8; 4];
    stream
        .read_exact(&mut prefix[..1])
        .map_err(|_| Status::Unknown)?;
    // Retained host idle wait is unbounded only until the first actual byte.
    if idle {
        stream.set_deadline(Some(Instant::now() + FRAME_TIME));
    }
    stream
        .read_exact(&mut prefix[1..])
        .map_err(|_| Status::Unknown)?;
    let len = u32::from_be_bytes(prefix) as usize;
    if len == 0 || len > limit {
        return Err(Status::Unknown);
    }
    let mut header = vec![0; len];
    stream
        .read_exact(&mut header)
        .and_then(|_| stream.read_exact(&mut prefix))
        .map_err(|_| Status::Unknown)?;
    let count = u32::from_be_bytes(prefix) as usize;
    if count > BLOCK {
        return Err(Status::Unknown);
    }
    let mut raw = vec![0; count];
    stream.read_exact(&mut raw).map_err(|_| Status::Unknown)?;
    let frame = MysyncFolderFrame {
        header,
        raw,
        body: 0..len,
    };
    Ok(frame)
}
fn eof(stream: &mut DeadlineStream, call: &Call<'_>) -> Result<(), Status> {
    let mut b = [0];
    if matches!(stream.read(&mut b), Ok(0)) && call.check().is_ok() {
        Ok(())
    } else {
        Err(Status::Unknown)
    }
}
fn metadata(value: &Value, limit: usize) -> Result<Vec<u8>, Status> {
    let v = serde_json::to_vec(value).map_err(|_| Status::Invalid)?;
    if v.is_empty() || v.len() > limit {
        Err(Status::Invalid)
    } else {
        Ok(v)
    }
}
unsafe fn optional_text<'a>(value: MysyncSlice, max: usize) -> Result<Option<&'a str>, Status> {
    if value.len == 0 && value.data.is_null() {
        Ok(None)
    } else {
        unsafe { text(value, max) }.map(Some)
    }
}
fn name(s: &str) -> bool {
    !matches!(s, "" | "." | "..") && !s.contains(['/', '\\']) && !s.chars().any(char::is_control)
}
fn mime(s: &str) -> bool {
    s.split_once('/')
        .is_some_and(|(a, b)| !a.is_empty() && !b.is_empty() && !b.contains('/'))
        && s.bytes().all(|b| b.is_ascii_graphic())
}
fn outer_id(s: &str, account: &str, root_allowed: bool) -> bool {
    let (prefix, item) = s.split_once('.').map_or((s, None), |(p, i)| (p, Some(i)));
    let Some((a, d)) = prefix.split_once('_') else {
        return false;
    };
    a == account
        && valid_id(a)
        && valid_id(d)
        && match item {
            None => root_allowed,
            Some(i) => folder::valid_id(i),
        }
}
unsafe fn broad_metadata(
    q: &MysyncFolderQuery,
    account: &str,
    raw: &[u8],
) -> Result<Vec<u8>, Status> {
    let id = unsafe { optional_text(q.id, 258) }?;
    let n = unsafe { optional_text(q.name, 255) }?;
    let m = unsafe { optional_text(q.mime, 255) }?;
    let parent = unsafe { optional_text(q.parent, 258) }?;
    let version = unsafe { optional_text(q.version, 64) }?;
    if q.kind == ROOTS {
        if id.is_some()
            || n.is_some()
            || m.is_some()
            || parent.is_some()
            || version.is_some()
            || q.offset != 0
            || q.length != 0
            || q.size != 0
            || !raw.is_empty()
        {
            return Err(Status::Invalid);
        }
        return metadata(&json!({"op":"roots"}), META);
    }
    let id = id
        .filter(|s| outer_id(s, account, matches!(q.kind, LIST | STAT)))
        .ok_or(Status::Invalid)?;
    let mut value = json!({"id":id});
    let op = match q.kind {
        LIST | STAT | DELETE | TRASH | RESTORE | MOUNT | UNMOUNT => {
            if n.is_some()
                || m.is_some()
                || parent.is_some()
                || version.is_some()
                || q.offset != 0
                || q.length != 0
                || q.size != 0
                || !raw.is_empty()
            {
                return Err(Status::Invalid);
            }
            match q.kind {
                LIST => "list",
                STAT => "stat",
                DELETE => "delete",
                TRASH => "trash",
                RESTORE => "restore",
                MOUNT => "mount",
                _ => "unmount",
            }
        }
        READ | WRITE => {
            if n.is_some() || m.is_some() || parent.is_some() || version.is_some() || q.size != 0 {
                return Err(Status::Invalid);
            }
            let len = if q.kind == READ {
                if !raw.is_empty() {
                    return Err(Status::Invalid);
                }
                q.length
            } else {
                if q.length != 0 {
                    return Err(Status::Invalid);
                }
                raw.len() as u64
            };
            if !(1..=BLOCK as u64).contains(&len) || q.offset > i64::MAX as u64 - len {
                return Err(Status::Invalid);
            }
            value["offset"] = json!(q.offset);
            if q.kind == READ {
                value["length"] = json!(len);
                "read"
            } else {
                "write"
            }
        }
        CREATE | RENAME => {
            let n = n.filter(|s| name(s)).ok_or(Status::Invalid)?;
            if version.is_some() || q.offset != 0 || q.length != 0 || q.size != 0 || !raw.is_empty()
            {
                return Err(Status::Invalid);
            }
            value["name"] = json!(n);
            if q.kind == CREATE {
                if parent.is_some() {
                    return Err(Status::Invalid);
                }
                value["mime"] = json!(m.filter(|s| mime(s)).ok_or(Status::Invalid)?);
                "create"
            } else {
                if m.is_some() {
                    return Err(Status::Invalid);
                }
                if let Some(p) = parent {
                    if !outer_id(p, account, false)
                        || p.split_once('.').map(|s| s.0) != id.split_once('.').map(|s| s.0)
                    {
                        return Err(Status::Invalid);
                    }
                    value["parent"] = json!(p);
                }
                "rename"
            }
        }
        TRUNCATE | DIGEST | THUMBNAIL => {
            if n.is_some()
                || m.is_some()
                || parent.is_some()
                || q.offset != 0
                || q.length != 0
                || !raw.is_empty()
            {
                return Err(Status::Invalid);
            }
            match q.kind {
                TRUNCATE => {
                    if version.is_some() || q.size > i64::MAX as u64 {
                        return Err(Status::Invalid);
                    }
                    value["size"] = json!(q.size);
                    "truncate"
                }
                DIGEST => {
                    if q.size > 256 * 1024 * 1024 {
                        return Err(Status::Invalid);
                    }
                    value["size"] = json!(q.size);
                    value["version"] =
                        json!(version.filter(|v| valid_id(v)).ok_or(Status::Invalid)?);
                    "digest"
                }
                _ => {
                    if q.size != 0 {
                        return Err(Status::Invalid);
                    }
                    value["edge"] = json!(128);
                    value["version"] =
                        json!(version.filter(|v| valid_id(v)).ok_or(Status::Invalid)?);
                    "thumbnail"
                }
            }
        }
        _ => return Err(Status::Invalid),
    };
    value["op"] = json!(op);
    metadata(&value, META)
}
fn one(
    client: &MysyncClient,
    call: &Call<'_>,
    query: &[u8],
    raw: &[u8],
) -> Result<(Status, MysyncFolderFrame), Status> {
    let mut stream = confirmed_session(client, call, MODE_REQUEST)?;
    call.check()?;
    write_frame(&mut stream, query, raw, META)?;
    stream
        .stream
        .shutdown(std::net::Shutdown::Write)
        .map_err(|_| Status::Unknown)?;
    let mut frame = read_frame(&mut stream, META, false)?;
    eof(&mut stream, call)?;
    let status = match parse(&frame)? {
        Header::Result { result } => {
            let part = result.get();
            let start = (part.as_ptr() as usize)
                .checked_sub(frame.header.as_ptr() as usize)
                .ok_or(Status::Unknown)?;
            let end = start
                .checked_add(part.len())
                .filter(|n| *n <= frame.header.len())
                .ok_or(Status::Unknown)?;
            frame.body = start..end;
            Status::Ok
        }
        Header::Error { state, error } if frame.raw.is_empty() => status_error(state, &error)?,
        _ => return Err(Status::Unknown),
    };
    Ok((status, frame))
}
unsafe fn publish(
    out: *mut *mut MysyncFolderFrame,
    result: Result<(Status, MysyncFolderFrame), Status>,
) -> Status {
    match result {
        Ok((status, frame)) => {
            unsafe {
                *out = Box::into_raw(Box::new(frame));
            }
            status
        }
        Err(status) => status,
    }
}
unsafe fn init_out<T>(out: *mut *mut T) -> Result<(), Status> {
    if out.is_null() {
        return Err(Status::Invalid);
    }
    unsafe {
        *out = ptr::null_mut();
    }
    Ok(())
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_folder_request(
    client: *const MysyncClient,
    cancel: *mut MysyncCancel,
    query: *const MysyncFolderQuery,
    raw: MysyncSlice,
    out: *mut *mut MysyncFolderFrame,
) -> i32 {
    ffi(|| {
        if unsafe { init_out(out) }.is_err() {
            return Status::Invalid;
        }
        let Some(client) = (unsafe { client.as_ref() }) else {
            return Status::Invalid;
        };
        let Some(query) = (unsafe { query.as_ref() }) else {
            return Status::Invalid;
        };
        let raw = match unsafe { slice(raw, BLOCK) } {
            Ok(raw) => raw,
            Err(status) => return status,
        };
        let meta = match unsafe { broad_metadata(query, &client.identity.account, raw) } {
            Ok(meta) => meta,
            Err(status) => return status,
        };
        let call = match Call::new(unsafe { cancel.as_ref() }) {
            Ok(call) => call,
            Err(status) => return status,
        };
        unsafe { publish(out, one(client, &call, &meta, raw)) }
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_folder_frame_header(
    frame: *const MysyncFolderFrame,
) -> MysyncSlice {
    match unsafe { frame.as_ref() } {
        Some(frame) => {
            let b = frame.body();
            MysyncSlice {
                data: b.as_ptr(),
                len: b.len(),
            }
        }
        None => MysyncSlice {
            data: ptr::null(),
            len: 0,
        },
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_folder_frame_raw(
    frame: *const MysyncFolderFrame,
) -> MysyncSlice {
    match unsafe { frame.as_ref() } {
        Some(frame) if !frame.raw.is_empty() => MysyncSlice {
            data: frame.raw.as_ptr(),
            len: frame.raw.len(),
        },
        _ => MysyncSlice {
            data: ptr::null(),
            len: 0,
        },
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_folder_frame_free(frame: *mut MysyncFolderFrame) {
    if !frame.is_null() {
        drop(unsafe { Box::from_raw(frame) });
    }
}

fn actor_lock<T>(state: &Mutex<T>) -> Result<std::sync::MutexGuard<'_, T>, Status> {
    state.try_lock().map_err(|error| match error {
        std::sync::TryLockError::WouldBlock => Status::Busy,
        std::sync::TryLockError::Poisoned(_) => Status::Internal,
    })
}
fn terminal_error(frame: &MysyncFolderFrame) -> Result<Option<Status>, Status> {
    match parse(frame)? {
        Header::Error { state, error } if frame.raw.is_empty() => {
            Ok(Some(status_error(state, &error)?))
        }
        Header::Error { .. } => Err(Status::Unknown),
        _ => Ok(None),
    }
}
fn retained_start(
    client: &MysyncClient,
    call: &Call<'_>,
    mode: u8,
) -> Result<DeadlineStream, Status> {
    confirmed_session(client, call, mode)
}
struct HostState {
    next: u64,
    pending: Option<(u64, String)>,
}
pub struct MysyncFolderHost {
    session: RetainedSession,
    state: Mutex<HostState>,
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_folder_host_open(
    client: *const MysyncClient,
    cancel: *mut MysyncCancel,
    out: *mut *mut MysyncFolderHost,
    error: *mut *mut MysyncFolderFrame,
) -> i32 {
    ffi(|| {
        if unsafe { init_out(out) }.is_err() || unsafe { init_out(error) }.is_err() {
            return Status::Invalid;
        }
        let Some(client) = (unsafe { client.as_ref() }) else {
            return Status::Invalid;
        };
        let result = (|| {
            let call = Call::new(unsafe { cancel.as_ref() })?;
            let mut stream = retained_start(client, &call, MODE_HOST)?;
            let frame = read_frame(&mut stream, META, false)?;
            if let Some(status) = terminal_error(&frame)? {
                eof(&mut stream, &call)?;
                unsafe {
                    *error = Box::into_raw(Box::new(frame));
                }
                return Err(status);
            }
            if !frame.raw.is_empty()
                || !matches!(parse(&frame)?, Header::Claimed)
                || call.check().is_err()
            {
                return Err(Status::Unknown);
            }
            let session = RetainedSession::new(client, stream)?;
            Ok(MysyncFolderHost {
                session,
                state: Mutex::new(HostState {
                    next: 1,
                    pending: None,
                }),
            })
        })();
        match result {
            Ok(host) => {
                unsafe {
                    *out = Box::into_raw(Box::new(host));
                }
                Status::Ok
            }
            Err(status) => status,
        }
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_folder_host_next(
    host: *const MysyncFolderHost,
    cancel: *mut MysyncCancel,
    out: *mut *mut MysyncFolderFrame,
) -> i32 {
    ffi(|| {
        if unsafe { init_out(out) }.is_err() {
            return Status::Invalid;
        }
        let Some(host) = (unsafe { host.as_ref() }) else {
            return Status::Invalid;
        };
        let mut state = match actor_lock(&host.state) {
            Ok(v) => v,
            Err(s) => return s,
        };
        if state.pending.is_some() {
            return Status::Busy;
        }
        let result = host
            .session
            .with_command(unsafe { cancel.as_ref() }, None, |stream, call| {
                let work = (|| {
                    let frame = read_frame(stream, META, true)?;
                    if let Some(status) = terminal_error(&frame)? {
                        eof(stream, call)?;
                        return Ok((status, frame, None));
                    }
                    let Header::Request {
                        request_id,
                        operation,
                    } = parse(&frame)?
                    else {
                        return Err(Status::Unknown);
                    };
                    if request_id != state.next || request_id == u64::MAX || call.check().is_err() {
                        return Err(Status::Unknown);
                    }
                    // Provider has already validated exact existing peer DTO.
                    // Check the operation/raw shape at the shared API boundary,
                    // then expose only this original bounded host request.
                    let op: Value =
                        serde_json::from_str(operation.get()).map_err(|_| Status::Unknown)?;
                    let kind = op["op"].as_str().ok_or(Status::Unknown)?;
                    if !matches!(
                        kind,
                        "roots"
                            | "list"
                            | "stat"
                            | "read"
                            | "write"
                            | "create"
                            | "rename"
                            | "truncate"
                            | "delete"
                            | "trash"
                            | "restore"
                            | "mount"
                            | "unmount"
                            | "thumbnail"
                            | "digest"
                    ) || ((kind == "write") != (!frame.raw.is_empty()))
                        || op.get("hex").is_some()
                    {
                        return Err(Status::Unknown);
                    }
                    let kind = kind.to_owned();
                    Ok((Status::Ok, frame, Some((request_id, kind))))
                })();
                match work {
                    Ok((status, frame, pending)) => {
                        // The host has not received any request to execute until
                        // this boundary. A locally cancelled receive therefore
                        // has a precise result; do not publish a pending effect.
                        if let Err(cancelled) = call.check() {
                            return (Err(cancelled), false);
                        }
                        let keep = pending.is_some();
                        if let Some((id, kind)) = pending {
                            state.next = id + 1;
                            state.pending = Some((id, kind));
                        }
                        (Ok((status, frame)), keep)
                    }
                    // An interrupted idle or partial inbound frame has never
                    // been exposed to the filesystem owner. The original
                    // transport must retire, but its caller's cancellation
                    // is definitive. Host reply and broad mutation paths
                    // independently preserve Unknown after possible effects.
                    Err(status) => (Err(call.check().err().unwrap_or(status)), false),
                }
            });
        unsafe { publish(out, result) }
    })
}
#[derive(serde::Serialize)]
struct HostReply<'a> {
    kind: &'static str,
    request_id: u64,
    result: &'a RawValue,
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_folder_host_reply(
    host: *const MysyncFolderHost,
    cancel: *mut MysyncCancel,
    id: u64,
    result: MysyncSlice,
    raw: MysyncSlice,
    out: *mut *mut MysyncFolderFrame,
) -> i32 {
    ffi(|| {
        if unsafe { init_out(out) }.is_err() {
            return Status::Invalid;
        }
        let Some(host) = (unsafe { host.as_ref() }) else {
            return Status::Invalid;
        };
        let result = match unsafe { slice(result, META) } {
            Ok(v) => v,
            Err(s) => return s,
        };
        let raw = match unsafe { slice(raw, BLOCK) } {
            Ok(v) => v,
            Err(s) => return s,
        };
        let mut state = match actor_lock(&host.state) {
            Ok(v) => v,
            Err(s) => return s,
        };
        let Some((expected, kind)) = state.pending.as_ref() else {
            return Status::Invalid;
        };
        if id != *expected || (!raw.is_empty() && !matches!(kind.as_str(), "read" | "thumbnail")) {
            return Status::Invalid;
        }
        let original: &RawValue = match serde_json::from_slice(result) {
            Ok(v) => v,
            Err(_) => return Status::Invalid,
        };
        let meta = match serde_json::to_vec(&HostReply {
            kind: "reply",
            request_id: id,
            result: original,
        }) {
            Ok(v) if v.len() <= META => v,
            _ => return Status::Invalid,
        };
        let response = host.session.with_command(
            unsafe { cancel.as_ref() },
            Some(FRAME_TIME),
            |stream, call| {
                let work = (|| {
                    call.check()?;
                    write_frame(stream, &meta, raw, META)?;
                    let frame = read_frame(stream, META, false)?;
                    if !frame.raw.is_empty() || call.check().is_err() {
                        return Err(Status::Unknown);
                    }
                    let Header::Settled {
                        request_id,
                        state: status,
                        error,
                    } = parse(&frame)?
                    else {
                        return Err(Status::Unknown);
                    };
                    if request_id != id {
                        return Err(Status::Unknown);
                    }
                    let status = match (status, error) {
                        ("sent", None) => Status::Ok,
                        ("unknown", Some(e)) if bounded_error(&e) => Status::Unknown,
                        _ => return Err(Status::Unknown),
                    };
                    Ok((status, frame))
                })();
                match work {
                    Ok(v) => {
                        state.pending = None;
                        (Ok(v), true)
                    }
                    Err(status) => (Err(status), false),
                }
            },
        );
        unsafe { publish(out, response) }
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_folder_host_free(host: *mut MysyncFolderHost) {
    if !host.is_null() {
        drop(unsafe { Box::from_raw(host) });
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BrowsePhase {
    Catalog,
    Idle,
    Open,
    Retired,
}
struct BrowseState {
    phase: BrowsePhase,
    next: u64,
    pending: Option<u64>,
}
pub struct MysyncFolderBrowse {
    session: RetainedSession,
    state: Mutex<BrowseState>,
    account: String,
    local: String,
    version:u16,
}
fn browse_begin(
    stream: &mut DeadlineStream,
    account: &str,
    local: &str,
    version:u16,
    call: &Call<'_>,
) -> Result<MysyncFolderFrame, Status> {
    call.check()?;
    write_frame(
        stream,
        match version {1=>br#"{"kind":"catalog","version":1}"#.as_slice(),2=>br#"{"kind":"catalog","version":2,"reasons":true}"#.as_slice(),_=>return Err(Status::Invalid)},
        &[],
        BROWSE_META,
    )?;
    let frame = read_frame(stream, BROWSE_META, false)?;
    if !frame.raw.is_empty() || call.check().is_err() {
        return Err(Status::Unknown);
    }
    match parse(&frame)? {
        Header::CatalogBegin {
            version: actual,
            account: a,
            local_device: l,
        } if actual==version && a == account && l == local => Ok(frame),
        _ => Err(Status::AccountChanged),
    }
}
unsafe fn browse_open_version(version:u16,
    client: *const MysyncClient,
    cancel: *mut MysyncCancel,
    out: *mut *mut MysyncFolderBrowse,
    begin: *mut *mut MysyncFolderFrame,
) -> i32 {
    ffi(|| {
        if unsafe { init_out(out) }.is_err() || unsafe { init_out(begin) }.is_err() {
            return Status::Invalid;
        }
        let Some(client) = (unsafe { client.as_ref() }) else {
            return Status::Invalid;
        };
        let result = (|| {
            let call = Call::new(unsafe { cancel.as_ref() })?;
            let mut stream = retained_start(client, &call, MODE_BROWSE)?;
            let frame = browse_begin(
                &mut stream,
                &client.identity.account,
                &client.identity.local_device,
                version,
                &call,
            )?;
            let session = RetainedSession::new(client, stream)?;
            Ok((
                MysyncFolderBrowse {
                    session,
                    state: Mutex::new(BrowseState {
                        phase: BrowsePhase::Catalog,
                        next: 1,
                        pending: None,
                    }),
                    account: client.identity.account.clone(),
                    local: client.identity.local_device.clone(),
                    version,
                },
                frame,
            ))
        })();
        match result {
            Ok((browse, frame)) => {
                unsafe {
                    *out = Box::into_raw(Box::new(browse));
                    *begin = Box::into_raw(Box::new(frame));
                }
                Status::Ok
            }
            Err(s) => s,
        }
    })
}
/// Exact independent reviewed catalog v1; no wake fallback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_folder_browse_open(
    client:*const MysyncClient,cancel:*mut MysyncCancel,
    out:*mut *mut MysyncFolderBrowse,begin:*mut *mut MysyncFolderFrame,
)->i32{
    unsafe{browse_open_version(1,client,cancel,out,begin)}
}
/// Explicit reviewed wake v2, never silently fall back to v1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_folder_browse_open_v2(
    client:*const MysyncClient,cancel:*mut MysyncCancel,
    out:*mut *mut MysyncFolderBrowse,begin:*mut *mut MysyncFolderFrame,
)->i32{
    unsafe{browse_open_version(2,client,cancel,out,begin)}
}
unsafe fn browse_frame_call(
    browse: *const MysyncFolderBrowse,
    cancel: *mut MysyncCancel,
    out: *mut *mut MysyncFolderFrame,
    run: impl FnOnce(
        &MysyncFolderBrowse,
        &mut BrowseState,
        &mut DeadlineStream,
        &Call<'_>,
    ) -> Result<(Status, MysyncFolderFrame, bool), Status>,
) -> i32 {
    ffi(|| {
        if unsafe { init_out(out) }.is_err() {
            return Status::Invalid;
        }
        let Some(browse) = (unsafe { browse.as_ref() }) else {
            return Status::Invalid;
        };
        let mut state = match actor_lock(&browse.state) {
            Ok(v) => v,
            Err(s) => return s,
        };
        if state.phase == BrowsePhase::Retired {
            return Status::Unavailable;
        }
        let result = browse.session.with_command(
            unsafe { cancel.as_ref() },
            Some(FRAME_TIME),
            |stream, call| match run(browse, &mut state, stream, call) {
                Ok((status, frame, keep)) => {
                    if !keep {
                        state.phase = BrowsePhase::Retired;
                    }
                    (Ok((status, frame)), keep)
                }
                Err(Status::Invalid) => (Err(Status::Invalid), true),
                Err(status) => {
                    state.phase = BrowsePhase::Retired;
                    (Err(status), false)
                }
            },
        );
        unsafe { publish(out, result) }
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_folder_browse_catalog_next(
    browse: *const MysyncFolderBrowse,
    cancel: *mut MysyncCancel,
    out: *mut *mut MysyncFolderFrame,
) -> i32 {
    unsafe {
        browse_frame_call(browse, cancel, out, |_, state, stream, call| {
            if state.phase != BrowsePhase::Catalog {
                return Err(Status::Invalid);
            }
            let frame = read_frame(stream, BROWSE_META, false)?;
            if !frame.raw.is_empty() || call.check().is_err() {
                return Err(Status::Unknown);
            }
            match parse(&frame)? {
                Header::CatalogConnections { peers } if peers.get().starts_with('[') => {}
                Header::CatalogPage { roots } if roots.get().starts_with('[') => {}
                Header::CatalogEnd => state.phase = BrowsePhase::Idle,
                _ => return Err(Status::Unknown),
            }
            Ok((Status::Ok, frame, true))
        })
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_folder_browse_refresh(
    browse: *const MysyncFolderBrowse,
    cancel: *mut MysyncCancel,
    out: *mut *mut MysyncFolderFrame,
) -> i32 {
    unsafe {
        browse_frame_call(browse, cancel, out, |browse, state, stream, call| {
            if state.phase != BrowsePhase::Idle {
                return Err(Status::Invalid);
            }
            let frame = browse_begin(stream, &browse.account, &browse.local,browse.version, call)?;
            state.phase = BrowsePhase::Catalog;
            Ok((Status::Ok, frame, true))
        })
    }
}
// One explicit wake on the original retained catalog. A successful return
// exposes the actual typed outcome (including Unknown/Unsupported); a lost
// transport receipt is distinct and never causes automatic replay.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_folder_browse_wake(
    browse:*const MysyncFolderBrowse,cancel:*mut MysyncCancel,
    device:MysyncSlice,request_id:MysyncSlice,out:*mut *mut MysyncFolderFrame,
)->i32{
    unsafe{browse_frame_call(browse,cancel,out,|browse,state,stream,call|{
        if browse.version!=2||state.phase!=BrowsePhase::Idle{return Err(Status::Invalid);}
        let request=wake::Request{device_id:text(device,64)?.to_owned(),request_id:text(request_id,32)?.to_owned()};
        if !request.valid()||request.device_id==browse.local{return Err(Status::Invalid);}
        let meta=metadata(&json!({"kind":"wake_device","device_id":request.device_id,"request_id":request.request_id}),BROWSE_META)?;
        call.check()?;write_frame(stream,&meta,&[],BROWSE_META)?;
        let frame=read_frame(stream,BROWSE_META,false)?;
        if !frame.raw.is_empty()||call.check().is_err(){return Err(Status::Unknown);}
        let Header::WakeResult{request_id,device_id,state,reason}=parse(&frame)? else{return Err(Status::Unknown)};
        if request_id!=request.request_id||device_id!=request.device_id||!wake::Outcome::new(state,reason).valid(){return Err(Status::Unknown);}
        Ok((Status::Ok,frame,true))
    })}
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_folder_browse_select(
    browse: *const MysyncFolderBrowse,
    cancel: *mut MysyncCancel,
    selection: MysyncSlice,
    namespace: MysyncSlice,
    sequence: u64,
    out: *mut *mut MysyncFolderFrame,
) -> i32 {
    unsafe {
        browse_frame_call(browse, cancel, out, |browse, state, stream, call| {
            if state.phase != BrowsePhase::Idle {
                return Err(Status::Invalid);
            }
            let bytes = slice(selection, BROWSE_META)?;
            let selected: ReadSelection =
                serde_json::from_slice(bytes).map_err(|_| Status::Invalid)?;
            selected.validate().map_err(|_| Status::Invalid)?;
            if selected.descriptor.host_account != browse.account
                || selected.resource.app_id != "centeral.shared-folders"
            {
                return Err(Status::Invalid);
            }
            let operation = SessionOperationId {
                namespace: text(namespace, 32)?.to_owned(),
                sequence,
            };
            if !operation.is_valid() {
                return Err(Status::Invalid);
            }
            let meta = metadata(
                &json!({"kind":"open","selection":selected,"operation":operation}),
                BROWSE_META,
            )?;
            call.check()?;
            write_frame(stream, &meta, &[], BROWSE_META)?;
            let frame = read_frame(stream, BROWSE_META, false)?;
            if !frame.raw.is_empty() || call.check().is_err() {
                return Err(Status::Unknown);
            }
            let Header::Opened {
                selection,
                operation: receipt,
                session,
                guard,
            } = parse(&frame)?
            else {
                return Err(Status::Unknown);
            };
            let returned: ReadSelection =
                serde_json::from_str(selection.get()).map_err(|_| Status::Unknown)?;
            let returned_op: SessionOperationId =
                serde_json::from_str(receipt.get()).map_err(|_| Status::Unknown)?;
            let original: OwnAccountFolderContext =
                serde_json::from_str(guard.get()).map_err(|_| Status::Unknown)?;
            let w = &original.write;
            if returned != selected
                || returned_op != operation
                || original.operation != operation
                || original
                    .registration
                    .validate_for("centeral.shared-folders")
                    .is_err()
                || original.registration.account_public_key != browse.account
                || w.expected_account != browse.account
                || w.expected_local_device != browse.local
                || w.expected_peer_device != selected.descriptor.host_device
                || w.expected_protocol != folder::PROTOCOL
                || !w.expected_initiated_by_local
                || w.local_policy_revision.is_some()
                || w.provider_generation.len() != 32
                || !w
                    .provider_generation
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                || !w
                    .provider_generation
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                || w.peer_transport_generation == 0
                || w.session_created_at == 0
                || w.session_id != session
                || !folder::valid_id(session)
            {
                return Err(Status::Unknown);
            }
            state.phase = BrowsePhase::Open;
            Ok((Status::Ok, frame, true))
        })
    }
}
unsafe fn browse_operation(q: &MysyncFolderBrowseQuery) -> Result<RequestOperation, Status> {
    let id = unsafe { text(q.handle, folder::MAX_ID_BYTES) }?.to_owned();
    if !folder::valid_id(&id) {
        return Err(Status::Invalid);
    }
    let cursor = unsafe { optional_text(q.cursor, folder::MAX_ID_BYTES) }?.map(str::to_owned);
    if q.kind != B_LIST && cursor.is_some() {
        return Err(Status::Invalid);
    }
    if q.kind != B_READ_COPY && (q.offset != 0 || q.length != 0) {
        return Err(Status::Invalid);
    }
    let op = match q.kind {
        B_LIST => RequestOperation::Browse {
            operation: folder::FolderReadOperation::List {
                directory: id,
                cursor,
            },
        },
        B_STAT => RequestOperation::Browse {
            operation: folder::FolderReadOperation::Stat { item: id },
        },
        B_OPEN_COPY => RequestOperation::OpenCopy { item: id },
        B_READ_COPY => RequestOperation::ReadCopy {
            token: id,
            offset: q.offset,
            length: q.length,
        },
        B_FINISH_COPY => RequestOperation::FinishCopy { token: id },
        B_CLOSE_COPY => RequestOperation::CloseCopy { token: id },
        _ => return Err(Status::Invalid),
    };
    op.validate().map_err(|_| Status::Invalid)?;
    Ok(op)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_folder_browse_request(
    browse: *const MysyncFolderBrowse,
    cancel: *mut MysyncCancel,
    id: u64,
    query: *const MysyncFolderBrowseQuery,
    out: *mut *mut MysyncFolderFrame,
) -> i32 {
    unsafe {
        browse_frame_call(browse, cancel, out, |_, state, stream, call| {
            if state.phase != BrowsePhase::Open
                || state.pending.is_some()
                || id != state.next
                || id == u64::MAX
            {
                return Err(Status::Invalid);
            }
            let query = query.as_ref().ok_or(Status::Invalid)?;
            let op = browse_operation(query)?;
            let meta = metadata(
                &json!({"kind":"request","request_id":id,"operation":op}),
                BROWSE_META,
            )?;
            call.check()?;
            write_frame(stream, &meta, &[], BROWSE_META)?;
            let frame = read_frame(stream, BROWSE_META, false)?;
            if call.check().is_err() {
                return Err(Status::Unknown);
            }
            match parse(&frame)? {
                Header::Reply {
                    request_id,
                    results,
                } if request_id == id && results.get().starts_with('[') => {}
                _ => return Err(Status::Unknown),
            }
            state.next = id + 1;
            state.pending = Some(id);
            Ok((Status::Ok, frame, true))
        })
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_folder_browse_ack(
    browse: *const MysyncFolderBrowse,
    cancel: *mut MysyncCancel,
    id: u64,
    out: *mut *mut MysyncFolderFrame,
) -> i32 {
    unsafe {
        browse_frame_call(browse, cancel, out, |_, state, stream, call| {
            if state.phase != BrowsePhase::Open || state.pending != Some(id) {
                return Err(Status::Invalid);
            }
            let meta = metadata(&json!({"kind":"ack","request_id":id}), BROWSE_META)?;
            call.check()?;
            write_frame(stream, &meta, &[], BROWSE_META)?;
            let frame = read_frame(stream, BROWSE_META, false)?;
            if !frame.raw.is_empty()
                || call.check().is_err()
                || !matches!(parse(&frame)?,Header::Acknowledged{request_id}if request_id==id)
            {
                return Err(Status::Unknown);
            }
            state.pending = None;
            Ok((Status::Ok, frame, true))
        })
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_folder_browse_close(
    browse: *const MysyncFolderBrowse,
    cancel: *mut MysyncCancel,
    out: *mut *mut MysyncFolderFrame,
) -> i32 {
    unsafe {
        browse_frame_call(browse, cancel, out, |_, state, stream, call| {
            // Catalog without an Open can be released directly by freeing the
            // handle. Explicit Close here yields the existing original session
            // local/remote-settlement receipt, not a remote worker join.
            if state.phase != BrowsePhase::Open {
                return Err(Status::Invalid);
            }
            call.check()?;
            write_frame(stream, br#"{"kind":"close"}"#, &[], BROWSE_META)?;
            let frame = read_frame(stream, BROWSE_META, false)?;
            if !frame.raw.is_empty() || call.check().is_err() {
                return Err(Status::Unknown);
            }
            let Header::Closed {
                local_closed,
                remote_settlement: "unobserved",
            } = parse(&frame)?
            else {
                return Err(Status::Unknown);
            };
            let status = if local_closed {
                Status::Ok
            } else {
                Status::Unknown
            };
            // Require actual provider EOF after the unique terminal receipt.
            eof(stream, call)?;
            Ok((status, frame, false))
        })
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_folder_browse_free(browse: *mut MysyncFolderBrowse) {
    if !browse.is_null() {
        drop(unsafe { Box::from_raw(browse) });
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::{fs::PermissionsExt, net::UnixListener},
        thread,
    };
    fn borrowed(bytes: &[u8]) -> MysyncSlice {
        MysyncSlice {
            data: if bytes.is_empty() {
                ptr::null()
            } else {
                bytes.as_ptr()
            },
            len: bytes.len(),
        }
    }
    fn blank() -> MysyncSlice {
        borrowed(&[])
    }
    fn identity() -> Identity {
        Identity {
            account: "a".repeat(64),
            local_device: "b".repeat(64),
        }
    }
    fn listener(path: &Path) -> UnixListener {
        let listener = UnixListener::bind(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        listener
    }
    fn accept(listener: &UnixListener, mode: u8) -> DeadlineStream {
        let (mut stream, _) = listener.accept().unwrap();
        let id = identity();
        wire::write_identity(&mut stream, &id.account, &id.local_device).unwrap();
        let allowed = if mode == wire::IDENTITY_ONLY {
            MODE_REQUEST
        } else {
            mode
        };
        let actual = wire::read_confirmation(&mut stream, allowed, &id.account).unwrap();
        assert_eq!(actual, mode != wire::IDENTITY_ONLY);
        DeadlineStream {
            stream,
            deadline: Some(Instant::now() + Duration::from_secs(5)),
        }
    }
    fn send(stream: &mut DeadlineStream, value: Value, raw: &[u8]) {
        write_frame(stream, &serde_json::to_vec(&value).unwrap(), raw, META).unwrap();
    }
    fn header(frame: &MysyncFolderFrame) -> Value {
        serde_json::from_slice(&frame.header).unwrap()
    }
    fn op(kind: u32, id: &[u8]) -> MysyncFolderQuery {
        MysyncFolderQuery {
            kind,
            id: borrowed(id),
            name: blank(),
            mime: blank(),
            parent: blank(),
            version: blank(),
            offset: 0,
            length: 0,
            size: 0,
        }
    }
    #[test]
    fn exact_header_raw_payload_is_borrowed_and_extra_fields_refused() {
        let header = br#"{"kind":"result","result":[{"id":"owned","name":"x"}]}"#.to_vec();
        let frame = MysyncFolderFrame {
            body: 0..header.len(),
            header,
            raw: vec![],
        };
        let Header::Result { result } = parse(&frame).unwrap() else {
            panic!()
        };
        let offset = result.get().as_ptr() as usize - frame.header.as_ptr() as usize;
        assert_eq!(
            &frame.header[offset..offset + result.get().len()],
            result.get().as_bytes()
        );
        for raw in [
            br#"{"kind":"result","result":[],"state":null}"#.as_slice(),
            br#"{"kind":"result","result":[],"result":[]}"#,
            br#"{"kind":"result","extra":[]}"#,
        ] {
            let frame = MysyncFolderFrame {
                header: raw.to_vec(),
                body: 0..raw.len(),
                raw: vec![],
            };
            assert!(parse(&frame).is_err());
        }
    }
    #[test]
    fn exact_broad_raw_write_and_unknown_no_retry() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("socket");
        let l = listener(&path);
        let original = format!("{}_{}.opaque", "a".repeat(64), "c".repeat(64));
        let expected = original.clone();
        let bytes = (0..BLOCK).map(|i| (i * 17) as u8).collect::<Vec<_>>();
        let expected_bytes = bytes.clone();
        let server = thread::spawn(move || {
            drop(accept(&l, 0));
            let mut stream = accept(&l, MODE_REQUEST);
            let frame = read_frame(&mut stream, META, false).unwrap();
            assert_eq!(
                header(&frame),
                json!({"op":"write","id":expected,"offset":9})
            );
            assert_eq!(frame.raw, expected_bytes);
            assert_eq!(stream.read(&mut [0]).unwrap(), 0); // exact local half-close
            send(
                &mut stream,
                json!({"kind":"result","result":{"written":BLOCK}}),
                &[],
            );
            drop(stream);
            let mut stream = accept(&l, MODE_REQUEST);
            let frame = read_frame(&mut stream, META, false).unwrap();
            assert_eq!(header(&frame)["op"], "delete");
            assert_eq!(stream.read(&mut [0]).unwrap(), 0);
            send(
                &mut stream,
                json!({"kind":"error","state":"unknown","error":"Original device write outcome unobserved"}),
                &[],
            );
            drop(stream);
            l.set_nonblocking(true).unwrap();
            assert!(matches!(l.accept(),Err(e)if e.kind()==io::ErrorKind::WouldBlock));
        });
        let client = open_path(path, &Call::new(None).unwrap()).unwrap();
        let mut write = op(WRITE, original.as_bytes());
        write.offset = 9;
        let mut frame = ptr::null_mut();
        let status = unsafe {
            mysync_v1_folder_request(
                &client,
                ptr::null_mut(),
                &write,
                borrowed(&bytes),
                &mut frame,
            )
        };
        assert_eq!(status, Status::Ok as i32);
        let frame_ref = unsafe { &*frame };
        assert_eq!(
            serde_json::from_slice::<Value>(frame_ref.body()).unwrap(),
            json!({"written":BLOCK})
        );
        assert!(frame_ref.raw.is_empty());
        unsafe {
            mysync_v1_folder_frame_free(frame);
        }
        let delete = op(DELETE, original.as_bytes());
        let status = unsafe {
            mysync_v1_folder_request(&client, ptr::null_mut(), &delete, blank(), &mut frame)
        };
        assert_eq!(status, Status::Unknown as i32);
        assert_eq!(
            header(unsafe { &*frame })["error"],
            "Original device write outcome unobserved"
        );
        unsafe {
            mysync_v1_folder_frame_free(frame);
        }
        server.join().unwrap();
    }
    #[test]
    fn broad_query_rejects_raw_path_cross_peer_and_unused_fields() {
        let account = "a".repeat(64);
        for bad in [
            "/home/example".to_owned(),
            format!("{}_{}.x", "d".repeat(64), "c".repeat(64)),
        ] {
            assert!(unsafe { broad_metadata(&op(DELETE, bad.as_bytes()), &account, &[]) }.is_err());
        }
        let id = format!("{}_{}.opaque", account, "c".repeat(64));
        let mut q = op(WRITE, id.as_bytes());
        q.length = 4;
        assert!(unsafe { broad_metadata(&q, &account, &[0, 1, 2, 3]) }.is_err());
        q.length = 0;
        assert!(unsafe { broad_metadata(&q, &account, &[0, 1, 2, 3]) }.is_ok());
        let mut q = op(RENAME, id.as_bytes());
        q.name = borrowed(b"new");
        let parent = format!("{}_{}.other", account, "e".repeat(64));
        q.parent = borrowed(parent.as_bytes());
        assert!(unsafe { broad_metadata(&q, &account, &[]) }.is_err());
    }
    #[test]
    fn retained_host_exact_reply_sequence_and_unknown_next_independent() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("socket");
        let l = listener(&path);
        let server = thread::spawn(move || {
            drop(accept(&l, 0));
            let mut stream = accept(&l, MODE_HOST);
            send(&mut stream, json!({"kind":"claimed"}), &[]);
            send(
                &mut stream,
                json!({"kind":"request","request_id":1,"operation":{"op":"write","id":"file","offset":0}}),
                &[0, 255],
            );
            let reply = read_frame(&mut stream, META, false).unwrap();
            assert_eq!(
                header(&reply),
                json!({"kind":"reply","request_id":1,"result":{"written":2}})
            );
            assert!(reply.raw.is_empty());
            send(
                &mut stream,
                json!({"kind":"settled","request_id":1,"state":"unknown","error":"Original peer delivery unobserved"}),
                &[],
            );
            send(
                &mut stream,
                json!({"kind":"request","request_id":2,"operation":{"op":"list","id":"root"}}),
                &[],
            );
            let reply = read_frame(&mut stream, META, false).unwrap();
            assert_eq!(
                header(&reply),
                json!({"kind":"reply","request_id":2,"result":[]})
            );
            send(
                &mut stream,
                json!({"kind":"settled","request_id":2,"state":"sent"}),
                &[],
            );
        });
        let client = open_path(path, &Call::new(None).unwrap()).unwrap();
        let mut host = ptr::null_mut();
        let mut frame = ptr::null_mut();
        assert_eq!(
            unsafe { mysync_v1_folder_host_open(&client, ptr::null_mut(), &mut host, &mut frame) },
            Status::Ok as i32
        );
        assert_eq!(
            unsafe { mysync_v1_folder_host_next(host, ptr::null_mut(), &mut frame) },
            Status::Ok as i32
        );
        assert_eq!(unsafe { &*frame }.raw, [0, 255]);
        unsafe {
            mysync_v1_folder_frame_free(frame);
        }
        assert_eq!(
            unsafe {
                mysync_v1_folder_host_reply(
                    host,
                    ptr::null_mut(),
                    2,
                    borrowed(br#"{"written":2}"#),
                    blank(),
                    &mut frame,
                )
            },
            Status::Invalid as i32
        );
        assert_eq!(
            unsafe {
                mysync_v1_folder_host_reply(
                    host,
                    ptr::null_mut(),
                    1,
                    borrowed(br#"{"written":2}"#),
                    blank(),
                    &mut frame,
                )
            },
            Status::Unknown as i32
        );
        assert_eq!(
            header(unsafe { &*frame })["error"],
            "Original peer delivery unobserved"
        );
        unsafe {
            mysync_v1_folder_frame_free(frame);
        }
        assert_eq!(
            unsafe { mysync_v1_folder_host_next(host, ptr::null_mut(), &mut frame) },
            Status::Ok as i32
        );
        assert_eq!(header(unsafe { &*frame })["request_id"], 2);
        unsafe {
            mysync_v1_folder_frame_free(frame);
        }
        assert_eq!(
            unsafe {
                mysync_v1_folder_host_reply(
                    host,
                    ptr::null_mut(),
                    2,
                    borrowed(b"[]"),
                    blank(),
                    &mut frame,
                )
            },
            Status::Ok as i32
        );
        unsafe {
            mysync_v1_folder_frame_free(frame);
            mysync_v1_folder_host_free(host);
        }
        server.join().unwrap();
    }
    #[test]
    fn retained_host_idle_cancel_drops_original() {
        for partial in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("socket");
            let l = listener(&path);
            let (sent, observed) = std::sync::mpsc::channel();
            let server = thread::spawn(move || {
                drop(accept(&l, 0));
                let mut stream = accept(&l, MODE_HOST);
                send(&mut stream, json!({"kind":"claimed"}), &[]);
                if partial {
                    // A real prefix byte, not a complete admitted request.
                    stream.write_all(&[0]).unwrap();
                    stream.flush().unwrap();
                }
                sent.send(()).unwrap();
                assert_eq!(stream.read(&mut [0]).unwrap(), 0);
            });
            let client = open_path(path, &Call::new(None).unwrap()).unwrap();
            let mut host = ptr::null_mut();
            let mut frame = ptr::null_mut();
            assert_eq!(
                unsafe { mysync_v1_folder_host_open(&client, ptr::null_mut(), &mut host, &mut frame) },
                Status::Ok as i32
            );
            let host = unsafe { Box::from_raw(host) };
            let cancel = MysyncCancel::new();
            observed.recv_timeout(Duration::from_secs(2)).unwrap();
            thread::scope(|scope| {
                let join = scope.spawn(|| {
                    let mut frame = ptr::null_mut();
                    let status = unsafe {
                        mysync_v1_folder_host_next(&*host, &cancel as *const _ as *mut _, &mut frame)
                    };
                    assert!(frame.is_null(), "cancelled host exposed a request");
                    status
                });
                // Wait for the actual original socket cancellation attachment,
                // not a guessed fixed delay or repeated connect.
                let limit = Instant::now() + Duration::from_secs(2);
                while cancel.active.lock().unwrap().is_none() && Instant::now() < limit {
                    thread::yield_now();
                }
                assert!(cancel.active.lock().unwrap().is_some());
                if partial {
                    use std::os::fd::AsRawFd;
                    let mut consumed = false;
                    while Instant::now() < limit {
                        let mut unread: libc::c_int = -1;
                        let active = cancel.active.lock().unwrap();
                        let fd = active.as_ref().unwrap().as_raw_fd();
                        assert_eq!(unsafe { libc::ioctl(fd, libc::FIONREAD, &mut unread) }, 0);
                        drop(active);
                        if unread == 0 { consumed = true; break; }
                        thread::yield_now();
                    }
                    assert!(consumed, "original partial prefix was not consumed");
                }
                cancel.request();
                assert_eq!(join.join().unwrap(), Status::Cancelled as i32, "partial={partial}");
            });
            assert_eq!(
                unsafe { mysync_v1_folder_host_next(&*host, ptr::null_mut(), &mut frame) },
                Status::Unavailable as i32
            );
            assert!(frame.is_null());
            drop(host);
            server.join().unwrap();
        }
    }
    #[test]
    fn retained_browse_v2_explicit_wake_exact_no_rebind() {
        for wrong in [false,true] {
            let root=tempfile::tempdir().unwrap();let path=root.path().join("socket");let l=listener(&path);
            let peer="c".repeat(64);let request="d".repeat(32);let peer_server=peer.clone();let request_server=request.clone();
            let server=thread::spawn(move||{
                drop(accept(&l,0));let mut stream=accept(&l,MODE_BROWSE);
                let catalog=read_frame(&mut stream,BROWSE_META,false).unwrap();
                assert_eq!(header(&catalog),json!({"kind":"catalog","version":2,"reasons":true}));
                send(&mut stream,json!({"kind":"catalog_begin","version":2,"account":"a".repeat(64),"local_device":"b".repeat(64)}),&[]);
                send(&mut stream,json!({"kind":"catalog_connections","peers":[{"device_id":peer_server,"device_name":"Owned peer","has_reviewed_roots":false,"readiness":"unknown"}]}),&[]);
                send(&mut stream,json!({"kind":"catalog_end"}),&[]);
                let first=read_frame(&mut stream,BROWSE_META,false).unwrap();
                assert_eq!(header(&first),json!({"kind":"wake_device","device_id":peer_server,"request_id":request_server}));
                send(&mut stream,json!({"kind":"wake_result","device_id":peer_server,"request_id":if wrong{"f".repeat(32)}else{request_server.clone()},"state":"starting","reason":"host_starting"}),&[]);
                if !wrong{
                    let repeat=read_frame(&mut stream,BROWSE_META,false).unwrap();
                    assert_eq!(header(&repeat),header(&first));
                    send(&mut stream,json!({"kind":"wake_result","device_id":peer_server,"request_id":request_server,"state":"unknown","reason":"duplicate_original"}),&[]);
                }
                assert_eq!(stream.read(&mut [0]).unwrap(),0);
            });
            let client=open_path(path,&Call::new(None).unwrap()).unwrap();let mut browse=ptr::null_mut();let mut frame=ptr::null_mut();
            unsafe {
                assert_eq!(mysync_v1_folder_browse_open_v2(&client,ptr::null_mut(),&mut browse,&mut frame),Status::Ok as i32);
                mysync_v1_folder_frame_free(frame);
                for _ in 0..2{
                    assert_eq!(mysync_v1_folder_browse_catalog_next(browse,ptr::null_mut(),&mut frame),Status::Ok as i32);
                    mysync_v1_folder_frame_free(frame);
                }
                let status=mysync_v1_folder_browse_wake(browse,ptr::null_mut(),borrowed(peer.as_bytes()),borrowed(request.as_bytes()),&mut frame);
                if wrong{
                    assert_eq!(status,Status::Unknown as i32);assert!(frame.is_null());
                    assert_eq!(mysync_v1_folder_browse_wake(browse,ptr::null_mut(),borrowed(peer.as_bytes()),borrowed(request.as_bytes()),&mut frame),Status::Unavailable as i32);
                }else{
                    assert_eq!(status,Status::Ok as i32);
                    assert!(matches!(parse(&*frame).unwrap(),Header::WakeResult{state:wake::State::Starting,reason:wake::Reason::HostStarting,..}));
                    mysync_v1_folder_frame_free(frame);
                    assert_eq!(mysync_v1_folder_browse_wake(browse,ptr::null_mut(),borrowed(peer.as_bytes()),borrowed(request.as_bytes()),&mut frame),Status::Ok as i32);
                    assert!(matches!(parse(&*frame).unwrap(),Header::WakeResult{state:wake::State::Unknown,reason:wake::Reason::DuplicateOriginal,..}));
                    mysync_v1_folder_frame_free(frame);
                }
                mysync_v1_folder_browse_free(browse);
            }
            server.join().unwrap();
        }
    }
    #[test]
    fn retained_browse_exact_catalog_selection_request_ack_and_close() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("socket");
        let l = listener(&path);
        let account = "a".repeat(64);
        let local = "b".repeat(64);
        let peer = "c".repeat(64);
        let key = "d".repeat(64);
        let selected = json!({"resource":{"app_id":"centeral.shared-folders","resource_id":"shared"},
            "public_key":key,"descriptor":{"version":1,"export_id":"export","export_revision":7,
            "protocol":folder::PROTOCOL,"host_account":account,"host_device":peer,"resource_public_key":key,
            "root":folder::ROOT_HANDLE,"state":"active"}});
        let operation = json!({"namespace":"e".repeat(32),"sequence":1});
        let guard = json!({"operation":operation,"registration":{"account_public_key":account,
            "provider_instance":"f".repeat(32),"app":{"id":"centeral.shared-folders","display_name":"Shared folders",
            "protocols":[folder::PROTOCOL]},"registration_revision":"owned-revision"},"write":{
                "provider_generation":"1".repeat(32),"local_policy_revision":null,"expected_account":account,
                "expected_local_device":local,"session_id":"owned-session","session_created_at":1,"expected_peer_device":peer,
                "expected_protocol":folder::PROTOCOL,"expected_initiated_by_local":true,"peer_transport_generation":1}});
        let expected_selected = selected.clone();
        let expected_operation = operation.clone();
        let server = thread::spawn(move || {
            drop(accept(&l, 0));
            let mut stream = accept(&l, MODE_BROWSE);
            let frame = read_frame(&mut stream, BROWSE_META, false).unwrap();
            assert_eq!(header(&frame), json!({"kind":"catalog","version":1}));
            assert!(frame.raw.is_empty());
            send(
                &mut stream,
                json!({"kind":"catalog_begin","version":1,"account":account,"local_device":local}),
                &[],
            );
            send(
                &mut stream,
                json!({"kind":"catalog_connections","peers":[{"device_id":peer,"device_name":"owned","has_reviewed_roots":true}]}),
                &[],
            );
            send(
                &mut stream,
                json!({"kind":"catalog_page","roots":[{"device_id":peer,"device_name":"owned","display_name":"share","selection":expected_selected,"read":true,"new_file_upload_hint":false}]}),
                &[],
            );
            send(&mut stream, json!({"kind":"catalog_end"}), &[]);
            let frame = read_frame(&mut stream, BROWSE_META, false).unwrap();
            assert_eq!(
                header(&frame),
                json!({"kind":"open","selection":expected_selected,"operation":expected_operation})
            );
            send(
                &mut stream,
                json!({"kind":"opened","selection":expected_selected,"operation":expected_operation,
                "session":"owned-session","guard":guard}),
                &[],
            );
            let frame = read_frame(&mut stream, BROWSE_META, false).unwrap();
            assert_eq!(
                header(&frame),
                json!({"kind":"request","request_id":1,"operation":{"kind":"browse","operation":{"kind":"list","directory":"root","cursor":null}}})
            );
            send(
                &mut stream,
                json!({"kind":"reply","request_id":1,"results":[{"kind":"entries","entries":[],"next_cursor":null}]}),
                &[],
            );
            let frame = read_frame(&mut stream, BROWSE_META, false).unwrap();
            assert_eq!(header(&frame), json!({"kind":"ack","request_id":1}));
            send(
                &mut stream,
                json!({"kind":"acknowledged","request_id":1}),
                &[],
            );
            let frame = read_frame(&mut stream, BROWSE_META, false).unwrap();
            assert_eq!(header(&frame), json!({"kind":"close"}));
            send(
                &mut stream,
                json!({"kind":"closed","local_closed":true,"remote_settlement":"unobserved"}),
                &[],
            );
        });
        let client = open_path(path, &Call::new(None).unwrap()).unwrap();
        let mut browse = ptr::null_mut();
        let mut frame = ptr::null_mut();
        assert_eq!(
            unsafe {
                mysync_v1_folder_browse_open(&client, ptr::null_mut(), &mut browse, &mut frame)
            },
            Status::Ok as i32
        );
        unsafe {
            mysync_v1_folder_frame_free(frame);
        }
        for kind in ["catalog_connections", "catalog_page", "catalog_end"] {
            assert_eq!(
                unsafe {
                    mysync_v1_folder_browse_catalog_next(browse, ptr::null_mut(), &mut frame)
                },
                Status::Ok as i32
            );
            assert_eq!(header(unsafe { &*frame })["kind"], kind);
            unsafe {
                mysync_v1_folder_frame_free(frame);
            }
        }
        let selection = serde_json::to_vec(&selected).unwrap();
        assert_eq!(
            unsafe {
                mysync_v1_folder_browse_select(
                    browse,
                    ptr::null_mut(),
                    borrowed(&selection),
                    borrowed("e".repeat(32).as_bytes()),
                    1,
                    &mut frame,
                )
            },
            Status::Ok as i32
        );
        unsafe {
            mysync_v1_folder_frame_free(frame);
        }
        let query = MysyncFolderBrowseQuery {
            kind: B_LIST,
            handle: borrowed(b"root"),
            cursor: blank(),
            offset: 0,
            length: 0,
        };
        assert_eq!(
            unsafe {
                mysync_v1_folder_browse_request(browse, ptr::null_mut(), 1, &query, &mut frame)
            },
            Status::Ok as i32
        );
        unsafe {
            mysync_v1_folder_frame_free(frame);
        }
        assert_eq!(
            unsafe {
                mysync_v1_folder_browse_request(browse, ptr::null_mut(), 2, &query, &mut frame)
            },
            Status::Invalid as i32
        );
        assert_eq!(
            unsafe { mysync_v1_folder_browse_ack(browse, ptr::null_mut(), 1, &mut frame) },
            Status::Ok as i32
        );
        unsafe {
            mysync_v1_folder_frame_free(frame);
        }
        assert_eq!(
            unsafe { mysync_v1_folder_browse_close(browse, ptr::null_mut(), &mut frame) },
            Status::Ok as i32
        );
        assert_eq!(
            header(unsafe { &*frame })["remote_settlement"],
            "unobserved"
        );
        unsafe {
            mysync_v1_folder_frame_free(frame);
            mysync_v1_folder_browse_free(browse);
        }
        server.join().unwrap();
    }
}
