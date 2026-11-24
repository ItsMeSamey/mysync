//! Owned ConPTY integration. Public callers never handle raw Windows handles.
//! A process is assigned to its kill-on-close Job before its first instruction.
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows::Win32::Foundation::{
	ERROR_INSUFFICIENT_BUFFER, HANDLE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::Console::{
	COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole,
};
use windows::Win32::System::Threading::{
	CREATE_SUSPENDED, CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
	GetExitCodeProcess, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
	PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, ResumeThread, STARTUPINFOEXW,
	TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows::core::{HRESULT, PCWSTR, PWSTR};

use crate::windows::{JobPort, make_job_object, terminate_job, wait_on_job};

const POLL_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Character-cell dimensions accepted by ConPTY.
pub struct ConPtySize {
	/// Columns, in the inclusive range 1 through 4096.
	pub columns: u16,
	/// Rows, in the inclusive range 1 through 4096.
	pub rows: u16,
}

impl ConPtySize {
	fn native(self) -> io::Result<COORD> {
		if !(1..=4096).contains(&self.columns) || !(1..=4096).contains(&self.rows) {
			return Err(io::Error::new(
				io::ErrorKind::InvalidInput,
				"terminal size is out of range",
			));
		}
		Ok(COORD {
			X: self.columns as i16,
			Y: self.rows as i16,
		})
	}
}

/// Local application configuration, never a remote command-string request.
#[derive(Clone, Debug)]
pub struct ConPtyCommand {
	/// Absolute executable path selected by the local application.
	pub program: PathBuf,
	/// Locally configured arguments, individually quoted for CreateProcessW.
	pub arguments: Vec<OsString>,
	/// Optional locally selected process working directory.
	pub working_directory: Option<PathBuf>,
}

struct ConsoleHandle(HPCON);

impl Drop for ConsoleHandle {
	fn drop(&mut self) {
		// SAFETY: this unique HPCON was returned by CreatePseudoConsole. Normal
		// finish moves this owner to the joined close worker while draining output.
		// Fallback drop is last, after both local pipe endpoints have been closed.
		unsafe { ClosePseudoConsole(self.0) };
	}
}

struct ConsoleState(Mutex<Option<ConsoleHandle>>);

impl ConsoleState {
	fn resize(&self, size: ConPtySize) -> io::Result<()> {
		let native = size.native()?;
		let guard = self
			.0
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		let handle = guard
			.as_ref()
			.ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "terminal is closing"))?;
		// SAFETY: the lock retains HPCON and excludes take_for_close for the
		// entire call, including when the output pump is concurrently active.
		unsafe { ResizePseudoConsole(handle.0, native) }.map_err(io::Error::other)
	}

	fn take_for_close(&self) -> io::Result<ConsoleHandle> {
		self.0
			.lock()
			// Only borrowing and Option::take occur under this private lock;
			// poisoning cannot leave a partially updated ownership invariant.
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.take()
			.ok_or_else(|| {
				io::Error::new(io::ErrorKind::BrokenPipe, "terminal close already started")
			})
	}
}

/// Both endpoints remain owned here until finish. Borrowing does not duplicate
/// handles, and this type cannot be cloned or split into independently escaping owners.
pub struct ConPtyIo {
	reader: Option<NamedPipeServer>,
	writer: Option<NamedPipeServer>,
	console: Option<Arc<ConsoleState>>,
}

/// Disjoint borrowed handles for a full-duplex relay; none can outlive its owner.
pub struct ConPtyParts<'a> {
	/// UTF-8 VT output from the console.
	pub reader: &'a mut NamedPipeServer,
	/// Terminal input bytes sent to the console.
	pub writer: &'a mut NamedPipeServer,
	/// Resize control sharing the same borrow lifetime as the pipe endpoints.
	pub size: ConPtySizeHandle<'a>,
}

/// Borrowed resize control, never an independently owning console handle.
pub struct ConPtySizeHandle<'a>(&'a ConsoleState);

impl ConPtySizeHandle<'_> {
	/// Resize the live console after validating its character-cell bounds.
	pub fn resize(&self, size: ConPtySize) -> io::Result<()> {
		self.0.resize(size)
	}
}

impl ConPtyIo {
	/// Borrow disjoint input, output, and resize handles for a relay iteration.
	pub fn parts_mut(&mut self) -> ConPtyParts<'_> {
		ConPtyParts {
			reader: self
				.reader
				.as_mut()
				.expect("terminal output is owned until finish"),
			writer: self
				.writer
				.as_mut()
				.expect("terminal input is owned until finish"),
			size: ConPtySizeHandle(
				self.console
					.as_deref()
					.expect("terminal console is owned until finish"),
			),
		}
	}

	/// Resize outside a parts borrow.
	pub fn resize(&self, size: ConPtySize) -> io::Result<()> {
		let console = self
			.console
			.as_ref()
			.ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "terminal is closing"))?;
		console.resize(size)
	}
}

impl Drop for ConPtyIo {
	fn drop(&mut self) {
		// Close both pipe endpoints before the final HPCON owner can be released.
		drop(self.writer.take());
		drop(self.reader.take());
		drop(self.console.take());
	}
}

/// One process leader, its retained Job, and the console finalization owner.
pub struct ConPtyProcess {
	process: OwnedHandle,
	process_id: u32,
	job: Option<JobPort>,
	console: Option<Arc<ConsoleState>>,
	closing: Option<tokio::task::JoinHandle<()>>,
	pending_io: Option<ConPtyIo>,
	terminated: bool,
	job_settled: bool,
	console_closed: bool,
	exit_status: Option<ExitStatus>,
}

/// Startup error with every created native process retained for explicit cleanup.
pub struct ConPtySpawnFailure {
	/// Original startup failure; never replaced by a later cleanup result.
	pub error: io::Error,
	/// Exact process and I/O owner, if CreateProcessW succeeded at any point.
	pub cleanup: Option<(ConPtyProcess, ConPtyIo)>,
}

impl From<io::Error> for ConPtySpawnFailure {
	fn from(error: io::Error) -> Self {
		Self {
			error,
			cleanup: None,
		}
	}
}

impl ConPtyProcess {
	/// Create a real console, assign the suspended child to its Job, then resume.
	pub async fn spawn(
		command: &ConPtyCommand,
		size: ConPtySize,
	) -> Result<(Self, ConPtyIo), ConPtySpawnFailure> {
		let native_size = size.native()?;
		let (reader, output_for_console) = output_pipe().await?;
		let (writer, input_for_console) = input_pipe().await?;
		// SAFETY: both borrowed File handles remain alive through this call and
		// are synchronous pipe ends. The opposite ends are retained by Tokio.
		let handle = match unsafe {
			CreatePseudoConsole(
				native_size,
				HANDLE(input_for_console.as_raw_handle()),
				HANDLE(output_for_console.as_raw_handle()),
				0,
			)
		} {
			Ok(handle) => handle,
			Err(error) => return Err(io::Error::other(error).into()),
		};
		let console = Arc::new(ConsoleState(Mutex::new(Some(ConsoleHandle(handle)))));
		let io = ConPtyIo {
			reader: Some(reader),
			writer: Some(writer),
			console: Some(console.clone()),
		};
		// Keep raw STARTUPINFO/attribute pointers in this synchronous helper.
		// Only owned, Send handles can remain in the async state below.
		let started = start_attached(command, handle);
		drop(input_for_console);
		drop(output_for_console);
		let NativeStarted {
			process,
			process_id,
			job,
		} = match started {
			Ok(started) => started,
			Err(failed) => {
				if let Some(process) = failed.process {
					let job_settled = failed.job.is_none();
					let owner = Self {
						process,
						process_id: failed.process_id,
						job: failed.job,
						console: Some(console),
						closing: None,
						pending_io: None,
						terminated: false,
						job_settled,
						console_closed: false,
						exit_status: None,
					};
					return Err(ConPtySpawnFailure {
						error: failed.error,
						cleanup: Some((owner, io)),
					});
				}
				// No child was created. Still join console shutdown before a
				// plain startup error can leave this function.
				return Err(close_failed_console(failed.error, console, io).await.into());
			}
		};
		// No operation after ResumeThread can fail before the owner is returned.
		let owner = Self {
			process,
			process_id,
			job: Some(job),
			console: Some(console),
			closing: None,
			pending_io: None,
			terminated: false,
			job_settled: false,
			console_closed: false,
			exit_status: None,
		};
		Ok((owner, io))
	}

	/// Native process identifier, for reporting this owned process only.
	pub fn id(&self) -> u32 {
		self.process_id
	}

	/// Leader exit is distinct from whole-Job settlement.
	pub async fn leader_exited(&mut self) -> io::Result<ExitStatus> {
		if let Some(status) = self.exit_status {
			return Ok(status);
		}
		let status = wait_process(&self.process).await?;
		self.exit_status = Some(status);
		Ok(status)
	}

	/// Request termination of this owned Job; this is not settlement evidence.
	pub fn terminate_container(&mut self) -> io::Result<()> {
		if self.terminated {
			return Ok(());
		}
		if let Some(job) = &self.job {
			terminate_job(job.job, 1)?;
		} else {
			// This phase is possible only when Job assignment failed before
			// ResumeThread: the exact retained leader is still suspended and
			// cannot have created descendants. Already-exited leaders need no signal.
			// SAFETY: this owned process handle remains valid for both calls.
			let status = unsafe { WaitForSingleObject(HANDLE(self.process.as_raw_handle()), 0) };
			if status == WAIT_FAILED {
				return Err(io::Error::last_os_error());
			}
			if status != WAIT_OBJECT_0 {
				if status != WAIT_TIMEOUT {
					return Err(io::Error::other("unexpected suspended process wait status"));
				}
				unsafe { TerminateProcess(HANDLE(self.process.as_raw_handle()), 1) }
					.map_err(io::Error::other)?;
			}
		}
		self.terminated = true;
		Ok(())
	}

	/// Start tracked console closure while the existing output pump keeps
	/// forwarding its final bytes to EOF. Later resize calls return BrokenPipe.
	/// finish must subsequently join this worker; dropping it is not settlement.
	pub fn begin_close(&mut self) -> io::Result<()> {
		if self.closing.is_some() || self.console_closed {
			return Ok(());
		}
		let console = self
			.console
			.as_ref()
			.ok_or_else(|| io::Error::other("terminal console is unavailable"))?;
		let handle = console.take_for_close()?;
		self.closing = Some(tokio::task::spawn_blocking(move || drop(handle)));
		Ok(())
	}

	/// Consume the I/O owner and retain this future through completion. The
	/// caller keeps this process owner if an OS operation reports an error.
	/// Do not cancel this future: its blocking console-close task must be joined.
	pub async fn finish(&mut self, io: ConPtyIo) -> io::Result<ExitStatus> {
		// The caller owns exactly one I/O object for this process. Store it
		// BEFORE a fallible native operation so pre-close errors retain it.
		debug_assert!(self.pending_io.is_none());
		self.pending_io = Some(io);
		self.retry_finish().await
	}

	/// Retry only unsettled native ownership after finish returned an error.
	/// Output errors from the original finish stay recorded by the caller.
	pub async fn retry_finish(&mut self) -> io::Result<ExitStatus> {
		self.terminate_container()?;
		if !self.console_closed {
			self.begin_close()?;
			// Check both owners before moving either into the retained close
			// future. No fallible early return can drop one without joining it.
			if self.closing.is_none() || self.pending_io.is_none() {
				return Err(io::Error::other(
					"terminal I/O owners have not been returned for finalization",
				));
			}
			let closing = self.closing.take().expect("checked above");
			let io = self.pending_io.take().expect("checked above");
			// Normal exit forwarded to EOF before this point; failed relay
			// cleanup drains locally. Always await this future to completion.
			let closed = drain_and_join(closing, io).await;
			self.console_closed = true;
			closed?;
		}
		if let Some(job) = &self.job {
			while !self.job_settled {
				if wait_on_job(job.completion_port, Some(Duration::ZERO))?.is_break() {
					self.job_settled = true;
					break;
				}
				tokio::time::sleep(POLL_INTERVAL).await;
			}
		}
		self.leader_exited().await
	}
}

struct NativeStarted {
	process: OwnedHandle,
	process_id: u32,
	job: JobPort,
}

struct StartFailure {
	error: io::Error,
	process: Option<OwnedHandle>,
	process_id: u32,
	job: Option<JobPort>,
}

impl From<io::Error> for StartFailure {
	fn from(error: io::Error) -> Self {
		Self {
			error,
			process: None,
			process_id: 0,
			job: None,
		}
	}
}

fn start_attached(command: &ConPtyCommand, console: HPCON) -> Result<NativeStarted, StartFailure> {
	let application = wide(command.program.as_os_str())?;
	if !command.program.is_absolute() {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			"terminal program must be an absolute path",
		)
		.into());
	}
	let mut command_line = command_line(command)?;
	let directory = command
		.working_directory
		.as_ref()
		.map(|path| wide(path.as_os_str()))
		.transpose()?;
	let attributes = Attributes::new(console)?;
	let mut startup = STARTUPINFOEXW::default();
	startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
	startup.lpAttributeList = attributes.pointer;
	let mut information = PROCESS_INFORMATION::default();
	// SAFETY: all UTF-16 buffers are terminated and allocated through this call;
	// command_line is writable. The attribute list points to our retained HPCON.
	// No inheritable handles are admitted. The child starts suspended.
	unsafe {
		CreateProcessW(
			PCWSTR(application.as_ptr()),
			Some(PWSTR(command_line.as_mut_ptr())),
			None,
			None,
			false,
			CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT,
			None,
			directory
				.as_ref()
				.map_or(PCWSTR::null(), |value| PCWSTR(value.as_ptr())),
			&startup.StartupInfo,
			&mut information,
		)
	}
	.map_err(io::Error::other)?;
	// SAFETY: successful creation returns two distinct owned handles; each is
	// converted exactly once, before another operation can return an error.
	let process = unsafe { OwnedHandle::from_raw_handle(information.hProcess.0) };
	let thread = unsafe { OwnedHandle::from_raw_handle(information.hThread.0) };
	let job = match make_job_object(HANDLE(process.as_raw_handle()), true) {
		Ok(job) => job,
		Err(error) => {
			return Err(StartFailure {
				error,
				process: Some(process),
				process_id: information.dwProcessId,
				job: None,
			});
		}
	};
	// SAFETY: this is our returned primary thread. Its process is already in
	// the retained kill-on-close Job before any application instruction runs.
	let resumed = unsafe { ResumeThread(HANDLE(thread.as_raw_handle())) };
	if resumed != 1 {
		// Capture GetLastError before any handle destructor can overwrite it.
		let error = if resumed == u32::MAX {
			io::Error::last_os_error()
		} else {
			io::Error::other("terminal primary thread had an unexpected suspend count")
		};
		return Err(StartFailure {
			error,
			process: Some(process),
			process_id: information.dwProcessId,
			job: Some(job),
		});
	}
	Ok(NativeStarted {
		process,
		process_id: information.dwProcessId,
		job,
	})
}

impl Drop for ConPtyProcess {
	fn drop(&mut self) {
		if !self.terminated {
			// A fallback shutdown request, never a cleanup-success report.
			let _ = self.terminate_container();
		}
		// The kill-on-close Job is released before our console reference. If I/O
		// still lives, its private Arc delays console destruction until pipes close.
		drop(self.job.take());
		drop(self.console.take());
	}
}

async fn close_failed_console(
	original: io::Error,
	console: Arc<ConsoleState>,
	io: ConPtyIo,
) -> io::Error {
	let mut details = vec![original.to_string()];
	// Only reached if CreateProcessW did not produce a child. Every later
	// startup failure returns its exact owner via ConPtySpawnFailure::cleanup.
	if let Err(error) = close_console(console, io).await {
		details.push(format!("close startup console: {error}"));
	}
	io::Error::new(original.kind(), details.join("; "))
}

async fn close_console(console: Arc<ConsoleState>, io: ConPtyIo) -> io::Result<()> {
	let handle = console.take_for_close()?;
	let closing = tokio::task::spawn_blocking(move || drop(handle));
	drain_and_join(closing, io).await
}

async fn drain_and_join(closing: tokio::task::JoinHandle<()>, mut io: ConPtyIo) -> io::Result<()> {
	drop(io.writer.take());
	drop(io.console.take());
	let mut reader = io
		.reader
		.take()
		.expect("terminal output is owned until close");
	let drain = async move {
		let mut buffer = [0; 16 * 1024];
		let result = loop {
			match reader.read(&mut buffer).await {
				Ok(0) => break Ok(()),
				Ok(_) => {}
				Err(error)
					if matches!(
						error.kind(),
						io::ErrorKind::BrokenPipe | io::ErrorKind::UnexpectedEof
					) =>
				{
					break Ok(());
				}
				Err(error) => break Err(error),
			}
		};
		// An output read failure must close this pipe before awaiting HPCON close.
		// Otherwise older Windows may remain blocked trying to write its last frame.
		drop(reader);
		result
	};
	// Retain both through completion even when one reports an error.
	let (closed, drained) = tokio::join!(closing, drain);
	closed.map_err(io::Error::other)?;
	drained
}

async fn wait_process(process: &OwnedHandle) -> io::Result<ExitStatus> {
	loop {
		// SAFETY: the borrowed handle is kept alive through this nonblocking probe.
		let result = unsafe { WaitForSingleObject(HANDLE(process.as_raw_handle()), 0) };
		if result == WAIT_OBJECT_0 {
			let mut code = 0;
			// SAFETY: the process is signalled and code points to writable storage.
			unsafe { GetExitCodeProcess(HANDLE(process.as_raw_handle()), &mut code) }
				.map_err(io::Error::other)?;
			return Ok(ExitStatus::from_raw(code));
		}
		if result == WAIT_FAILED {
			return Err(io::Error::last_os_error());
		}
		if result != WAIT_TIMEOUT {
			return Err(io::Error::other("unexpected process wait status"));
		}
		tokio::time::sleep(POLL_INTERVAL).await;
	}
}

struct Attributes {
	_storage: Vec<usize>,
	pointer: LPPROC_THREAD_ATTRIBUTE_LIST,
}

impl Attributes {
	fn new(console: HPCON) -> io::Result<Self> {
		let mut bytes = 0;
		// SAFETY: this sizing query passes no buffer and writes only bytes.
		let sizing = unsafe { InitializeProcThreadAttributeList(None, 1, None, &mut bytes) };
		match sizing {
			Err(error)
				if error.code() == HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0)
					&& bytes > 0 => {}
			Err(error) => return Err(io::Error::other(error)),
			Ok(()) => return Err(io::Error::other("attribute sizing unexpectedly succeeded")),
		}
		let mut storage = vec![0usize; bytes.div_ceil(std::mem::size_of::<usize>())];
		let pointer = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast());
		// SAFETY: storage is pointer-aligned and at least the reported byte size.
		unsafe { InitializeProcThreadAttributeList(Some(pointer), 1, None, &mut bytes) }
			.map_err(io::Error::other)?;
		let owner = Self {
			_storage: storage,
			pointer,
		};
		// SAFETY: the initialized list is retained until process creation. For
		// PSEUDOCONSOLE, Win32 takes the HPCON value, not a pointer to that value.
		unsafe {
			UpdateProcThreadAttribute(
				pointer,
				0,
				PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
				Some(console.0 as *const _),
				std::mem::size_of::<HPCON>(),
				None,
				None,
			)
		}
		.map_err(io::Error::other)?;
		Ok(owner)
	}
}

impl Drop for Attributes {
	fn drop(&mut self) {
		// SAFETY: list initialization succeeded and storage is still alive.
		unsafe { DeleteProcThreadAttributeList(self.pointer) };
	}
}

fn wide(value: &OsStr) -> io::Result<Vec<u16>> {
	let mut result: Vec<u16> = value.encode_wide().collect();
	if result.contains(&0) || result.len() >= 32_767 {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			"invalid Windows command text",
		));
	}
	result.push(0);
	Ok(result)
}

fn command_line(command: &ConPtyCommand) -> io::Result<Vec<u16>> {
	let mut result = Vec::new();
	for argument in std::iter::once(command.program.as_os_str())
		.chain(command.arguments.iter().map(OsString::as_os_str))
	{
		if !result.is_empty() {
			result.push(u16::from(b' '));
		}
		let argument = wide(argument)?;
		quote_argument(&argument[..argument.len() - 1], &mut result);
	}
	if result.len() >= 32_767 {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			"Windows command line is too long",
		));
	}
	result.push(0);
	Ok(result)
}

fn quote_argument(argument: &[u16], output: &mut Vec<u16>) {
	const QUOTE: u16 = b'"' as u16;
	const SLASH: u16 = b'\\' as u16;
	output.push(QUOTE);
	let mut slashes = 0;
	for &unit in argument {
		if unit == SLASH {
			slashes += 1;
			continue;
		}
		output.extend(std::iter::repeat_n(
			SLASH,
			slashes * if unit == QUOTE { 2 } else { 1 },
		));
		if unit == QUOTE {
			output.push(SLASH);
		}
		output.push(unit);
		slashes = 0;
	}
	output.extend(std::iter::repeat_n(SLASH, slashes * 2));
	output.push(QUOTE);
}

fn pipe_name(direction: &str) -> String {
	use std::collections::hash_map::RandomState;
	use std::hash::{BuildHasher, Hasher};
	use std::sync::atomic::{AtomicU64, Ordering};
	static NEXT_PIPE: AtomicU64 = AtomicU64::new(0);
	let sequence = NEXT_PIPE.fetch_add(1, Ordering::Relaxed);
	let mut hash = RandomState::new().build_hasher();
	hash.write_u32(std::process::id());
	hash.write_u64(sequence);
	format!(
		r"\\.\pipe\centeral-pty-{}-{sequence}-{direction}-{:016x}",
		std::process::id(),
		hash.finish()
	)
}

async fn output_pipe() -> io::Result<(NamedPipeServer, std::fs::File)> {
	use std::os::windows::fs::OpenOptionsExt;
	let path = pipe_name("out");
	let parent = ServerOptions::new()
		.access_inbound(true)
		.access_outbound(false)
		.first_pipe_instance(true)
		.reject_remote_clients(true)
		.max_instances(1)
		.create(&path)?;
	// This end deliberately omits FILE_FLAG_OVERLAPPED: ConPTY requires synchronous handles.
	let console = std::fs::OpenOptions::new()
		.write(true)
		.share_mode(0)
		.security_qos_flags(0x0001_0000)
		.open(&path)?;
	parent.connect().await?;
	Ok((parent, console))
}

async fn input_pipe() -> io::Result<(NamedPipeServer, std::fs::File)> {
	use std::os::windows::fs::OpenOptionsExt;
	let path = pipe_name("in");
	let parent = ServerOptions::new()
		.access_inbound(false)
		.access_outbound(true)
		.first_pipe_instance(true)
		.reject_remote_clients(true)
		.max_instances(1)
		.create(&path)?;
	let console = std::fs::OpenOptions::new()
		.read(true)
		.share_mode(0)
		.security_qos_flags(0x0001_0000)
		.open(&path)?;
	parent.connect().await?;
	Ok((parent, console))
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn dimensions_fit_the_native_coordinate_range() {
		for columns in [0, 4097, u16::MAX] {
			assert!(ConPtySize { columns, rows: 24 }.native().is_err());
		}
		assert_eq!(
			ConPtySize {
				columns: 4096,
				rows: 1
			}
			.native()
			.unwrap()
			.X,
			4096
		);
	}

	#[test]
	fn argument_quoting_keeps_empty_spaces_quotes_and_trailing_slashes() {
		for (value, expected) in [
			("", "\"\""),
			("two words", "\"two words\""),
			("a\"b", "\"a\\\"b\""),
			("a\\", "\"a\\\\\""),
		] {
			let mut output = Vec::new();
			quote_argument(&value.encode_utf16().collect::<Vec<_>>(), &mut output);
			assert_eq!(String::from_utf16(&output).unwrap(), expected);
		}
	}
}
