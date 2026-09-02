//! Safe wrappers for RocksDB background-work controls no longer exposed by rust-rocksdb.

use rocksdb::{AsRawPtr, DB, ffi_raw};
use std::ffi::CStr;

/// Pause RocksDB flush and compaction background work.
pub fn pause(db: &DB) -> Result<(), String> {
    transition(db, true)
}

/// Resume RocksDB flush and compaction background work.
pub fn resume(db: &DB) -> Result<(), String> {
    transition(db, false)
}

fn transition(db: &DB, pause: bool) -> Result<(), String> {
    let mut error = std::ptr::null_mut();
    // SAFETY: `db` stays borrowed for the entire call, so its RocksDB pointer is
    // live. RocksDB owns the returned error string and requires `rocksdb_free`.
    unsafe {
        let raw = db.as_raw_ptr();
        if pause {
            ffi_raw::rocksdb_pause_background_work(raw, &mut error);
        } else {
            ffi_raw::rocksdb_continue_background_work(raw, &mut error);
        }
        if error.is_null() {
            return Ok(());
        }
        let message = CStr::from_ptr(error).to_string_lossy().into_owned();
        ffi_raw::rocksdb_free(error.cast());
        Err(message)
    }
}
