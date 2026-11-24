#!/usr/bin/env python3
"""Reject generated dependency trees and executable/archive blobs in Git."""

from __future__ import annotations

import os
from pathlib import Path
import subprocess
import sys

# These pinned, locally modified upstream libraries are project source.
SOURCE_VENDOR_LIBRARIES = {
    "ashpd-0.11.1", "enigo", "iced_runtime-0.14.0", "screencapturekit", "vte",
    "windows-capture",
}
FORBIDDEN_PARTS = {"vendor", "node_modules", "target", ".gradle"}
FORBIDDEN_SUFFIXES = {
    ".a", ".class", ".dll", ".dylib", ".exe", ".jar", ".lib", ".o", ".obj", ".so", ".ttf", ".wasm",
}


def tracked_files() -> list[Path]:
    output = subprocess.check_output(["git", "ls-files", "-z"])
    return [Path(os.fsdecode(item)) for item in output.split(b"\0") if item]


def in_generated_tree(path: Path) -> bool:
    parts = path.parts
    if parts[:2] == ("crates", "vendor") and len(parts) > 3 and parts[2] in SOURCE_VENDOR_LIBRARIES:
        parts = parts[3:]
    return bool(FORBIDDEN_PARTS.intersection(parts))


def main() -> int:
    violations: list[str] = []
    for path in tracked_files():
        if in_generated_tree(path):
            violations.append(f"generated/dependency tree is tracked: {path}")
        if path.suffix.lower() in FORBIDDEN_SUFFIXES:
            violations.append(f"compiled/archive blob is tracked: {path}")

    root_ignore = Path(".gitignore").read_text(encoding="utf-8").splitlines()
    if any(line.strip().lstrip("/") == "Cargo.lock" for line in root_ignore):
        violations.append("root Cargo.lock must not be ignored for the application workspace")

    for required in ("LICENSE-MIT", "LICENSE-APACHE", "THIRD_PARTY_LICENSES.md"):
        if not Path(required).is_file():
            violations.append(f"required licensing file is missing: {required}")

    if violations:
        print("repository hygiene check failed:", file=sys.stderr)
        for violation in violations:
            print(f"  - {violation}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
