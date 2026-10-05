use centeralssh_core::{HostRecord, SshEngine};
use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "centeralssh",
    version,
    about = "System shells between devices through Centeral",
    long_about = "Open the CenteralSSH desktop app with no arguments, or expose and connect to Centeral-authenticated system shells from the command line."
)]
struct Args {
    #[command(subcommand)]
    command: Option<CliCommand>,
}

#[derive(Debug, Subcommand)]
pub enum CliCommand {
    /// List system shells available through Centeral.
    Hosts {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// List system shells exposed by this device.
    Services {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Expose this device's system shell and keep serving it.
    Expose {
        /// Human-readable shell name.
        #[arg(long, short)]
        name: Option<String>,
        /// Centeral group ID allowed to connect. Repeat as needed.
        #[arg(long = "group")]
        groups: Vec<String>,
    },
    /// Stop exposing a local service.
    Remove {
        /// Service ID shown by `centeralssh services`.
        service_id: String,
    },
    /// Publish configured shells and keep serving them.
    Serve,
    /// Connect this terminal to a remote system shell.
    Connect {
        /// Host ID or an exact, case-insensitive host name.
        host: String,
    },
}

pub fn command() -> Option<CliCommand> {
    Args::parse().command
}

pub fn run(command: CliCommand) -> Result<(), String> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?
        .block_on(run_async(command))
}

async fn run_async(command: CliCommand) -> Result<(), String> {
    match command {
        CliCommand::Hosts { json } => {
            let hosts = SshEngine::open_default()
                .map_err(|error| error.to_string())?
                .discover()
                .await
                .map_err(|error| error.to_string())?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&hosts).map_err(|error| error.to_string())?
                );
            } else if hosts.is_empty() {
                println!("No remote shells are currently available.");
            } else {
                for host in hosts {
                    println!("{}\t{}\t{}", host.service_id, host.name, host.device_name);
                }
            }
        }
        CliCommand::Services { json } => {
            let engine = SshEngine::open_default().map_err(|error| error.to_string())?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(engine.services())
                        .map_err(|error| error.to_string())?
                );
            } else if engine.services().is_empty() {
                println!("This device is not exposing any system shells.");
            } else {
                for service in engine.services() {
                    println!("{}\t{}\tmanaged shell", service.id, service.name,);
                }
            }
        }
        CliCommand::Expose { name, groups } => {
            let port = crate::shell::ensure_server().await?;
            let mut engine = SshEngine::open_default().map_err(|error| error.to_string())?;
            let service = engine
                .add_service(name.unwrap_or_default(), "127.0.0.1", port, groups)
                .await
                .map_err(|error| error.to_string())?;
            println!("Exposed {} ({})", service.name, service.id);
            serve(engine, port).await?;
        }
        CliCommand::Remove { service_id } => {
            SshEngine::open_default()
                .map_err(|error| error.to_string())?
                .remove_service(&service_id)
                .await
                .map_err(|error| error.to_string())?;
            println!("Removed {service_id}");
        }
        CliCommand::Serve => {
            let port = crate::shell::ensure_server().await?;
            let engine = SshEngine::open_default().map_err(|error| error.to_string())?;
            serve(engine, port).await?;
        }
        CliCommand::Connect { host } => connect(&host).await?,
    }
    Ok(())
}

async fn serve(mut engine: SshEngine, port: u16) -> Result<(), String> {
    engine
        .retarget_services("127.0.0.1", port)
        .await
        .map_err(|error| error.to_string())?;
    engine
        .publish_all()
        .await
        .map_err(|error| error.to_string())?;
    println!("Shell ready through Centeral. Press Ctrl-C to stop.");
    tokio::signal::ctrl_c()
        .await
        .map_err(|error| error.to_string())
}

async fn connect(selector: &str) -> Result<(), String> {
    let engine = SshEngine::open_default().map_err(|error| error.to_string())?;
    let hosts = engine.discover().await.map_err(|error| error.to_string())?;
    let host = select_host(&hosts, selector)?;
    let forward = engine
        .connect(host)
        .await
        .map_err(|error| error.to_string())?;
    let host = forward.host.clone();
    let port = forward.port;
    let result = tokio::task::spawn_blocking(move || bridge_stdio(&host, port))
        .await
        .map_err(|error| error.to_string())
        .and_then(|result| result);
    let close = engine
        .close_forward(&forward.id)
        .await
        .map_err(|error| error.to_string());
    match (result, close) {
        (Ok(()), result) => result,
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(close)) => Err(format!("{error}; could not release the forward: {close}")),
    }
}

fn bridge_stdio(host: &str, port: u16) -> Result<(), String> {
    use std::io::Write;
    let mut output = std::net::TcpStream::connect((host, port))
        .map_err(|error| format!("could not connect to the Centeral forward: {error}"))?;
    output
        .set_nodelay(true)
        .map_err(|error| error.to_string())?;
    let mut input = output.try_clone().map_err(|error| error.to_string())?;
    let (input_sender, input_receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = input_sender.send(pump_input(&mut input, &mut std::io::stdin()));
    });
    std::io::copy(&mut output, &mut std::io::stdout()).map_err(|error| error.to_string())?;
    std::io::stdout()
        .flush()
        .map_err(|error| error.to_string())?;
    if let Ok(result) = input_receiver.try_recv() {
        result.map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn pump_input(
    socket: &mut std::net::TcpStream,
    input: &mut impl std::io::Read,
) -> std::io::Result<()> {
    let copied = std::io::copy(input, &mut *socket);
    let shutdown = socket.shutdown(std::net::Shutdown::Write);
    copied.map(|_| ()).and(shutdown)
}

fn select_host<'a>(hosts: &'a [HostRecord], selector: &str) -> Result<&'a HostRecord, String> {
    if let Some(host) = hosts.iter().find(|host| host.service_id == selector) {
        return Ok(host);
    }
    let matches = hosts
        .iter()
        .filter(|host| host.name.eq_ignore_ascii_case(selector))
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [host] => Ok(host),
        [] => Err(format!("no available host matches {selector:?}")),
        _ => Err(format!(
            "more than one host is named {selector:?}; use its service ID"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn piped_input_half_closes_the_socket_after_the_last_byte() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes).unwrap();
            bytes
        });
        let mut stream = std::net::TcpStream::connect(address).unwrap();
        pump_input(&mut stream, &mut &b"echo complete\n"[..]).unwrap();
        assert_eq!(server.join().unwrap(), b"echo complete\n");
    }
}
