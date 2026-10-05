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
    for variable in ["PEEROXIDE_NODE", "HOLEPUNCH_NODE"] {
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
    panic!("Holepunch JavaScript interop tests require real Node.js, not Bun");
}
