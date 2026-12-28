//! Private CUHJ1 durability verification for the Android upload owner.
//! The exact app-data directory descriptor comes from the trusted in-process
//! runtime, never a Binder/JNI caller path. No generic proof op or constructor.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rustix::fd::AsFd;
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, Stat};
use rustix::process::geteuid;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read};

const MAGIC: &[u8] = b"CUHJ1\0";
const MAX_FRAME: usize = 16384;
const MAX_BYTES: u64 = 32 * 1024 * 1024;
const ROOT: &str = "linked-upload-host-v1";
const FILE: &str = "receipt.frames";
const PACKAGE: &str = "dev.myfm";
const SIGNER: &str = "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe";

fn refused() -> io::Error {
    io::Error::other("Original Android upload journal unavailable")
}
fn os<T>(result: rustix::io::Result<T>) -> io::Result<T> {
    result.map_err(|_| refused())
}
fn check(value: bool) -> io::Result<()> {
    if value { Ok(()) } else { Err(refused()) }
}
fn hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn same_node(a: &Stat, b: &Stat) -> bool {
    a.st_dev == b.st_dev && a.st_ino == b.st_ino
}
fn same_file(a: &Stat, b: &Stat) -> bool {
    same_node(a, b)
        && a.st_uid == b.st_uid
        && a.st_mode == b.st_mode
        && a.st_nlink == b.st_nlink
        && a.st_size == b.st_size
        && a.st_ctime == b.st_ctime
        && a.st_ctime_nsec == b.st_ctime_nsec
        && a.st_mtime == b.st_mtime
        && a.st_mtime_nsec == b.st_mtime_nsec
}
fn owned_dir(stat: &Stat, private: bool) -> bool {
    FileType::from_raw_mode(stat.st_mode) == FileType::Directory
        && stat.st_uid == geteuid().as_raw()
        && stat.st_mode & if private { 0o077 } else { 0o022 } == 0
}
fn private_file(stat: &Stat) -> bool {
    FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
        && stat.st_uid == geteuid().as_raw()
        && stat.st_nlink == 1
        && stat.st_mode & 0o077 == 0
        && stat.st_size > 0
        && stat.st_size as u64 <= MAX_BYTES
}
fn open_dir(parent: impl AsFd, name: &str) -> io::Result<rustix::fd::OwnedFd> {
    let fd = os(fs::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ))?;
    check(owned_dir(&os(fs::fstat(&fd))?, true))?;
    Ok(fd)
}
fn check_name(parent: impl AsFd, name: &str, identity: &Stat) -> io::Result<()> {
    check(same_node(
        &os(fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW))?,
        identity,
    ))
}

/// Actual expected original facts assembled from the retained native stamp,
/// trusted FGS owner/account and observed local package identity. This is
/// internal to the service; no public JSON-to-proof conversion.
pub(super) struct ExpectedJournalHeader<'a> {
    pub(super) attempt: &'a str,
    pub(super) grant: &'a str,
    pub(super) root_identity: &'a str,
    pub(super) service_instance: &'a str,
    pub(super) android_provider_generation: &'a str,
    pub(super) account: &'a str,
    pub(super) account_generation: u64,
    pub(super) fgs_owner_nonce: &'a str,
    pub(super) uid: u32,
    pub(super) install_epoch: &'a str,
    /// Exact original native serialized BrokerBinding, not caller bytes.
    pub(super) native_binding_bytes: &'a [u8],
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    format: String,
    attempt: String,
    grant: String,
    root_identity: String,
    service_instance: String,
    android_provider_generation: String,
    account: String,
    account_generation: u64,
    fgs_owner_nonce: String,
    package: String,
    uid: u32,
    signer: String,
    install_epoch: String,
    binding: String,
}
impl ExpectedJournalHeader<'_> {
    fn valid(&self) -> bool {
        [
            self.attempt,
            self.grant,
            self.root_identity,
            self.android_provider_generation,
            self.account,
            self.fgs_owner_nonce,
            self.install_epoch,
        ]
        .iter()
        .all(|s| hex(s, 64))
            && hex(self.service_instance, 32)
            && self.attempt != self.grant
            && self.attempt != self.root_identity
            && self.grant != self.root_identity
            && self.uid > 0
            && self.account_generation > 0
            && (1..=8192).contains(&self.native_binding_bytes.len())
    }
    fn matches(&self, raw: &[u8]) -> io::Result<()> {
        let h: Header = serde_json::from_slice(raw).map_err(|_| refused())?;
        let binding = STANDARD.decode(&h.binding).map_err(|_| refused())?;
        check(
            h.format == "centeral.myfm-upload-host.v1"
                && h.attempt == self.attempt
                && h.grant == self.grant
                && h.root_identity == self.root_identity
                && h.service_instance == self.service_instance
                && h.android_provider_generation == self.android_provider_generation
                && h.account == self.account
                && h.account_generation == self.account_generation
                && h.fgs_owner_nonce == self.fgs_owner_nonce
                && h.package == PACKAGE
                && h.uid == self.uid
                && h.signer == SIGNER
                && h.install_epoch == self.install_epoch
                && binding == self.native_binding_bytes
                && STANDARD.encode(&binding) == h.binding,
        )
    }
}

/// Expected content, constructed solely from the actual retained native
/// PendingOpen/Work/JoinedReply or exact retirement. The first frame is
/// validated by the complete typed header rather than JSON object ordering.
pub(super) enum ExpectedFrame<'a> {
    OpenPending,
    OpenJoined(&'a [u8]),
    WorkPending(&'a [u8]),
    WorkJoined(&'a [u8]),
    RetirementObserved(&'a [u8]),
    OpenNotAdmitted(&'a [u8]),
}
impl ExpectedFrame<'_> {
    fn kind(&self) -> u8 {
        match self {
            Self::OpenPending => 1,
            Self::OpenJoined(_) => 2,
            Self::WorkPending(_) => 3,
            Self::WorkJoined(_) => 4,
            Self::RetirementObserved(_) => 5,
            Self::OpenNotAdmitted(_) => 6,
        }
    }
    fn matches(&self, body: &[u8]) -> bool {
        match self {
            Self::OpenPending => true,
            Self::OpenJoined(expected)
            | Self::WorkPending(expected)
            | Self::WorkJoined(expected)
            | Self::RetirementObserved(expected)
            | Self::OpenNotAdmitted(expected) => *expected == body,
        }
    }
}

#[derive(Clone, Copy)]
enum Phase {
    Initial,
    Prepared,
    Open,
    Pending(u64, u64),
    Joined,
    Retiring,
}
struct Sequence {
    phase: Phase,
    highest_request: u64,
    broker_sequence: u64,
}
fn number(raw: &[u8]) -> u64 {
    u64::from_be_bytes(raw.try_into().expect("validated frame number length"))
}
impl Sequence {
    fn new() -> Self {
        Self {
            phase: Phase::Initial,
            highest_request: 0,
            broker_sequence: 0,
        }
    }
    fn advance(&mut self, kind: u8, body: &[u8]) -> io::Result<()> {
        self.phase = match (self.phase, kind) {
            (Phase::Initial, 1) => Phase::Prepared,
            (Phase::Prepared, 2) if body.len() == 64 => Phase::Open,
            // Actual signed MyFM exact original NotAdmitted receipt. It
            // cannot follow a lease, a work frame, or another terminal frame.
            (Phase::Prepared, 6) if body.len() == 96 => Phase::Retiring,

            (Phase::Open | Phase::Joined, 3) if body.len() == 148 => {
                let request = number(&body[..8]);
                let sequence = number(&body[8..16]);
                let chunk = u32::from_be_bytes(body[48..52].try_into().map_err(|_| refused())?);
                check(
                    request > self.highest_request
                        && self.broker_sequence.checked_add(1) == Some(sequence)
                        && request <= i64::MAX as u64
                        && sequence <= i64::MAX as u64
                        && chunk <= 65503
                        && (chunk != 0 || body[52..84].iter().all(|b| *b == 0)),
                )?;
                self.highest_request = request;
                self.broker_sequence = sequence;
                Phase::Pending(request, sequence)
            }
            (Phase::Pending(request, sequence), 4) if body.len() == 80 => {
                check(number(&body[..8]) == request && number(&body[8..16]) == sequence)?;
                Phase::Joined
            }
            (
                Phase::Prepared
                | Phase::Open
                | Phase::Pending(_, _)
                | Phase::Joined
                | Phase::Retiring,
                5,
            ) if (1..=8192).contains(&body.len()) => Phase::Retiring,
            _ => return Err(refused()),
        };
        Ok(())
    }
}

/// The private success value is only issued after reading the original full
/// chain and forcing its actual current descriptor. It is not a caller
/// assertion, a path, or a capability to create a new operation.
pub(super) struct VerifiedJournalFrame {
    revision: u64,
    digest: [u8; 32],
}
impl VerifiedJournalFrame {
    pub(super) fn revision(&self) -> u64 {
        self.revision
    }
    pub(super) fn digest(&self) -> [u8; 32] {
        self.digest
    }
}

pub(super) fn verify(
    trusted_app_data: impl AsFd,
    expected_header: &ExpectedJournalHeader<'_>,
    expected_frame: ExpectedFrame<'_>,
    expected_revision: u64,
    observed_digest: [u8; 32],
) -> io::Result<VerifiedJournalFrame> {
    check(expected_header.valid() && expected_revision > 0)?;
    let app = trusted_app_data.as_fd();
    check(owned_dir(&os(fs::fstat(app))?, false))?;
    let no_backup = open_dir(app, "no_backup")?;
    let root = open_dir(&no_backup, ROOT)?;
    let attempt = open_dir(&root, expected_header.attempt)?;
    let no_backup_id = os(fs::fstat(&no_backup))?;
    let root_id = os(fs::fstat(&root))?;
    let attempt_id = os(fs::fstat(&attempt))?;
    let fd = os(fs::openat(
        &attempt,
        FILE,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ))?;
    let identity = os(fs::fstat(&fd))?;
    check(private_file(&identity))?;
    check_name(&attempt, FILE, &identity)?;
    let mut file = File::from(fd);
    let mut magic = [0u8; 6];
    file.read_exact(&mut magic).map_err(|_| refused())?;
    check(magic.as_slice() == MAGIC)?;
    let mut chain = [0u8; 32];
    let mut seq = 0u64;
    let mut total = MAGIC.len() as u64;
    let mut states = Sequence::new();
    let mut last_matches = false;
    loop {
        let mut prefix = [0u8; 12];
        match file.read(&mut prefix[..1]).map_err(|_| refused())? {
            0 => break,
            1 => file.read_exact(&mut prefix[1..]).map_err(|_| refused())?,
            _ => return Err(refused()),
        }
        let len = u32::from_be_bytes(prefix[..4].try_into().map_err(|_| refused())?) as usize;
        let revision = number(&prefix[4..]);
        check((2..=MAX_FRAME).contains(&len) && seq.checked_add(1) == Some(revision))?;
        total = total
            .checked_add((12 + len + 32) as u64)
            .ok_or_else(refused)?;
        check(total <= MAX_BYTES && total <= identity.st_size as u64)?;
        let mut data = vec![0u8; len];
        let mut digest = [0u8; 32];
        file.read_exact(&mut data).map_err(|_| refused())?;
        file.read_exact(&mut digest).map_err(|_| refused())?;
        let actual: [u8; 32] = Sha256::new()
            .chain_update(chain)
            .chain_update(prefix)
            .chain_update(&data)
            .finalize()
            .into();
        check(digest == actual)?;
        let kind = data[0];
        let body = &data[1..];
        states.advance(kind, body)?;
        if revision == 1 {
            expected_header.matches(body)?;
        }
        last_matches = revision == expected_revision
            && kind == expected_frame.kind()
            && expected_frame.matches(body);
        seq = revision;
        chain = digest;
    }
    check(
        total == identity.st_size as u64
            && seq == expected_revision
            && chain == observed_digest
            && last_matches,
    )?;
    let check_current = || -> io::Result<()> {
        check_name(app, "no_backup", &no_backup_id)?;
        check_name(&no_backup, ROOT, &root_id)?;
        check_name(&root, expected_header.attempt, &attempt_id)?;
        check_name(&attempt, FILE, &identity)?;
        check(
            same_file(&os(fs::fstat(&file))?, &identity)
                && same_file(
                    &os(fs::statat(&attempt, FILE, AtFlags::SYMLINK_NOFOLLOW))?,
                    &identity,
                ),
        )
    };
    check_current()?;
    // Independent durable native proof. No writes here; Kotlin already forced
    // the actual append. The initial creation also needs directory metadata
    // durability along the exact owned hierarchy.
    os(fs::fsync(&file))?;
    if expected_revision == 1 {
        os(fs::fsync(&attempt))?;
        os(fs::fsync(&root))?;
        os(fs::fsync(&no_backup))?;
    }
    check_current()?;
    Ok(VerifiedJournalFrame {
        revision: seq,
        digest: chain,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs as host;
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
    use std::path::{Path, PathBuf};

    struct Fixture {
        _dir: tempfile::TempDir,
        app: rustix::fd::OwnedFd,
        file: PathBuf,
        header: Vec<u8>,
        binding: Vec<u8>,
    }
    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const G: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const R: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    const N: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
    const U: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    const F: &str = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
    const I: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const SERVICE: &str = "22222222222222222222222222222222";

    fn mkdir(path: &Path) {
        host::create_dir(path).unwrap();
        host::set_permissions(path, host::Permissions::from_mode(0o700)).unwrap();
    }
    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let no = dir.path().join("no_backup");
            mkdir(&no);
            let root = no.join(ROOT);
            mkdir(&root);
            let at = root.join(A);
            mkdir(&at);
            let file = at.join(FILE);
            let binding = b"{\"owned_fixture\":true}".to_vec();
            let header = serde_json::to_vec(&json!({
                "format":"centeral.myfm-upload-host.v1", "attempt":A,"grant":G,
                "root_identity":R,"service_instance":SERVICE,"android_provider_generation":N,
                "account":U,"account_generation":7,"fgs_owner_nonce":F,
                "package":PACKAGE,"uid":12345,"signer":SIGNER,"install_epoch":I,
                "binding":STANDARD.encode(&binding)
            }))
            .unwrap();
            let app = fs::open(
                dir.path(),
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
                Mode::empty(),
            )
            .unwrap();
            Self {
                _dir: dir,
                app,
                file,
                header,
                binding,
            }
        }
        fn expected(&self) -> ExpectedJournalHeader<'_> {
            ExpectedJournalHeader {
                attempt: A,
                grant: G,
                root_identity: R,
                service_instance: SERVICE,
                android_provider_generation: N,
                account: U,
                account_generation: 7,
                fgs_owner_nonce: F,
                uid: 12345,
                install_epoch: I,
                native_binding_bytes: &self.binding,
            }
        }
        fn write(&self, frames: &[(u8, &[u8])]) -> [u8; 32] {
            let mut f = host::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&self.file)
                .unwrap();
            f.write_all(MAGIC).unwrap();
            let mut chain = [0u8; 32];
            for (i, (kind, body)) in frames.iter().enumerate() {
                let mut data = vec![*kind];
                data.extend_from_slice(body);
                let mut prefix = Vec::new();
                prefix.extend_from_slice(&(data.len() as u32).to_be_bytes());
                prefix.extend_from_slice(&((i + 1) as u64).to_be_bytes());
                chain = Sha256::new()
                    .chain_update(chain)
                    .chain_update(&prefix)
                    .chain_update(&data)
                    .finalize()
                    .into();
                f.write_all(&prefix).unwrap();
                f.write_all(&data).unwrap();
                f.write_all(&chain).unwrap();
            }
            f.sync_all().unwrap();
            chain
        }
    }

    #[test]
    fn exact_native_header_and_last_payload_are_independently_forced() {
        let f = Fixture::new();
        let open = [3u8; 64];
        let digest = f.write(&[(1, &f.header), (2, &open)]);
        let before = host::read(&f.file).unwrap();
        let proof = verify(
            &f.app,
            &f.expected(),
            ExpectedFrame::OpenJoined(&open),
            2,
            digest,
        )
        .unwrap();
        assert_eq!(proof.revision(), 2);
        assert_eq!(proof.digest(), digest);
        assert_eq!(host::read(&f.file).unwrap(), before);
        assert!(
            verify(
                &f.app,
                &f.expected(),
                ExpectedFrame::OpenJoined(&[4u8; 64]),
                2,
                digest
            )
            .is_err()
        );
        assert!(
            verify(
                &f.app,
                &f.expected(),
                ExpectedFrame::OpenJoined(&open),
                2,
                [0; 32]
            )
            .is_err()
        );
        let mut wrong = f.expected();
        wrong.android_provider_generation = R;
        assert!(verify(&f.app, &wrong, ExpectedFrame::OpenJoined(&open), 2, digest).is_err());
    }

    #[test]
    fn pending_header_directory_chain_and_torn_or_aliased_original_fail_closed() {
        let f = Fixture::new();
        let digest = f.write(&[(1, &f.header)]);
        assert!(verify(&f.app, &f.expected(), ExpectedFrame::OpenPending, 1, digest).is_ok());
        host::OpenOptions::new()
            .append(true)
            .open(&f.file)
            .unwrap()
            .write_all(&[0, 1])
            .unwrap();
        let torn = host::read(&f.file).unwrap();
        assert!(verify(&f.app, &f.expected(), ExpectedFrame::OpenPending, 1, digest).is_err());
        assert_eq!(host::read(&f.file).unwrap(), torn);
        let retained = f.file.with_file_name("owned-original");
        host::rename(&f.file, &retained).unwrap();
        symlink(&retained, &f.file).unwrap();
        assert!(verify(&f.app, &f.expected(), ExpectedFrame::OpenPending, 1, digest).is_err());
        assert!(host::symlink_metadata(&f.file).unwrap().is_symlink());
    }

    #[test]
    fn private_original_mode_hardlink_and_named_owner_are_verified() {
        let f = Fixture::new();
        let digest = f.write(&[(1, &f.header)]);
        let linked = f.file.with_file_name("owned-hardlink");
        host::hard_link(&f.file, &linked).unwrap();
        assert!(verify(&f.app, &f.expected(), ExpectedFrame::OpenPending, 1, digest).is_err());
        host::remove_file(linked).unwrap();
        host::set_permissions(&f.file, host::Permissions::from_mode(0o644)).unwrap();
        assert!(verify(&f.app, &f.expected(), ExpectedFrame::OpenPending, 1, digest).is_err());
        host::set_permissions(&f.file, host::Permissions::from_mode(0o600)).unwrap();
        assert!(verify(&f.app, &f.expected(), ExpectedFrame::OpenPending, 1, digest).is_ok());
    }

    #[test]
    fn duplicate_or_relabelled_work_frame_and_extra_header_fields_are_rejected() {
        let f = Fixture::new();
        let open = [3u8; 64];
        let mut pending = [0u8; 148];
        pending[..8].copy_from_slice(&11u64.to_be_bytes());
        pending[8..16].copy_from_slice(&1u64.to_be_bytes());
        let digest = f.write(&[(1, &f.header), (2, &open), (3, &pending)]);
        assert!(
            verify(
                &f.app,
                &f.expected(),
                ExpectedFrame::WorkPending(&pending),
                3,
                digest
            )
            .is_ok()
        );
        let mut altered = pending;
        altered[..8].copy_from_slice(&12u64.to_be_bytes());
        assert!(
            verify(
                &f.app,
                &f.expected(),
                ExpectedFrame::WorkPending(&altered),
                3,
                digest
            )
            .is_err()
        );
        let f = Fixture::new();
        let mut header: serde_json::Value = serde_json::from_slice(&f.header).unwrap();
        header["untrusted_path"] = json!("/owned/not-authority");
        let raw = serde_json::to_vec(&header).unwrap();
        let digest = f.write(&[(1, &raw)]);
        assert!(verify(&f.app, &f.expected(), ExpectedFrame::OpenPending, 1, digest).is_err());
    }
}

#[cfg(all(test, target_os = "linux", feature = "mesh-core"))]
mod actual_kotlin_cross_language {
    use super::*;
    use crate::service::folder_read::upload::android_broker::BrokerBinding;
    use centeral_sdk::live_folder_upload as upload;
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    fn digest(value: &str) -> [u8; 32] {
        ::hex::decode(value).unwrap().try_into().unwrap()
    }
    #[test]
    fn actual_kotlin_kind6_and_open_joined_exact_native_framing() {
        let source = std::path::PathBuf::from(
            std::env::var_os("CENTERAL_KOTLIN_UPLOAD_FIXTURES")
                .expect("Actual owned Kotlin fixture directory"),
        );
        let binding = BrokerBinding {
            provider: "1".repeat(32),
            account: "a".repeat(64),
            device: "b".repeat(64),
            app: "centeral.shared-folders".into(),
            resource: format!("account-only-v1:android-upload:{}", "9".repeat(64)),
            public_key: "e".repeat(64),
            export: "root-1".into(),
            revision: 1,
            root_identity: "f".repeat(64),
            session: "owned-session".into(),
            peer_account: "a".repeat(64),
            peer_device: "d".repeat(64),
            profile: upload::UploadProfile::large_chunks(),
            registration_revision: "owned-revision".into(),
            protocol: upload::PROTOCOL.into(),
        };
        let native_bytes = serde_json::to_vec(&binding).unwrap();
        let grant = "2".repeat(64);
        let lease = "4".repeat(64);
        for (name, attempt, kind, sha, terminal) in [
            (
                "kind6",
                "3".repeat(64),
                6,
                "cae75219aecb1699ee852f0e0beb1cf11cbd193e3dd7620bcd2173fc8c2a4491",
                "9c88d0dcdb4e772a4e1c49d4948c81b466169daa27db73c92386993ac5c2854a",
            ),
            (
                "open-joined",
                "8".repeat(64),
                2,
                "e270dc66e2bce4e61432b3466a4d208c78dd7cdee2906cbe1d18387601582839",
                "3a162b2460fedbbe9e63a63de8510ddd5b5e562ec5610083a7573482ee9aa963",
            ),
        ] {
            let data = std::fs::read(source.join(format!("owned-{name}-api28.cuhj"))).unwrap();
            assert_eq!(
                data,
                std::fs::read(source.join(format!("owned-{name}-api35.cuhj"))).unwrap()
            );
            assert_eq!(::hex::encode(Sha256::digest(&data)), sha);
            assert_eq!(
                native_bytes,
                std::fs::read(source.join(format!("owned-{name}-api28.binding"))).unwrap()
            );
            assert_eq!(
                native_bytes,
                std::fs::read(source.join(format!("owned-{name}-api35.binding"))).unwrap()
            );
            let dir = tempfile::tempdir().unwrap();
            let app = dir.path().join("app");
            let files = app.join("files");
            let backup = app.join("no_backup");
            let root = backup.join(ROOT);
            let original = root.join(&attempt);
            for path in [&app, &files, &backup, &root, &original] {
                std::fs::DirBuilder::new().mode(0o700).create(path).unwrap();
            }
            let path = original.join(FILE);
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .unwrap()
                .write_all(&data)
                .unwrap();
            let held=super::super::folder_upload_android_root::OriginalMobileJournalRoot::from_retained_mobile_files(&files).unwrap();
            let android = "5".repeat(64);
            let fgs = "6".repeat(64);
            let install = "7".repeat(64);
            let mut header = ExpectedJournalHeader {
                attempt: &attempt,
                grant: &grant,
                root_identity: &binding.root_identity,
                service_instance: &binding.provider,
                android_provider_generation: &android,
                account: &binding.account,
                account_generation: 2,
                fgs_owner_nonce: &fgs,
                uid: 12345,
                install_epoch: &install,
                native_binding_bytes: &native_bytes,
            };
            if kind == 6 {
                let mut body = [0u8; 96];
                body[..32].copy_from_slice(&digest(&grant));
                body[32..64].copy_from_slice(&digest(&attempt));
                body[64..].copy_from_slice(&Sha256::digest(&native_bytes));
                held.verify_frame(|fd| {
                    verify(
                        fd,
                        &header,
                        ExpectedFrame::OpenNotAdmitted(&body),
                        2,
                        digest(terminal),
                    )
                })
                .unwrap();
                body[0] ^= 1;
                assert!(
                    held.verify_frame(|fd| verify(
                        fd,
                        &header,
                        ExpectedFrame::OpenNotAdmitted(&body),
                        2,
                        digest(terminal)
                    ))
                    .is_err()
                );
                body[0] ^= 1;
                let wrong = "0".repeat(64);
                header.grant = &wrong;
                assert!(
                    held.verify_frame(|fd| verify(
                        fd,
                        &header,
                        ExpectedFrame::OpenNotAdmitted(&body),
                        2,
                        digest(terminal)
                    ))
                    .is_err()
                );
            } else {
                let mut h = Sha256::new();
                h.update(b"centeral-myfm-original-upload-open-v1");
                for fact in [
                    native_bytes.as_slice(),
                    attempt.as_bytes(),
                    grant.as_bytes(),
                    lease.as_bytes(),
                ] {
                    h.update((fact.len() as u64).to_be_bytes());
                    h.update(fact);
                }
                let joined: [u8; 32] = h.finalize().into();
                assert_eq!(
                    ::hex::encode(joined),
                    "e6827f77692c7128ee244ec6be99b0ab29ed3309efe933dbec9b91c322aa2f36"
                );
                let mut body = [0u8; 64];
                body[..32].copy_from_slice(&digest(&lease));
                body[32..].copy_from_slice(&joined);
                held.verify_frame(|fd| {
                    verify(
                        fd,
                        &header,
                        ExpectedFrame::OpenJoined(&body),
                        2,
                        digest(terminal),
                    )
                })
                .unwrap();
                body[32] ^= 1;
                assert!(
                    held.verify_frame(|fd| verify(
                        fd,
                        &header,
                        ExpectedFrame::OpenJoined(&body),
                        2,
                        digest(terminal)
                    ))
                    .is_err()
                );
                body[32] ^= 1;
                let mut wrong_binding = native_bytes.clone();
                wrong_binding[10] ^= 1;
                header.native_binding_bytes = &wrong_binding;
                assert!(
                    held.verify_frame(|fd| verify(
                        fd,
                        &header,
                        ExpectedFrame::OpenJoined(&body),
                        2,
                        digest(terminal)
                    ))
                    .is_err()
                );
            }
            assert_eq!(std::fs::read(path).unwrap(), data);
        }
        let mut phase = Sequence::new();
        phase.advance(1, b"").unwrap();
        phase.advance(2, &[1; 64]).unwrap();
        assert!(phase.advance(6, &[2; 96]).is_err());
        let mut phase = Sequence::new();
        phase.advance(1, b"").unwrap();
        phase.advance(6, &[2; 96]).unwrap();
        assert!(phase.advance(6, &[2; 96]).is_err());
    }
}
