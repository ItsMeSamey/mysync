use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, OnceCell};

static SHELL_PORT: OnceCell<u16> = OnceCell::const_new();

#[cfg(unix)]
unsafe extern "C" {
    fn setsid() -> std::ffi::c_int;
}

#[cfg(unix)]
fn detach_shell_session(command: &mut tokio::process::Command) {
    // SAFETY: pre_exec runs in the forked child; setsid is an async-signal-safe
    // syscall and performs no allocation/locking. The child has not become a
    // process-group leader. No tty is allocated or caller process is signalled.
    unsafe {
        command.pre_exec(|| {
            if setsid() < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
}

pub async fn ensure_server() -> Result<u16, String> {
    SHELL_PORT
        .get_or_try_init(|| async {
            let listener = TcpListener::bind(("127.0.0.1", 0))
                .await
                .map_err(|error| format!("could not bind the local shell: {error}"))?;
            let port = listener
                .local_addr()
                .map_err(|error| error.to_string())?
                .port();
            tokio::spawn(async move {
                while let Ok((socket, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        if let Err(error) = serve(socket).await {
                            eprintln!("centeralssh: {error}");
                        }
                    });
                }
            });
            Ok(port)
        })
        .await
        .copied()
}

async fn serve(socket: tokio::net::TcpStream) -> Result<(), String> {
    socket
        .set_nodelay(true)
        .map_err(|error| error.to_string())?;
    let mut command = shell_command();
    let mut child = command
        .env("TERM", "xterm-256color")
        .env("CENTERALSSH", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("could not start the system shell: {error}"))?;
    let mut stdin = child.stdin.take().ok_or("the shell has no input pipe")?;
    let stdout = child.stdout.take().ok_or("the shell has no output pipe")?;
    let stderr = child.stderr.take().ok_or("the shell has no error pipe")?;
    let (mut socket_input, socket_output) = socket.into_split();
    let output = Arc::new(Mutex::new(socket_output));
    let input = async move {
        let result = tokio::io::copy(&mut socket_input, &mut stdin).await;
        // A peer write-half EOF must become shell stdin EOF while output remains readable.
        drop(stdin);
        result.map(|_| ())
    };
    let outputs = async {
        tokio::try_join!(
            forward_output(stdout, output.clone()),
            forward_output(stderr, output.clone()),
        )
        .map(|_| ())
    };
    tokio::pin!(input, outputs);
    let mut input_done = false;
    let mut output_done = false;
    loop {
        tokio::select! {
            result = &mut input, if !input_done => {
                input_done = true;
                if let Err(error) = result {
                    return relay_failure(&mut child, error).await;
                }
            }
            result = &mut outputs, if !output_done => {
                output_done = true;
                if let Err(error) = result {
                    return relay_failure(&mut child, error).await;
                }
            }
            status = child.wait() => {
                status.map_err(|error| format!("could not reap the system shell: {error}"))?;
                if !output_done {
                    // Descendants may retain output pipes after the owning shell exits.
                    match tokio::time::timeout(Duration::from_secs(2), &mut outputs).await {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => return Err(format!("could not relay shell output: {error}")),
                        Err(_) => return Err("shell output remained open after the shell exited".into()),
                    }
                }
                return Ok(());
            }
        }
    }
}

async fn relay_failure(
    child: &mut tokio::process::Child,
    error: std::io::Error,
) -> Result<(), String> {
    let cleanup = child.kill().await;
    match cleanup {
        Ok(()) => Err(format!("shell connection failed: {error}")),
        Err(cleanup) => Err(format!(
            "shell connection failed: {error}; could not stop the owned shell: {cleanup}"
        )),
    }
}

async fn forward_output(
    mut input: impl AsyncRead + Unpin,
    output: Arc<Mutex<tokio::net::tcp::OwnedWriteHalf>>,
) -> std::io::Result<()> {
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let count = input.read(&mut buffer).await?;
        if count == 0 {
            return Ok(());
        }
        output.lock().await.write_all(&buffer[..count]).await?;
    }
}

fn shell_command() -> tokio::process::Command {
    #[cfg(windows)]
    {
        let shell = std::env::var("ComSpec")
            .ok()
            .filter(|path| std::path::Path::new(path).is_file())
            .unwrap_or_else(|| "cmd.exe".into());
        let mut command = tokio::process::Command::new(shell);
        command.args(["/D", "/Q"]);
        command
    }
    #[cfg(not(windows))]
    {
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|path| std::path::Path::new(path).is_file())
            .unwrap_or_else(|| {
                if std::path::Path::new("/bin/bash").is_file() {
                    "/bin/bash".into()
                } else {
                    "/bin/sh".into()
                }
            });
        let mut command = tokio::process::Command::new(shell);
        command.arg("-i");
        #[cfg(unix)]
        detach_shell_session(&mut command);
        command
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_owns_a_detached_session_and_exits_after_stdin_eof() {
        unsafe extern "C" {
            fn getsid(pid: std::ffi::c_int) -> std::ffi::c_int;
        }
        let mut child = shell_command()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let id = child.id().unwrap() as std::ffi::c_int;
        // SAFETY: getsid only reads session metadata for our retained owned child.
        assert_eq!(
            unsafe { getsid(id) },
            id,
            "shell must not inherit the caller's controlling session"
        );
        let mut input = child.stdin.take().unwrap();
        input
            .write_all(b"printf 'DETACHED_SESSION_OK\\n'\n")
            .await
            .unwrap();
        drop(input);
        let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("DETACHED_SESSION_OK"));
    }

    #[tokio::test]
    async fn command_stream_relays_stdout_stderr_and_finishes_after_input_eof() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let session = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            serve(socket).await
        });
        let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
        #[cfg(windows)]
        let command = b"echo CENTERAL_STDOUT\r\necho CENTERAL_STDERR 1>&2\r\n";
        #[cfg(not(windows))]
        let command = b"printf 'CENTERAL_STDOUT\\n'; printf 'CENTERAL_STDERR\\n' >&2\n";
        socket.write_all(command).await.unwrap();
        socket.shutdown().await.unwrap();
        let mut bytes = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), socket.read_to_end(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(3), session)
            .await
            .unwrap()
            .unwrap();
        result.unwrap();
        let output = String::from_utf8_lossy(&bytes);
        assert!(output.contains("CENTERAL_STDOUT"), "{output}");
        assert!(output.contains("CENTERAL_STDERR"), "{output}");
    }

    #[tokio::test]
    async fn stderr_larger_than_a_pipe_buffer_cannot_block_stdout_or_shell_exit() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let session = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            serve(socket).await
        });
        let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
        #[cfg(windows)]
        let command = b"for /L %i in (1,1,8192) do @echo CENTERAL_ERRLINE 1>&2\r\necho CENTERAL_DONE\r\nexit\r\n";
        #[cfg(not(windows))]
        let command = b"i=0; while [ $i -lt 8192 ]; do printf 'CENTERAL_ERRLINE\\n' >&2; i=$((i+1)); done; printf 'CENTERAL_DONE\\n'; exit\n";
        socket.write_all(command).await.unwrap();
        socket.shutdown().await.unwrap();
        let mut bytes = Vec::new();
        tokio::time::timeout(Duration::from_secs(20), socket.read_to_end(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(3), session)
            .await
            .unwrap()
            .unwrap();
        result.unwrap();
        let output = String::from_utf8_lossy(&bytes);
        assert!(output.contains("CENTERAL_DONE"), "{output}");
        assert_eq!(
            output
                .lines()
                .filter(|line| line.trim() == "CENTERAL_ERRLINE")
                .count(),
            8192
        );
    }
}
