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
fn thumb_version(st: &Stat) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(
        format!(
            "{}:{}:{}:{}:{}:{}:{}",
            st.st_dev,
            st.st_ino,
            st.st_size,
            st.st_mtime,
            st.st_mtime_nsec,
            st.st_ctime,
            st.st_ctime_nsec
        )
        .as_bytes(),
    ))
}
fn thumb_file(path: &str) -> bool {
    matches!(
        path.rsplit('.')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str(),
        "jpg"
            | "jpeg"
            | "png"
            | "webp"
            | "gif"
            | "bmp"
            | "avif"
            | "heic"
            | "heif"
            | "mp4"
            | "mkv"
            | "webm"
            | "mov"
            | "avi"
            | "pdf"
    )
}
fn item(path: &str, stat: &Stat, edit: bool, whole: bool) -> V {
    let dir = directory(stat);
    let mutable = edit && !path.is_empty() && (whole || path.contains('/'));
    let mut out = json!({"node":format!("{}/{}",token(stat),path),"name":path.rsplit('/').next(),
        "mime":if dir {DIR} else {"application/octet-stream"},"size":stat.st_size,
        "writable":edit && (whole || !path.is_empty()),"rename":mutable,"move":mutable,"delete":mutable});
    if !dir && thumb_file(path) {
        out["thumbnailVersion"] = json!(thumb_version(stat));
    }
    out
}
fn join(path: &str, leaf: &str) -> String {
    if path.is_empty() {
        leaf.to_owned()
    } else {
        format!("{path}/{leaf}")
    }
}
fn hash_pinned(file: &File, size: u64, start: std::time::Instant, deadline: std::time::Duration) -> R<String> {
    use sha2::{Digest, Sha256};
    require(size <= super::DIGEST_MAX && start.elapsed() < deadline)?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0u8; (128 * 1024).min(size as usize)];
    let mut pos = 0;
    while pos < size {
        require(start.elapsed() < deadline)?;
        let len = (size - pos).min(buffer.len() as u64) as usize;
        let got = file.read_at(&mut buffer[..len], pos)?;
        require(got > 0)?;
        hash.update(&buffer[..got]);
        pos += got as u64;
    }
    // A bounded EOF sentinel catches concurrent growth, including empty files.
    let mut sentinel = [0u8; 1];
    require(start.elapsed() < deadline && file.read_at(&mut sentinel, size)? == 0)?;
    require(start.elapsed() < deadline)?;
    Ok(hex::encode(hash.finalize()))
}
fn serve(root: &File, input: &V, allow_digest: bool) -> R<V> {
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
    require(op != "digest" || allow_digest)?;
    // Only the local host chooses the scope, never the peer request.
    let whole = input["whole"] == true;
    let edit = input["edit"] == true;
    require(edit || matches!(op, "read" | "stat" | "list" | "digest"))?;
    let (f, st, path) = resolve(
        root,
        &base,
        input["node"].as_str().ok_or("node")?,
        matches!(op, "write" | "truncate"),
        whole,
    )?;
    match op {
        "stat" => {
            let mut out = item(&path, &st, edit, whole);
            if allow_digest && !directory(&st) && st.st_size >= 0 && st.st_size as u64 <= super::DIGEST_MAX {
                out["digestVersion"] = json!(thumb_version(&st));
            }
            Ok(out)
        },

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
        "digest" if !directory(&st) => {
            let size = q["size"].as_u64().ok_or("size")?;
            require(st.st_size >= 0 && st.st_size as u64 == size && q["version"] == thumb_version(&st))?;
            let start = std::time::Instant::now();
            let deadline = std::time::Duration::from_secs(8);
            let hash = hash_pinned(&f, size, start, deadline)?;
            require(q["version"] == thumb_version(&fs::fstat(&f)?))?;
            let (_, now, _) = resolve(root, &base, input["node"].as_str().ok_or("node")?, false, whole)?;
            require(start.elapsed() < deadline && q["version"] == thumb_version(&now))?;
            Ok(json!({"id":q["id"],"size":size,"version":q["version"],"sha256":hash}))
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
    serve(&root, &input, false)
}

fn volume_root(input: &V) -> R<File> {
    let path = input["base"].as_str().ok_or("base")?;
    let suffix = path.strip_prefix("/storage/").ok_or("storage")?;
    require(
        component(suffix)
            || suffix
                .strip_prefix("emulated/")
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())),
    )?;
    require(!matches!(suffix, "self" | "emulated"))?;
    Ok(File::from(fs::open(
        path,
        flags() | F::DIRECTORY | F::RDONLY,
        Mode::empty(),
    )?))
}
fn verify_digest_binding(root: &File, input: &V, start: std::time::Instant) -> R<()> {
    let base = fs::fstat(root)?;
    require(input["binding"] == token(&base))?;
    let (_, now, _) = resolve(root, &base, input["node"].as_str().ok_or("node")?, false,
        input["whole"] == true)?;
    require(start.elapsed() < std::time::Duration::from_secs(8) &&
        input["request"]["version"] == thumb_version(&now))
}
pub(super) fn dispatch(input: &V) -> R<V> {
    let start = std::time::Instant::now();
    let result = serve(&volume_root(input)?, input, true)?;
    if input["request"]["op"] == "digest" {
        // Reopen the live mount path, not just the held root FD. The local
        // grant binding and final object version must still match.
        verify_digest_binding(&volume_root(input)?, input, start)?;
    }
    Ok(result)
}

// Local-only capability handoff. The peer protocol never carries socket
// names or FDs; the Android host creates a random abstract endpoint, and
// the native helper opens the exact admitted file using existing confinement.
#[cfg(target_os = "android")]
pub(super) fn thumbnail_descriptor(input: &V) -> R<()> {
    thumbnail_from_root(&volume_root(input)?, input)
}
#[cfg(any(target_os = "android", test))]
fn thumbnail_from_root(root: &File, input: &V) -> R<()> {
    use rustix::net::{
        self, AddressFamily, SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketAddrUnix,
        SocketFlags, SocketType,
    };
    use std::{
        io::{IoSlice, Read, Write},
        mem::MaybeUninit,
        os::fd::AsFd,
    };
    let sockname = input["socket"].as_str().ok_or("socket")?;
    require(sockname.len() == 64 && sockname.bytes().all(|b| b.is_ascii_hexdigit()))?;
    let base = fs::fstat(root)?;
    require(input["binding"] == token(&base))?;
    let q = &input["request"];
    require(valid(q) && q["op"] == "thumbnail")?;
    let node = input["node"].as_str().ok_or("node")?;
    let whole = input["whole"] == true;
    let (f, st, path) = resolve(root, &base, node, false, whole)?;
    require(!directory(&st) && thumb_file(&path) && q["version"] == thumb_version(&st))?;
    let listener = net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )?;
    net::bind(
        &listener,
        &SocketAddrUnix::new_abstract_name(sockname.as_bytes())?,
    )?;
    net::listen(&listener, 1)?;
    net::sockopt::set_socket_timeout(
        &listener,
        net::sockopt::Timeout::Recv,
        Some(std::time::Duration::from_secs(3)),
    )?;
    println!("ready");
    std::io::stdout().flush()?;
    let peer = net::accept_with(&listener, SocketFlags::CLOEXEC)?;
    require(net::sockopt::socket_peercred(&peer)?.uid == rustix::process::getuid())?;
    net::sockopt::set_socket_timeout(
        &peer,
        net::sockopt::Timeout::Recv,
        Some(std::time::Duration::from_secs(5)),
    )?;
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut ancillary = SendAncillaryBuffer::new(&mut space);
    let fds = [f.as_fd()];
    require(ancillary.push(SendAncillaryMessage::ScmRights(&fds)))?;
    require(
        net::sendmsg(
            &peer,
            &[IoSlice::new(b"T")],
            &mut ancillary,
            SendFlags::NOSIGNAL,
        )? == 1,
    )?;
    // Final version fence: an image rewritten during decode is not returned.
    let mut ack = [0u8; 1];
    File::from(peer).read_exact(&mut ack)?;
    require(ack == [b'K'] && q["version"] == thumb_version(&fs::fstat(&f)?))?;
    let (_, now, _) = resolve(root, &base, node, false, whole)?;
    require(q["version"] == thumb_version(&now))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs as io, os::unix::fs::symlink};
    #[test]
    fn thumbnail_descriptor_is_pinned_and_rechecks_current_identity() -> R<()> {
        use rustix::net::{
            self, AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendFlags,
            SocketAddrUnix, SocketFlags, SocketType,
        };
        use std::{io::IoSliceMut, mem::MaybeUninit, thread, time::Duration};
        let temp = tempfile::tempdir()?;
        let pictures = temp.path().join("Pictures");
        io::create_dir(&pictures)?;
        let path = pictures.join("sample.png");
        io::write(&path, b"synthetic source")?;
        let root = File::open(temp.path())?;
        let base = fs::fstat(&root)?;
        let binding = token(&base);
        let (_, st) = child(&base, &File::open(&pictures)?, "sample.png", false, false)?;
        let node = format!("{}/Pictures/sample.png", token(&st));
        let version = thumb_version(&st);
        let request = json!({"op":"thumbnail","id":"opaque","edge":128,"version":version});
        let command = json!({"binding":binding,"node":node,"request":request});
        let run = |replace: bool| -> R<bool> {
            let nonce = hex::encode(rand::random::<[u8; 32]>());
            let mut input = command.clone();
            input["socket"] = json!(nonce);
            let owned = root.try_clone()?;
            let worker = thread::spawn(move || thumbnail_from_root(&owned, &input).is_ok());
            let addr = SocketAddrUnix::new_abstract_name(nonce.as_bytes())?;
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            let peer = loop {
                let try_socket = net::socket_with(
                    AddressFamily::UNIX,
                    SocketType::STREAM,
                    SocketFlags::CLOEXEC,
                    None,
                )?;
                if net::connect(&try_socket, &addr).is_ok() {
                    break try_socket;
                }
                if std::time::Instant::now() >= deadline {
                    assert!(!worker.join().unwrap());
                    return Err("socket timeout".into());
                }
                thread::sleep(Duration::from_millis(10));
            };
            net::sockopt::set_socket_timeout(
                &peer,
                net::sockopt::Timeout::Recv,
                Some(Duration::from_secs(2)),
            )?;
            let mut marker = [0u8; 1];
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut control = RecvAncillaryBuffer::new(&mut space);
            let received = net::recvmsg(
                &peer,
                &mut [IoSliceMut::new(&mut marker)],
                &mut control,
                RecvFlags::CMSG_CLOEXEC,
            )?;
            assert_eq!(received.bytes, 1);
            assert_eq!(marker, [b'T']);
            let mut descriptors = control
                .drain()
                .flat_map(|msg| match msg {
                    RecvAncillaryMessage::ScmRights(fds) => fds.collect::<Vec<_>>(),
                    _ => Vec::new(),
                })
                .collect::<Vec<_>>();
            assert_eq!(descriptors.len(), 1);
            let f = File::from(descriptors.pop().unwrap());
            let mut data = [0u8; 16];
            assert_eq!(f.read_at(&mut data, 0)?, 16);
            assert_eq!(&data, b"synthetic source");
            if replace {
                io::rename(&path, pictures.join("old.png"))?;
                io::write(&path, b"newer fixture!!")?;
            }
            assert_eq!(net::send(&peer, b"K", SendFlags::NOSIGNAL)?, 1);
            Ok(worker.join().unwrap())
        };
        assert!(run(false)?);
        assert!(!run(true)?);
        Ok(())
    }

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
        let binding = serve(&root, &json!({"approve":true}), true)?["binding"]
            .as_str()
            .unwrap()
            .to_owned();
        let query = |node: &str, edit: bool, mut request: V| {
            request["id"] = json!("handle");
            serve(
                &root,
                &json!({"binding":binding,"node":node,"edit":edit,"request":request}),
                true,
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
        assert!(item.get("digestVersion").is_none());
        let file = item["node"].as_str().unwrap();
        use sha2::Digest;
        let empty=query(file,false,json!({"op":"stat"}))?;
        let empty_version=empty["digestVersion"].as_str().unwrap();
        assert_eq!(query(file,false,json!({"op":"digest","size":0,"version":empty_version}))?["sha256"],hex::encode(sha2::Sha256::digest(b"")));
        assert!(query(folder,false,list.clone())?[0].get("digestVersion").is_none());
        assert!(query(folder, true, create).is_err());
        let write = json!({"op":"write","offset":0,"hex":"616263"});
        assert!(query(file, false, write.clone()).is_err());
        assert_eq!(query(file, true, write)?["written"], 3);
        query(file, true, json!({"op":"truncate","size":2}))?;
        assert_eq!(
            query(file, false, json!({"op":"read","offset":0,"length":4}))?["hex"],
            "6162"
        );
        let current = query(file, false, json!({"op":"stat"}))?;
        let version = current["digestVersion"].as_str().unwrap();
        let req = json!({"op":"digest","size":2,"version":version});
        let pin=File::open(docs.join("note.txt"))?;
        let now=std::time::Instant::now();
        let limit=std::time::Duration::from_secs(8);
        assert_eq!(hash_pinned(&pin,2,now,limit)?,hex::encode(sha2::Sha256::digest(b"ab")));
        assert!(hash_pinned(&pin,1,now,limit).is_err()); // bounded extra byte
        assert!(hash_pinned(&pin,3,now,limit).is_err()); // premature EOF
        assert!(hash_pinned(&pin,2,now,std::time::Duration::ZERO).is_err());
        let binding_check=json!({"binding":binding,"node":file,"request":{"op":"digest","id":"handle","size":2,"version":version}});
        verify_digest_binding(&root,&binding_check,std::time::Instant::now())?;
        // Different synthetic root represents changed mount binding without
        // actual platform mount access.
        assert!(verify_digest_binding(&File::open(&docs)?,&binding_check,std::time::Instant::now()).is_err());

        let elevated=json!({"binding":binding,"node":file,"edit":true,"whole":true,"request":{"op":"stat","id":"handle"}});
        assert!(serve(&root,&elevated,false)?.get("digestVersion").is_none());
        let mut denied=elevated.clone();denied["request"]=json!({"op":"digest","id":"handle","size":2,"version":version});
        assert!(serve(&root,&denied,false).is_err());
        use sha2::Sha256;
        assert_eq!(query(file,false,req.clone())?,
            json!({"id":"handle","size":2,"version":version,"sha256":hex::encode(Sha256::digest(b"ab"))}));
        assert!(query(folder,false,req.clone()).is_err());
        let mut wrong=req.clone();wrong["size"]=json!(3);
        assert!(query(file,false,wrong).is_err());
        query(file,true,json!({"op":"write","offset":0,"hex":"6364"}))?;
        assert!(query(file,false,req.clone()).is_err());
        assert!(verify_digest_binding(&root,&binding_check,std::time::Instant::now()).is_err());
        let current=query(file,false,json!({"op":"stat"}))?;
        let cap=super::super::DIGEST_MAX;
        assert!(query(file,false,json!({"op":"digest","size":cap+1,"version":current["digestVersion"]})).is_err());
        // A sparse oversized file exercises the admission limit without
        // allocating data; no reading/hashing of the oversized object.
        let oversized=query(folder,true,json!({"op":"create","name":"large","mime":"application/octet-stream"}))?;
        let large=oversized["node"].as_str().unwrap();
        std::fs::OpenOptions::new().write(true).open(docs.join("large"))?.set_len(cap+1)?;
        assert!(query(large,false,json!({"op":"stat"}))?.get("digestVersion").is_none());
        query(large,true,json!({"op":"delete"}))?;
        let replaced=query(folder,true,json!({"op":"create","name":"replace","mime":"application/octet-stream"}))?;
        let old=replaced["node"].as_str().unwrap();
        let old_version=query(old,false,json!({"op":"stat"}))?["digestVersion"].clone();
        // Retain the original inode under another name so the replacement
        // cannot reuse its inode number.
        std::fs::rename(docs.join("replace"),docs.join("original"))?;
        io::write(docs.join("replace"),b"")?;
        assert!(query(old,false,json!({"op":"digest","size":0,"version":old_version})).is_err());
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
                &json!({"binding":"stale","node":base,"request":list}), true
            )
            .is_err()
        );
        let check = json!({"binding":binding,"whole":true,"edit":true,
            "trashPaths":["Documents/notes.txt","../secret",".ssh/id_rsa",".MyFM-Trash/foo"]});
        assert_eq!(serve(&root, &check, false)?, json!([true, false, false, false]));
        let account = |node: &str, mut request: V| {
            request["id"] = json!("handle");
            serve(
                &root,
                &json!({"binding":binding,"node":node,"edit":true,"whole":true,"request":request}),
                false,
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
