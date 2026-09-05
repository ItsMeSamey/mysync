use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

fn package_runner() -> &'static str {
    if Command::new("npm").arg("--version").output().is_ok() {
        "npm"
    } else {
        "bun"
    }
}

fn js_runtime() -> &'static str {
    if Command::new("node").arg("--version").output().is_ok() {
        "node"
    } else {
        "bun"
    }
}

pub fn cleanup() {}

pub fn install() {
    let hypercore = Path::new("tests/js/node_modules/hypercore/package.json");
    let corestore = Path::new("tests/js/node_modules/corestore/package.json");
    if hypercore.exists() && corestore.exists() {
        return;
    }
    let runner = package_runner();
    let status = Command::new(runner)
        .current_dir("tests/js")
        .args(["install", "--ignore-scripts", "--offline"])
        .status()
        .unwrap_or_else(|error| panic!("Unable to run {runner} install: {error}"));
    assert!(
        status.success(),
        "offline {runner} install did not run successfully"
    );
}

pub fn run_script(script: &str, args: &[&str]) -> String {
    let mut command = Command::new(js_runtime());
    command.current_dir("tests/js").arg(script).args(args);
    let output = command.output().expect("Unable to run Hypercore JS script");
    assert!(
        output.status.success(),
        "JS script {script} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("JS script output is UTF-8")
}

pub fn vectors() -> HashMap<String, String> {
    let runner = package_runner();
    let output = Command::new(runner)
        .current_dir("tests/js")
        .args(["run", "--silent", "vectors"])
        .output()
        .unwrap_or_else(|error| {
            panic!("Unable to run Hypercore JS vector generator with {runner}: {error}")
        });
    assert!(
        output.status.success(),
        "JS vector generation failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("JS vector output is UTF-8")
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}
