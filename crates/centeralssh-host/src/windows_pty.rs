#![forbid(unsafe_code)]
//! Windows PTY adapter; native handles and Win32 calls remain inside process-wrap.
use crate::HostConfig;
use centeral_sdk::terminal_stream::TerminalSize;
use process_wrap::conpty::{ConPtyCommand, ConPtyIo, ConPtyProcess, ConPtySize, ConPtySizeHandle};
use std::io;
use std::process::ExitStatus;
use tokio::net::windows::named_pipe::NamedPipeServer;

pub(crate) struct OwnedPtyProcess {
    inner: ConPtyProcess,
}

pub(crate) struct PtyIo {
    inner: ConPtyIo,
}

/// A failed start is not settled if any native process was created.
pub(crate) struct SpawnFailure {
    pub error: io::Error,
    pub cleanup: Option<(OwnedPtyProcess, PtyIo)>,
}

impl From<io::Error> for SpawnFailure {
    fn from(error: io::Error) -> Self {
        Self {
            error,
            cleanup: None,
        }
    }
}

/// Disjoint borrows permit concurrent input, output, and resize. The owner must
/// be returned intact to finish after all relay futures release these borrows.
pub(crate) struct PtyParts<'a> {
    pub reader: &'a mut NamedPipeServer,
    pub writer: &'a mut NamedPipeServer,
    pub size: PtySizeHandle<'a>,
}

pub(crate) struct PtySizeHandle<'a>(ConPtySizeHandle<'a>);

impl PtySizeHandle<'_> {
    pub fn resize(&self, size: TerminalSize) -> io::Result<()> {
        self.0.resize(native_size(size))
    }

    pub fn eof_byte(&self) -> io::Result<u8> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "ConPTY has no platform-wide terminal EOF byte; use the shell's normal exit command",
        ))
    }
}

impl PtyIo {
    pub fn parts_mut(&mut self) -> PtyParts<'_> {
        let parts = self.inner.parts_mut();
        PtyParts {
            reader: parts.reader,
            writer: parts.writer,
            size: PtySizeHandle(parts.size),
        }
    }

    pub fn resize(&self, size: TerminalSize) -> io::Result<()> {
        self.inner.resize(native_size(size))
    }
}

impl OwnedPtyProcess {
    pub async fn spawn(
        config: &HostConfig,
        size: TerminalSize,
    ) -> Result<(Self, PtyIo), SpawnFailure> {
        if config.windows_system_shell
            && (!config.program.is_absolute()
                || !config.program.is_file()
                || !config
                    .program
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.eq_ignore_ascii_case("cmd.exe")))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the Windows shell requires an absolute ComSpec path to cmd.exe",
            )
            .into());
        }
        // ConPTY translates the console API to UTF-8 terminal output. Unlike
        // legacy pipe mode, it does not need a cmd /K chcp command-string setup.
        // Program and arguments still originate only in trusted local HostConfig.
        let command = ConPtyCommand {
            program: config.program.clone(),
            arguments: config.arguments.clone(),
            working_directory: config.working_directory.clone(),
        };
        let (inner, io) = ConPtyProcess::spawn(&command, native_size(size))
            .await
            .map_err(|failed| SpawnFailure {
                error: failed.error,
                cleanup: failed
                    .cleanup
                    .map(|(inner, io)| (Self { inner }, PtyIo { inner: io })),
            })?;
        Ok((Self { inner }, PtyIo { inner: io }))
    }

    pub fn id(&self) -> u32 {
        self.inner.id()
    }

    pub async fn leader_exited(&mut self) -> io::Result<ExitStatus> {
        self.inner.leader_exited().await
    }

    pub fn terminate_container(&mut self) -> io::Result<()> {
        self.inner.terminate_container()
    }

    /// Keep the current output pump alive through EOF after this call. The
    /// native close task is retained here and will be joined by finish.
    pub fn begin_close(&mut self) -> io::Result<()> {
        self.inner.begin_close()
    }

    /// Retain and await this future; it owns the output drain and joined console
    /// close task. The process owner survives an error for explicit cleanup retry.
    pub async fn finish(&mut self, io: PtyIo) -> io::Result<ExitStatus> {
        self.inner.finish(io.inner).await
    }

    pub async fn retry_finish(&mut self) -> io::Result<ExitStatus> {
        self.inner.retry_finish().await
    }
}

fn native_size(size: TerminalSize) -> ConPtySize {
    ConPtySize {
        columns: size.columns,
        rows: size.rows,
    }
}
