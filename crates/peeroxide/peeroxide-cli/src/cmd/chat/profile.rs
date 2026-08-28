//! Profile directory management for the peeroxide chat system.
//!
//! ## Directory Layout
//!
//! ```text
//! ~/.config/peeroxide/chat/profiles/<name>/
//! ├── seed         # 32 raw bytes (Ed25519 seed)
//! ├── name         # UTF-8 screen name (optional)
//! ├── bio          # UTF-8 bio text (optional)
//! └── friends      # tab-separated: pubkey\talias\tcached_name\tcached_bio_line
//! ```
//!
//! The shared known-users cache lives one level up at
//! `~/.config/peeroxide/chat/known_users` and is process-wide, not per
//! profile — see `known_users::shared_known_users_path`.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;
#[cfg(test)]
use std::sync::{Mutex, OnceLock};

use peeroxide_dht::hyperdht::KeyPair;

use super::names;

const MAX_PROFILE_TEXT_BYTES: u64 = 64 * 1024;

pub(super) fn validate_profile_text(value: &str) -> io::Result<()> {
    if value.len() as u64 > MAX_PROFILE_TEXT_BYTES {
        Err(io::Error::new(io::ErrorKind::InvalidInput, "profile text is too large"))
    } else {
        Ok(())
    }
}

fn create_unique_staging_file(path: &std::path::Path) -> io::Result<(PathBuf, fs::File)> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "profile file has no parent directory")
    })?;
    let leaf = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("profile");
    for _ in 0..16 {
        let temporary = parent.join(format!(
            ".{leaf}.tmp-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(file) => return Ok((temporary, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to create unique profile staging file",
    ))
}

fn atomic_replace_file(path: &std::path::Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "profile file has no parent directory")
    })?;
    if !parent.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "profile directory does not exist",
        ));
    }
    let (temporary, mut file) = create_unique_staging_file(path)?;
    let write_result = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }

    #[cfg(not(windows))]
    let commit = fs::rename(&temporary, path);

    #[cfg(windows)]
    let commit = {
        if !path.exists() {
            fs::rename(&temporary, path)
        } else {
            let mut backup_dir = None;
            for _ in 0..16 {
                let candidate = parent.join(format!(
                    ".profile-backup-{}-{:016x}",
                    std::process::id(),
                    rand::random::<u64>()
                ));
                match fs::create_dir(&candidate) {
                    Ok(()) => {
                        backup_dir = Some(candidate);
                        break;
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => {
                        let _ = fs::remove_file(&temporary);
                        return Err(error);
                    }
                }
            }
            let Some(backup_dir) = backup_dir else {
                let _ = fs::remove_file(&temporary);
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "failed to create unique profile backup directory",
                ));
            };
            let backup = backup_dir.join("previous");
            if let Err(error) = fs::rename(path, &backup) {
                let _ = fs::remove_dir(&backup_dir);
                Err(error)
            } else if let Err(error) = fs::rename(&temporary, path) {
                if let Err(restore_error) = fs::rename(&backup, path) {
                    tracing::error!(
                        %error,
                        %restore_error,
                        backup = ?backup,
                        destination = ?path,
                        "profile update failed and previous value could not be restored"
                    );
                }
                let _ = fs::remove_dir(&backup_dir);
                Err(error)
            } else {
                if let Err(error) = fs::remove_file(&backup) {
                    tracing::warn!(?backup, %error, "failed to remove committed profile backup");
                } else if let Err(error) = fs::remove_dir(&backup_dir) {
                    tracing::warn!(?backup_dir, %error, "failed to remove profile backup directory");
                }
                Ok(())
            }
        }
    };

    if let Err(error) = commit {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    #[cfg(unix)]
    if let Err(error) = fs::File::open(parent).and_then(|directory| directory.sync_all()) {
        // Replacement already committed. Reporting failure now would make callers
        // believe the previous value is still authoritative.
        tracing::warn!(?path, %error, "failed to sync profile directory after commit");
    }
    Ok(())
}

pub(super) fn write_profile_text(
    profile_name: &str,
    field: &str,
    value: &str,
) -> io::Result<()> {
    validate_profile_text(value)?;
    if !matches!(field, "name" | "bio") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid profile text field",
        ));
    }
    atomic_replace_file(&profile_dir(profile_name)?.join(field), value.as_bytes())
}
const MAX_FRIENDS_FILE_BYTES: u64 = 16 * 1024 * 1024;

fn read_text_limited(path: &std::path::Path, max_bytes: u64) -> io::Result<String> {
    let file = fs::File::open(path)?;
    if file.metadata()?.len() > max_bytes {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "file is too large"));
    }
    let mut value = String::new();
    file.take(max_bytes + 1).read_to_string(&mut value)?;
    if value.len() as u64 > max_bytes {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "file is too large"));
    }
    Ok(value)
}

/// A local chat identity stored on disk.
#[derive(Debug, Clone)]
pub struct Profile {
    /// Directory name used to identify this profile on disk.
    pub name: String,
    /// Raw Ed25519 seed (32 bytes).
    pub seed: [u8; 32],
    /// Optional human-readable screen name.
    pub screen_name: Option<String>,
    /// Optional biography text.
    pub bio: Option<String>,
}

/// A trusted contact stored in the `friends` file.
#[derive(Debug, Clone)]
pub struct Friend {
    /// The friend's Ed25519 public key (32 bytes).
    pub pubkey: [u8; 32],
    /// Local alias chosen by the profile owner.
    pub alias: Option<String>,
    /// Most recently cached screen name announced by the friend.
    pub cached_name: Option<String>,
    /// Most recently cached first line of bio announced by the friend.
    pub cached_bio_line: Option<String>,
}

/// Returns `~/.config/peeroxide/chat/profiles/`.
pub fn profiles_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".config")
        .join("peeroxide")
        .join("chat")
        .join("profiles")
}

/// Returns the directory for a specific named profile.
pub fn profile_dir(name: &str) -> io::Result<PathBuf> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "profile name must be a single path component",
        ));
    }
    let mut components = std::path::Path::new(name).components();
    if !matches!(components.next(), Some(std::path::Component::Normal(_)))
        || components.next().is_some()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "profile name must be a single path component",
        ));
    }
    Ok(profiles_dir().join(name))
}

/// Creates a new profile on disk.
///
/// Generates a fresh random 32-byte seed, creates the profile directory, and
/// writes the seed (and optional screen name) to disk.  Fails if the profile
/// already exists.
pub fn create_profile(name: &str, screen_name: Option<&str>) -> io::Result<Profile> {
    let dir = profile_dir(name)?;
    create_profile_at(name, &dir, screen_name)
}

fn create_profile_at(
    name: &str,
    dir: &std::path::Path,
    screen_name: Option<&str>,
) -> io::Result<Profile> {
    let mut seed = [0u8; 32];
    {
        use rand::RngCore;
        rand::rng().fill_bytes(&mut seed);
    }
    let effective_screen_name = match screen_name {
        Some(sn) => sn.to_owned(),
        None => names::generate_name_from_seed(&KeyPair::from_seed(seed).public_key),
    };
    // Validate every caller-controlled field before creating persistent state.
    validate_profile_text(&effective_screen_name)?;

    let parent = dir.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "profile path has no parent directory")
    })?;
    fs::create_dir_all(parent)?;
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir).map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("profile '{}' already exists at {}", name, dir.display()),
            )
        } else {
            error
        }
    })?;

    let result = (|| -> io::Result<()> {
        let seed_path = dir.join("seed");
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut seed_file = options.open(&seed_path)?;
        seed_file.write_all(&seed)?;
        seed_file.sync_all()?;

        let name_path = dir.join("name");
        let mut name_file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&name_path)?;
        name_file.write_all(effective_screen_name.as_bytes())?;
        name_file.sync_all()?;
        #[cfg(unix)]
        if let Err(error) = fs::File::open(dir).and_then(|directory| directory.sync_all()) {
            tracing::warn!(%error, profile = name, "failed to sync new profile directory");
        }
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_dir_all(dir);
        return Err(error);
    }

    Ok(Profile {
        name: name.to_owned(),
        seed,
        screen_name: Some(effective_screen_name),
        bio: None,
    })
}

/// Loads an existing profile from disk.
pub fn load_profile(name: &str) -> io::Result<Profile> {
    let dir = profile_dir(name)?;

    let seed = read_seed(&dir.join("seed"), name)?;

    let screen_name = match read_optional_text(&dir.join("name"))? {
        Some(name) => Some(name),
        None => Some(names::generate_name_from_seed(
            &KeyPair::from_seed(seed).public_key,
        )),
    };
    let bio = read_optional_text(&dir.join("bio"))?;

    Ok(Profile {
        name: name.to_owned(),
        seed,
        screen_name,
        bio,
    })
}

pub fn load_or_create_profile(name: &str) -> io::Result<Profile> {
    match load_profile(name) {
        Ok(p) => Ok(p),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            eprintln!("*** creating new profile '{name}'");
            create_profile(name, None)
        }
        Err(e) => Err(e),
    }
}

/// Deletes a profile and all its files from disk.
pub fn delete_profile(name: &str) -> io::Result<()> {
    let dir = profile_dir(name)?;
    if !dir.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("profile '{}' does not exist", name),
        ));
    }
    fs::remove_dir_all(dir)
}

/// Lists all profile names (subdirectory names inside `profiles_dir()`).
pub fn list_profiles() -> io::Result<Vec<String>> {
    let dir = profiles_dir();
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            if let Some(n) = entry.file_name().to_str() {
                names.push(n.to_owned());
            }
        }
    }
    names.sort();
    Ok(names)
}

/// Loads the `friends` file for the given profile.
///
/// Lines are tab-separated: `<64-hex-pubkey>\t<alias>\t<cached_name>\t<cached_bio_line>`.
/// Lines starting with `#` are comments and are skipped.  When the same
/// public key appears more than once, the **last** entry wins.
pub fn load_friends(profile_name: &str) -> io::Result<Vec<Friend>> {
    let path = profile_dir(profile_name)?.join("friends");
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content = read_text_limited(&path, MAX_FRIENDS_FILE_BYTES)?;

    let mut map: HashMap<[u8; 32], (usize, Friend)> = HashMap::new();
    let mut order: Vec<[u8; 32]> = Vec::new();

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.splitn(4, '\t').collect();
        let pubkey = match decode_pubkey(parts[0]) {
            Ok(k) => k,
            Err(_) => continue,
        };
        let alias = optional_field(parts.get(1).copied());
        let cached_name = optional_field(parts.get(2).copied());
        let cached_bio_line = optional_field(parts.get(3).copied());

        let friend = Friend {
            pubkey,
            alias,
            cached_name,
            cached_bio_line,
        };

        if let Some(existing) = map.get_mut(&pubkey) {
            existing.1 = friend;
        } else {
            let idx = order.len();
            order.push(pubkey);
            map.insert(pubkey, (idx, friend));
        }
    }

    let mut result: Vec<(usize, Friend)> = map.into_values().collect();
    result.sort_by_key(|(idx, _)| *idx);
    Ok(result.into_iter().map(|(_, f)| f).collect())
}

/// Appends or updates a friend entry in the `friends` file.
///
/// The entry is always appended; deduplication happens at read time (latest
/// entry wins).
pub fn save_friend(profile_name: &str, friend: &Friend) -> io::Result<()> {
    let path = profile_dir(profile_name)?.join("friends");
    if fs::metadata(&path).map(|metadata| metadata.len()).unwrap_or(0) > MAX_FRIENDS_FILE_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "friends file is too large"));
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;

    let line = format!(
        "{}\t{}\t{}\t{}\n",
        hex::encode(friend.pubkey),
        friend.alias.as_deref().unwrap_or(""),
        friend.cached_name.as_deref().unwrap_or(""),
        friend.cached_bio_line.as_deref().unwrap_or(""),
    );
    if file.metadata()?.len().saturating_add(line.len() as u64) > MAX_FRIENDS_FILE_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "friends file is too large"));
    }
    file.write_all(line.as_bytes())
}

/// Removes a friend from the `friends` file by rewriting the file without
/// any entries for the given public key.
pub fn remove_friend(profile_name: &str, pubkey: &[u8; 32]) -> io::Result<()> {
    let path = profile_dir(profile_name)?.join("friends");
    if !path.exists() {
        return Ok(());
    }
    let content = read_text_limited(&path, MAX_FRIENDS_FILE_BYTES)?;
    let target_hex = hex::encode(pubkey);

    let filtered: String = content
        .lines()
        .filter(|line| {
            let l = line.trim();
            if l.is_empty() || l.starts_with('#') {
                return true;
            }
            let first_field = l.split('\t').next().unwrap_or("");
            first_field != target_hex
        })
        .map(|l| format!("{}\n", l))
        .collect();

    atomic_replace_file(&path, filtered.as_bytes())
}

#[cfg(test)]
pub(crate) fn test_home_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn read_seed(path: &std::path::Path, profile_name: &str) -> io::Result<[u8; 32]> {
    let mut file = fs::File::open(path)?;
    let mut seed = [0u8; 32];
    file.read_exact(&mut seed).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("profile '{profile_name}': seed file must be exactly 32 bytes"),
            )
        } else {
            error
        }
    })?;
    let mut extra = [0u8; 1];
    if file.read(&mut extra)? != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("profile '{profile_name}': seed file must be exactly 32 bytes"),
        ));
    }
    Ok(seed)
}

fn read_optional_text(path: &std::path::Path) -> io::Result<Option<String>> {
    match read_text_limited(path, MAX_PROFILE_TEXT_BYTES) {
        Ok(s) => {
            let trimmed = s.trim().to_owned();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed))
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn decode_pubkey(s: &str) -> Result<[u8; 32], hex::FromHexError> {
    let bytes = hex::decode(s)?;
    if bytes.len() != 32 {
        // `hex::FromHexError` has no wrong-length variant; `InvalidStringLength`
        // is the closest available error for a well-formed but wrong-sized decode.
        return Err(hex::FromHexError::InvalidStringLength);
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&bytes);
    Ok(key)
}

fn optional_field(s: Option<&str>) -> Option<String> {
    match s {
        Some(v) if !v.is_empty() => Some(v.to_owned()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    fn do_create_profile(
        profiles_root: &std::path::Path,
        name: &str,
        screen_name: Option<&str>,
    ) -> io::Result<Profile> {
        create_profile_at(name, &profiles_root.join(name), screen_name)
    }

    fn do_load_profile(profiles_root: &std::path::Path, name: &str) -> io::Result<Profile> {
        let dir = profiles_root.join(name);
        let seed_bytes = fs::read(dir.join("seed"))?;
        if seed_bytes.len() != 32 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "seed must be 32 bytes",
            ));
        }
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&seed_bytes);
        let screen_name = match read_optional_text(&dir.join("name"))? {
            Some(name) => Some(name),
            None => Some(crate::cmd::chat::names::generate_name_from_seed(
                &KeyPair::from_seed(seed).public_key,
            )),
        };
        let bio = read_optional_text(&dir.join("bio"))?;
        Ok(Profile {
            name: name.to_owned(),
            seed,
            screen_name,
            bio,
        })
    }

    #[test]
    fn profile_directory_rejects_path_traversal() {
        for name in ["", ".", "..", "../escape", "a/b", r"a\b"] {
            assert_eq!(profile_dir(name).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        }
        assert!(profile_dir("alice").is_ok());
    }

    #[test]
    fn profile_create_load_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();

        let created = do_create_profile(root, "alice", Some("Alice Liddell")).unwrap();
        assert_eq!(created.name, "alice");
        assert_eq!(created.screen_name.as_deref(), Some("Alice Liddell"));
        assert!(created.bio.is_none());

        let loaded = do_load_profile(root, "alice").unwrap();
        assert_eq!(loaded.name, "alice");
        assert_eq!(loaded.seed, created.seed);
        assert_eq!(loaded.screen_name, created.screen_name);
    }

    #[test]
    fn profile_create_no_screen_name() {
        let tmp = TempDir::new().unwrap();
        let created = do_create_profile(tmp.path(), "bob", None).unwrap();
        let expected = crate::cmd::chat::names::generate_name_from_seed(
            &KeyPair::from_seed(created.seed).public_key,
        );
        assert_eq!(created.screen_name.as_deref(), Some(expected.as_str()));
        let loaded = do_load_profile(tmp.path(), "bob").unwrap();
        assert_eq!(loaded.screen_name.as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn profile_seed_reader_rejects_oversized_file_without_bulk_read() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("seed");
        let file = fs::File::create(&path).unwrap();
        file.set_len(1024 * 1024 * 1024).unwrap();
        let error = read_seed(&path, "oversized").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn profile_seed_is_32_bytes() {
        let tmp = TempDir::new().unwrap();
        let created = do_create_profile(tmp.path(), "carol", None).unwrap();
        let raw = fs::read(tmp.path().join("carol").join("seed")).unwrap();
        assert_eq!(raw.len(), 32);
        assert_eq!(raw.as_slice(), created.seed.as_slice());
    }

    #[test]
    fn invalid_profile_text_leaves_no_profile_directory() {
        let tmp = TempDir::new().unwrap();
        let invalid = "x".repeat(MAX_PROFILE_TEXT_BYTES as usize + 1);
        let error = do_create_profile(tmp.path(), "invalid", Some(&invalid)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(!tmp.path().join("invalid").exists());
    }

    #[cfg(unix)]
    #[test]
    fn profile_seed_is_private() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        do_create_profile(tmp.path(), "private", None).unwrap();
        let mode = fs::metadata(tmp.path().join("private").join("seed"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn atomic_profile_replace_preserves_complete_values() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("name");
        fs::write(&path, b"old").unwrap();
        atomic_replace_file(&path, b"new value").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new value");
        assert!(fs::read_dir(tmp.path())
            .unwrap()
            .all(|entry| !entry.unwrap().file_name().to_string_lossy().contains(".tmp-")));
    }

    fn write_friends_file(dir: &std::path::Path, content: &str) -> io::Result<()> {
        fs::create_dir_all(dir)?;
        fs::write(dir.join("friends"), content)
    }

    fn parse_friends_from_dir(dir: &std::path::Path) -> io::Result<Vec<Friend>> {
        let path = dir.join("friends");
        if !path.exists() {
            return Ok(Vec::new());
        }
        let content = fs::read_to_string(&path)?;
        let mut map: HashMap<[u8; 32], (usize, Friend)> = HashMap::new();
        let mut order: Vec<[u8; 32]> = Vec::new();

        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let parts: Vec<&str> = line.splitn(4, '\t').collect();
            let pubkey = match decode_pubkey(parts[0]) {
                Ok(k) => k,
                Err(_) => continue,
            };
            let alias = optional_field(parts.get(1).copied());
            let cached_name = optional_field(parts.get(2).copied());
            let cached_bio_line = optional_field(parts.get(3).copied());
            let friend = Friend {
                pubkey,
                alias,
                cached_name,
                cached_bio_line,
            };
            if let Some(existing) = map.get_mut(&pubkey) {
                existing.1 = friend;
            } else {
                let idx = order.len();
                order.push(pubkey);
                map.insert(pubkey, (idx, friend));
            }
        }
        let mut result: Vec<(usize, Friend)> = map.into_values().collect();
        result.sort_by_key(|(idx, _)| *idx);
        Ok(result.into_iter().map(|(_, f)| f).collect())
    }

    fn pubkey_from_u8(n: u8) -> [u8; 32] {
        let mut k = [0u8; 32];
        k[0] = n;
        k
    }

    #[test]
    fn friends_parse_basic() {
        let tmp = TempDir::new().unwrap();
        let key_a = pubkey_from_u8(1);
        let key_b = pubkey_from_u8(2);
        let content = format!(
            "# comment\n{}\talias_a\tCached A\tBio A\n{}\t\t\t\n",
            hex::encode(key_a),
            hex::encode(key_b),
        );
        write_friends_file(tmp.path(), &content).unwrap();

        let friends = parse_friends_from_dir(tmp.path()).unwrap();
        assert_eq!(friends.len(), 2);

        assert_eq!(friends[0].pubkey, key_a);
        assert_eq!(friends[0].alias.as_deref(), Some("alias_a"));
        assert_eq!(friends[0].cached_name.as_deref(), Some("Cached A"));
        assert_eq!(friends[0].cached_bio_line.as_deref(), Some("Bio A"));

        assert_eq!(friends[1].pubkey, key_b);
        assert!(friends[1].alias.is_none());
        assert!(friends[1].cached_name.is_none());
        assert!(friends[1].cached_bio_line.is_none());
    }

    #[test]
    fn friends_dedup_last_wins() {
        let tmp = TempDir::new().unwrap();
        let key = pubkey_from_u8(42);
        let content = format!(
            "{}\told_alias\told_name\told_bio\n{}\tnew_alias\tnew_name\tnew_bio\n",
            hex::encode(key),
            hex::encode(key),
        );
        write_friends_file(tmp.path(), &content).unwrap();

        let friends = parse_friends_from_dir(tmp.path()).unwrap();
        assert_eq!(friends.len(), 1);
        assert_eq!(friends[0].alias.as_deref(), Some("new_alias"));
        assert_eq!(friends[0].cached_name.as_deref(), Some("new_name"));
    }

    #[test]
    fn friends_skips_malformed_lines() {
        let tmp = TempDir::new().unwrap();
        let key = pubkey_from_u8(5);
        let content = format!(
            "not-hex\talias\tname\tbio\n{}\tvalid\t\t\n",
            hex::encode(key),
        );
        write_friends_file(tmp.path(), &content).unwrap();
        let friends = parse_friends_from_dir(tmp.path()).unwrap();
        assert_eq!(friends.len(), 1);
        assert_eq!(friends[0].pubkey, key);
    }

    #[test]
    fn create_profile_without_name_gets_generated_name() {
        let seed = [99u8; 32];
        let name = crate::cmd::chat::names::generate_name_from_seed(&seed);
        assert!(
            name.contains('_'),
            "generated name must contain underscore: {name}"
        );
        let parts: Vec<&str> = name.splitn(3, '_').collect();
        assert_eq!(parts.len(), 3);
        assert!(parts[2].chars().all(|c| c.is_ascii_digit()));
    }

    #[test]
    fn create_profile_user_name_preserved() {
        let tmp = TempDir::new().unwrap();
        let created = do_create_profile(tmp.path(), "named", Some("MyCustomName")).unwrap();
        assert_eq!(created.screen_name.as_deref(), Some("MyCustomName"));
        let loaded = do_load_profile(tmp.path(), "named").unwrap();
        assert_eq!(loaded.screen_name.as_deref(), Some("MyCustomName"));
    }

    #[test]
    fn load_profile_derives_name_when_file_missing() {
        let tmp = TempDir::new().unwrap();
        let created = do_create_profile(tmp.path(), "missing-name", Some("Custom")).unwrap();
        fs::remove_file(tmp.path().join("missing-name").join("name")).unwrap();

        let loaded = do_load_profile(tmp.path(), "missing-name").unwrap();
        let expected = crate::cmd::chat::names::generate_name_from_seed(
            &KeyPair::from_seed(created.seed).public_key,
        );
        assert_eq!(loaded.screen_name.as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn profile_create_no_screen_name_uses_pubkey() {
        let tmp = TempDir::new().unwrap();
        let created = do_create_profile(tmp.path(), "pubkey-create", None).unwrap();
        let expected = crate::cmd::chat::names::generate_name_from_seed(
            &KeyPair::from_seed(created.seed).public_key,
        );
        assert_eq!(created.screen_name.as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn profile_load_missing_name_uses_pubkey() {
        let tmp = TempDir::new().unwrap();
        let created = do_create_profile(tmp.path(), "pubkey-load", Some("Shown")).unwrap();
        fs::remove_file(tmp.path().join("pubkey-load").join("name")).unwrap();

        let loaded = do_load_profile(tmp.path(), "pubkey-load").unwrap();
        let expected = crate::cmd::chat::names::generate_name_from_seed(
            &KeyPair::from_seed(created.seed).public_key,
        );
        assert_eq!(loaded.screen_name.as_deref(), Some(expected.as_str()));
    }
}
