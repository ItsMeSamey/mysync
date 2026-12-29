// SPDX-License-Identifier: MIT
//! Single native entry point. The selected role owns its original runtime;
//! the headless service and clients never load the Qt desktop library.
#[cfg(target_os = "linux")]
#[path = "centeral-account.rs"]
mod account;
#[cfg(target_os = "linux")]
#[path = "centeral-passwords.rs"]
mod passwords;
#[cfg(target_os = "linux")]
#[path = "centeral-provider.rs"]
mod provider;

#[cfg(target_os = "linux")]
mod native {
    use std::{
        ffi::{CString, OsString, c_char, c_int, c_void},
        os::unix::ffi::OsStrExt,
        process::ExitCode,
    };

    #[derive(Debug, PartialEq, Eq)]
    enum Role {
        Gui,
        Provider,
        Wake,
        Help,
    }

    fn select(role: Option<&std::ffi::OsStr>) -> Option<Role> {
        Some(match role {
            None => Role::Gui,
            Some(s) => match s.to_str()? {
                "gui" => Role::Gui,
                "provider" => Role::Provider,
                "wake" => Role::Wake,
                "--help" | "-h" => Role::Help,
                _ => return None,
            },
        })
    }

    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
    }

    // Internal function table passed only to the installed GUI DSO, not
    // exported as part of the public libmysync client API.
    type AccountReply = unsafe extern "C" fn(*mut c_void, *const u8, usize) -> c_int;
    type AccountRequest = unsafe extern "C" fn(
        *const u8, usize, c_int, *mut c_void, AccountReply,
    ) -> c_int;

    unsafe extern "C" fn account_request(
        input: *const u8, len: usize, cancel: c_int,
        context: *mut c_void, reply: AccountReply,
    ) -> c_int {
        use std::os::fd::BorrowedFd;
        if input.is_null() || len == 0 || len > 128 * 1024 || cancel < 0 {
            return 2;
        }
        // The trusted installed DSO owns input and cancel for this synchronous
        // call. Rust duplicates the descriptor; the GUI retains its own.
        let response = std::panic::catch_unwind(|| {
            let bytes = unsafe { std::slice::from_raw_parts(input, len) };
            let original = unsafe { BorrowedFd::borrow_raw(cancel) };
            let duplicate = original.try_clone_to_owned().ok()?;
            Some(super::account::run_ui_request(bytes, duplicate))
        });
        match response {
            Ok(Some(bytes)) if bytes.len() <= 1024 * 1024 => unsafe {
                reply(context, bytes.as_ptr(), bytes.len())
            },
            _ => 1,
        }
    }

    fn gui(program: OsString, args: Vec<OsString>) -> Result<u8, &'static str> {
        let path = std::env::current_exe().map_err(|_| "Cannot locate MySync executable.")?;
        let prefix = path
            .parent()
            .and_then(|p| p.parent())
            .ok_or("Cannot locate MySync installation.")?;
        let library = prefix.join("lib/mysync/libmysync-ui.so");
        let filename = CString::new(library.as_os_str().as_bytes())
            .map_err(|_| "Invalid MySync installation path.")?;
        let values: Vec<CString> = std::iter::once(program)
            .chain(args)
            .map(|value| CString::new(value.as_os_str().as_bytes()))
            .collect::<Result<_, _>>()
            .map_err(|_| "Invalid Qt argument.")?;
        let argc = c_int::try_from(values.len()).map_err(|_| "Too many Qt arguments.")?;
        // Qt may mutate argv strings, so each one must have writable owned storage.
        let mut storage: Vec<Vec<u8>> = values
            .into_iter()
            .map(CString::into_bytes_with_nul)
            .collect();
        let mut argv: Vec<*mut c_char> =
            storage.iter_mut().map(|v| v.as_mut_ptr().cast()).collect();
        argv.push(std::ptr::null_mut());
        // Trusted installed sibling path, never cwd/LD_LIBRARY_PATH discovery.
        // Keep loaded through process teardown: Qt may retain global callbacks.
        let result = unsafe {
            let handle = dlopen(filename.as_ptr(), 2); // RTLD_NOW | RTLD_LOCAL
            if handle.is_null() {
                return Err("Could not load installed MySync desktop library.");
            }
            let symbol = dlsym(handle, c"mysync_ui_main_v2".as_ptr());
            if symbol.is_null() {
                return Err("Installed MySync desktop library has an incompatible ABI.");
            }
            let entry: unsafe extern "C" fn(c_int, *mut *mut c_char, AccountRequest) -> c_int =
                std::mem::transmute(symbol);
            entry(argc, argv.as_mut_ptr(), account_request)
        };
        Ok(u8::try_from(result).unwrap_or(1))
    }

    pub fn dispatch() -> ExitCode {
        let mut all = std::env::args_os();
        let program = all.next().unwrap_or_else(|| "mysync".into());
        let role = all.next();
        let Some(role) = select(role.as_deref()) else {
            eprintln!("Unknown MySync command; use mysync --help.");
            return ExitCode::from(2);
        };
        let args = all.collect::<Vec<_>>();
        match role {
            Role::Gui => match gui(program, args) {
                Ok(code) => ExitCode::from(code),
                Err(message) => {
                    eprintln!("{message}");
                    ExitCode::FAILURE
                }
            },
            Role::Provider => super::provider::run_cli(args),
            Role::Wake if args.is_empty() => match super::passwords::wake() {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("MySync wake failed: {error}");
                    ExitCode::FAILURE
                }
            },
            Role::Wake => ExitCode::from(2),
            Role::Help if args.is_empty() => {
                println!(
                    "Usage: mysync [gui|provider|wake]"
                );
                ExitCode::SUCCESS
            }
            Role::Help => ExitCode::from(2),

        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn exact_role_selection() {
            use std::ffi::OsStr;
            assert_eq!(select(None), Some(Role::Gui));
            for (word, expected) in [
                ("gui", Role::Gui),
                ("provider", Role::Provider),
                ("wake", Role::Wake),
                ("--help", Role::Help),
            ] {
                assert_eq!(select(Some(OsStr::new(word))), Some(expected));
            }
            for word in ["centeral-provider", "account", "control-sync", "folders",
                         "resource-exchange", "ui-host", "unknown", "--Desktop", ""] {
                assert_eq!(select(Some(OsStr::new(word))), None);
            }
        }

    }
}
#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    native::dispatch()
}
#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("The native MySync dispatcher is currently a Linux product.");
    std::process::ExitCode::from(2)
}
