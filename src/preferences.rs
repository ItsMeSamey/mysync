//! Non-secret desktop appearance preferences, independent of account credentials.

use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const MAX_PREFERENCES_BYTES: u64 = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    System,
    Light,
    Dark,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredPreferences {
    theme: ThemeMode,
}

#[derive(Clone, Debug)]
pub struct ThemePreferences {
    path: PathBuf,
}

impl ThemePreferences {
    pub fn for_profile() -> Self {
        Self::at(
            directories::BaseDirs::new()
                .map(|dirs| dirs.config_dir().join("centeral").join("appearance.json"))
                .unwrap_or_else(|| PathBuf::from("./appearance.json")),
        )
    }

    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn load(&self) -> Result<ThemeMode, String> {
        Ok(self
            .read_existing()?
            .map_or(ThemeMode::System, |preferences| preferences.theme))
    }

    fn read_existing(&self) -> Result<Option<StoredPreferences>, String> {
        self.read_existing_bytes()?
            .map(|bytes| {
                serde_json::from_slice(&bytes).map_err(|error| {
                    format!(
                        "invalid appearance preferences at line {}, column {}; existing file retained",
                        error.line(),
                        error.column()
                    )
                })
            })
            .transpose()
    }

    fn read_existing_bytes(&self) -> Result<Option<Vec<u8>>, String> {
        match std::fs::symlink_metadata(&self.path) {
            Ok(metadata) if !metadata.is_file() => {
                return Err("appearance preferences are not a regular file".into());
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("inspect appearance preferences: {error}")),
        }
        let file = std::fs::File::open(&self.path)
            .map_err(|error| format!("read appearance preferences: {error}"))?;
        let mut bytes = Vec::new();
        file.take(MAX_PREFERENCES_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("read appearance preferences: {error}"))?;
        if bytes.len() as u64 > MAX_PREFERENCES_BYTES {
            return Err("appearance preferences exceed the supported size".into());
        }
        Ok(Some(bytes))
    }

    /// Error means no commit was observed. A successful save may carry a
    /// durability warning after the atomic replacement; callers must apply the
    /// committed selection even when displaying that warning.
    pub fn save(&self, theme: ThemeMode) -> Result<Option<String>, String> {
        self.save_with_commit(theme, |temporary, destination| {
            std::fs::rename(temporary, destination)
        })
    }

    fn save_with_commit(
        &self,
        theme: ThemeMode,
        commit: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
    ) -> Result<Option<String>, String> {
        // Do not convert unreadable, malformed or future preferences into
        // defaults and then overwrite them on the next appearance click.
        self.read_existing()?;
        let parent = self
            .path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        #[cfg(unix)]
        let missing = missing_directory_chain(parent);
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("create appearance preferences directory: {error}"))?;
        #[cfg(unix)]
        for directory in missing.iter().rev() {
            let ancestor = directory
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            std::fs::File::open(ancestor)
                .and_then(|directory| directory.sync_all())
                .map_err(|error| format!("sync appearance preferences parent: {error}"))?;
        }
        let temporary = parent.join(format!(
            ".appearance-{}-{:032x}.tmp",
            std::process::id(),
            rand::random::<u128>()
        ));
        let bytes = serde_json::to_vec(&StoredPreferences { theme })
            .map_err(|error| format!("encode appearance preferences: {error}"))?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temporary)
            .map_err(|error| format!("create appearance preferences temporary file: {error}"))?;
        let result = (|| {
            file.write_all(&bytes)
                .map_err(|error| format!("write appearance preferences: {error}"))?;
            file.sync_all()
                .map_err(|error| format!("sync appearance preferences: {error}"))?;
            drop(file);
            // Revalidate after staging so an ordinary external config edit
            // that became unreadable while saving is retained.
            self.read_existing()?;
            let warning = match commit(&temporary, &self.path) {
                Ok(()) => None,
                Err(error) => {
                    // A filesystem can report failure after replacement. The
                    // exact intended bytes are the only accepted postcondition.
                    let committed = self
                        .read_existing_bytes()
                        .ok()
                        .flatten()
                        .is_some_and(|current| current == bytes);
                    if !committed {
                        return Err(format!(
                            "could not confirm appearance preferences commit: {error}"
                        ));
                    }
                    Some(format!(
                        "Appearance saved; its file was verified after a replacement error: {error}"
                    ))
                }
            };
            #[cfg(unix)]
            let warning = match std::fs::File::open(parent)
                .and_then(|directory| directory.sync_all())
            {
                Ok(()) => warning,
                Err(error) => {
                    let sync_warning =
                        format!("Appearance saved, but its directory could not be synced: {error}");
                    Some(match warning {
                        Some(previous) => format!("{previous}. {sync_warning}"),
                        None => sync_warning,
                    })
                }
            };
            Ok(warning)
        })();
        // Only our create_new staging name is eligible for cleanup. It may
        // remain after a reported failure whose postcondition was already met.
        let _ = std::fs::remove_file(&temporary);
        result
    }
}

#[cfg(unix)]
fn missing_directory_chain(path: &Path) -> Vec<PathBuf> {
    let mut missing = Vec::new();
    let mut current = path;
    while !current.exists() {
        missing.push(current.to_path_buf());
        let Some(parent) = current.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() {
            break;
        }
        current = parent;
    }
    missing
}

#[cfg(test)]
mod tests {
    use super::{ThemeMode, ThemePreferences};

    #[test]
    fn absent_appearance_defaults_to_system_without_creating_files() {
        let temporary = tempfile::tempdir().unwrap();
        let parent = temporary.path().join("new-profile");
        let preferences = ThemePreferences::at(parent.join("appearance.json"));
        assert_eq!(preferences.load().unwrap(), ThemeMode::System);
        assert!(!parent.exists());
    }

    #[test]
    fn appearance_roundtrips_through_fresh_owners_without_touching_account() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("appearance.json");
        let account = temporary.path().join("account.json");
        let sentinel = b"synthetic account sentinel, not a credential";
        std::fs::write(&account, sentinel).unwrap();
        for mode in [ThemeMode::Dark, ThemeMode::Light, ThemeMode::System] {
            assert!(ThemePreferences::at(&path).save(mode).unwrap().is_none());
            assert_eq!(ThemePreferences::at(&path).load().unwrap(), mode);
            assert_eq!(std::fs::read(&account).unwrap(), sentinel);
        }
        assert_eq!(std::fs::read_dir(temporary.path()).unwrap().count(), 2);
    }

    #[test]
    fn malformed_or_future_appearance_is_not_overwritten() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("appearance.json");
        let preferences = ThemePreferences::at(&path);
        let cases = [
            b"not json".to_vec(),
            br#"{"theme":"future-mode"}"#.to_vec(),
            br#"{"theme":"dark","future_field":true}"#.to_vec(),
            vec![b' '; 1025],
        ];
        for original in cases {
            std::fs::write(&path, &original).unwrap();
            assert!(preferences.load().is_err());
            assert!(preferences.save(ThemeMode::Light).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), original);
            assert_eq!(std::fs::read_dir(temporary.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn appearance_read_error_is_not_treated_as_absent() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("appearance.json");
        std::fs::create_dir(&path).unwrap();
        let sentinel = path.join("retained");
        std::fs::write(&sentinel, b"retained").unwrap();
        let preferences = ThemePreferences::at(&path);
        assert!(preferences.load().is_err());
        assert!(preferences.save(ThemeMode::Dark).is_err());
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"retained");
    }

    #[test]
    fn failed_appearance_commit_preserves_previous_selection_and_cleans_staging() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("appearance.json");
        let preferences = ThemePreferences::at(&path);
        preferences.save(ThemeMode::Dark).unwrap();
        let original = std::fs::read(&path).unwrap();
        let failure = preferences.save_with_commit(ThemeMode::Light, |_, _| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "ordinary replacement failure",
            ))
        });
        assert!(
            failure
                .unwrap_err()
                .contains("appearance preferences commit")
        );
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(ThemePreferences::at(&path).load().unwrap(), ThemeMode::Dark);
        assert_eq!(std::fs::read_dir(temporary.path()).unwrap().count(), 1);
    }

    #[test]
    fn committed_appearance_is_recognized_after_reported_replacement_error() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("appearance.json");
        let preferences = ThemePreferences::at(&path);
        preferences.save(ThemeMode::Dark).unwrap();
        let warning = preferences
            .save_with_commit(ThemeMode::Light, |staging, destination| {
                std::fs::rename(staging, destination)?;
                Err(std::io::Error::other("reported after replacement"))
            })
            .unwrap();
        assert!(
            warning
                .unwrap()
                .contains("verified after a replacement error")
        );
        assert_eq!(
            ThemePreferences::at(&path).load().unwrap(),
            ThemeMode::Light
        );
        assert_eq!(std::fs::read_dir(temporary.path()).unwrap().count(), 1);
    }
}
