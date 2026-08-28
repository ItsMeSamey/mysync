//! C wrappers

extern crate libc;
use libc::size_t;

use std::{
    ffi::{c_char, c_uchar, c_ulonglong, CStr, CString},
    ptr, slice,
};

use tokio::runtime::Runtime;

use crate::Hyperbee;

type RuntimePointer = *mut Runtime;
type HyperbeePointer = *mut Hyperbee;
type HbDiskPointer = HyperbeePointer;

/// Type of callback we pass results to
/// seq == 0 means the key was not found
pub type HbGetResultCallback = unsafe extern "C" fn(
    error_code: i64,
    error_message: *const c_char,
    seq: c_ulonglong,
    value_buff: *mut u8,
    value_len: size_t,
);

/// Take a Rust thing and create a pointer to pass C, and make rust "forget" about
/// it so the underlying memory is not freed
fn to_c<T>(obj: T) -> *mut T {
    Box::into_raw(Box::new(obj))
}

/// Borrow an object owned by the C caller.
///
/// The pointer remains owned by C until the corresponding `close_*` call.
unsafe fn from_c_ref<'a, T>(pointer: *mut T) -> Option<&'a T> {
    pointer.as_ref()
}

#[no_mangle]
unsafe extern "C" fn deallocate_rust_string(ptr: *mut c_char) {
    if !ptr.is_null() {
        drop(CString::from_raw(ptr));
    }
}

/// This is intended for the C code to call for deallocating the
/// Rust-allocated u8 array.
/// https://stackoverflow.com/questions/39224904/how-to-expose-a-rust-vect-to-ffi/39270881#39270881
#[no_mangle]
unsafe extern "C" fn deallocate_rust_buffer(ptr: *mut u8, len: size_t) {
    if !ptr.is_null() {
        let slice = std::ptr::slice_from_raw_parts_mut(ptr, len);
        drop(Box::from_raw(slice));
    }
}

pub fn string_from_c_str(c_str: *const c_char) -> Option<String> {
    if c_str.is_null() {
        return None;
    }
    unsafe { Some(CStr::from_ptr(c_str).to_string_lossy().into_owned()) }
}

/// Initialize the async runtime
#[no_mangle]
// TODO handle errors
pub extern "C" fn init_runtime() -> RuntimePointer {
    match Runtime::new() {
        Ok(rt) => to_c(rt),
        Err(_e) => {
            // TODO use tracing: println!("Error setting up runtime!: {}", e);
            ptr::null_mut()
        }
    }
}

/// Close async runtime
#[no_mangle]
pub unsafe extern "C" fn close_runtime(rt: RuntimePointer) {
    if !rt.is_null() {
        drop(Box::from_raw(rt));
    }
}

#[no_mangle]
pub unsafe extern "C" fn close_hyperbee(hb: HbDiskPointer) {
    if !hb.is_null() {
        drop(Box::from_raw(hb));
    }
}

pub fn c_vec_from_vec<T>(vec: Vec<T>) -> (*mut T, size_t) {
    if vec.is_empty() {
        return (ptr::null_mut(), 0);
    }
    let boxed = vec.into_boxed_slice();
    let len = boxed.len();
    let ptr = Box::into_raw(boxed) as *mut T;
    (ptr, len)
}

/// Load a Hyperbee from a directory
#[no_mangle]
// TODO handle errors
pub unsafe extern "C" fn hyperbee_from_storage_directory(
    rt: RuntimePointer,
    storage_directory: *const c_char,
) -> HyperbeePointer {
    let Some(rt) = from_c_ref(rt) else {
        return ptr::null_mut();
    };
    let storage_directory = match string_from_c_str(storage_directory) {
        None => {
            // TODO use tracing: println!("No `storage_directory` provided to connect to");
            return ptr::null_mut();
        }
        Some(x) => x,
    };

    let hb = rt.block_on(async { Hyperbee::from_storage_dir(storage_directory).await });
    match hb {
        Ok(r) => to_c(r),
        Err(_) => ptr::null_mut(),
    }
}

unsafe fn vec_from_c_vec(bytes: *const c_uchar, bytes_length: size_t) -> Option<Vec<u8>> {
    if bytes_length == 0 {
        return Some(Vec::new());
    }
    if bytes.is_null() {
        return None;
    }
    Some(slice::from_raw_parts(bytes, bytes_length).to_vec())
}

fn callback_message(message: &str) -> *mut c_char {
    // Error strings should never contain interior NULs, but replace them rather
    // than panicking across the C ABI if an upstream error does.
    let clean = message.replace('\0', "\u{fffd}");
    CString::new(clean)
        .unwrap_or_else(|_| CString::default())
        .into_raw()
}

#[no_mangle]
pub unsafe extern "C" fn hb_get(
    rt: RuntimePointer,
    hb: HbDiskPointer,
    key_buff: *const c_uchar,
    key_size: size_t,
    callback: Option<HbGetResultCallback>,
) -> i32 {
    let Some(callback) = callback else {
        return -1;
    };
    let Some(rt) = from_c_ref(rt) else {
        return -1;
    };
    let Some(hb) = from_c_ref(hb) else {
        return -1;
    };
    let Some(rkey) = vec_from_c_vec(key_buff, key_size) else {
        return -1;
    };

    // Clone the Rust handle before spawning. The C caller may legally close its
    // opaque Hyperbee pointer as soon as this function returns; retaining a
    // borrowed Box in the task would otherwise become a use-after-free.
    let hb = hb.clone();
    rt.spawn(async move {
        match hb.get(&rkey).await {
            Ok(Some((seq, value))) => {
                let (value_buff, value_len) = value.map(c_vec_from_vec).unwrap_or((ptr::null_mut(), 0));
                unsafe { callback(0, ptr::null(), seq, value_buff, value_len) };
            }
            Ok(None) => {
                unsafe { callback(0, ptr::null(), 0, ptr::null_mut(), 0) };
            }
            Err(error) => {
                let message = callback_message(&error.to_string());
                unsafe { callback(1, message, 0, ptr::null_mut(), 0) };
            }
        }
    });
    0
}
