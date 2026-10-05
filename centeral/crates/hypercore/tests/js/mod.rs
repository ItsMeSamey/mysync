#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

fn is_real_node(path: &Path) -> bool {
    Command::new(path)
        .args([
            "-p",
            "process.release?.name === 'node' && !process.versions.bun ? 'node' : ''",
        ])
        .output()
        .is_ok_and(|output| output.status.success() && output.stdout == b"node\n")
}

pub fn node_runtime() -> PathBuf {
    for variable in ["HYPERCORE_NODE", "HOLEPUNCH_NODE"] {
        if let Some(path) = std::env::var_os(variable).map(PathBuf::from) {
            assert!(
                is_real_node(&path),
                "{variable} is not real Node.js: {}",
                path.display()
            );
            return path;
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        for relative in [
            ".local/bin/node-real",
            ".local/lib/node-v24.20.0-linux-x64/bin/node",
        ] {
            let path = PathBuf::from(&home).join(relative);
            if is_real_node(&path) {
                return path;
            }
        }
    }
    for candidate in ["node", "nodejs"] {
        let path = PathBuf::from(candidate);
        if is_real_node(&path) {
            return path;
        }
    }
    panic!("Hypercore JS compatibility tests require real Node.js, not Bun");
}

pub fn cleanup() {}

pub fn install() {
    let hypercore = Path::new("tests/js/node_modules/hypercore/package.json");
    let corestore = Path::new("tests/js/node_modules/corestore/package.json");
    if hypercore.exists() && corestore.exists() {
        return;
    }
    panic!(
        "Hypercore JS oracle is not installed; run `npm ci --ignore-scripts` in tests/js before the compatibility suite"
    );
}

pub fn run_script(script: &str, args: &[&str]) -> String {
    let output = Command::new(node_runtime())
        .current_dir("tests/js")
        .arg(script)
        .args(args)
        .output()
        .expect("Unable to run Hypercore JS script");
    assert!(
        output.status.success(),
        "JS script {script} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("JS script output is UTF-8")
}

pub fn vectors() -> HashMap<String, String> {
    run_script("interop.js", &[])
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}
