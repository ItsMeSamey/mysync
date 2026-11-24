#![forbid(unsafe_code)]
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    centeral_vpn::run_privileged_helper().await
}
#[cfg(not(all(target_os = "linux", feature = "linux-backend")))]
fn main() -> std::process::ExitCode {
    std::process::ExitCode::from(2)
}
