#!/usr/bin/env python3
"""Reject generated dependency trees and executable/archive blobs in Git."""

from __future__ import annotations

import os
import hashlib
import stat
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


SOURCE_FONT = Path("assets/source/SpaceGrotesk[wght].ttf")
SOURCE_FONT_LICENSE = Path("assets/OFL-SpaceGrotesk.txt")
SOURCE_FONT_HASH = "acad6de1fc93436f5c0f1f4137751ef04f1aea3063e7036535970ffcfbd79f72"
SOURCE_FONT_LICENSE_HASH = "564ce565c371c5e5bbf286006565a7c9aa55a9f56e7ca58d56e05d649dd61a72"


def tracked_files() -> dict[Path, tuple[str, str]]:
    output = subprocess.check_output(["git", "ls-files", "--stage", "-z"])
    files: dict[Path, tuple[str, str]] = {}
    for item in output.split(b"\0"):
        if not item:
            continue
        entry, name = item.split(b"\t", 1)
        mode, oid, stage = entry.split()
        path = Path(os.fsdecode(name))
        files[path] = (mode.decode(), oid.decode()) if stage == b"0" and path not in files else ("unmerged", "")
    return files


def is_pinned_source_font(path: Path, tracked: dict[Path, tuple[str, str]]) -> bool:
    if path != SOURCE_FONT:
        return False
    root = Path.cwd().resolve()
    for source, digest, oid in (
        (SOURCE_FONT, SOURCE_FONT_HASH, "a1b2e6c26093066510a31147e7aec9abdc8d6c5e"),
        (SOURCE_FONT_LICENSE, SOURCE_FONT_LICENSE_HASH, "cb512b9af44ff61e75e1aad387b7424cdfab36a3"),
    ):
        if tracked.get(source) != ("100644", oid):
            return False
        try:
            mode = source.lstat().st_mode
            if not stat.S_ISREG(mode) or mode & 0o111 or source.resolve() != root / source:
                return False
            actual = hashlib.sha256()
            with source.open("rb") as stream:
                for chunk in iter(lambda: stream.read(65536), b""):
                    actual.update(chunk)
            if actual.hexdigest() != digest:
                return False
        except OSError:
            return False
    return True


def in_generated_tree(path: Path) -> bool:
    parts = path.parts
    if parts[:2] == ("crates", "vendor") and len(parts) > 3 and parts[2] in SOURCE_VENDOR_LIBRARIES:
        parts = parts[3:]
    return bool(FORBIDDEN_PARTS.intersection(parts))


def main() -> int:
    violations: list[str] = []
    tracked = tracked_files()
    for path in tracked:
        if in_generated_tree(path):
            violations.append(f"generated/dependency tree is tracked: {path}")
        if path.suffix.lower() in FORBIDDEN_SUFFIXES and not is_pinned_source_font(path, tracked):
            violations.append(f"compiled/archive blob is tracked: {path}")

    root_ignore = Path(".gitignore").read_text(encoding="utf-8").splitlines()
    if any(line.strip().lstrip("/") == "Cargo.lock" for line in root_ignore):
        violations.append("root Cargo.lock must not be ignored for the application workspace")

    for required in ("LICENSE", "NOTICE", "THIRD_PARTY_LICENSES.md"):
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
