use std::collections::HashMap;
use std::fs::{remove_dir_all, remove_file};
use std::path::Path;
use std::process::Command;

pub fn cleanup() {
    if Path::new("tests/js/node_modules").exists() {
        remove_dir_all("tests/js/node_modules").expect("Unable to remove node_modules");
    }
    if Path::new("tests/js/package-lock.json").exists() {
        remove_file("tests/js/package-lock.json").expect("Unable to remove package-lock.json");
    }
}

pub fn install() {
    let status = Command::new("npm")
        .current_dir("tests/js")
        .args(["install", "--ignore-scripts"])
        .status()
        .expect("Unable to run npm install");
    assert!(status.success(), "npm install did not run successfully");
}

pub fn vectors() -> HashMap<String, String> {
    let output = Command::new("npm")
        .current_dir("tests/js")
        .args(["run", "--silent", "vectors"])
        .output()
        .expect("Unable to run Hypercore JS vector generator");
    assert!(output.status.success(), "JS vector generation failed: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout)
        .expect("JS vector output is UTF-8")
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}
