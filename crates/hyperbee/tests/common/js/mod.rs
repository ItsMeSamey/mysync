use super::{
    build_whole_script, git_root, join_paths, run_code, run_make_from_dir_with_arg, Error,
};
use std::{
    env,
    path::{Path, PathBuf},
    process::{Command, Output},
};

pub static REL_PATH_TO_NODE_MODULES: &str = "./tests/common/js/node_modules";
pub static REL_PATH_TO_JS_DIR: &str = "./tests/common/js";

fn is_real_node(path: &Path) -> bool {
    Command::new(path)
        .args([
            "-p",
            "process.release?.name === 'node' && !process.versions.bun ? 'node' : ''",
        ])
        .output()
        .is_ok_and(|out| out.status.success() && out.stdout == b"node\n")
}

pub fn js_runtime() -> super::Result<PathBuf> {
    if let Some(path) = env::var_os("HYPERBEE_NODE").map(PathBuf::from) {
        if is_real_node(&path) {
            return Ok(path);
        }
        return Err(Box::new(Error::TestError(format!(
            "HYPERBEE_NODE does not point to a real Node.js executable: {}",
            path.display()
        ))));
    }

    if let Some(home) = env::var_os("HOME") {
        let path = PathBuf::from(home).join(".local/bin/node-real");
        if is_real_node(&path) {
            return Ok(path);
        }
    }

    let path = PathBuf::from("node");
    if is_real_node(&path) {
        return Ok(path);
    }

    Err(Box::new(Error::TestError(
        "Hyperbee JS oracles require Node.js; the `node` on PATH is Bun or unavailable".into(),
    )))
}

pub fn run_oracle_script(script: &str) -> super::Result<Output> {
    require_js_data()?;
    let output = Command::new(js_runtime()?)
        .current_dir(REL_PATH_TO_JS_DIR)
        .arg(script)
        .output()?;
    if !output.status.success() {
        return Err(Box::new(Error::TestError(format!(
            "Hyperbee JavaScript oracle {script} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ))));
    }
    Ok(output)
}

pub fn require_js_data() -> Result<(), Box<dyn std::error::Error>> {
    let _ = run_make_from_dir_with_arg(REL_PATH_TO_JS_DIR, "")?;
    Ok(())
}

pub fn path_to_node_modules() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let p = join_paths!(git_root()?, &REL_PATH_TO_NODE_MODULES);
    Ok(p.into())
}

static POST_SCRIPT: &str = "
await hb.close();
})()
";

static SCRIPT_FILE_NAME: &str = "script.js";

fn build_command(_working_dir: &str, script_path: &str) -> String {
    format!(
        "NODE_PATH={} {} {}",
        path_to_node_modules().unwrap().display(),
        js_runtime().unwrap().display(),
        script_path
    )
}

fn build_pre_script(storage_dir: &str, opt: Option<&str>) -> String {
    let opt = opt.unwrap_or("{writable: false}");
    format!(
        "
const Hypercore = require('hypercore');
const Hyperbee = require('hyperbee');
const storageDir = \'{storage_dir}\';
const core = new Hypercore(storageDir, {opt});
const hb = new Hyperbee(core);
(async() => {{
    const write = (x) => process.stdout.write(x);
    await hb.ready();"
    )
}

fn writable_pre_script(storage_dir: &str) -> String {
    build_pre_script(storage_dir, Some("{writable: true}"))
}

fn no_write_pre_script(storage_dir: &str) -> String {
    build_pre_script(storage_dir, None)
}

pub fn run_js(storage_dir: &str, script: &str) -> Result<Output, Box<dyn std::error::Error>> {
    require_js_data()?;
    let code = build_whole_script(&no_write_pre_script(storage_dir), script, POST_SCRIPT);
    run_code(&code, SCRIPT_FILE_NAME, build_command, vec![])
}

pub fn run_js_writable<T: AsRef<Path>>(storage_dir: T, script: &str) -> super::Result<Output> {
    require_js_data()?;
    let path = storage_dir.as_ref();
    let code = build_whole_script(
        &writable_pre_script(&path.to_string_lossy()),
        script,
        POST_SCRIPT,
    );
    run_code(&code, SCRIPT_FILE_NAME, build_command, vec![])
}
