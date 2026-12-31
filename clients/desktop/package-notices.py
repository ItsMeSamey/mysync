#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Stage notices for the actual locked native MySync client graph."""

import gzip
import hashlib
import json
import os
from pathlib import Path
import re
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

    # Workspace metadata unifies optional features from unrelated binaries.
    # Keep only edges in the native client's locked normal/build graph.
    included = {p["id"] for p in metadata["packages"] if (p["name"], p["version"]) in expected}
    for node in metadata["resolve"]["nodes"]:
        node["deps"] = [dep for dep in node["deps"] if dep["pkg"] in included]
        node["dependencies"] = [dep for dep in node["dependencies"] if dep in included]
    collector = dependency_notice_collector()
    local_package = os.environ.get("MY_LOCAL_PACKAGE") == "1"
    collector.package_dependency_notices(metadata, output, root_packages=("mysync-client",),
                                         local_package=local_package, content_addressed=local_package)
    index = json.loads((output / "share/dependency-notices.json").read_text())
    actual = {(row["name"], row["version"]) for row in index}
    if actual != expected:
        raise ValueError("Packaged notices differ from the native client release graph")

    # rustc's static standard library is not a separate Cargo package.
    # Preserve the installed toolchain's actual library copyright document and
    # its dual-license texts, rather than copying unrelated compiler artifacts.
    sysroot = Path(subprocess.check_output([rustc, "--print", "sysroot"], text=True).strip())
    rustdoc = sysroot / "share/doc/rust"
    stage_rust_standard_library_notices(rustdoc, output / "rust-standard-library")
    finish_local_notice_profile(output, local_package, os.environ.get("MY_LOCAL_STAGE_ROOT"),
                                os.environ.get("MY_LOCAL_NOTICE_DIR"))


def finish_local_notice_profile(output: Path, local_package: bool, stage_root: str | None,
                                external_notice_dir: str | None) -> str | None:
    if not local_package or not external_notice_dir:
        return None
    if not stage_root:
        raise ValueError("External notices require an explicit package DESTDIR")
    from scripts.local_notice_store import local_notice_export
    record = local_notice_export(Path(stage_root).absolute(), output.absolute(), Path(external_notice_dir),
                                 "libmysync")
    output.mkdir(parents=True, exist_ok=True)
    reference = output / "LOCAL-NOTICES.json"
    reference.write_text(json.dumps({"format":"my-local-notice-reference.v1", "record":record},
                                    indent=2, sort_keys=True) + "\n")
    reference.chmod(0o644)
    return record


def stage_rust_standard_library_notices(rustdoc: Path, destination: Path):
    """Preserve all actual std notice bytes; compress only the large HTML."""
    destination.mkdir(parents=True, exist_ok=True)
    records = []
    for name in ("COPYRIGHT-library.html", "licenses/MIT.txt",
                 "licenses/Apache-2.0.txt", "licenses/LLVM-exception.txt"):
        source = rustdoc / name
        if not source.is_file():
            raise ValueError(f"Rust standard-library notice unavailable: {name}")
        original = source.read_bytes()
        if name.endswith(".html"):
            stored = gzip.compress(original, compresslevel=9, mtime=0)
            target = destination / (source.name + ".gz")
            codec = "gzip"
            if gzip.decompress(stored) != original:
                raise ValueError("Rust notice compression did not preserve source bytes")
        else:
            stored = original
            target = destination / source.name
            codec = "none"
        target.write_bytes(stored)
        target.chmod(0o644)
        records.append({"original_path": name, "stored_path": target.name, "compression": codec,
            "original_bytes": len(original), "original_sha256": hashlib.sha256(original).hexdigest(),
            "stored_bytes": len(stored), "stored_sha256": hashlib.sha256(stored).hexdigest()})
    index = destination / "NOTICE-INDEX.json"
    index.write_text(json.dumps({"format": "mysync.rust-std-notices.v1", "files": records},
                               indent=2, sort_keys=True) + "\n")
    index.chmod(0o644)
    legacy = destination / "COPYRIGHT-library.html"
    if legacy.is_file() and not legacy.is_symlink():
        # A repeated stage may contain the previous generated uncompressed
        # copy. Remove only when its exact bytes are already preserved.
        if hashlib.sha256(legacy.read_bytes()).hexdigest() == records[0]["original_sha256"]:
            legacy.unlink()

if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("usage: package-notices.py OUTPUT")
    main(Path(sys.argv[1]))
