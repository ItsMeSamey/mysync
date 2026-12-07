//! The installed Windows DNS Client module is the only policy writer.
use super::*;
use centeral_vpn_windows_peer::{JournalFiles, ProcessIdentity};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::{
    fmt::Write as _,
    io::{Read as _, Write as _},
    os::windows::{
        io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    System::{
        Pipes::PeekNamedPipe,
        SystemInformation::GetSystemDirectoryW,
        Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject},
    },
};

const MAX_OUTPUT: usize = 512 * 1024;
const MAX_ROWS: usize = 256;
pub const WINDOWS_NRPT_WORK_BUDGET: Duration = Duration::from_secs(8);
const WORKER_STOP_GRACE: u32 = 250;
const WORKER_POLL: Duration = Duration::from_millis(25);
const REMOVE_READY: &str = "CENTERAL_NRPT_EXACT_REMOVE_READY_V1";

struct PolicyLock(OwnedHandle);

impl PolicyLock {
    fn take() -> io::Result<Self> {
        let name: Vec<u16> = "Global\\Centeral.WindowsDnsClient.Nrpt.v1"
            .encode_utf16()
            .chain([0])
            .collect();
        // SAFETY: the name is NUL terminated, and default ACLs are sufficient
        // for coordination. Failure to open an existing mutex blocks changes.
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: this exact successful handle is owned by this function.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        // SAFETY: the handle remains live throughout the wait.
        let acquired = unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) };
        if !matches!(acquired, WAIT_OBJECT_0 | WAIT_ABANDONED) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(Self(handle))
    }
}

impl Drop for PolicyLock {
    fn drop(&mut self) {
        // SAFETY: this stack-only guard is dropped on its acquiring thread;
        // it owns an acquired reference to the exact named mutex.
        unsafe { ReleaseMutex(self.0.as_raw_handle()) };
    }
}

const INIT: &str = r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$WarningPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$env:PSModulePath = [IO.Path]::Combine($PSHOME, 'Modules')
Import-Module ([IO.Path]::Combine($PSHOME, 'Modules\DnsClient\DnsClient.psd1')) -ErrorAction Stop
function Flags($r, $effective) {
    $daCa = if ($effective) { $r.DirectAccessIPsecCARestriction } else { $r.IPsecCARestriction }
    @{
        da = $r.DirectAccessEnabled
        da_security = $r.DirectAccessQueryIPsecRequired
        dnssec = $r.DnsSecEnabled
        dnssec_validation = $r.DnsSecValidationRequired
        dnssec_security = $r.DnsSecQueryIPsecRequired
        da_servers = @($r.DirectAccessDnsServers | Where-Object { $null -ne $_ })
        da_proxy_type = [string]$r.DirectAccessProxyType
        da_proxy = [string]$r.DirectAccessProxyName
        da_encryption = [string]$r.DirectAccessQueryIPsecEncryption
        dnssec_encryption = [string]$r.DnsSecQueryIPsecEncryption
        da_ca = [string]$daCa
        dnssec_ca = [string]$r.DnsSecIPsecCARestriction
    }
}
function Local($r) {
    @{
        name = [string]$r.Name
        comment = [string]$r.Comment
        display = [string]$r.DisplayName
        version = $r.Version
        namespaces = @($r.Namespace | Where-Object { $null -ne $_ })
        servers = @($r.NameServers | Where-Object { $null -ne $_ })
        encoding = [string]$r.NameEncoding
        flags = (Flags $r $false)
    }
}
function Effective($r) {
    @{
        namespace = [string]$r.Namespace
        servers = @($r.NameServers | Where-Object { $null -ne $_ })
        encoding = [string]$r.NameEncoding
        query = [string]$r.QueryPolicy
        fallback = [string]$r.SecureNameQueryFallback
        flags = (Flags $r $true)
    }
}
function Emit($rows) {
    if ($null -eq $rows) { '[]'; return }
    ConvertTo-Json -InputObject @($rows) -Depth 8 -Compress
}
"#;

fn system_directory() -> io::Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    let mut buf = [0u16; 32768];
    // SAFETY: writable buffer, length expressed in UTF-16 characters.
    let written = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if written == 0 || written >= buf.len() {
        return Err(unverified());
    }
    let directory = PathBuf::from(std::ffi::OsString::from_wide(&buf[..written]));
    if !directory.is_absolute() {
        return Err(unverified());
    }
    Ok(directory)
}

fn spawn(script: &str, stdin: Stdio, deadline: Instant) -> io::Result<Child> {
    remaining(deadline)?;
    let system = system_directory()?;
    let windows = system.parent().ok_or_else(unverified)?;
    Command::new(system.join("WindowsPowerShell\\v1.0\\powershell.exe"))
        .env_clear()
        .env("SystemRoot", windows)
        .env("WINDIR", windows)
        .current_dir(&system)
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!("{INIT}\n{script}"))
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or_else(|| io::ErrorKind::TimedOut.into())
}

fn wait_worker(child: &Child, milliseconds: u32) -> io::Result<bool> {
    // SAFETY: the exact child handle is retained throughout the bounded wait.
    match unsafe { WaitForSingleObject(child.as_raw_handle(), milliseconds) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

fn available_bytes(stdout: &ChildStdout) -> io::Result<u32> {
    let mut available = 0;
    // SAFETY: the original private stdout pipe has one reader. No competing
    // operation can hold its synchronous handle while this Peek runs.
    let peeked = unsafe {
        PeekNamedPipe(
            stdout.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut available,
            std::ptr::null_mut(),
        )
    };
    if peeked != 0 {
        return Ok(available);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error().map(|value| value as u32) {
        Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED) => Ok(0),
        _ => Err(error),
    }
}

fn drain(child: &mut Child, deadline: Instant) -> io::Result<Vec<u8>> {
    let mut stdout = child.stdout.take().ok_or_else(unverified)?;
    let mut buffer = [0; 8192];
    let mut output = Vec::new();
    loop {
        let left = remaining(deadline)?;
        let available = available_bytes(&stdout)?;
        if available > 0 {
            // With one reader, these bytes cannot be taken before this read.
            let limit = (available as usize).min(buffer.len());
            let read = stdout.read(&mut buffer[..limit])?;
            if read == 0 || output.len() + read > MAX_OUTPUT {
                return Err(unverified());
            }
            output.extend_from_slice(&buffer[..read]);
            continue;
        }
        if child.try_wait()?.is_some() {
            // Its last bytes may have arrived between Peek and process exit.
            if available_bytes(&stdout)? == 0 {
                return Ok(output);
            }
            continue;
        }
        let nap = left.min(WORKER_POLL).as_millis().max(1) as u32;
        wait_worker(child, nap)?;
    }
}

fn collect<T: DeserializeOwned>(mut child: Child, deadline: Instant) -> io::Result<Vec<T>> {
    drop(child.stdin.take());
    let output = match drain(&mut child, deadline) {
        Ok(output) => output,
        Err(error) => {
            // Terminate only the owned subprocess. Even confirmed process
            // exit cannot settle a CIM mutation entered before termination.
            if !matches!(child.try_wait(), Ok(Some(_))) {
                let _ = child.kill();
                let _ = wait_worker(&child, WORKER_STOP_GRACE);
            }
            return Err(error);
        }
    };
    if !child.try_wait()?.is_some_and(|status| status.success()) {
        return Err(unverified());
    }
    let rows: Vec<T> = serde_json::from_slice(&output).map_err(|_| unverified())?;
    if rows.len() > MAX_ROWS {
        return Err(unverified());
    }
    Ok(rows)
}

fn query<T: DeserializeOwned>(script: &str, deadline: Instant) -> io::Result<Vec<T>> {
    collect(spawn(script, Stdio::null(), deadline)?, deadline)
}

fn local(deadline: Instant) -> io::Result<Vec<LocalRule>> {
    query(
        "Emit @(DnsClient\\Get-DnsClientNrptRule | ForEach-Object { Local $_ })",
        deadline,
    )
}

const OBSERVE: &str = r#"
$before = @(DnsClient\Get-DnsClientNrptRule | ForEach-Object { Local $_ })
$policy = @(DnsClient\Get-DnsClientNrptPolicy -Effective | ForEach-Object { Effective $_ })
$after = @(DnsClient\Get-DnsClientNrptRule | ForEach-Object { Local $_ })
Emit @(@{before = $before; policy = $policy; after = $after})
"#;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyObservation {
    before: Vec<LocalRule>,
    policy: Vec<EffectiveRule>,
    after: Vec<LocalRule>,
}

fn observe_policy(script: &str, deadline: Instant) -> io::Result<PolicyObservation> {
    let rows: Vec<PolicyObservation> = query(script, deadline)?;
    let [observation] = <[PolicyObservation; 1]>::try_from(rows).map_err(|_| unverified())?;
    if [&observation.before, &observation.after]
        .iter()
        .any(|rows| rows.len() > MAX_ROWS)
        || observation.policy.len() > MAX_ROWS
    {
        return Err(unverified());
    }
    Ok(observation)
}

fn script_servers(plan: &Plan) -> String {
    plan.servers
        .iter()
        .map(|server| format!("'{server}'"))
        .collect::<Vec<_>>()
        .join(",")
}

fn prepare_add(record: &Record, deadline: Instant) -> io::Result<Child> {
    let servers = script_servers(&record.plan);
    spawn(
        &format!(
            r#"
if ([Console]::In.ReadLine() -cne '{tag}') {{ throw 'Original durable dispatch was not released' }}
$all = @(DnsClient\Get-DnsClientNrptRule)
if (@($all | Where-Object {{ $_.Comment -ceq '{tag}' -or $_.Namespace -contains '{ROOT}' }}).Count -ne 0) {{ Emit @(); exit 0 }}
$added = @(DnsClient\Add-DnsClientNrptRule -Namespace '{ROOT}' -NameServers @({servers}) -NameEncoding '{ENCODING}' -DisplayName '{DISPLAY_NAME}' -Comment '{tag}' -PassThru | ForEach-Object {{ Local $_ }})
if ($added.Count -ne 1) {{ throw 'Add did not return original identity' }}
Emit $added
"#,
            tag = record.tag
        ),
        Stdio::piped(),
        deadline,
    )
}

fn prepare_remove(record: &Record, name: &str, deadline: Instant) -> io::Result<Child> {
    let servers = script_servers(&record.plan);
    // The final native match runs before the release barrier. It must not
    // extend the caller's consent if policy observation itself takes time.
    spawn(
        &format!(
            r#"
$hits = @(DnsClient\Get-DnsClientNrptRule | Where-Object {{ $_.Comment -ceq '{tag}' -or $_.Name -ieq '{name}' }})
$canRemove = $false
if ($hits.Count -eq 1) {{
    $r = Local $hits[0]
    $f = $r.flags
    $canRemove = ($r.name -ieq '{name}' -and $r.comment -ceq '{tag}' -and $r.display -ceq '{DISPLAY_NAME}' -and $r.version -eq 2 `
        -and $r.namespaces.Count -eq 1 -and $r.namespaces[0] -ceq '{ROOT}' -and $r.encoding -ceq '{ENCODING}' `
        -and (($r.servers -join ',') -ceq (@({servers}) -join ',')) `
        -and !$f.da -and !$f.da_security -and !$f.dnssec -and !$f.dnssec_validation -and !$f.dnssec_security `
        -and $f.da_servers.Count -eq 0 -and !$f.da_proxy -and !$f.da_ca -and !$f.dnssec_ca `
        -and $f.da_proxy_type -cin @('', 'UseDefault', 'NoProxy') `
        -and $f.da_encryption -cin @('', 'None') -and $f.dnssec_encryption -cin @('', 'None'))
}}
[Console]::Write('{REMOVE_READY}')
[Console]::Out.Flush()
if ([Console]::In.ReadLine() -cne '{tag}') {{ throw 'Original durable dispatch was not released' }}
if (!$canRemove) {{ Emit @('not_submitted'); exit 0 }}
DnsClient\Remove-DnsClientNrptRule -Name '{name}' -Force -Confirm:$false
Emit @('completed')
"#,
            tag = record.tag
        ),
        Stdio::piped(),
        deadline,
    )
}

fn wait_removal_gate(
    child: &mut Child,
    deadline: Instant,
    current: &impl Fn() -> bool,
) -> io::Result<()> {
    let mut readiness = [0; REMOVE_READY.len()];
    let mut received = 0;
    while received < readiness.len() {
        check_current(current)?;
        let left = remaining(deadline)?;
        let stdout = child.stdout.as_mut().ok_or_else(unverified)?;
        let readable = available_bytes(stdout)? as usize;
        if readable == 0 {
            if child.try_wait()?.is_some() {
                return Err(unverified());
            }
            let nap = left.min(WORKER_POLL).as_millis().max(1) as u32;
            wait_worker(child, nap)?;
            continue;
        }
        let end = (received + readable).min(readiness.len());
        let read = stdout.read(&mut readiness[received..end])?;
        if read == 0 {
            return Err(unverified());
        }
        received += read;
        if readiness[..received] != REMOVE_READY.as_bytes()[..received] {
            return Err(unverified());
        }
    }
    Ok(())
}

const PRESENT: &str = r#"
$spec = @{
    'Add-DnsClientNrptRule' = @('Namespace','NameServers','NameEncoding','DisplayName','Comment','PassThru')
    'Get-DnsClientNrptRule' = @('Name')
    'Get-DnsClientNrptPolicy' = @('Effective')
    'Remove-DnsClientNrptRule' = @('Name','Force')
}
foreach ($name in $spec.Keys) {
    $command = Get-Command ('DnsClient\' + $name) -ErrorAction Stop
    foreach ($parameter in $spec[$name]) {
        if (!$command.Parameters.ContainsKey($parameter)) { throw 'Unsupported DnsClient contract' }
    }
}
"#;

fn preflight(plan: &Plan, deadline: Instant) -> io::Result<Vec<EffectiveRule>> {
    let observed = observe_policy(&format!("{PRESENT}\n{OBSERVE}"), deadline)?;
    let local = || observed.before.iter().chain(&observed.after);
    if local().any(|row| row.comment.starts_with(TAG_PREFIX)) {
        return Err(cleanup_needed());
    }
    if local().any(|row| row.namespaces.iter().any(|value| value == ROOT)) {
        return Err(withheld());
    }
    split_baseline(plan, observed.policy)
}

fn cleanup_needed() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "original Windows DNS policy requires cleanup",
    )
}

impl ProcessStamp {
    fn capture(process: ProcessIdentity) -> Self {
        let (pid, birth, sid) = process.parts();
        Self {
            pid,
            birth,
            sid: sid.to_vec(),
        }
    }

    fn exited(&self) -> io::Result<bool> {
        ProcessIdentity::from_claim(self.pid, self.birth, self.sid.clone()).confirmed_exited()
    }
}

fn expected_digest(record: &Record) -> io::Result<[u8; 32]> {
    let material = serde_json::to_vec(&(
        &record.binding,
        &record.plan,
        &record.helper,
        &record.tag,
        &record.baseline,
    ))
    .map_err(|_| unverified())?;
    let mut digest = Sha256::new();
    digest.update(b"Centeral Windows NRPT issued rule v1\0");
    digest.update(material);
    Ok(digest.finalize().into())
}

fn decode(bytes: &[u8]) -> io::Result<Record> {
    let record: Record = serde_json::from_slice(bytes).map_err(|_| unverified())?;
    if !record.valid_shape() || record.digest != expected_digest(&record)? {
        return Err(unverified());
    }
    Ok(record)
}

fn staged_is_valid(live: Option<&Record>, next: &Record) -> bool {
    live.map_or(matches!(next.phase, Phase::Prepared), |old| {
        old.successor(next)
    })
}

struct OpenRecord {
    files: JournalFiles,
    bytes: Option<Vec<u8>>,
    record: Option<Record>,
}

fn load_record(
    mut files: JournalFiles,
    account: &str,
    app: &str,
    current: &impl Fn() -> bool,
) -> io::Result<OpenRecord> {
    let mut state = files.snapshot()?;
    let check = |record: Record| {
        if !in_local_scope(&record.binding, account, app) {
            return Err(cleanup_needed());
        }
        Ok(record)
    };
    let mut record = state
        .live
        .as_deref()
        .map(|bytes| check(decode(bytes)?))
        .transpose()?;
    if let Some(next) = state.next.take() {
        let staged = check(decode(&next)?)?;
        if !staged_is_valid(record.as_ref(), &staged) {
            return Err(unverified());
        }
        check_current(current)?;
        files.publish_staged(state.live.as_deref(), &next)?;
        state.live = Some(next);
        record = Some(staged);
    }
    Ok(OpenRecord {
        files,
        bytes: state.live,
        record,
    })
}

pub struct WindowsNrpt {
    binding: LeaseBinding,
    files: JournalFiles,
    bytes: Option<Vec<u8>>,
    record: Option<Record>,
}

/// Current NRPT resolution evidence for the Windows DNS Client and original lease.
#[derive(Debug)]
pub struct WindowsDnsEffective {
    binding: LeaseBinding,
    digest: [u8; 32],
    policy: ClientDnsPolicy,
    expires_at: u64,
}

impl WindowsDnsEffective {
    pub fn binding(&self) -> &LeaseBinding {
        &self.binding
    }
    pub fn policy(&self) -> ClientDnsPolicy {
        self.policy
    }
}

/// Local generated rule absence and no remaining effective root rule.
#[derive(Debug)]
pub struct WindowsDnsAbsent(LeaseBinding);

impl WindowsDnsAbsent {
    pub fn binding(&self) -> &LeaseBinding {
        &self.0
    }
}

impl WindowsNrpt {
    /// This is a read-only feasibility check. Only activate can supply evidence.
    pub fn probe(configuration: &ClientConfiguration) -> io::Result<()> {
        let plan = Plan::from_configuration(configuration)?;
        preflight(&plan, Instant::now() + WINDOWS_NRPT_WORK_BUDGET).map(|_| ())
    }

    pub fn profile_identity(profile: &Path) -> io::Result<(u64, [u8; 16])> {
        JournalFiles::nrpt_profile_identity(profile)
    }

    /// Observe the exact elevated journal without creating or publishing it.
    pub fn probe_profile(
        profile: &Path,
        original_profile: (u64, [u8; 16]),
        original_user_sid: &[u8],
    ) -> io::Result<()> {
        let Some(image) =
            JournalFiles::inspect_nrpt_profile(profile, original_profile, original_user_sid)?
        else {
            return Ok(());
        };
        let live = image.live.as_deref().map(decode).transpose()?;
        // Any staged generation first needs the elevated recovery owner.
        if image.next.is_some()
            || live.is_some_and(|record| !matches!(record.phase, Phase::Retired(_)))
        {
            return Err(cleanup_needed());
        }
        Ok(())
    }

    pub fn open(
        profile: &Path,
        original_profile: (u64, [u8; 16]),
        original_user_sid: &[u8],
        binding: &LeaseBinding,
    ) -> io::Result<Self> {
        if !binding.is_valid() {
            return Err(unverified());
        }
        let files = JournalFiles::for_nrpt_profile(profile, original_profile, original_user_sid)?;
        let loaded = load_record(files, &binding.account_id, &binding.owner_app_id, &|| true)?;
        Ok(Self {
            binding: binding.clone(),
            files: loaded.files,
            bytes: loaded.bytes,
            record: loaded.record,
        })
    }

    /// Ordinary elevated maintenance for a previously issued local policy.
    /// The checkpoint supplies the binding; this does not open a Provider lease.
    pub fn recover_local_profile(
        profile: &Path,
        original_profile: (u64, [u8; 16]),
        original_user_sid: &[u8],
        account: &str,
        app: &str,
        current: impl Fn() -> bool,
    ) -> io::Result<()> {
        if !valid_local_scope(account, app) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        check_current(&current)?;
        let present =
            JournalFiles::inspect_nrpt_profile(profile, original_profile, original_user_sid)?
                .is_some();
        check_current(&current)?;
        if !present {
            return Ok(());
        }
        let files = JournalFiles::for_nrpt_profile(profile, original_profile, original_user_sid)?;
        let loaded = load_record(files, account, app, &current)?;
        check_current(&current)?;
        let Some(original) = loaded.record.as_ref() else {
            return Ok(());
        };
        if matches!(original.phase, Phase::Retired(_)) {
            return Ok(());
        }
        if !original.helper.exited()? {
            return Err(cleanup_needed());
        }
        let mut owner = Self {
            binding: original.binding.clone(),
            files: loaded.files,
            bytes: loaded.bytes,
            record: loaded.record,
        };
        let _machine = PolicyLock::take()?;
        owner.reconcile_locked(Instant::now() + WINDOWS_NRPT_WORK_BUDGET, &current)?;
        check_current(&current)
    }

    pub fn binding(&self) -> &LeaseBinding {
        &self.binding
    }

    fn save(&mut self, record: Record) -> io::Result<()> {
        if !record.valid_shape()
            || record.digest != expected_digest(&record)?
            || !staged_is_valid(self.record.as_ref(), &record)
        {
            return Err(unverified());
        }
        let next = serde_json::to_vec(&record).map_err(|_| unverified())?;
        self.files.stage(self.bytes.as_deref(), &next)?;
        self.files.publish_staged(self.bytes.as_deref(), &next)?;
        self.bytes = Some(next);
        self.record = Some(record);
        Ok(())
    }

    pub fn activate(
        &mut self,
        binding: &LeaseBinding,
        configuration: &ClientConfiguration,
        current: impl Fn() -> bool,
    ) -> io::Result<WindowsDnsEffective> {
        if self.binding != *binding
            || configuration.digest().ok().as_ref() != Some(&binding.config_digest)
        {
            return Err(unverified());
        }
        let deadline = Instant::now() + WINDOWS_NRPT_WORK_BUDGET;
        let live = || current() && before_expiry(configuration.expires_at_unix_seconds);
        check_current(&live)?;
        let _machine = PolicyLock::take()?;
        let plan = Plan::from_configuration(configuration)?;
        let helper = ProcessStamp::capture(ProcessIdentity::current()?);
        if !activation_record_is_owned(self.record.as_ref(), binding, &helper) {
            return Err(cleanup_needed());
        }
        let may_issue = may_issue(self.record.as_ref(), binding);
        if may_issue {
            let baseline = preflight(&plan, deadline)?;
            let mut tag = TAG_PREFIX.to_owned();
            let mut random = [0u8; 24];
            getrandom::fill(&mut random).map_err(|_| unverified())?;
            for byte in random {
                write!(tag, "{byte:02x}").map_err(|_| unverified())?;
            }
            let mut prepared = Record {
                version: 1,
                binding: binding.clone(),
                plan,
                helper,
                digest: [0; 32],
                tag,
                baseline,
                phase: Phase::Prepared,
            };
            prepared.digest = expected_digest(&prepared)?;
            check_current(&live)?;
            self.save(prepared)?;
        }
        if let Some(prepared) = self
            .record
            .clone()
            .filter(|record| record.binding == *binding && matches!(record.phase, Phase::Prepared))
        {
            self.dispatch(prepared, &live, deadline)?;
        }
        let record = self.attach_result(binding, deadline)?;
        let evidence = WindowsDnsEffective {
            binding: binding.clone(),
            digest: record.digest,
            policy: record.plan.policy,
            expires_at: configuration.expires_at_unix_seconds,
        };
        self.verify_before(&evidence, live, deadline)?;
        Ok(evidence)
    }

    fn dispatch(
        &mut self,
        mut prepared: Record,
        current: &impl Fn() -> bool,
        deadline: Instant,
    ) -> io::Result<()> {
        if ProcessStamp::capture(ProcessIdentity::current()?) != prepared.helper {
            return Err(cleanup_needed());
        }
        check_current(current)?;
        let mut child = prepare_add(&prepared, deadline)?;
        let released = (|| {
            let worker = ProcessStamp::capture(ProcessIdentity::observe(child.as_handle())?);
            prepared.phase = Phase::Issued(worker);
            self.save(prepared.clone())?;
            check_current(current)?;
            remaining(deadline)?;
            // The child cannot call the cmdlet until its original identity and
            // intent have both been committed. EOF before the marker aborts it.
            let stdin = child.stdin.as_mut().ok_or_else(unverified)?;
            writeln!(stdin, "{}", prepared.tag)
        })();
        let reply = collect::<LocalRule>(child, deadline);
        released?;
        match reply.as_deref() {
            Ok([]) => {
                // Only the precheck returns success without entering Add.
                prepared.phase = Phase::NotSubmitted;
                self.save(prepared)?;
                Err(withheld())
            }
            Ok([row]) if prepared.matches(row) => {
                // The exact native child joined synchronously with valid
                // PassThru evidence. Preserve its Name before readback.
                prepared.phase = Phase::Known(row.name.clone());
                self.save(prepared)
            }
            // Loss/malformed output leaves Issued. Discovery never redispatches.
            _ => Ok(()),
        }
    }

    fn attach_result(&mut self, binding: &LeaseBinding, deadline: Instant) -> io::Result<Record> {
        let mut record = self.record.clone().ok_or_else(unverified)?;
        if record.binding != *binding || !matches!(record.phase, Phase::Issued(_) | Phase::Known(_))
        {
            return Err(unverified());
        }
        if let Phase::Issued(worker) = &record.phase {
            if !worker.exited()? {
                return Err(cleanup_needed());
            }
        }
        let rules = local(deadline)?;
        let original = record.observation(&rules)?.ok_or_else(unverified)?;
        if matches!(record.phase, Phase::Issued(_)) {
            record.phase = Phase::Known(original.name.clone());
            self.save(record.clone())?;
        }
        Ok(record)
    }

    /// Recheck the current local provenance and the complete effective table.
    pub fn verify(
        &self,
        evidence: &WindowsDnsEffective,
        current: impl Fn() -> bool,
    ) -> io::Result<()> {
        self.verify_before(evidence, current, Instant::now() + WINDOWS_NRPT_WORK_BUDGET)
    }

    fn verify_before(
        &self,
        evidence: &WindowsDnsEffective,
        current: impl Fn() -> bool,
        deadline: Instant,
    ) -> io::Result<()> {
        let live = || current() && before_expiry(evidence.expires_at);
        check_current(&live)?;
        let record = self.record.as_ref().ok_or_else(unverified)?;
        if record.binding != evidence.binding
            || record.digest != evidence.digest
            || !matches!(record.phase, Phase::Known(_))
        {
            return Err(unverified());
        }
        let observed = observe_policy(OBSERVE, deadline)?;
        let original = current_local(record, &observed.before)?;
        verify_effective(&record.plan, &record.baseline, observed.policy)?;
        if current_local(record, &observed.after)? != original {
            return Err(unverified());
        }
        check_current(&live)
    }

    // Missing tag after issued Add stays unresolved even after worker exit:
    // a terminated PowerShell client does not prove its CIM request outcome.
    fn reconcile_locked(
        &mut self,
        deadline: Instant,
        current: &impl Fn() -> bool,
    ) -> io::Result<()> {
        check_current(current)?;
        let Some(record) = self.record.clone() else {
            return Ok(());
        };
        if matches!(record.phase, Phase::Retired(_)) {
            return Ok(());
        }
        let helper = ProcessStamp::capture(ProcessIdentity::current()?);
        if record.helper == helper && record.binding == self.binding {
            return Ok(());
        }
        if !record.helper.exited()? {
            return Err(cleanup_needed());
        }
        if let Phase::Issued(worker) = &record.phase {
            if !worker.exited()? {
                return Err(cleanup_needed());
            }
        }
        self.retire_locked(&record.binding, deadline, current)
            .map(|_| ())
            .map_err(cleanup_or_interrupted)
    }

    pub fn retire(&mut self, binding: &LeaseBinding) -> io::Result<WindowsDnsAbsent> {
        if self.binding != *binding {
            return Err(unverified());
        }
        let _machine = PolicyLock::take()?;
        // Attached teardown has its own original-operation cleanup authority.
        self.retire_locked(binding, Instant::now() + WINDOWS_NRPT_WORK_BUDGET, &|| true)
    }

    fn retire_locked(
        &mut self,
        binding: &LeaseBinding,
        deadline: Instant,
        current: &impl Fn() -> bool,
    ) -> io::Result<WindowsDnsAbsent> {
        let empty = || Ok(WindowsDnsAbsent(binding.clone()));
        let Some(mut record) = self.record.clone() else {
            return empty();
        };
        if record.binding != *binding {
            if may_issue(Some(&record), binding) {
                return empty();
            }
            return Err(cleanup_needed());
        }
        if matches!(record.phase, Phase::Issued(_)) {
            record = self
                .attach_result(binding, deadline)
                .map_err(|_| cleanup_needed())?;
        }
        let terminal = match &record.phase {
            Phase::RemoveIssued { worker, .. } => worker.exited()?,
            _ => true,
        };
        if !terminal {
            return Err(cleanup_needed());
        }
        let observed = local(deadline)?;
        if let Some(prepared) =
            removal_preparation(&record, &observed, terminal).map_err(|_| cleanup_needed())?
        {
            check_current(current)?;
            if record != prepared {
                self.save(prepared.clone())?;
            }
            self.dispatch_remove(prepared, deadline, current)
                .map_err(cleanup_or_interrupted)?;
            record = self.record.clone().ok_or_else(unverified)?;
            if let Phase::RemoveIssued { worker, .. } = &record.phase {
                if !worker.exited()? {
                    return Err(cleanup_needed());
                }
            }
        }
        let proof = observe_policy(OBSERVE, deadline)?;
        verify_absence(&record, &proof.before, &proof.policy, &proof.after)
            .map_err(|_| cleanup_needed())?;
        let retired = match &record.phase {
            Phase::Prepared | Phase::NotSubmitted => Some(None),
            Phase::Known(name)
            | Phase::Removing(name)
            | Phase::RemovePrepared { name, .. }
            | Phase::RemoveIssued { name, .. }
            | Phase::RemoveObserved { name, .. } => Some(Some(name.clone())),
            _ => None,
        };
        if let Some(retired) = retired {
            record.phase = Phase::Retired(retired);
            self.save(record)?;
        }
        empty()
    }

    fn dispatch_remove(
        &mut self,
        mut prepared: Record,
        deadline: Instant,
        current: &impl Fn() -> bool,
    ) -> io::Result<()> {
        let Phase::RemovePrepared { name, attempt } = &prepared.phase else {
            return Err(unverified());
        };
        let name = name.clone();
        let attempt = *attempt;
        check_current(current)?;
        let mut child = prepare_remove(&prepared, &name, deadline)?;
        let mut issued = false;
        let mut marker_attempted = false;
        let released = (|| {
            let worker = ProcessStamp::capture(ProcessIdentity::observe(child.as_handle())?);
            prepared.phase = Phase::RemoveIssued {
                name: name.clone(),
                attempt,
                worker,
            };
            self.save(prepared.clone())?;
            issued = true;
            wait_removal_gate(&mut child, deadline, current)?;
            remaining(deadline)?;
            let stdin = child.stdin.as_mut().ok_or_else(unverified)?;
            release_removal_marker(stdin, &prepared.tag, current, &mut marker_attempted)
        })();
        let reply = collect::<RemovalResult>(child, deadline);
        if issued && !marker_attempted {
            // No code path released the original child's only gate. Closing
            // its stdin cannot authorize a mutation, even if joining failed.
            prepared.phase = Phase::RemoveObserved {
                name,
                attempt,
                result: RemovalResult::NotSubmitted,
            };
            self.save(prepared)?;
        } else if marker_attempted
            && let Ok(results) = reply
            && let [result] = results.as_slice()
        {
            prepared.phase = Phase::RemoveObserved {
                name,
                attempt,
                result: result.clone(),
            };
            self.save(prepared)?;
        }
        // An uncertain send or wait after release stays issued until the
        // exact worker and local/effective policy can be reconciled.
        if marker_attempted {
            released.map_err(|_| cleanup_needed())
        } else {
            released
        }
    }
}

fn cleanup_or_interrupted(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::Interrupted {
        error
    } else {
        cleanup_needed()
    }
}

fn before_expiry(expires_at: u64) -> bool {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .is_ok_and(|now| now.as_secs() < expires_at)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_timeout_fixture() {
        if std::env::var_os("CENTERAL_NRPT_WORKER_TIMEOUT_FIXTURE_24").is_some() {
            std::thread::sleep(Duration::from_secs(30));
        }
    }

    #[test]
    fn bounded_drain_terminates_the_owned_worker_without_a_policy_operation() {
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "windows_nrpt::native::tests::worker_timeout_fixture",
                "--nocapture",
            ])
            .env("CENTERAL_NRPT_WORKER_TIMEOUT_FIXTURE_24", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let witness = child.as_handle().try_clone_to_owned().unwrap();
        let started = Instant::now();
        let result = collect::<()>(child, started + Duration::from_millis(200));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
        // SAFETY: this is a retained observation-only duplicate of the child.
        assert_eq!(
            unsafe { WaitForSingleObject(witness.as_raw_handle(), 0) },
            WAIT_OBJECT_0
        );
    }
}
