// SPDX-License-Identifier: MIT
use super::*;
use centeral_sdk::control_portable_exchange::{
    CONTROL_CHUNK_BYTES, CONTROL_HEAD_WAIT_SECS, ControlHeadEvent, ControlPortableCommandRef as Command, decode_control_roster, writer_for,
};
const CONTROL_DEADLINE: Duration = Duration::from_secs(40);
pub struct MysyncControlPortable(RetainedSession);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_control_portable_open(
    client: *const MysyncClient,
    cancel: *mut MysyncCancel,
    expected: MysyncSlice,
    out: *mut *mut MysyncControlPortable,
    roster: *mut *mut MysyncRoster,
) -> i32 {
    ffi(|| {
        if !out.is_null() {
            unsafe {
                *out = ptr::null_mut();
            }
        }
        if !roster.is_null() {
            unsafe {
                *roster = ptr::null_mut();
            }
        }
        if out.is_null() || roster.is_null() {
            return Status::Invalid;
        }
        let Some(client) = (unsafe { client.as_ref() }) else {
            return Status::Invalid;
        };
        let expected = match unsafe { slice(expected, 64) } {
            Ok(v) => v,
            Err(s) => return s,
        };
        if !expected.is_empty() {
            let Ok(id) = std::str::from_utf8(expected) else {
                return Status::Invalid;
            };
            if !valid_id(id) {
                return Status::Invalid;
            }
            if id != client.identity.account {
                return Status::AccountChanged;
            }
        }
        let call = match Call::new(unsafe { cancel.as_ref() }) {
            Ok(c) => c,
            Err(s) => return s,
        };
        // Mode 5 admission may seed the historical resource. Once its
        // confirmation starts, cancellation or a lost reply cannot prove
        // that no seed occurred; preserve Unknown rather than a replay hint.
        let mut stream = match connect(&client.path, &client.generation, &call) {
            Ok(v) => v,
            Err(s) => return s,
        };
        let identity = match wire::read_identity(&mut stream) {
            Ok(v) => v,
            Err(_) => return call.before_send(),
        };
        if identity != client.identity {
            return Status::AccountChanged;
        }
        if call.check().is_err() {
            return Status::Cancelled;
        }
        if wire::write_confirmation(&mut stream, wire::CONTROL_PORTABLE, Some(&identity.account))
            .is_err()
            || call.check().is_err()
        {
            return Status::Unknown;
        }
        stream.set_deadline(Some(Instant::now() + CONTROL_DEADLINE));
        let values = match wire::read_reply(&mut stream) {
            Reply::Value(value) => {
                match decode_control_roster(&value, &client.identity.local_device) {
                    Ok(ids) => ids
                        .into_iter()
                        .map(|id| id.into_bytes().try_into().expect("validated roster ID"))
                        .collect(),
                    Err(_) => return Status::Unknown,
                }
            }
            Reply::Rejected => return Status::Rejected,
            _ => return Status::Unknown,
        };
        if call.check().is_err() {
            return Status::Unknown;
        }
        let session = match RetainedSession::new(client, stream) {
            Ok(v) => v,
            Err(_) => return Status::Unknown,
        };
        unsafe {
            *out = Box::into_raw(Box::new(MysyncControlPortable(session)));
            *roster = Box::into_raw(Box::new(MysyncRoster(values)));
        }
        Status::Ok
    })
}
fn command(
    session: &MysyncControlPortable,
    cancel: Option<&MysyncCancel>,
    command: Command<'_>,
) -> Result<Reply, Status> {
    let deadline = if matches!(command, Command::WaitHeads) { CONTROL_DEADLINE + Duration::from_secs(CONTROL_HEAD_WAIT_SECS) } else { CONTROL_DEADLINE };
    session
        .0
        .with_command(cancel, Some(deadline), |stream, call| {
            if call.check().is_err() {
                return (Err(Status::Cancelled), false);
            }
            if command.write(stream).is_err() {
                return (Err(Status::Unknown), false);
            }
            let closing = matches!(command, Command::Close);
            let reply = if closing {
                complete_reply(stream)
            } else {
                wire::read_reply(stream)
            };
            if call.check().is_err() {
                return (Err(Status::Unknown), false);
            }
            let valid = match (&command, &reply) {
                (Command::WaitHeads, Reply::Value(v)) => ControlHeadEvent::decode(v).is_ok(),
                (Command::Read { .. }, Reply::Value(v)) => v.len() <= CONTROL_CHUNK_BYTES,
                (Command::Read { .. }, Reply::Absent)
                | (Command::Write { .. } | Command::Close, Reply::Applied) => true,
                (_, Reply::Rejected) => return (Err(Status::Rejected), false),
                _ => false,
            };
            if valid {
                (Ok(reply), !closing)
            } else {
                (Err(Status::Unknown), false)
            }
        })
}
unsafe fn key<'a>(input: MysyncSlice) -> Result<&'a str, Status> {
    let key = unsafe { text(input, 152) }?;
    writer_for(key).map_err(|_| Status::Invalid)?;
    Ok(key)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_control_portable_read(
    session: *const MysyncControlPortable,
    cancel: *mut MysyncCancel,
    input: MysyncSlice,
    out: *mut *mut MysyncBuffer,
) -> i32 {
    ffi(|| {
        if out.is_null() {
            return Status::Invalid;
        }
        unsafe {
            *out = ptr::null_mut();
        }
        let Some(session) = (unsafe { session.as_ref() }) else {
            return Status::Invalid;
        };
        let key = match unsafe { key(input) } {
            Ok(v) => v,
            Err(s) => return s,
        };
        match command(session, unsafe { cancel.as_ref() }, Command::Read { key }) {
            Ok(reply) => unsafe { value_result(reply, out, true) },
            Err(s) => s,
        }
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_control_portable_write(
    session: *const MysyncControlPortable,
    cancel: *mut MysyncCancel,
    input: MysyncSlice,
    value: MysyncSlice,
) -> i32 {
    ffi(|| {
        let Some(session) = (unsafe { session.as_ref() }) else {
            return Status::Invalid;
        };
        let key = match unsafe { key(input) } {
            Ok(v) => v,
            Err(s) => return s,
        };
        let bytes = match unsafe { slice(value, CONTROL_CHUNK_BYTES) } {
            Ok(v) => v,
            Err(s) => return s,
        };
        match command(
            session,
            unsafe { cancel.as_ref() },
            Command::Write { key, bytes },
        ) {
            Ok(reply) => mutation_result(reply),
            Err(s) => s,
        }
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_control_portable_wait_heads(
    session: *const MysyncControlPortable, cancel: *mut MysyncCancel, out: *mut u8,
) -> i32 {
    ffi(|| {
        if out.is_null() { return Status::Invalid; }
        unsafe { *out = 0; }
        let Some(session) = (unsafe { session.as_ref() }) else { return Status::Invalid; };
        match command(session, unsafe { cancel.as_ref() }, Command::WaitHeads) {
            Ok(Reply::Value(v)) => match ControlHeadEvent::decode(&v) {
                Ok(event) => { unsafe { *out = event as u8; } Status::Ok }
                Err(_) => Status::Unknown,
            },
            Ok(_) => Status::Unknown,
            Err(s) => s,
        }
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_control_portable_close(
    session: *const MysyncControlPortable,
    cancel: *mut MysyncCancel,
) -> i32 {
    ffi(|| {
        let Some(session) = (unsafe { session.as_ref() }) else {
            return Status::Invalid;
        };
        match command(session, unsafe { cancel.as_ref() }, Command::Close) {
            Ok(reply) => mutation_result(reply),
            Err(s) => s,
        }
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_control_portable_free(session: *mut MysyncControlPortable) {
    if !session.is_null() {
        drop(unsafe { Box::from_raw(session) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::control_portable_exchange::{
        ControlPortableCommand, encode_control_roster, read_control_command,
    };
    use std::{
        os::unix::{fs::PermissionsExt, net::UnixListener},
        sync::{Arc, mpsc},
        thread,
    };
    fn id() -> Identity {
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
    fn accept(l: &UnixListener, mode: u8) -> UnixStream {
        let (mut s, _) = l.accept().unwrap();
        let id = id();
        wire::write_identity(&mut s, &id.account, &id.local_device).unwrap();
        assert_eq!(
            wire::read_confirmation(&mut s, wire::CONTROL_PORTABLE, &id.account).unwrap(),
            mode != 0
        );
        s
    }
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
    fn setup(l: &UnixListener) -> UnixStream {
        drop(accept(l, wire::IDENTITY_ONLY));
        let mut s = accept(l, wire::CONTROL_PORTABLE);
        let local = id().local_device;
        let roster = encode_control_roster(&[local.clone(), "c".repeat(64)], &local).unwrap();
        wire::write_reply(&mut s, &Reply::Value(roster)).unwrap();
        s
    }
    fn open(path: PathBuf) -> MysyncControlPortable {
        let c = open_path(path, &Call::new(None).unwrap()).unwrap();
        let mut s = ptr::null_mut();
        let mut roster = ptr::null_mut();
        let expected = id().account;
        assert_eq!(
            unsafe {
                mysync_v1_control_portable_open(
                    &c,
                    ptr::null_mut(),
                    borrowed(expected.as_bytes()),
                    &mut s,
                    &mut roster,
                )
            },
            Status::Ok as i32
        );
        assert_eq!(unsafe { (*roster).0.len() }, 2);
        unsafe {
            mysync_v1_roster_free(roster);
            *Box::from_raw(s)
        }
    }
    #[test]
    fn exact_retained_empty_absence_write_close() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("socket");
        let l = listener(&path);
        let key = format!("writer/{}/index", id().local_device);
        let remote_key = key.clone();
        let actor = thread::spawn(move || {
            let mut s = setup(&l);
            assert_eq!(
                read_control_command(&mut s).unwrap(),
                ControlPortableCommand::Read {
                    key: remote_key.clone()
                }
            );
            wire::write_reply(&mut s, &Reply::Absent).unwrap();
            assert_eq!(
                read_control_command(&mut s).unwrap(),
                ControlPortableCommand::Read {
                    key: remote_key.clone()
                }
            );
            wire::write_reply(&mut s, &Reply::Value(vec![])).unwrap();
            assert_eq!(
                read_control_command(&mut s).unwrap(),
                ControlPortableCommand::Write {
                    key: remote_key,
                    bytes: vec![0, 255]
                }
            );
            wire::write_reply(&mut s, &Reply::Applied).unwrap();
            assert_eq!(
                read_control_command(&mut s).unwrap(),
                ControlPortableCommand::Close
            );
            wire::write_reply(&mut s, &Reply::Applied).unwrap();
        });
        let h = open(path);
        assert_eq!(
            command(&h, None, Command::Read { key: &key }),
            Ok(Reply::Absent)
        );
        assert_eq!(
            command(&h, None, Command::Read { key: &key }),
            Ok(Reply::Value(vec![]))
        );
        assert_eq!(
            command(
                &h,
                None,
                Command::Write {
                    key: &key,
                    bytes: &[0, 255]
                }
            ),
            Ok(Reply::Applied)
        );
        assert_eq!(command(&h, None, Command::Close), Ok(Reply::Applied));
        assert_eq!(command(&h, None, Command::Close), Err(Status::Unavailable));
        actor.join().unwrap();
    }
    #[test]
    fn head_wait_exact_receipts_and_malformed_retires() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("socket");
        let l = listener(&path);
        let actor = thread::spawn(move || {
            let mut s = setup(&l);
            for value in [vec![1], vec![2], vec![3], vec![1,2]] {
                assert_eq!(read_control_command(&mut s).unwrap(), ControlPortableCommand::WaitHeads);
                wire::write_reply(&mut s, &Reply::Value(value)).unwrap();
            }
        });
        let h = open(path);
        for expected in [1,2,3] {
            let mut out = 0;
            assert_eq!(unsafe { mysync_v1_control_portable_wait_heads(&h, ptr::null_mut(), &mut out) }, Status::Ok as i32);
            assert_eq!(out, expected);
        }
        let mut out = 255;
        assert_eq!(unsafe { mysync_v1_control_portable_wait_heads(&h, ptr::null_mut(), &mut out) }, Status::Unknown as i32);
        assert_eq!(out, 0);
        assert_eq!(command(&h,None,Command::WaitHeads), Err(Status::Unavailable));
        actor.join().unwrap();
    }
    #[test]
    fn cancel_head_wait_retires_exact_original_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("socket");
        let l = listener(&path);
        let (tx, rx) = mpsc::channel();
        let actor = thread::spawn(move || {
            let mut s = setup(&l);
            assert_eq!(read_control_command(&mut s).unwrap(), ControlPortableCommand::WaitHeads);
            tx.send(()).unwrap();
            let mut byte = [0];
            assert_eq!(s.read(&mut byte).unwrap(), 0);
        });
        let h = Arc::new(open(path));
        let cancel = Arc::new(MysyncCancel::new());
        let child=h.clone(); let token=cancel.clone();
        let worker=thread::spawn(move || command(&child,Some(&token),Command::WaitHeads));
        rx.recv().unwrap();
        assert_eq!(command(&h,None,Command::WaitHeads),Err(Status::Busy));
        cancel.request();
        assert_eq!(worker.join().unwrap(),Err(Status::Unknown));
        assert_eq!(command(&h,None,Command::WaitHeads),Err(Status::Unavailable));
        actor.join().unwrap();
    }
    #[test]
    fn cancel_active_exact_socket_and_no_rebind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("socket");
        let l = listener(&path);
        let (tx, rx) = mpsc::channel();
        let actor = thread::spawn(move || {
            let mut s = setup(&l);
            assert!(matches!(
                read_control_command(&mut s).unwrap(),
                ControlPortableCommand::Write { .. }
            ));
            tx.send(()).unwrap();
            let mut byte = [0];
            assert_eq!(s.read(&mut byte).unwrap(), 0);
        });
        let h = Arc::new(open(path));
        let cancel = Arc::new(MysyncCancel::new());
        let child = h.clone();
        let token = cancel.clone();
        let key = format!("writer/{}/index", id().local_device);
        let worker = thread::spawn(move || {
            command(
                &child,
                Some(&token),
                Command::Write {
                    key: &key,
                    bytes: b"v",
                },
            )
        });
        rx.recv().unwrap();
        assert_eq!(command(&h, None, Command::Close), Err(Status::Busy));
        cancel.request();
        assert_eq!(worker.join().unwrap(), Err(Status::Unknown));
        assert_eq!(command(&h, None, Command::Close), Err(Status::Unavailable));
        actor.join().unwrap();
    }
    #[test]
    fn rejected_reply_retires_original() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("socket");
        let l = listener(&path);
        let actor = thread::spawn(move || {
            let mut s = setup(&l);
            assert_eq!(
                read_control_command(&mut s).unwrap(),
                ControlPortableCommand::Close
            );
            wire::write_reply(&mut s, &Reply::Rejected).unwrap();
        });
        let h = open(path);
        assert_eq!(command(&h, None, Command::Close), Err(Status::Rejected));
        assert_eq!(command(&h, None, Command::Close), Err(Status::Unavailable));
        actor.join().unwrap();
    }
    #[test]
    fn stale_generation_and_pre_cancel_are_not_replayed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("socket");
        let l = listener(&path);
        let actor = thread::spawn(move || {
            let mut s = setup(&l);
            let mut byte = [0];
            assert_eq!(s.read(&mut byte).unwrap(), 0);
        });
        let h = open(path.clone());
        let already = MysyncCancel::new();
        already.request();
        assert_eq!(
            command(&h, Some(&already), Command::Close),
            Err(Status::Cancelled)
        );
        fs::remove_file(&path).unwrap();
        let successor = listener(&path);
        successor.set_nonblocking(true).unwrap();
        assert_eq!(command(&h, None, Command::Close), Err(Status::Unavailable));
        assert_eq!(
            successor.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        actor.join().unwrap();
    }
    #[test]
    fn admitted_bind_with_lost_receipt_is_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("socket");
        let l = listener(&path);
        let actor = thread::spawn(move || {
            drop(accept(&l, wire::IDENTITY_ONLY));
            drop(accept(&l, wire::CONTROL_PORTABLE));
        });
        let client = open_path(path, &Call::new(None).unwrap()).unwrap();
        let mut h = ptr::null_mut();
        let mut r = ptr::null_mut();
        assert_eq!(
            unsafe {
                mysync_v1_control_portable_open(
                    &client,
                    ptr::null_mut(),
                    borrowed(id().account.as_bytes()),
                    &mut h,
                    &mut r,
                )
            },
            Status::Unknown as i32
        );
        assert!(h.is_null() && r.is_null());
        actor.join().unwrap();
    }
}
