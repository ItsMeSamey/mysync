//! Machine-local, per-profile admission files. The lock coordinates cooperating
//! processes running under the original Windows account. The profile and storage
//! directory inherit the account's existing Windows protections.
use crate::journal_record::{
    DraftStatus, LIMIT, MAX_RECORD_BYTES, Record, classify_draft, encode_record, record_from_bytes,
    successor,
};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    mem::{offset_of, size_of, zeroed},
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Component, Path, PathBuf, Prefix},
    ptr,
};
use windows_sys::Win32::{
    Foundation::{ERROR_ALREADY_EXISTS, HANDLE, LocalFree},
    Security::{
        Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW,
            ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
            SE_FILE_OBJECT,
        },
        DACL_SECURITY_INFORMATION, EqualSid, OWNER_SECURITY_INFORMATION, SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_WRITE_THROUGH, FILE_ID_INFO, FILE_RENAME_INFO,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK, FileDispositionInfo,
        FileIdInfo, FileRenameInfo, GetDriveTypeW, GetFileInformationByHandle,
        GetFileInformationByHandleEx, GetFileType, GetVolumeInformationByHandleW,
        SetFileInformationByHandle,
    },
    System::Com::CoTaskMemFree,
    UI::Shell::{FOLDERID_LocalAppData, FOLDERID_ProgramData, SHGetKnownFolderPath},
};

const LOCK: &str = "admission.lock";
const STAGING: &str = "admission.next";
const DRAFT: &str = "admission.draft";
const DELETE_ACCESS: u32 = 0x0001_0000;
const DRIVE_FIXED: u32 = 3;
const PIN_DIRECTORY_ACCESS: u32 = 0x0002_00a0; // READ_CONTROL | FILE_READ_ATTRIBUTES | FILE_TRAVERSE

#[derive(Clone, Copy, Eq, PartialEq)]
struct FileId(u64, [u8; 16]);

struct Original {
    handle: File,
    id: FileId,
}

pub struct JournalFiles {
    root: PathBuf,
    _directories: Vec<Original>,
    _lock: File,
    sid: Option<Vec<u8>>,
    staged: Option<FileId>,
    live: Option<(u64, FileId)>,
}

pub struct JournalSnapshot {
    pub live: Option<Vec<u8>>,
    pub next: Option<Vec<u8>>,
}

/// Read-only observation of the original profile namespace. Only guarded,
/// structurally known issued generations appear in the snapshot.
pub enum JournalDiagnostic {
    Absent,
    /// No issued state can be inferred from an unguarded namespace.
    MissingGuardWithArtifacts,
    Guarded {
        snapshot: JournalSnapshot,
        draft: DraftStatus,
        /// An issued name exists, but its generation could not be validated.
        issued_next_blocked: bool,
    },
}

enum OpenProfile {
    Absent,
    MissingGuardWithArtifacts,
    Guarded(JournalFiles),
}

struct Checkpoints {
    stable: Vec<(u64, Original)>,
    next: Option<Original>,
    draft: Option<io::Result<Original>>,
    issued_next_blocked: bool,
    records: Vec<Record>,
    staged_record: Option<Record>,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "foreign or uncertain Windows admission journal",
    )
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn raw(file: &File) -> HANDLE {
    file.as_raw_handle().cast()
}

fn known_directory(id: &windows_sys::core::GUID) -> io::Result<PathBuf> {
    let mut result = ptr::null_mut();
    let status = unsafe { SHGetKnownFolderPath(id, 0, ptr::null_mut(), &mut result) };
    if status < 0 || result.is_null() {
        return Err(invalid());
    }
    let mut length = 0;
    // A successful shell call allocated a NUL-terminated wide string.
    let path = unsafe {
        while *result.add(length) != 0 {
            length += 1;
        }
        use std::os::windows::ffi::OsStringExt;
        let path = PathBuf::from(std::ffi::OsString::from_wide(std::slice::from_raw_parts(
            result, length,
        )));
        CoTaskMemFree(result.cast());
        path
    };
    Ok(path)
}

fn inspect(handle: File, directory: bool, sid: Option<&[u8]>) -> io::Result<Original> {
    let mut basic: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
    let mut id: FILE_ID_INFO = unsafe { zeroed() };
    if unsafe { GetFileType(raw(&handle)) } != FILE_TYPE_DISK
        || unsafe { GetFileInformationByHandle(raw(&handle), &mut basic) } == 0
        || unsafe {
            GetFileInformationByHandleEx(
                raw(&handle),
                FileIdInfo,
                (&mut id as *mut FILE_ID_INFO).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        } == 0
        || basic.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (basic.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0) != directory
        || (!directory && basic.nNumberOfLinks != 1)
    {
        return Err(invalid());
    }
    if let Some(sid) = sid {
        let mut owner = ptr::null_mut();
        let mut descriptor = ptr::null_mut();
        let valid = unsafe {
            let status = GetSecurityInfo(
                raw(&handle),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut descriptor,
            );
            let valid = status == 0
                && !owner.is_null()
                && EqualSid(owner, sid.as_ptr().cast_mut().cast()) != 0;
            if !descriptor.is_null() {
                LocalFree(descriptor.cast());
            }
            valid
        };
        if !valid {
            return Err(invalid());
        }
    }
    Ok(Original {
        handle,
        id: FileId(id.VolumeSerialNumber, id.FileId.Identifier),
    })
}

fn pin_directory_tree(path: &Path) -> io::Result<Vec<Original>> {
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Err(invalid());
    };
    if !matches!(prefix.kind(), Prefix::Disk(_)) || components.next() != Some(Component::RootDir) {
        return Err(invalid());
    }
    let mut cursor = PathBuf::from(prefix.as_os_str());
    cursor.push("\\");
    if unsafe { GetDriveTypeW(wide(&cursor).as_ptr()) } != DRIVE_FIXED {
        return Err(invalid());
    }
    let mut directories = vec![open_directory(&cursor, None)?];
    for component in components {
        let Component::Normal(part) = component else {
            return Err(invalid());
        };
        if matches!(part.encode_wide().last(), Some(32 | 46))
            || part
                .encode_wide()
                .any(|character| character == 0 || character == u16::from(b':'))
        {
            return Err(invalid());
        }
        cursor.push(part);
        directories.push(open_directory(&cursor, None)?);
    }
    if directories.len() == 1 {
        return Err(invalid());
    }
    Ok(directories)
}

fn require_ntfs(directory: &Original) -> io::Result<()> {
    let mut name = [0u16; 16];
    let found = unsafe {
        GetVolumeInformationByHandleW(
            raw(&directory.handle),
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    };
    if found == 0 || name[..5] != [78, 84, 70, 83, 0] {
        return Err(invalid());
    }
    Ok(())
}

fn open_directory(path: &Path, sid: Option<&[u8]>) -> io::Result<Original> {
    inspect(
        OpenOptions::new()
            .access_mode(PIN_DIRECTORY_ACCESS)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?,
        true,
        sid,
    )
}

fn own_directory(path: &Path, sid: Option<&[u8]>) -> io::Result<Original> {
    match fs::create_dir(path) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error),
    }
    open_directory(path, sid)
}

const NRPT_ADMIN_ACL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
const NRPT_ADMIN_INFORMATION: u32 = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;

fn admin_directory(path: &Path, create: bool) -> io::Result<Original> {
    if create {
        let sddl: Vec<u16> = NRPT_ADMIN_ACL.encode_utf16().chain([0]).collect();
        let mut descriptor = ptr::null_mut();
        // SAFETY: fixed valid SDDL with output allocated by Windows.
        let parsed = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        };
        if parsed == 0 {
            return Err(io::Error::last_os_error());
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let name = wide(path);
        // SAFETY: exact fixed known-folder child and live descriptor through the call.
        let created = unsafe { CreateDirectoryW(name.as_ptr(), &attributes) };
        let error = io::Error::last_os_error();
        // SAFETY: this is the original descriptor allocated by Windows above.
        unsafe {
            LocalFree(descriptor.cast());
        }
        if created == 0 && error.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) {
            return Err(error);
        }
    }
    let opened = open_directory(path, None)?;
    require_ntfs(&opened)?;
    let mut descriptor = ptr::null_mut();
    // SAFETY: pinned exact handle with READ_CONTROL; descriptor is allocated by Windows.
    let observed = unsafe {
        GetSecurityInfo(
            raw(&opened.handle),
            SE_FILE_OBJECT,
            NRPT_ADMIN_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if observed != 0 || descriptor.is_null() {
        return Err(invalid());
    }
    let mut encoded = ptr::null_mut();
    let mut length = 0;
    // SAFETY: observed descriptor stays alive until after serialization.
    let converted = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            NRPT_ADMIN_INFORMATION,
            &mut encoded,
            &mut length,
        )
    };
    unsafe {
        LocalFree(descriptor.cast());
    }
    if converted == 0 || encoded.is_null() {
        return Err(invalid());
    }
    // SAFETY: bounded original UTF-16 buffer from the serializer. Trim its NUL.
    let matches = if (1..=128).contains(&length) {
        let text = unsafe { std::slice::from_raw_parts(encoded, length as usize) };
        let text = String::from_utf16_lossy(text);
        matches!(
            text.trim_end_matches('\0'),
            NRPT_ADMIN_ACL | "O:BAD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
        )
    } else {
        false
    };
    unsafe {
        LocalFree(encoded.cast());
    }
    if !matches {
        return Err(invalid());
    }
    Ok(opened)
}

fn read_bounded(mut handle: &File, limit: usize) -> io::Result<Vec<u8>> {
    handle.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    handle.take((limit + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(invalid());
    }
    Ok(bytes)
}

fn read_record(handle: &File) -> io::Result<Record> {
    record_from_bytes(read_bounded(handle, MAX_RECORD_BYTES)?)
}

fn checkpoint_name(number: u64) -> String {
    format!("admission-{number:020}.json")
}

fn checkpoint_number(name: &str) -> Option<u64> {
    let number = name
        .strip_prefix("admission-")?
        .strip_suffix(".json")?
        .parse()
        .ok()?;
    (number != 0 && checkpoint_name(number) == name).then_some(number)
}

impl JournalFiles {
    pub fn for_profile(profile: &Path, account: &str, app: &str) -> io::Result<Self> {
        match Self::open_profile(profile, account, app, true)? {
            OpenProfile::Guarded(files) => Ok(files),
            _ => Err(invalid()),
        }
    }

    pub fn inspect_profile(
        profile: &Path,
        account: &str,
        app: &str,
    ) -> io::Result<Option<JournalSnapshot>> {
        match Self::open_profile(profile, account, app, false)? {
            OpenProfile::Absent => Ok(None),
            OpenProfile::MissingGuardWithArtifacts => Err(invalid()),
            OpenProfile::Guarded(mut files) => files.snapshot().map(Some),
        }
    }

    pub fn diagnose_profile(
        profile: &Path,
        account: &str,
        app: &str,
    ) -> io::Result<JournalDiagnostic> {
        let files = match Self::open_profile(profile, account, app, false)? {
            OpenProfile::Absent => return Ok(JournalDiagnostic::Absent),
            OpenProfile::MissingGuardWithArtifacts => {
                return Ok(JournalDiagnostic::MissingGuardWithArtifacts);
            }
            OpenProfile::Guarded(files) => files,
        };
        let seen = files.inspect_names(false, true)?;
        let draft = classify_draft(
            seen.draft.as_ref().map(|entry| match entry {
                Ok(entry) => read_record(&entry.handle),
                Err(error) => Err(io::Error::from(error.kind())),
            }),
            seen.records.last(),
        );
        Ok(JournalDiagnostic::Guarded {
            snapshot: seen.snapshot(),
            draft,
            issued_next_blocked: seen.issued_next_blocked,
        })
    }

    pub fn nrpt_profile_identity(profile: &Path) -> io::Result<(u64, [u8; 16])> {
        let directories = pin_directory_tree(profile)?;
        let sid = crate::ProcessIdentity::current()?.user_sid;
        let owner = open_directory(profile, Some(&sid))?;
        require_ntfs(&owner)?;
        if directories.last().map(|entry| entry.id) != Some(owner.id) {
            return Err(invalid());
        }
        let FileId(volume, file) = owner.id;
        Ok((volume, file))
    }

    pub fn for_nrpt_profile(
        profile: &Path,
        expected: (u64, [u8; 16]),
        original_sid: &[u8],
    ) -> io::Result<Self> {
        match Self::open_scope(
            profile,
            "NRPT",
            "NRPT",
            true,
            Some((expected, original_sid)),
        )? {
            OpenProfile::Guarded(files) => Ok(files),
            _ => Err(invalid()),
        }
    }

    pub fn inspect_nrpt_profile(
        profile: &Path,
        expected: (u64, [u8; 16]),
        original_sid: &[u8],
    ) -> io::Result<Option<JournalSnapshot>> {
        match Self::open_scope(
            profile,
            "NRPT",
            "NRPT",
            false,
            Some((expected, original_sid)),
        )? {
            OpenProfile::Absent => Ok(None),
            OpenProfile::MissingGuardWithArtifacts => Err(invalid()),
            OpenProfile::Guarded(mut files) => files.snapshot().map(Some),
        }
    }

    fn open_profile(
        profile: &Path,
        account: &str,
        app: &str,
        create: bool,
    ) -> io::Result<OpenProfile> {
        Self::open_scope(profile, account, app, create, None)
    }

    fn open_scope(
        profile: &Path,
        account: &str,
        app: &str,
        create: bool,
        nrpt_original: Option<((u64, [u8; 16]), &[u8])>,
    ) -> io::Result<OpenProfile> {
        if account.is_empty() || app.is_empty() {
            return Err(invalid());
        }
        let mut directories = pin_directory_tree(profile)?;
        let FileId(volume, file) = directories.last().ok_or_else(invalid)?.id;
        let sid = crate::ProcessIdentity::current()?.user_sid;
        let original = open_directory(profile, Some(&sid))?;
        if original.id != FileId(volume, file) {
            return Err(invalid());
        }
        if let Some((expected, original_sid)) = nrpt_original {
            require_ntfs(&original)?;
            if expected != (volume, file) || original_sid != sid.as_slice() {
                return Err(invalid());
            }
        }
        directories.push(original);
        let mut scope = Sha256::new();
        if nrpt_original.is_some() {
            scope.update(b"Centeral Windows NRPT journal scope v1\0" as &[u8]);
        } else {
            scope.update(b"Centeral Windows admission journal scope v1\0" as &[u8]);
        }
        scope.update(volume.to_le_bytes());
        scope.update(file);
        for field in [account.as_bytes(), app.as_bytes()] {
            scope.update((field.len() as u64).to_le_bytes());
            scope.update(field);
        }
        let root;
        let owner;
        if nrpt_original.is_some() {
            // A same-user unelevated client must have no write authority over
            // the journal an elevated helper will trust for a policy deletion.
            scope.update(&sid);
            let program_data = known_directory(&FOLDERID_ProgramData)?;
            directories.extend(pin_directory_tree(&program_data)?);
            let base = program_data.join("CenteralWindowsNrpt");
            match admin_directory(&base, create) {
                Ok(directory) => directories.push(directory),
                Err(error) if !create && error.kind() == io::ErrorKind::NotFound => {
                    return Ok(OpenProfile::Absent);
                }
                Err(error) => return Err(error),
            }
            root = base.join(format!("{:x}", scope.finalize()));
            let guarded = if create {
                own_directory(&root, None)
            } else {
                open_directory(&root, None)
            };
            match guarded {
                Ok(directory) => directories.push(directory),
                Err(error) if !create && error.kind() == io::ErrorKind::NotFound => {
                    return Ok(OpenProfile::Absent);
                }
                Err(error) => return Err(error),
            }
            owner = None;
        } else {
            let local = known_directory(&FOLDERID_LocalAppData)?;
            directories.extend(pin_directory_tree(&local)?);
            directories.push(open_directory(&local, Some(&sid))?);
            let base = local.join("CenteralAdmission");
            root = base.join(format!("{:x}", scope.finalize()));
            for path in [&base, &root] {
                let guarded = if create {
                    own_directory(path, Some(&sid))
                } else {
                    open_directory(path, Some(&sid))
                };
                match guarded {
                    Ok(directory) => directories.push(directory),
                    Err(error) if !create && error.kind() == io::ErrorKind::NotFound => {
                        return Ok(OpenProfile::Absent);
                    }
                    Err(error) => return Err(error),
                }
            }
            owner = Some(sid);
        }
        let mut lock = OpenOptions::new();
        lock.read(true)
            .write(create)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        require_ntfs(directories.last().ok_or_else(invalid)?)?;
        let lock_path = root.join(LOCK);
        let file = match lock.open(&lock_path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if fs::read_dir(&root)?.next().transpose()?.is_some() {
                    // An ordinary contender can create the original guard
                    // after our first open. Never create one over artifacts.
                    match lock.open(&lock_path) {
                        Ok(file) => file,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {
                            return Ok(OpenProfile::MissingGuardWithArtifacts);
                        }
                        Err(error) => return Err(error),
                    }
                } else if create {
                    match lock.create_new(true).open(&lock_path) {
                        Ok(file) => file,
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                            lock.create_new(false).open(&lock_path)?
                        }
                        Err(error) => return Err(error),
                    }
                } else {
                    return Ok(OpenProfile::Absent);
                }
            }
            Err(error) => return Err(error),
        };
        let file = inspect(file, false, owner.as_deref())?.handle;
        file.try_lock().map_err(io::Error::from)?;
        if !read_bounded(&file, 0)?.is_empty() {
            return Err(invalid());
        }
        Ok(OpenProfile::Guarded(Self {
            root,
            _directories: directories,
            _lock: file,
            sid: owner,
            staged: None,
            live: None,
        }))
    }

    fn observe(&self, path: &Path, deleting: bool, sharing: u32) -> io::Result<Original> {
        let mut options = OpenOptions::new();
        options
            .read(true)
            .share_mode(sharing)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        if deleting {
            // GENERIC_READ includes READ_CONTROL, needed to validate the owner.
            options.access_mode(0x8000_0000 | DELETE_ACCESS);
        }
        inspect(options.open(path)?, false, self.sid.as_deref())
    }

    fn inspect_names(&self, writable_stage: bool, diagnose: bool) -> io::Result<Checkpoints> {
        let mut stable = Vec::new();
        let mut next = None;
        let mut issued_next_blocked = false;
        let mut draft = None;
        for entry in fs::read_dir(&self.root)?.take(7) {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_str().ok_or_else(invalid)?;
            match name {
                LOCK => (),
                DRAFT => {
                    // Verify the same access mutation would need to reclaim
                    // an exact draft. Diagnosis only opens and reads it.
                    let observed = self.observe(&entry.path(), true, FILE_SHARE_READ);
                    draft = Some(if diagnose { observed } else { Ok(observed?) });
                }
                STAGING => {
                    let mut options = OpenOptions::new();
                    options
                        .read(true)
                        .share_mode(FILE_SHARE_READ)
                        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_WRITE_THROUGH);
                    if writable_stage {
                        options.access_mode(0xc000_0000 | DELETE_ACCESS);
                    }
                    match options
                        .open(entry.path())
                        .and_then(|file| inspect(file, false, self.sid.as_deref()))
                    {
                        Ok(staged) => next = Some(staged),
                        Err(_) if diagnose => issued_next_blocked = true,
                        Err(error) => return Err(error),
                    }
                }
                _ if stable.len() < 3 => {
                    let number = checkpoint_number(name).ok_or_else(invalid)?;
                    stable.push((
                        number,
                        self.observe(&entry.path(), !diagnose, FILE_SHARE_READ)?,
                    ));
                }
                _ => return Err(invalid()),
            }
        }
        stable.sort_by_key(|entry| entry.0);
        if !stable
            .windows(2)
            .all(|pair| pair[0].0.checked_add(1) == Some(pair[1].0))
            || stable
                .first()
                .is_some_and(|entry| stable.len() == 1 && entry.0 != 1)
        {
            return Err(invalid());
        }
        if let Some(staged) = self.staged {
            if next.as_ref().map(|entry| entry.id) != Some(staged) {
                return Err(invalid());
            }
        }
        if self.live.is_some() && self.live != stable.last().map(|(n, entry)| (*n, entry.id)) {
            return Err(invalid());
        }
        let records = stable
            .iter()
            .map(|(number, entry)| {
                let record = read_record(&entry.handle)?;
                if record.number != *number {
                    return Err(invalid());
                }
                Ok(record)
            })
            .collect::<io::Result<Vec<_>>>()?;
        if !records
            .windows(2)
            .all(|pair| pair[1].parent == pair[0].digest())
        {
            return Err(invalid());
        }
        let staged_record = match next
            .as_ref()
            .map(|entry| {
                let record = read_record(&entry.handle)?;
                let (number, parent) = successor(records.last())?;
                if record.number != number || record.parent != parent {
                    return Err(invalid());
                }
                Ok(record)
            })
            .transpose()
        {
            Ok(record) => record,
            Err(_) if diagnose => {
                issued_next_blocked = true;
                None
            }
            Err(error) => return Err(error),
        };
        Ok(Checkpoints {
            stable,
            next,
            draft,
            records,
            staged_record,
            issued_next_blocked,
        })
    }

    pub fn snapshot(&mut self) -> io::Result<JournalSnapshot> {
        let seen = self.inspect_names(false, false)?;
        let snapshot = seen.snapshot();
        self.live = seen.stable.last().map(|(n, entry)| (*n, entry.id));
        self.staged = seen.next.map(|entry| entry.id);
        Ok(snapshot)
    }

    pub fn stage(&mut self, expected_live: Option<&[u8]>, next: &[u8]) -> io::Result<()> {
        let seen = self.inspect_names(false, false)?;
        if seen.next.is_some() || live_bytes(&seen) != expected_live || next.len() > LIMIT {
            return Err(invalid());
        }
        let (number, parent) = successor(seen.records.last())?;
        if let Some(draft) = seen.draft.transpose()? {
            // A complete abandoned draft remains provably tied to this exact
            // predecessor. Torn or foreign material needs explicit recovery.
            let record = read_record(&draft.handle)?;
            if record.number != number || record.parent != parent {
                return Err(invalid());
            }
            delete_exact(draft)?;
        }
        let opened = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .access_mode(0xc000_0000 | DELETE_ACCESS)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_WRITE_THROUGH)
            .open(self.root.join(DRAFT))?;
        let mut original = inspect(opened, false, self.sid.as_deref())?;
        let encoded = encode_record(number, parent, next);
        let prepared = original
            .handle
            .write_all(&encoded)
            .and_then(|_| original.handle.sync_all())
            .and_then(|_| {
                if read_record(&original.handle)?.bytes != encoded {
                    return Err(invalid());
                }
                Ok(())
            });
        if let Err(error) = prepared {
            let _ = delete_exact(original);
            return Err(error);
        }
        let directory = self._directories.last().ok_or_else(invalid)?;
        rename_exact(&original, directory, STAGING)?;
        self.staged = Some(original.id);
        original.handle.sync_all()?;
        Ok(())
    }

    pub fn publish_staged(
        &mut self,
        expected_live: Option<&[u8]>,
        expected_next: &[u8],
    ) -> io::Result<()> {
        let mut seen = self.inspect_names(true, false)?;
        let staged = seen.next.take().ok_or_else(invalid)?;
        if self.staged != Some(staged.id)
            || live_bytes(&seen) != expected_live
            || seen.staged_record.as_ref().map(Record::payload) != Some(expected_next)
        {
            return Err(invalid());
        }
        staged.handle.sync_all()?;
        // Finish pruning from a previously interrupted publication. The newest
        // two names remain untouched, even if the next write cannot complete.
        if seen.stable.len() == 3 {
            delete_exact(seen.stable.remove(0).1)?;
        }
        let (generation, _) = successor(seen.records.last())?;
        let name = checkpoint_name(generation);
        let directory = self._directories.last().ok_or_else(invalid)?;
        rename_exact(&staged, directory, &name)?;
        // The retained handle is write-through. NTFS flushes metadata changes
        // from write-through requests, including renames. Flush again before
        // exposing the publication to the caller.
        staged.handle.sync_all()?;
        let published = self.observe(
            &self.root.join(name),
            false,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        )?;
        if published.id != staged.id || read_record(&published.handle)?.payload() != expected_next {
            return Err(invalid());
        }
        self.staged = None;
        self.live = Some((generation, published.id));
        if seen.stable.len() == 2 {
            // Publication is already durable. The next publish retries pruning
            // before allowing a fourth committed generation.
            let _ = delete_exact(seen.stable.remove(0).1);
        }
        Ok(())
    }
}

impl Checkpoints {
    fn snapshot(&self) -> JournalSnapshot {
        JournalSnapshot {
            live: live_bytes(self).map(<[u8]>::to_vec),
            next: self
                .staged_record
                .as_ref()
                .map(|record| record.payload().to_vec()),
        }
    }
}

fn live_bytes(seen: &Checkpoints) -> Option<&[u8]> {
    seen.records.last().map(Record::payload)
}

fn rename_exact(source: &Original, directory: &Original, leaf: &str) -> io::Result<()> {
    let wide: Vec<u16> = leaf.encode_utf16().chain([0]).collect();
    let name_bytes = (wide.len() - 1) * size_of::<u16>();
    let length = (offset_of!(FILE_RENAME_INFO, FileName) + wide.len() * size_of::<u16>())
        .max(size_of::<FILE_RENAME_INFO>());
    let mut buffer = vec![0usize; length.div_ceil(size_of::<usize>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // The zeroed, aligned Win32 buffer leaves ReplaceIfExists false. Its tail
    // stores a generated single-component UTF-16 name relative to the pin.
    let renamed = unsafe {
        (*info).RootDirectory = raw(&directory.handle);
        (*info).FileNameLength = name_bytes as u32;
        ptr::copy_nonoverlapping(
            wide.as_ptr(),
            ptr::addr_of_mut!((*info).FileName).cast(),
            wide.len(),
        );
        SetFileInformationByHandle(
            raw(&source.handle),
            FileRenameInfo,
            info.cast(),
            length as u32,
        )
    };
    if renamed == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn delete_exact(original: Original) -> io::Result<()> {
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    if unsafe {
        SetFileInformationByHandle(
            raw(&original.handle),
            FileDispositionInfo,
            (&disposition as *const FILE_DISPOSITION_INFO).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_names_and_predecessor_bytes_are_exact() {
        assert_eq!(checkpoint_number(&checkpoint_name(2)), Some(2));
        assert_eq!(checkpoint_number("admission-2.json"), None);
        assert_eq!(checkpoint_number(&checkpoint_name(0)), None);
        let old = record_from_bytes(encode_record(1, [0; 32], b"old")).unwrap();
        let unrelated = record_from_bytes(encode_record(1, [0; 32], b"foreign")).unwrap();
        let (number, parent) = successor(Some(&old)).unwrap();
        let next = record_from_bytes(encode_record(number, parent, b"new")).unwrap();
        assert_eq!(next.number, 2);
        assert_eq!(next.parent, old.digest());
        assert_ne!(next.parent, unrelated.digest());
        assert_eq!(next.payload(), b"new");
        assert!(record_from_bytes(encode_record(1, [1; 32], b"foreign")).is_err());
        let mut torn = encode_record(number, parent, b"new");
        torn.pop();
        assert!(record_from_bytes(torn).is_err());
    }
}
