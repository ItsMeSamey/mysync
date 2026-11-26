#!/usr/bin/env python3
"""Verify the pinned Kotlin-UI source snapshot and packaged original notices."""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path, PurePosixPath
import zipfile


def notice_path(name: str) -> bool:
    return name in {"LICENSE.txt", "ORIGIN.json", "UPSTREAM.json"} or (
        "/" not in name and name.startswith("SOURCE-")
    ) or name.startswith("src/main/resource-provenance/")


def verify_source(root: Path) -> dict[str, bytes]:
    metadata = json.loads((root / "UPSTREAM.json").read_text(encoding="utf-8"))
    adapted = {item["path"]: item for item in metadata.get("adapted_files", [])}
    source: dict[str, bytes] = {}
    for original in metadata["files"]:
        name = original["path"]
        path = PurePosixPath(name)
        if path.is_absolute() or ".." in path.parts or str(path) != name or name in source:
            raise ValueError(f"Invalid or duplicate Kotlin-UI source path: {name}")
        file = root / path
        if file.is_symlink() or not file.is_file():
            raise ValueError(f"Missing regular Kotlin-UI source: {name}")
        data = file.read_bytes()
        expected = adapted.get(name, original)
        if len(data) != expected["bytes"] or hashlib.sha256(data).hexdigest() != expected["sha256"]:
            raise ValueError(f"Kotlin-UI source differs from its recorded revision: {name}")
        source[name] = data
    if set(adapted) - source.keys():
        raise ValueError("A local adaptation has no original source binding")
    source["UPSTREAM.json"] = (root / "UPSTREAM.json").read_bytes()
    notices = {name: data for name, data in source.items() if notice_path(name)}
    if not notices.get("LICENSE.txt") or not notices.get("ORIGIN.json"):
        raise ValueError("The original Kotlin-UI license and origin are required")
    for file in root.rglob("*"):
        if file.is_file() and file.relative_to(root).as_posix() not in source:
            raise ValueError(f"Unrecorded Kotlin-UI source: {file.relative_to(root)}")
    return notices


def verify_archive(archive: Path, notices: dict[str, bytes]) -> int:
    prefix = "assets/third_party/kotlin-ui/"
    with zipfile.ZipFile(archive) as package:
        names = [item.filename for item in package.infolist() if not item.is_dir()]
        expected = {prefix + name: data for name, data in notices.items()}
        actual = [name for name in names if name.startswith(prefix)]
        if set(actual) != expected.keys() or len(actual) != len(expected):
            raise ValueError("The package does not contain the exact Kotlin-UI notice set")
        for name, data in expected.items():
            if package.read(name) != data:
                raise ValueError(f"Packaged Kotlin-UI notice differs from source: {name}")
    return len(expected)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path,
                        default=Path(__file__).resolve().parents[1] / "android/native-ui")
    parser.add_argument("--archive", type=Path, action="append", default=[])
    args = parser.parse_args()
    notices = verify_source(args.source)
    print(f"Pinned Kotlin-UI source verified; {len(notices)} notice/provenance files")
    for archive in args.archive:
        print(f"{archive.name}: {verify_archive(archive, notices)} exact packaged notices")


if __name__ == "__main__":
    main()
