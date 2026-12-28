// SPDX-License-Identifier: GPL-3.0-only
//! Android local host only. The signed host resolves the selected base, mode,
//! file identities and paths from private storage, separate from the peer request.
use super::{DIR, R, V, json, name, valid};
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags as F, RenameFlags, Stat};
use std::{fs::File, os::unix::fs::FileExt};

fn require(ok: bool) -> R<()> {
    if !ok {
        return Err("denied".into());
    }
    Ok(())
}
fn member(s: &str, whole: bool) -> bool {
    if whole && s.starts_with('.') {
        let visible = s.trim_start_matches('.');
        let stem = visible
            .split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        return name(s)
            && component(visible)
            && !matches!(
                stem.as_str(),
                "myfm-trash"
                    | "ssh"
                    | "aws"
                    | "env"
                    | "netrc"
                    | "npmrc"
                    | "pypirc"
                    | "git-credentials"
                    | "authinfo"
                    | "docker"
                    | "kube"
                    | "password-store"
                    | "mozilla"
                    | "config"
                    | "git"
            );
    }
    component(s) || whole && matches!(s, "Android" | "data" | "obb" | "media")
}
fn component(s: &str) -> bool {
    let lower = s.to_lowercase();
    let stem = lower.split('.').next().unwrap_or_default();
    name(s)
        && !s.starts_with('.')
        && s.trim() == s
        && !s.ends_with('.')
        && !matches!(
            stem,
            "android"
                | "data"
                | "obb"
                | "keyrings"
                | "keystore"
                | "credentials"
                | "passwords"
                | "mypass"
                | "mysync"
                | "centeral"
                | "system volume information"
                | "$recycle.bin"
                | "lost+found"
                | "id_rsa"
                | "id_ed25519"
                | "id_ecdsa"
                | "id_dsa"
                | "gnupg"
                | "keychain"
                | "secrets"
                | "private"
                | "wallet"
                | "vault"
        )
        && !matches!(
            lower.rsplit('.').next(),
            Some(
                "mypass"
                    | "kdbx"
                    | "kdb"
                    | "p12"
                    | "pfx"
                    | "pem"
                    | "key"
                    | "jks"
                    | "keystore"
                    | "gpg"
                    | "ovpn"
                    | "ppk"
            )
        )
}
fn public(s: &str) -> bool {
    matches!(
        s,
        "DCIM"
            | "Pictures"
            | "Movies"
            | "Music"
            | "Documents"
            | "Download"
            | "Podcasts"
            | "Audiobooks"
            | "Recordings"
            | "Ringtones"
            | "Alarms"
            | "Notifications"
    )
}
fn flags() -> F {
    F::CLOEXEC | F::NOFOLLOW | F::NONBLOCK
}
fn token(s: &Stat) -> String {
    format!("{}:{}", s.st_dev, s.st_ino)
}
fn directory(s: &Stat) -> bool {
    FileType::from_raw_mode(s.st_mode) == FileType::Directory
}
fn child(base: &Stat, dir: &File, s: &str, write: bool, whole: bool) -> R<(File, Stat)> {
    require(member(s, whole))?;
    let kind = FileType::from_raw_mode(fs::statat(dir, s, AtFlags::SYMLINK_NOFOLLOW)?.st_mode);
    require(matches!(kind, FileType::Directory | FileType::RegularFile))?;
    let mode = if write { F::WRONLY } else { F::RDONLY };
    let f = File::from(fs::openat(dir, s, flags() | mode, Mode::empty())?);
    let st = fs::fstat(&f)?;
    require(
        st.st_dev == base.st_dev
            && (directory(&st)
                || (FileType::from_raw_mode(st.st_mode) == FileType::RegularFile
                    && st.st_nlink == 1)),
    )?;
    Ok((f, st))
}
fn resolve(
    root: &File,
    base: &Stat,
    node: &str,
    write: bool,
    whole: bool,
) -> R<(File, Stat, String)> {
    let (expected, path) = node.split_once('/').ok_or("node")?;
    let mut dir = root.try_clone()?;
    let mut st = fs::fstat(&dir)?;
    if !path.is_empty() {
        require(path.len() <= 4096)?;
        let mut parts = path.split('/').peekable();
        require(whole || public(parts.peek().ok_or("public")?))?;
        while let Some(part) = parts.next() {
            (dir, st) = child(base, &dir, part, write && parts.peek().is_none(), whole)?;
        }
    }
    require(token(&st) == expected)?;
    Ok((dir, st, path.to_owned()))
}
fn item(path: &str, stat: &Stat, edit: bool, whole: bool) -> V {
    let dir = directory(stat);
    let mutable = edit && !path.is_empty() && (whole || path.contains('/'));
    json!({"node":format!("{}/{}",token(stat),path),"name":path.rsplit('/').next(),
        "mime":if dir {DIR} else {"application/octet-stream"},"size":stat.st_size,
        "writable":edit && (whole || !path.is_empty()),"rename":mutable,"move":mutable,"delete":mutable})
}
fn join(path: &str, leaf: &str) -> String {
    if path.is_empty() {
        leaf.to_owned()
    } else {
        format!("{path}/{leaf}")
    }
}
fn serve(root: &File, input: &V) -> R<V> {
    let base = fs::fstat(root)?;
    if input["approve"] == true {
        return Ok(json!({"binding":token(&base)}));
    }
    require(input["binding"] == token(&base))?;
    // Only a local whole-volume grant can ask which original paths may appear in Trash.
    if let Some(paths) = input["trashPaths"].as_array() {
        require(input["whole"] == true && input["edit"] == true && paths.len() <= 1024)?;
        return Ok(V::Array(
            paths
                .iter()
                .map(|path| {
                    json!(
                        path.as_str().is_some_and(
                            |s| s.len() <= 4096 && s.split('/').all(|p| member(p, true))
                        )
                    )
                })
                .collect(),
        ));
    }
    let q = &input["request"];
    require(valid(q))?;
    let op = q["op"].as_str().ok_or("op")?;
    // Only the local host chooses the scope, never the peer request.
    let whole = input["whole"] == true;
    let edit = input["edit"] == true;
    require(edit || matches!(op, "read" | "stat" | "list"))?;
    let (f, st, path) = resolve(
        root,
        &base,
        input["node"].as_str().ok_or("node")?,
        matches!(op, "write" | "truncate"),
        whole,
    )?;
    match op {
        "stat" => Ok(item(&path, &st, edit, whole)),
        "list" if directory(&st) => {
            let mut result = vec![];
            for entry in Dir::read_from(&f)? {
                let e = entry?;
                let Ok(s) = e.file_name().to_str() else {
                    continue;
                };
                if !whole && path.is_empty() && !public(s) {
                    continue;
                }
                let Ok((_, stat)) = child(&base, &f, s, false, whole) else {
                    continue;
                };
                if !whole && path.is_empty() && !directory(&stat) {
                    continue;
                }
                require(result.len() < 1024)?;
                result.push(item(&join(&path, s), &stat, edit, whole));
            }
            Ok(V::Array(result))
        }
        "read" if !directory(&st) => {
            let mut bytes = vec![0; q["length"].as_u64().ok_or("size")? as usize];
            let n = f.read_at(&mut bytes, q["offset"].as_u64().ok_or("offset")?)?;
            Ok(json!({"hex":hex::encode(&bytes[..n])}))
        }
        "write" if !directory(&st) => {
            let bytes = hex::decode(q["hex"].as_str().ok_or("hex")?)?;
            f.write_all_at(&bytes, q["offset"].as_u64().ok_or("offset")?)?;
            f.sync_data()?;
            Ok(json!({"written":bytes.len()}))
        }
        "truncate" if !directory(&st) => {
            f.set_len(q["size"].as_u64().ok_or("size")?)?;
            f.sync_data()?;
            Ok(json!({"ok":true}))
        }
        "create" if directory(&st) && (whole || !path.is_empty()) => {
            let leaf = q["name"].as_str().ok_or("name")?;
            require(member(leaf, whole))?;
            if q["mime"] == DIR {
                fs::mkdirat(&f, leaf, Mode::RWXU)?;
            } else {
                let _fd = fs::openat(
                    &f,
                    leaf,
                    flags() | F::CREATE | F::EXCL | F::WRONLY,
                    Mode::RUSR | Mode::WUSR,
                )?;
            }
            Ok(item(
                &join(&path, leaf),
                &child(&base, &f, leaf, false, whole)?.1,
                edit,
                whole,
            ))
        }
        "rename" | "delete" => {
            let (parent, old) = match path.rsplit_once('/') {
                Some(pair) => pair,
                None if whole && !path.is_empty() => ("", path.as_str()),
                None => return Err("protected".into()),
            };
            let mut src = root.try_clone()?;
            for part in parent.split('/').filter(|p| !p.is_empty()) {
                src = child(&base, &src, part, false, whole)?.0;
            }
            require(token(&child(&base, &src, old, false, whole)?.1) == token(&st))?;
            if op == "delete" {
                fs::unlinkat(
                    &src,
                    old,
                    if directory(&st) {
                        AtFlags::REMOVEDIR
                    } else {
                        AtFlags::empty()
                    },
                )?;
                return Ok(json!({"ok":true}));
            }
            let leaf = q["name"].as_str().ok_or("name")?;
            require(member(leaf, whole))?;
            let (dest, target) = if q.get("parent").is_some() {
                let (dest, dst, target) = resolve(
                    root,
                    &base,
                    input["destination"].as_str().ok_or("parent")?,
                    false,
                    whole,
                )?;
                require(directory(&dst) && (whole || !target.is_empty()))?;
                (dest, target)
            } else {
                (src.try_clone()?, parent.to_owned())
            };
            fs::renameat_with(&src, old, &dest, leaf, RenameFlags::NOREPLACE)?;
            Ok(item(
                &join(&target, leaf),
                &child(&base, &dest, leaf, false, whole)?.1,
                edit,
                whole,
            ))
        }
        _ => Err("unsupported".into()),
    }
}
// Android chooses the user profile. Neither base nor profile is taken from the request.
#[cfg(target_os = "android")]
pub(super) fn android_files(user: u32, mut input: V) -> R<V> {
    let dir = format!("/storage/emulated/{user}/Android");
    let root = File::from(fs::open(
        dir.as_str(),
        flags() | F::DIRECTORY | F::RDONLY,
        Mode::empty(),
    )?);
    input["whole"] = json!(true);
    input["edit"] = json!(true);
    serve(&root, &input)
}

pub(super) fn dispatch(input: &V) -> R<V> {
    let path = input["base"].as_str().ok_or("base")?;
    let suffix = path.strip_prefix("/storage/").ok_or("storage")?;
    require(
        component(suffix)
            || suffix
                .strip_prefix("emulated/")
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())),
    )?;
    require(!matches!(suffix, "self" | "emulated"))?;
    let root = File::from(fs::open(
        path,
        flags() | F::DIRECTORY | F::RDONLY,
        Mode::empty(),
    )?);
    serve(&root, input)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs as io, os::unix::fs::symlink};
    #[test]
    fn ordinary_dotfiles_require_whole_storage() {
        for s in [".hidden", ".nomedia", ".gitignore", ".settings.json"] {
            assert!(member(s, true));
            assert!(!member(s, false));
        }
        for s in [
            ".",
            "..",
            "../x",
            ".a/b",
            ".MyFM-Trash",
            ".ssh",
            "..gnupg",
            ".env.local",
            ".vault.kdbx",
            ".id_ed25519",
            ".private",
        ] {
            assert!(!member(s, true));
        }
    }

    #[test]
    fn public_volume() -> R<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let temp = std::env::temp_dir().join(format!("centeral-{}-{now}", std::process::id()));
        io::create_dir(&temp)?;
        let docs = temp.join("Documents");
        io::create_dir(&docs)?;
        io::create_dir(temp.join("Android"))?;
        for name in [
            ".hidden",
            "vault.kdbx",
            "id_ed25519",
            "secrets",
            "passwords.csv",
            "a.key",
            "Android",
        ] {
            io::write(docs.join(name), b"blocked")?;
        }
        symlink(temp.join("Android"), docs.join("shortcut"))?;
        io::write(docs.join("a"), b"private")?;
        io::hard_link(docs.join("a"), docs.join("b"))?;
        let root = File::open(&temp)?;
        let binding = serve(&root, &json!({"approve":true}))?["binding"]
            .as_str()
            .unwrap()
            .to_owned();
        let query = |node: &str, edit: bool, mut request: V| {
            request["id"] = json!("handle");
            serve(
                &root,
                &json!({"binding":binding,"node":node,"edit":edit,"request":request}),
            )
        };
        let base = format!("{binding}/");
        let list = json!({"op":"list"});
        let dirs = query(&base, true, list.clone())?;
        assert_eq!(dirs.as_array().unwrap().len(), 1);
        let folder = dirs[0]["node"].as_str().unwrap();
        assert_eq!(query(folder, true, list.clone())?, json!([]));
        let create = json!({"op":"create","name":"note.txt","mime":"text/plain"});
        assert!(query(folder, false, create.clone()).is_err());
        assert!(query(&base, true, create.clone()).is_err());
        assert!(query(folder, true, json!({"op":"delete"})).is_err());
        let item = query(folder, true, create.clone())?;
        let file = item["node"].as_str().unwrap();
        assert!(query(folder, true, create).is_err());
        let write = json!({"op":"write","offset":0,"hex":"616263"});
        assert!(query(file, false, write.clone()).is_err());
        assert_eq!(query(file, true, write)?["written"], 3);
        query(file, true, json!({"op":"truncate","size":2}))?;
        assert_eq!(
            query(file, false, json!({"op":"read","offset":0,"length":4}))?["hex"],
            "6162"
        );
        io::write(docs.join("taken"), b"existing")?;
        for name in ["taken", "../escape", "secrets", ".hidden"] {
            assert!(query(file, true, json!({"op":"rename","name":name})).is_err());
        }
        let renamed = query(file, true, json!({"op":"rename","name":"new"}))?;
        io::write(docs.join("note.txt"), b"replacement")?;
        assert!(query(file, true, json!({"op":"delete"})).is_err());
        query(
            renamed["node"].as_str().unwrap(),
            true,
            json!({"op":"delete"}),
        )?;
        assert!(dispatch(&json!({"base":"/","approve":true})).is_err());
        assert!(
            serve(
                &root,
                &json!({"binding":"stale","node":base,"request":list})
            )
            .is_err()
        );
        let check = json!({"binding":binding,"whole":true,"edit":true,
            "trashPaths":["Documents/notes.txt","../secret",".ssh/id_rsa",".MyFM-Trash/foo"]});
        assert_eq!(serve(&root, &check)?, json!([true, false, false, false]));
        let account = |node: &str, mut request: V| {
            request["id"] = json!("handle");
            serve(
                &root,
                &json!({"binding":binding,"node":node,"edit":true,"whole":true,"request":request}),
            )
        };
        let file = account(
            &base,
            json!({"op":"create","name":"one","mime":"text/plain"}),
        )?;
        assert_eq!(file["rename"], true);
        let next = account(
            file["node"].as_str().unwrap(),
            json!({"op":"rename","name":"two"}),
        )?;
        account(next["node"].as_str().unwrap(), json!({"op":"delete"}))?;
        assert!(account(&base, json!({"op":"delete"})).is_err());
        io::remove_dir_all(temp)?;
        Ok(())
    }
}
