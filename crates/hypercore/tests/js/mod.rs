use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

pub fn cleanup() {}

pub fn install() {
    let hypercore = Path::new("tests/js/node_modules/hypercore/package.json");
    let corestore = Path::new("tests/js/node_modules/corestore/package.json");
    if hypercore.exists() && corestore.exists() {
        return;
    }
    let status = Command::new("npm")
        .current_dir("tests/js")
        .args(["install", "--ignore-scripts", "--offline"])
        .status()
        .expect("Unable to run npm install");
    assert!(
        status.success(),
        "offline npm install did not run successfully"
    );
}

pub fn run_script(script: &str, args: &[&str]) -> String {
    let mut command = Command::new("node");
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
    let output = Command::new("npm")
        .current_dir("tests/js")
        .args(["run", "--silent", "vectors"])
        .output()
        .expect("Unable to run Hypercore JS vector generator");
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
