// SPDX-License-Identifier: MIT
//! Typed Control linked-file metadata and original-descriptor actor calls.
//! The client identity is pinned to the actual provider generation by parent.
//! No caller app id, path, raw request, automatic retry or receipt inference.
use super::*;
use centeral_sdk::{
    control_file_exchange::{
        ControlFileAction, ControlFileFailure, ControlFileMetadataCommand, ControlFileObservation, ControlFileReceipt,
        ControlFileRoster, ControlFileSelection, SOURCE_FD_MARKER,
    },
    file_transfer::TransferOffer,
};
use std::{
    mem::{self, MaybeUninit},
    os::fd::RawFd,
};

pub struct MysyncControlFileRoster(ControlFileRoster);
#[repr(C)]
pub struct MysyncControlFileDevice {
    pub id: [u8; 64],
    pub name: MysyncSlice,
    pub platform: MysyncSlice,
    pub local: u8,
}
#[repr(C)]
pub struct MysyncControlFileReceipt {
    pub offer_id: [u8; 32],
    pub account: [u8; 64],
    pub device: [u8; 64],
    pub size: u64,
    pub sha256: [u8; 64],
    pub acknowledged: u64,
    pub phase: u32,
}
#[repr(C)]
pub struct MysyncControlFileObservation {
    pub kind: u32, // 1 = live retained actor; 2 = exact durable retirement receipt
    pub offer_id: [u8; 32],
    pub cancellation_requested: u8,
    pub cancellation_dispatched: u8,
    pub has_receipt: u8,
    pub receipt: MysyncControlFileReceipt,
}
/// Explicitly versioned observation output: v1 layout is untouched.
#[repr(C)]
pub struct MysyncControlFileFailure {
    pub offer_id:[u8;32],pub account:[u8;64],pub device:[u8;64],pub size:u64,pub sha256:[u8;64],
    pub reason:u8,pub pending:u8,pub exhausted:u8,pub free:u8,
}
#[repr(C)]
pub struct MysyncControlFileObservationV2{
    pub base:MysyncControlFileObservation,
    pub failure:MysyncControlFileFailure, // set only if base.kind==3
}
#[repr(C)]
pub struct MysyncControlFileOffer {
    pub id: MysyncSlice,
    pub name: MysyncSlice,
    pub size: u64,
    pub sha256: MysyncSlice,
}
fn id_fixed<const N: usize>(value: &str) -> Result<[u8; N], Status> {
    if value.len() != N
        || !value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(Status::Invalid);
    }
    value.as_bytes().try_into().map_err(|_| Status::Invalid)
}
unsafe fn identity_text<const N: usize>(input: MysyncSlice) -> Result<String, Status> {
    let text = unsafe { text(input, N) }?;
    id_fixed::<N>(text)?;
    Ok(text.to_owned())
}
unsafe fn selection(
    owner: MysyncSlice,
    device: MysyncSlice,
) -> Result<ControlFileSelection, Status> {
    Ok(ControlFileSelection {
        owner: unsafe { identity_text::<64>(owner) }?,
        device: unsafe { identity_text::<64>(device) }?,
    })
}
fn metadata(
    client: &MysyncClient,
    call: &Call<'_>,
    command: ControlFileMetadataCommand,
) -> Result<Reply, Status> {
    let mut stream = confirmed_session(client, call, wire::CONTROL_FILE_METADATA)?;
    command.write(&mut stream).map_err(|_| Status::Unknown)?;
    stream
        .stream
        .shutdown(std::net::Shutdown::Write)
        .map_err(|_| Status::Unknown)?;
    let reply = complete_reply(&mut stream);
    Ok(if call.check().is_err() {
        Reply::Unknown
    } else {
        reply
    })
}
fn result_value(reply: Reply, allow_absent: bool) -> Result<Vec<u8>, Status> {
    match reply {
        Reply::Value(v) => Ok(v),
        Reply::Absent if allow_absent => Err(Status::Absent),
        Reply::Rejected => Err(Status::Rejected),
        _ => Err(Status::Unknown),
    }
}
fn validate_fd(fd: RawFd, size: u64) -> Result<(), Status> {
    if fd < 0 {
        return Err(Status::Invalid);
    }
    // Borrowed C descriptor: never take ownership or reopen a path. C caller
    // must retain the exact readable descriptor until this synchronous call returns.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || flags & libc::O_PATH != 0 || flags & libc::O_ACCMODE == libc::O_WRONLY {
        return Err(Status::Invalid);
    }
    let mut meta = MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::fstat(fd, meta.as_mut_ptr()) } != 0 {
        return Err(Status::Invalid);
    }
    let meta = unsafe { meta.assume_init() };
    if meta.st_mode & libc::S_IFMT != libc::S_IFREG
        || meta.st_size < 0
        || meta.st_size as u64 != size
    {
        return Err(Status::Invalid);
    }
    Ok(())
}
fn send_source(stream: &DeadlineStream, fd: RawFd) -> io::Result<()> {
    // cmsg storage aligned for cmsghdr on both Linux targets. Exactly one
    // SCM_RIGHTS descriptor accompanies the single fixed marker byte.
    let mut storage = [0usize; 8];
    let length = unsafe { libc::CMSG_SPACE(mem::size_of::<RawFd>() as u32) } as usize;
    if length > mem::size_of_val(&storage) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SCM_RIGHTS storage",
        ));
    }
    let mut marker = SOURCE_FD_MARKER;
    let mut iov = libc::iovec {
        iov_base: (&mut marker as *mut u8).cast(),
        iov_len: 1,
    };
    let mut message: libc::msghdr = unsafe { mem::zeroed() };
    message.msg_iov = &mut iov;
    message.msg_iovlen = 1;
    message.msg_control = storage.as_mut_ptr().cast();
    message.msg_controllen = length;
    let header = unsafe { libc::CMSG_FIRSTHDR(&message) };
    if header.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SCM_RIGHTS header",
        ));
    }
    unsafe {
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(mem::size_of::<RawFd>() as u32) as usize;
        ptr::write_unaligned(libc::CMSG_DATA(header).cast::<RawFd>(), fd);
    }
    stream.stream.set_write_timeout(stream.remaining()?)?;
    let n = unsafe { libc::sendmsg(stream.stream.as_raw_fd(), &message, libc::MSG_NOSIGNAL) };
    if n == 1 {
        Ok(())
    } else if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "Original FD marker not sent",
        ))
    }
}
fn action(
    client: &MysyncClient,
    call: &Call<'_>,
    command: ControlFileAction,
    fd: Option<RawFd>,
) -> Result<Reply, Status> {
    let mut stream = confirmed_session(client, call, wire::CONTROL_FILE_ACTOR)?;
    // After the first action byte, failure cannot establish that original
    // admission did not occur. Never resend an offer or cancel automatically.
    command.write(&mut stream).map_err(|_| Status::Unknown)?;
    if let Some(fd) = fd {
        send_source(&stream, fd).map_err(|_| Status::Unknown)?;
    }
    stream
        .stream
        .shutdown(std::net::Shutdown::Write)
        .map_err(|_| Status::Unknown)?;
    let reply = complete_reply(&mut stream);
    Ok(if call.check().is_err() {
        Reply::Unknown
    } else {
        reply
    })
}
fn receipt(
    value: ControlFileReceipt,
    client: &MysyncClient,
    selection: &ControlFileSelection,
    offer: &str,
) -> Result<MysyncControlFileReceipt, Status> {
    if value.account != client.identity.account
        || value.device != selection.device
        || value.offer_id != offer
    {
        return Err(Status::Unknown);
    }
    Ok(MysyncControlFileReceipt {
        offer_id: id_fixed(&value.offer_id).map_err(|_| Status::Unknown)?,
        account: id_fixed(&value.account).map_err(|_| Status::Unknown)?,
        device: id_fixed(&value.device).map_err(|_| Status::Unknown)?,
        size: value.size,
        sha256: id_fixed(&value.sha256).map_err(|_| Status::Unknown)?,
        acknowledged: value.acknowledged,
        phase: value.phase as u32,
    })
}
fn observation(
    value: ControlFileObservation,
    client: &MysyncClient,
    selection: &ControlFileSelection,
    offer: &str,
) -> Result<MysyncControlFileObservation, Status> {
    match value {
        ControlFileObservation::Retained {
            offer_id,
            cancellation_requested,
            cancellation_dispatched,
            receipt: maybe,
        } => {
            if offer_id != offer {
                return Err(Status::Unknown);
            }
            let has_receipt = maybe.is_some() as u8;
            let receipt = match maybe {
                Some(value) => receipt(value, client, selection, offer)?,
                None => unsafe { mem::zeroed() },
            };
            Ok(MysyncControlFileObservation {
                kind: 1,
                offer_id: id_fixed(offer).map_err(|_| Status::Unknown)?,
                cancellation_requested: cancellation_requested as u8,
                cancellation_dispatched: cancellation_dispatched as u8,
                has_receipt,
                receipt,
            })
        }
        ControlFileObservation::Durable(value) => {
            let receipt = receipt(value, client, selection, offer)?;
            Ok(MysyncControlFileObservation {
                kind: 2,
                offer_id: receipt.offer_id,
                cancellation_requested: 0,
                cancellation_dispatched: 0,
                has_receipt: 1,
                receipt,
            })
        }
        ControlFileObservation::NotAdmitted(_)=>Err(Status::Rejected), // legacy output cannot represent explicit failure
    }
}
fn failure_v2(value:ControlFileFailure,client:&MysyncClient,selection:&ControlFileSelection,offer:&str)
    ->Result<MysyncControlFileObservationV2,Status>{
    if value.account!=client.identity.account||value.device!=selection.device||value.offer_id!=offer{return Err(Status::Unknown);}
    let failure=MysyncControlFileFailure{offer_id:id_fixed(&value.offer_id).map_err(|_|Status::Unknown)?,
        account:id_fixed(&value.account).map_err(|_|Status::Unknown)?,device:id_fixed(&value.device).map_err(|_|Status::Unknown)?,
        size:value.size,sha256:id_fixed(&value.sha256).map_err(|_|Status::Unknown)?,
        reason:value.reason as u8,pending:value.pending,exhausted:value.exhausted,free:value.free};
    let mut base:MysyncControlFileObservation=unsafe{mem::zeroed()};base.kind=3;base.offer_id=failure.offer_id;
    Ok(MysyncControlFileObservationV2{base,failure})
}
fn observation_v2(value:ControlFileObservation,client:&MysyncClient,selection:&ControlFileSelection,offer:&str)
    ->Result<MysyncControlFileObservationV2,Status>{
    match value{
        ControlFileObservation::NotAdmitted(failure)=>failure_v2(failure,client,selection,offer),
        other=>Ok(MysyncControlFileObservationV2{base:observation(other,client,selection,offer)?,failure:unsafe{mem::zeroed()}}),
    }
}
fn output_slice(value: &str) -> MysyncSlice {
    MysyncSlice {
        data: value.as_ptr(),
        len: value.len(),
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_control_file_roster(
    client: *const MysyncClient,
    cancel: *mut MysyncCancel,
    out: *mut *mut MysyncControlFileRoster,
) -> i32 {
    ffi(|| {
        if out.is_null() {
            return Status::Invalid;
        }
        unsafe {
            *out = ptr::null_mut();
        }
        let client = require_client!(client);
        let call = get_or_return!(Call::new(unsafe { cancel.as_ref() }));
        let value = get_or_return!(
            metadata(client, &call, ControlFileMetadataCommand::Roster)
                .and_then(|r| result_value(r, false))
        );
        let roster = get_or_return!(
            ControlFileRoster::decode(&value, &client.identity.local_device)
                .map_err(|_| Status::Unknown)
        );
        unsafe {
            *out = Box::into_raw(Box::new(MysyncControlFileRoster(roster)));
        }
        Status::Ok
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_control_file_roster_len(
    roster: *const MysyncControlFileRoster,
) -> usize {
    unsafe { roster.as_ref() }.map_or(0, |r| r.0.devices.len())
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_control_file_roster_owner(
    roster: *const MysyncControlFileRoster,
    out: *mut [u8; 64],
) -> i32 {
    ffi(|| {
        if out.is_null() {
            return Status::Invalid;
        }
        unsafe {
            *out = [0; 64];
        }
        let Some(roster) = (unsafe { roster.as_ref() }) else {
            return Status::Invalid;
        };
        let value = get_or_return!(id_fixed(&roster.0.owner));
        unsafe {
            *out = value;
        }
        Status::Ok
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_control_file_roster_device(
    roster: *const MysyncControlFileRoster,
    index: usize,
    out: *mut MysyncControlFileDevice,
) -> i32 {
    ffi(|| {
        if out.is_null() {
            return Status::Invalid;
        }
        unsafe {
            ptr::write_bytes(out, 0, 1);
        }
        let Some(device) = (unsafe { roster.as_ref() }).and_then(|r| r.0.devices.get(index)) else {
            return Status::Invalid;
        };
        let id = get_or_return!(id_fixed(&device.id));
        unsafe {
            *out = MysyncControlFileDevice {
                id,
                name: output_slice(&device.name),
                platform: output_slice(&device.platform),
                local: device.local as u8,
            };
        }
        Status::Ok
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_control_file_roster_free(roster: *mut MysyncControlFileRoster) {
    if !roster.is_null() {
        drop(unsafe { Box::from_raw(roster) });
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_control_file_review(
    client: *const MysyncClient,
    cancel: *mut MysyncCancel,
    owner: MysyncSlice,
    device: MysyncSlice,
    out: *mut [u8; 64],
) -> i32 {
    ffi(|| {
        if out.is_null() {
            return Status::Invalid;
        }
        unsafe {
            *out = [0; 64];
        }
        let client = require_client!(client);
        let selection = get_or_return!(unsafe { selection(owner, device) });
        let call = get_or_return!(Call::new(unsafe { cancel.as_ref() }));
        let value = get_or_return!(
            metadata(client, &call, ControlFileMetadataCommand::Review(selection))
                .and_then(|r| result_value(r, false))
        );
        let value = get_or_return!(
            std::str::from_utf8(&value)
                .map_err(|_| Status::Unknown)
                .and_then(|text| id_fixed(text).map_err(|_| Status::Unknown))
        );
        unsafe {
            *out = value;
        }
        Status::Ok
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_control_file_status(
    client: *const MysyncClient,
    cancel: *mut MysyncCancel,
    owner: MysyncSlice,
    device: MysyncSlice,
    offer: MysyncSlice,
    out: *mut MysyncControlFileObservation,
) -> i32 {
    ffi(|| {
        if out.is_null() {
            return Status::Invalid;
        }
        unsafe {
            ptr::write_bytes(out, 0, 1);
        }
        let client = require_client!(client);
        let selection = get_or_return!(unsafe { selection(owner, device) });
        let offer_id = get_or_return!(unsafe { identity_text::<32>(offer) });
        let call = get_or_return!(Call::new(unsafe { cancel.as_ref() }));
        let value = get_or_return!(
            metadata(
                client,
                &call,
                ControlFileMetadataCommand::Status {
                    selection: selection.clone(),
                    offer_id: offer_id.clone()
                }
            )
            .and_then(|r| result_value(r, true))
        );
        let value = get_or_return!(
            ControlFileObservation::decode(&value)
                .map_err(|_| Status::Unknown)
                .and_then(|v| observation(v, client, &selection, &offer_id))
        );
        unsafe {
            *out = value;
        }
        Status::Ok
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_control_file_status_v2(
    client: *const MysyncClient,
    cancel: *mut MysyncCancel,
    owner: MysyncSlice,
    device: MysyncSlice,
    offer: MysyncSlice,
    out: *mut MysyncControlFileObservationV2,
) -> i32 {
    ffi(|| {
        if out.is_null() {
            return Status::Invalid;
        }
        unsafe {
            ptr::write_bytes(out, 0, 1);
        }
        let client = require_client!(client);
        let selection = get_or_return!(unsafe { selection(owner, device) });
        let offer_id = get_or_return!(unsafe { identity_text::<32>(offer) });
        let call = get_or_return!(Call::new(unsafe { cancel.as_ref() }));
        let value = get_or_return!(
            metadata(
                client,
                &call,
                ControlFileMetadataCommand::Status {
                    selection: selection.clone(),
                    offer_id: offer_id.clone()
                }
            )
            .and_then(|r| result_value(r, true))
        );
        let value = get_or_return!(
            ControlFileObservation::decode(&value)
                .map_err(|_| Status::Unknown)
                .and_then(|v| observation_v2(v, client, &selection, &offer_id))
        );
        unsafe {
            *out = value;
        }
        Status::Ok
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_control_file_start(
    client: *const MysyncClient,
    cancel: *mut MysyncCancel,
    owner: MysyncSlice,
    device: MysyncSlice,
    review: MysyncSlice,
    offer: *const MysyncControlFileOffer,
    fd: RawFd,
) -> i32 {
    ffi(|| {
        let client = require_client!(client);
        let selection = get_or_return!(unsafe { selection(owner, device) });
        let review = get_or_return!(unsafe { identity_text::<64>(review) });
        let Some(offer) = (unsafe { offer.as_ref() }) else {
            return Status::Invalid;
        };
        let offer = TransferOffer {
            id: get_or_return!(unsafe { identity_text::<32>(offer.id) }),
            file_name: get_or_return!(unsafe { text(offer.name, 255) }).to_owned(),
            size: offer.size,
            sha256: get_or_return!(unsafe { identity_text::<64>(offer.sha256) }),
        };
        if offer.validate().is_err() {
            return Status::Invalid;
        }
        get_or_return!(validate_fd(fd, offer.size));
        let call = get_or_return!(Call::new(unsafe { cancel.as_ref() }));
        let reply = get_or_return!(action(
            client,
            &call,
            ControlFileAction::Start {
                selection,
                review,
                offer
            },
            Some(fd)
        ));
        mutation_result(reply)
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_control_file_cancel(
    client: *const MysyncClient,
    cancel: *mut MysyncCancel,
    owner: MysyncSlice,
    device: MysyncSlice,
    offer: MysyncSlice,
) -> i32 {
    ffi(|| {
        let client = require_client!(client);
        let selection = get_or_return!(unsafe { selection(owner, device) });
        let offer_id = get_or_return!(unsafe { identity_text::<32>(offer) });
        let call = get_or_return!(Call::new(unsafe { cancel.as_ref() }));
        let reply = get_or_return!(action(
            client,
            &call,
            ControlFileAction::Cancel {
                selection,
                offer_id
            },
            None
        ));
        mutation_result(reply)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::control_file_exchange::ControlFilePhase;
    use std::{
        os::fd::FromRawFd,
        os::unix::{fs::PermissionsExt, net::UnixListener},
        thread,
    };
    fn ident() -> Identity {
        Identity {
            account: "a".repeat(64),
            local_device: "b".repeat(64),
        }
    }
    fn selected() -> ControlFileSelection {
        ControlFileSelection {
            owner: "d".repeat(64),
            device: "c".repeat(64),
        }
    }
    fn receive_source(socket: &UnixStream) -> File {
        let mut marker = 0u8;
        let mut iov = libc::iovec {
            iov_base: (&mut marker as *mut u8).cast(),
            iov_len: 1,
        };
        let mut storage = [0usize; 8];
        let mut msg: libc::msghdr = unsafe { mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = storage.as_mut_ptr().cast();
        msg.msg_controllen = mem::size_of_val(&storage);
        assert_eq!(
            unsafe { libc::recvmsg(socket.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) },
            1
        );
        assert_eq!(marker, SOURCE_FD_MARKER);
        assert_eq!(msg.msg_flags & (libc::MSG_CTRUNC | libc::MSG_TRUNC), 0);
        let header = unsafe { libc::CMSG_FIRSTHDR(&msg) };
        assert!(!header.is_null());
        assert_eq!(
            unsafe { ((*header).cmsg_level, (*header).cmsg_type) },
            (libc::SOL_SOCKET, libc::SCM_RIGHTS)
        );
        assert_eq!(unsafe { (*header).cmsg_len }, unsafe {
            libc::CMSG_LEN(mem::size_of::<RawFd>() as u32)
        } as usize);
        assert!(unsafe { libc::CMSG_NXTHDR(&msg, header) }.is_null());
        let fd = unsafe { ptr::read_unaligned(libc::CMSG_DATA(header).cast::<RawFd>()) };
        assert_ne!(
            unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
        unsafe { File::from_raw_fd(fd) }
    }
    #[test]
    fn original_readable_regular_fd_single_kernel_marker_cloexec() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owned");
        fs::write(&path, b"typed fixture").unwrap();
        let source = File::open(&path).unwrap();
        let fd = source.as_raw_fd();
        assert_eq!(validate_fd(fd, 13), Ok(()));
        assert_eq!(validate_fd(fd, 12), Err(Status::Invalid));
        assert_eq!(validate_fd(-1, 13), Err(Status::Invalid));
        let directory = File::open(dir.path()).unwrap();
        assert_eq!(validate_fd(directory.as_raw_fd(), 0), Err(Status::Invalid));
        let writable = OpenOptions::new().write(true).open(&path).unwrap();
        assert_eq!(validate_fd(writable.as_raw_fd(), 13), Err(Status::Invalid));
        let (client, mut server) = UnixStream::pair().unwrap();
        let stream = DeadlineStream {
            stream: client,
            deadline: Some(Instant::now() + Duration::from_secs(2)),
        };
        send_source(&stream, fd).unwrap();
        stream.stream.shutdown(std::net::Shutdown::Write).unwrap();
        let mut original = receive_source(&server);
        let mut trailing = [0];
        assert_eq!(server.read(&mut trailing).unwrap(), 0);
        let mut data = Vec::new();
        original.read_to_end(&mut data).unwrap();
        assert_eq!(data, b"typed fixture");
        assert_eq!(source.metadata().unwrap().len(), 13); // borrowed caller FD still owned
    }
    fn fixture_listener(path: &Path) -> UnixListener {
        let l = UnixListener::bind(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        l
    }
    fn accept(l: &UnixListener, mode: u8) -> UnixStream {
        let (mut s, _) = l.accept().unwrap();
        let id = ident();
        wire::write_identity(&mut s, &id.account, &id.local_device).unwrap();
        assert_eq!(
            wire::read_confirmation(&mut s, wire::CONTROL_FILE_ACTOR, &id.account).unwrap(),
            mode != 0
        );
        s
    }
    #[test]
    fn mode7_exact_start_original_fd_terminal_eof_no_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = dir.path().join("sock");
        let l = fixture_listener(&endpoint);
        let source = dir.path().join("file");
        fs::write(&source, b"file").unwrap();
        let original = File::open(&source).unwrap();
        fs::remove_file(&source).unwrap(); // no path exists to substitute
        let expected = TransferOffer {
            id: "e".repeat(32),
            file_name: "file".into(),
            size: 4,
            sha256: "f".repeat(64),
        };
        let expected_server = expected.clone();
        let server = thread::spawn(move || {
            drop(accept(&l, wire::IDENTITY_ONLY));
            let mut s = accept(&l, wire::CONTROL_FILE_ACTOR);
            assert_eq!(
                ControlFileAction::read(&mut s).unwrap(),
                ControlFileAction::Start {
                    selection: selected(),
                    review: "1".repeat(64),
                    offer: expected_server
                }
            );
            let mut received = receive_source(&s);
            let mut bytes = Vec::new();
            received.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, b"file");
            let mut extra = [0];
            assert_eq!(s.read(&mut extra).unwrap(), 0);
            wire::write_reply(&mut s, &Reply::Applied).unwrap();
        });
        let c = open_path(endpoint, &Call::new(None).unwrap()).unwrap();
        let call = Call::new(None).unwrap();
        assert_eq!(
            action(
                &c,
                &call,
                ControlFileAction::Start {
                    selection: selected(),
                    review: "1".repeat(64),
                    offer: expected
                },
                Some(original.as_raw_fd())
            ),
            Ok(Reply::Applied)
        );
        server.join().unwrap();
        assert_eq!(original.metadata().unwrap().len(), 4);
    }
    #[test]
    fn status_v2_failure_projection_preserves_identity_and_v1_does_not_misreport(){
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("dummy");fs::write(&path,b"owned").unwrap();
        let client=MysyncClient{path:path.clone(),generation:File::open(&path).unwrap(),identity:ident()};
        let failure=ControlFileFailure{offer_id:"e".repeat(32),account:ident().account,device:selected().device,size:4,sha256:"f".repeat(64),
            reason:centeral_sdk::control_file_exchange::ControlFileFailureReason::LanesUnavailable,pending:4,exhausted:0,free:0};
        let offer=failure.offer_id.clone();let value=ControlFileObservation::NotAdmitted(failure.clone());
        assert!(matches!(observation(value.clone(),&client,&selected(),&offer),Err(Status::Rejected)));
        let valid=observation_v2(value,&client,&selected(),&offer).unwrap();
        assert_eq!(valid.base.kind,3);assert_eq!(valid.base.has_receipt,0);
        assert_eq!((valid.failure.reason,valid.failure.pending,valid.failure.exhausted,valid.failure.free),(4,4,0,0));
        assert_eq!(valid.failure.offer_id,[b'e';32]);assert_eq!(valid.failure.sha256,[b'f';64]);
        let mut foreign=failure;foreign.device="2".repeat(64);
        assert!(matches!(observation_v2(ControlFileObservation::NotAdmitted(foreign),&client,&selected(),&offer),Err(Status::Unknown)));
    }

    #[test]
    fn status_refuses_foreign_receipt_even_when_wire_valid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dummy");
        fs::write(&path, b"owned").unwrap();
        let c = MysyncClient {
            path: path.clone(),
            generation: File::open(&path).unwrap(),
            identity: ident(),
        };
        let mut original = ControlFileReceipt {
            offer_id: "e".repeat(32),
            account: ident().account,
            device: selected().device,
            size: 4,
            sha256: "f".repeat(64),
            acknowledged: 4,
            phase: ControlFilePhase::Completed,
        };
        let expected = original.offer_id.clone();
        let valid = observation(
            ControlFileObservation::Durable(original.clone()),
            &c,
            &selected(),
            &expected,
        )
        .unwrap();
        assert_eq!(valid.kind, 2);
        assert_eq!(valid.receipt.phase, 5);
        assert_eq!(valid.receipt.acknowledged, 4);
        original.device = "2".repeat(64);
        assert!(matches!(
            observation(
                ControlFileObservation::Durable(original),
                &c,
                &selected(),
                &expected
            ),
            Err(Status::Unknown)
        ));
    }
}
