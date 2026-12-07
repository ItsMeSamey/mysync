use super::*;
use std::os::windows::io::IntoRawHandle;
use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer, ServerOptions};
use windows_sys::Win32::{
    Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE, LocalFree},
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SDDL_REVISION_1,
        },
        SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, FILE_READ_DATA, FILE_WRITE_DATA, OPEN_EXISTING,
        SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
    },
    System::{Pipes::PeekNamedPipe, Threading::GetCurrentProcess},
};

struct LocalAllocation(*mut std::ffi::c_void);
impl Drop for LocalAllocation {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

fn sid_text(bytes: &[u8]) -> io::Result<String> {
    // These bytes come from the token reader, never from an unverified stamp.
    if bytes.len() < 8 || bytes.len() != 8 + 4 * usize::from(bytes[1]) || bytes.len() > 68 {
        return Err(invalid());
    }
    let mut aligned = vec![0u32; bytes.len().div_ceil(4)];
    unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), aligned.as_mut_ptr().cast(), bytes.len()) };
    let sid = aligned.as_mut_ptr().cast();
    if unsafe { IsValidSid(sid) } == 0 {
        return Err(invalid());
    }
    let mut text = ptr::null_mut();
    check(unsafe { ConvertSidToStringSidW(sid, &mut text) })?;
    let _text = LocalAllocation(text.cast());
    // The converter returns an allocated, NUL-terminated UTF-16 SID string.
    let mut count = 0;
    while unsafe { *text.add(count) } != 0 {
        count += 1;
    }
    String::from_utf16(unsafe { std::slice::from_raw_parts(text, count) }).map_err(|_| invalid())
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct PipeName([u8; 32]);
impl PipeName {
    pub fn nonce(&self) -> [u8; 32] {
        self.0
    }
    pub fn from_nonce(nonce: [u8; 32]) -> Self {
        Self(nonce)
    }
    fn path(&self) -> String {
        use std::fmt::Write;
        let mut name = String::from(r"\\.\pipe\centeral-vpn-");
        for byte in self.0 {
            write!(name, "{byte:02x}").expect("string write");
        }
        name
    }
}

pub struct PendingPipe {
    server: NamedPipeServer,
    child: PinnedProcess,
    name: PipeName,
}
pub struct ConnectedHelper {
    server: NamedPipeServer,
    child: PinnedProcess,
}
impl PendingPipe {
    /// Called after the Provider authenticates the SDK operation and receives
    /// its approved child's stamp. The process pin predates the pipe instance.
    pub fn create(expected: &ProcessIdentity) -> io::Result<Self> {
        let child = PinnedProcess::open(expected)?;
        let mut id = [0; 32];
        getrandom::fill(&mut id).map_err(io::Error::other)?;
        Self::with_pin(PipeName(id), child)
    }

    /// The bootstrap instance takes a duplicate of the actual original child
    /// process handle returned by launch. It never opens a PID-derived handle.
    pub fn create_for_original(name: PipeName, process: BorrowedHandle<'_>) -> io::Result<Self> {
        if name.nonce() == [0; 32] {
            return Err(invalid());
        }
        Self::with_pin(name, PinnedProcess::from_original(process)?)
    }

    fn with_pin(name: PipeName, child: PinnedProcess) -> io::Result<Self> {
        let local = unsafe { BorrowedHandle::borrow_raw(GetCurrentProcess()) };
        let owner = user_sid(local)?;
        let helper = user_sid(child.process.as_handle())?;
        let owner = sid_text(&owner)?;
        let helper = sid_text(&helper)?;
        // Full control for the creating account; only data read/write and
        // SYNCHRONIZE for the independently observed helper account. No generic
        // write on a foreign SID (that would include FILE_CREATE_PIPE_INSTANCE).
        let sddl = format!("D:P(A;;GA;;;{owner})(A;;0x00100003;;;{helper})");
        let sddl: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
        let mut sd = ptr::null_mut();
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                ptr::null_mut(),
            )
        })?;
        let _sd = LocalAllocation(sd);
        let mut sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        // SAFETY: Tokio uses this live descriptor synchronously in CreateNamedPipeW.
        let server = unsafe {
            ServerOptions::new()
                .first_pipe_instance(true)
                .reject_remote_clients(true)
                .max_instances(1)
                .create_with_security_attributes_raw(name.path(), (&raw mut sa).cast())
        }?;
        child.check_live()?;
        Ok(Self {
            server,
            child,
            name,
        })
    }
    pub fn name(&self) -> &PipeName {
        &self.name
    }
    /// Cancellation drops this exact pipe instance and process pin.
    /// No replacement connection is accepted as this child.
    pub async fn connect(self) -> io::Result<ConnectedHelper> {
        self.server.connect().await?;
        self.child.check_connected_client(self.server.as_handle())?;
        Ok(ConnectedHelper {
            server: self.server,
            child: self.child,
        })
    }
}
impl ConnectedHelper {
    /// Keep a duplicate of this same pipe instance only for endpoint identity
    /// checks while Tokio owns mutable access to the original byte stream.
    pub fn control_parts(
        &mut self,
    ) -> io::Result<(
        impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + '_,
        impl Fn() -> io::Result<()> + Send + Sync + '_,
    )> {
        let same_pipe = self.server.as_handle().try_clone_to_owned()?;
        let child = &self.child;
        Ok((&mut self.server, move || {
            child.check_connected_client(same_pipe.as_handle())
        }))
    }
    pub fn revalidate(&self) -> io::Result<()> {
        self.child.check_connected_client(self.server.as_handle())
    }
    pub fn channel(&mut self) -> impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + '_ {
        &mut self.server
    }
}

pub struct ProviderRecoveryPipeProbe(OwnedHandle);

impl ProviderRecoveryPipeProbe {
    pub fn check_quiet(&self) -> io::Result<()> {
        let mut waiting = 0;
        // SAFETY: the exact client opened this pipe for overlapped I/O. No
        // payload buffer is supplied and waiting is valid for the call.
        let ready = unsafe {
            PeekNamedPipe(
                self.0.as_raw_handle(),
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                &mut waiting,
                ptr::null_mut(),
            )
        };
        if ready == 0 {
            return Err(io::Error::last_os_error());
        }
        if waiting != 0 {
            return Err(invalid());
        }
        Ok(())
    }
}

pub struct ConnectedProvider {
    client: NamedPipeClient,
    provider: PinnedProcess,
}
impl ConnectedProvider {
    /// Helper receives the originally pinned Provider stamp and random name over
    /// its GUI-owned bootstrap channel. The far end is verified before Hello.
    pub fn connect(name: &PipeName, expected: &ProcessIdentity) -> io::Result<Self> {
        let provider = PinnedProcess::open(expected)?;
        let client = Self::connect_client(name, &provider, false)?;
        Ok(Self { client, provider })
    }

    /// Reuse the same retained original process across a bounded rendezvous wait.
    pub fn connect_pinned(name: &PipeName, provider: &PinnedProcess) -> io::Result<Self> {
        Self::connect_pinned_with_access(name, provider, false)
    }

    /// The same-SID recovery bootstrap can take generic read access for its
    /// non-consuming synchronous observation of the overlapped native pipe.
    pub fn connect_pinned_recovery(name: &PipeName, provider: &PinnedProcess) -> io::Result<Self> {
        Self::connect_pinned_with_access(name, provider, true)
    }

    fn connect_pinned_with_access(
        name: &PipeName,
        provider: &PinnedProcess,
        recovery: bool,
    ) -> io::Result<Self> {
        let client = Self::connect_client(name, provider, recovery)?;
        let retained = PinnedProcess::from_original(provider.process.as_handle())?;
        if retained.expected != provider.expected {
            return Err(invalid());
        }
        Ok(Self {
            client,
            provider: retained,
        })
    }

    fn connect_client(
        name: &PipeName,
        provider: &PinnedProcess,
        recovery: bool,
    ) -> io::Result<NamedPipeClient> {
        provider.check_live()?;
        let path: Vec<u16> = name.path().encode_utf16().chain(Some(0)).collect();
        let flags = FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;
        let raw = unsafe {
            CreateFileW(
                path.as_ptr(),
                (if recovery {
                    GENERIC_READ
                } else {
                    FILE_READ_DATA
                }) | FILE_WRITE_DATA
                    | windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                flags,
                ptr::null_mut(),
            )
        };
        if raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        provider.check_connected_server(handle.as_handle())?;
        // Tokio takes ownership of the file handle, including registration failure.
        unsafe { NamedPipeClient::from_raw_handle(handle.into_raw_handle()) }
    }
    /// Keep the same overlapped pipe instance available for an immediate
    /// non-consuming check at the native DNS removal boundary.
    pub fn recovery_pipe_probe(&self) -> io::Result<ProviderRecoveryPipeProbe> {
        self.revalidate()?;
        Ok(ProviderRecoveryPipeProbe(
            self.client.as_handle().try_clone_to_owned()?,
        ))
    }
    /// Access to the same authenticated pipe and a separate peer check.
    pub fn control_parts(
        &mut self,
    ) -> io::Result<(
        impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + '_,
        impl Fn() -> io::Result<()> + Send + Sync + '_,
    )> {
        let pipe = self.client.as_handle().try_clone_to_owned()?;
        let provider = &self.provider;
        Ok((&mut self.client, move || {
            provider.check_connected_server(pipe.as_handle())
        }))
    }
    /// Verify package/image on the same process handle as the pipe server pin.
    pub fn verify_original_process(
        &self,
        verify: impl FnOnce(BorrowedHandle<'_>) -> io::Result<()>,
    ) -> io::Result<()> {
        self.revalidate()?;
        verify(self.provider.process.as_handle())?;
        self.revalidate()
    }
    pub fn revalidate(&self) -> io::Result<()> {
        self.provider
            .check_connected_server(self.client.as_handle())
    }
    pub fn channel(&mut self) -> impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + '_ {
        &mut self.client
    }
}
