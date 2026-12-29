#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Stage notices for the actual locked native MySync client graph."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
from distribution_notices import dependency_notice_collector

def main(output: Path):
    cargo = os.environ.get("CARGO", "cargo")
    rustc = os.environ.get("RUSTC", "rustc")
    rust_version = subprocess.check_output([rustc, "-vV"], text=True)
    host, = re.findall(r"^host: (.+)$", rust_version, re.MULTILINE)
    base = [cargo, "--color", "never"]
    metadata = json.loads(subprocess.check_output(
        base + ["metadata", "--locked", "--offline", "--filter-platform", host,
                "--format-version", "1"], cwd=ROOT))
    graph = subprocess.check_output(
        base + ["tree", "--locked", "--offline", "-p", "mysync-client",
                "--target", host, "--edges", "normal,build", "--prefix", "none",
                "--format", "{p}"], cwd=ROOT, text=True)
    expected = set()
    for row in graph.splitlines():
        row = row.removesuffix(" (*)").removesuffix(" (proc-macro)")
        match = re.fullmatch(r"([A-Za-z0-9_-]+) v([^\s]+)(?: \((.+)\))?", row)
        if not match:
            raise ValueError(f"Unknown locked client package: {row}")
        expected.add(match.groups()[:2])

    collector = dependency_notice_collector()
    collector.package_dependency_notices(metadata, output, root_packages=("mysync-client",))
    index = json.loads((output / "share/dependency-notices.json").read_text())
    actual = {(row["name"], row["version"]) for row in index}
    if actual != expected:
        raise ValueError("Packaged notices differ from the native client release graph")

    # rustc's static standard library is not a separate Cargo package.
    # Preserve the installed toolchain's actual library copyright document and
    # its dual-license texts, rather than copying unrelated compiler artifacts.
    sysroot = Path(subprocess.check_output([rustc, "--print", "sysroot"], text=True).strip())
    rustdoc = sysroot / "share/doc/rust"
    destination = output / "rust-standard-library"
    destination.mkdir(parents=True, exist_ok=True)
    for name in ("COPYRIGHT-library.html", "licenses/MIT.txt",
                 "licenses/Apache-2.0.txt", "licenses/LLVM-exception.txt"):
        source = rustdoc / name
        if not source.is_file():
            raise ValueError(f"Rust standard-library notice unavailable: {name}")
        target = destination / source.name
        shutil.copyfile(source, target)
        target.chmod(0o644)

if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("usage: package-notices.py OUTPUT")
    main(Path(sys.argv[1]))
