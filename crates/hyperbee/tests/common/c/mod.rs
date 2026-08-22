use super::{check_cmd_output, git_root, target_debug_dir};
use std::process::{Command, Output};

pub static REL_PATH_TO_C_DIR: &str = "./tests/common/c";

pub fn run_make_with(make_arg: &str) -> Result<Output, Box<dyn std::error::Error>> {
    let git_root = git_root()?;
    let cmd = format!("cd {git_root} && cd {REL_PATH_TO_C_DIR} && make {make_arg}");
    check_cmd_output(
        Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .env("TARGET_DEBUG_DIR", target_debug_dir()?)
            .output()?,
    )
}

pub fn require_c_exe() -> Result<(), Box<dyn std::error::Error>> {
    let _ = run_make_with("")?;
    Ok(())
}
