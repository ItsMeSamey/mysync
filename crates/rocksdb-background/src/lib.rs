//! Safe wrappers for RocksDB background-work controls no longer exposed by rust-rocksdb.

#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

use rocksdb::{AsRawPtr, DB, ffi_raw};
use std::ffi::CStr;

/// Pause RocksDB flush and compaction background work.
#[forbid(unsafe_code)]
pub fn pause(db: &DB) -> Result<(), String> {
    transition(db, true)
}

/// Resume RocksDB flush and compaction background work.
#[forbid(unsafe_code)]
pub fn resume(db: &DB) -> Result<(), String> {
    transition(db, false)
}

fn transition(db: &DB, pause: bool) -> Result<(), String> {
    let mut error = std::ptr::null_mut();
    // SAFETY: the DB borrow remains live through both native calls. Its
    // pointer is neither retained nor exposed outside this private function.
    let raw = unsafe { db.as_raw_ptr() };
    if pause {
        // SAFETY: the shared DB borrow keeps raw alive for this thread-safe
        // operation. error is a valid writable, initially-null out-parameter.
        unsafe { ffi_raw::rocksdb_pause_background_work(raw, &mut error) };
    } else {
        // SAFETY: the same live DB and valid error out-parameter as above.
        unsafe { ffi_raw::rocksdb_continue_background_work(raw, &mut error) };
    }
    if error.is_null() {
        return Ok(());
    }
    // SAFETY: a failed RocksDB C call returns an owned NUL-terminated string.
    // Copy it before releasing it; no borrowed view escapes this function.
    let message = unsafe { CStr::from_ptr(error) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: error came from RocksDB, has not been freed, and no borrowed
    // string survives the owned copy. Free once with its matching allocator.
    unsafe { ffi_raw::rocksdb_free(error.cast()) };
    Err(message)
}
