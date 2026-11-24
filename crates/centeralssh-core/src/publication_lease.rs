//! Cross-process ownership of saved shell services.
//! Lock files remain after release; only the operating-system lock denotes ownership.

use crate::{APP_ID, Error, Result};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

const BUSY_MESSAGE: &str =
    "This shell is already running in another Centeral window. Stop it there before changing it.";

pub(crate) fn busy() -> Error {
    Error::Config(BUSY_MESSAGE.into())
}

pub(crate) fn is_busy(error: &Error) -> bool {
    matches!(error, Error::Config(message) if message == BUSY_MESSAGE)
}

pub(crate) struct PublicationLease {
    _file: File,
}

impl PublicationLease {
    pub(crate) fn try_acquire(root: &Path, key: (&str, &str, &str)) -> Result<Self> {
        let path = lease_path(root, key);
        let parent = path
            .parent()
            .ok_or_else(|| Error::Config("invalid shell ownership path".into()))?;
        std::fs::create_dir_all(parent).map_err(config_error)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(config_error)?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => Err(busy()),
            Err(std::fs::TryLockError::Error(error)) => Err(config_error(error)),
        }
    }
}

fn lease_path(root: &Path, key: (&str, &str, &str)) -> PathBuf {
    let mut path = root.join("runtime-owners").join(APP_ID);
    for (label, value) in [("account", key.0), ("device", key.1), ("service", key.2)] {
        path.push(label);
        let encoded = hex::encode(value.as_bytes());
        if encoded.is_empty() {
            path.push("_");
        } else {
            // IDs remain opaque. Encoding prevents path interpretation; chunks
            // keep long identifiers below a filesystem component limit.
            for chunk in encoded.as_bytes().chunks(120) {
                path.push(std::str::from_utf8(chunk).expect("hexadecimal is ASCII"));
            }
        }
    }
    path.join("owner.lock")
}

fn config_error(error: impl std::fmt::Display) -> Error {
    Error::Config(format!("shell ownership: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn assert_busy(result: Result<PublicationLease>) {
        match result {
            Err(Error::Config(message)) if message == BUSY_MESSAGE => {}
            Err(error) => panic!("expected ownership contention, got {error}"),
            Ok(_) => panic!("a competing owner unexpectedly acquired the lease"),
        }
    }

    #[test]
    fn independent_account_device_and_service_owners_do_not_contend() {
        let root = tempfile::tempdir().unwrap();
        let first =
            PublicationLease::try_acquire(root.path(), ("account", "device", "service")).unwrap();
        assert_busy(PublicationLease::try_acquire(
            root.path(),
            ("account", "device", "service"),
        ));
        let _other_account =
            PublicationLease::try_acquire(root.path(), ("other", "device", "service")).unwrap();
        let _other_device =
            PublicationLease::try_acquire(root.path(), ("account", "other", "service")).unwrap();
        let _other_service =
            PublicationLease::try_acquire(root.path(), ("account", "device", "other")).unwrap();
        let lock_path = lease_path(root.path(), ("account", "device", "service"));
        drop(first);
        assert!(
            lock_path.is_file(),
            "release must not unlink the ownership file"
        );
        let _successor =
            PublicationLease::try_acquire(root.path(), ("account", "device", "service")).unwrap();
    }

    #[test]
    fn opaque_identifiers_remain_inside_the_configuration_directory() {
        let root = tempfile::tempdir().unwrap();
        let key = ("../account", "/absolute/device", "a/../service");
        let path = lease_path(root.path(), key);
        assert!(path.starts_with(root.path()));
        assert!(
            !path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        );
        let _lease = PublicationLease::try_acquire(root.path(), key).unwrap();
        assert!(path.is_file());
    }

    #[test]
    fn lease_probe_process() {
        let Some(root) = std::env::var_os("CENTERAL_TEST_PUBLICATION_LEASE_ROOT") else {
            let root = tempfile::tempdir().unwrap();
            let lease =
                PublicationLease::try_acquire(root.path(), ("account", "device", "service"))
                    .unwrap();
            drop(lease);
            assert!(
                PublicationLease::try_acquire(root.path(), ("account", "device", "service"))
                    .is_ok()
            );
            return;
        };
        let result =
            PublicationLease::try_acquire(Path::new(&root), ("account", "device", "service"));
        let expected_busy = std::env::var_os("CENTERAL_TEST_PUBLICATION_LEASE_BUSY").is_some();
        if expected_busy {
            assert_busy(result);
        } else {
            result.unwrap();
        }
    }

    #[test]
    fn another_process_cannot_take_a_live_lease_and_can_take_a_released_one() {
        let root = tempfile::tempdir().unwrap();
        let lease =
            PublicationLease::try_acquire(root.path(), ("account", "device", "service")).unwrap();
        let run = |busy: bool| {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .arg("--exact")
                .arg("publication_lease::tests::lease_probe_process")
                .arg("--nocapture")
                .env("CENTERAL_TEST_PUBLICATION_LEASE_ROOT", root.path());
            if busy {
                command.env("CENTERAL_TEST_PUBLICATION_LEASE_BUSY", "1");
            } else {
                command.env_remove("CENTERAL_TEST_PUBLICATION_LEASE_BUSY");
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "child failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "the child must run its exact ownership assertion"
            );
        };
        run(true);
        drop(lease);
        run(false);
    }
}
