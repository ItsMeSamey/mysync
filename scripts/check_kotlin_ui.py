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


def _inventory(raw: bytes) -> dict:
    # Pinned by the consumer, not by the package we are checking.
    if hashlib.sha256(raw).hexdigest() != "7e1f944541c5c0f716e282343ef11f76be3aa4594b46ace83764410d746ec8f4":
        raise ValueError("Unexpected Kotlin-UI consumer inventory")
    return json.loads(raw)


def _selected_files(metadata: dict):
    overlay = metadata["supplier_overlay"]
    adapted = {item["path"]: item for item in metadata.get("adapted_files", [])}
    originals = {item["path"] for item in metadata["files"]}
    if set(adapted) - originals:
        raise ValueError("A local adaptation has no original source binding")
    additions = [dict(change["selected"], path=name) for name, change in overlay["paths"].items()
                 if change["kind"] == "supplier-local-addition"]
    for original in [*metadata["files"], *additions]:
        name = original["path"]
        expected = adapted.get(name, original)
        change = overlay["paths"].get(name)
        if change is not None:
            before = change["selected_preimage"]
            if before is None:
                if name in originals or change["kind"] != "supplier-local-addition":
                    raise ValueError(f"Conflicting supplier addition: {name}")
            elif name not in originals or any(before[k] != expected[k] for k in ("sha256", "bytes")):
                raise ValueError(f"Wrong base for supplier change: {name}")
            expected = change["selected"]
        yield name, expected, change is not None


def verify_source(root: Path) -> dict[str, bytes]:
    inventory = root / "UPSTREAM.json"
    if inventory.is_symlink() or not inventory.is_file() or inventory.stat().st_mode & 0o100:
        raise ValueError("Expected a regular non-executable Kotlin-UI inventory")
    raw = inventory.read_bytes()
    metadata = _inventory(raw)
    overlay = metadata["supplier_overlay"]
    source: dict[str, bytes] = {}
    blobs = {"UPSTREAM.json": overlay["original_inventory_blob"]}
    for name, expected, changed in _selected_files(metadata):
        path = PurePosixPath(name)
        if path.is_absolute() or ".." in path.parts or str(path) != name or name in source:
            raise ValueError(f"Invalid or duplicate Kotlin-UI source path: {name}")
        file = root / path
        if any((root / p).is_symlink() for p in (path, *path.parents)):
            raise ValueError(f"Symlink in Kotlin-UI source: {name}")
        if not file.is_file() or file.stat().st_mode & 0o100:
            raise ValueError(f"Missing regular Kotlin-UI source: {name}")
        data = file.read_bytes()
        blob = hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest()
        # The consumer pin binds both the installed bytes and the pre-backport
        # supplier blob. Keep the independently selected supplier map intact.
        override = metadata["consumer_overrides"].get(name)
        if override is not None:
            if len(data) != override["bytes"] or hashlib.sha256(data).hexdigest() != override["sha256"]:
                raise ValueError(f"Unexpected consumer adaptation: {name}")
            blob = override["supplier_blob"]
        blobs[name] = blob
        if changed and blob != expected["git_blob"]:
            raise ValueError(f"Unexpected selected supplier blob: {name}")
        if override is None and (len(data) != expected["bytes"] or hashlib.sha256(data).hexdigest() != expected["sha256"]):
            raise ValueError(f"Kotlin-UI source differs from its recorded revision: {name}")
        source[name] = data
    # Reconstruct the selected supplier map *before* this consumer inventory
    # replaced its original blob; separately authenticate the replacement above.
    digest = hashlib.sha256()
    for name in sorted(blobs):
        digest.update(f"100644 blob {blobs[name]}\t{name}\0".encode())
    if digest.hexdigest() != overlay["source_module_map_sha256"]:
        raise ValueError("Selected Kotlin-UI supplier map differs")
    source["UPSTREAM.json"] = raw
    notices = {name: data for name, data in source.items() if notice_path(name)}
    if not notices.get("LICENSE.txt") or not notices.get("ORIGIN.json"):
        raise ValueError("The original Kotlin-UI license and origin are required")
    for file in root.rglob("*"):
        if file.is_symlink() or (not file.is_dir() and file.relative_to(root).as_posix() not in source):
            raise ValueError(f"Unrecorded Kotlin-UI source: {file.relative_to(root)}")
    return notices


_PREFIX = "assets/third_party/kotlin-ui/"


def _members(package: zipfile.ZipFile, limit: int) -> dict[str, zipfile.ZipInfo]:
    members = {}
    for entry in package.infolist():
        if entry.is_dir() or not entry.filename.startswith(_PREFIX):
            continue
        name = entry.filename[len(_PREFIX):]
        if name in members or len(members) >= limit:
            raise ValueError("The package does not contain the exact Kotlin-UI notice set")
        members[name] = entry
    return members


def _read_member(package: zipfile.ZipFile, entry: zipfile.ZipInfo, size: int) -> bytes:
    if entry.file_size != size:
        raise ValueError(f"Packaged Kotlin-UI notice differs from source: {entry.filename}")
    with package.open(entry) as stream:
        data = stream.read(size + 1)
    if len(data) != size:
        raise ValueError(f"Packaged Kotlin-UI notice differs from source: {entry.filename}")
    return data


def verify_packaged_notices(package: zipfile.ZipFile) -> int:
    # Post-assembly: build/generated is normal. Trust the independent inventory
    # pin, not the producer directory, nor hashes claimed by an unchecked APK.
    members = _members(package, 34)
    # Only bound payload reads in our APK namespace, not the outer ZIP parser.
    for entry in members.values():
        if (entry.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED)
                or entry.compress_size > entry.file_size + 65536):
            raise ValueError(f"Invalid Kotlin-UI APK member encoding: {entry.filename}")
    inventory = members.pop("UPSTREAM.json", None)
    if inventory is None:
        raise ValueError("Missing packaged Kotlin-UI consumer inventory")
    metadata = _inventory(_read_member(package, inventory, 208904))
    expected = {name: row for name, row, _ in _selected_files(metadata) if notice_path(name)}
    if members.keys() != expected.keys():
        raise ValueError("The package does not contain the exact Kotlin-UI notice set")
    for name, row in expected.items():
        data = _read_member(package, members[name], row["bytes"])
        if hashlib.sha256(data).hexdigest() != row["sha256"]:
            raise ValueError(f"Packaged Kotlin-UI notice differs from source: {_PREFIX}{name}")
    return 1 + len(expected)


def verify_archive(archive: Path, notices: dict[str, bytes]) -> int:
    with zipfile.ZipFile(archive) as package:
        members = _members(package, len(notices))
        if members.keys() != notices.keys():
            raise ValueError("The package does not contain the exact Kotlin-UI notice set")
        for name, data in notices.items():
            if _read_member(package, members[name], len(data)) != data:
                raise ValueError(f"Packaged Kotlin-UI notice differs from source: {_PREFIX}{name}")
    return len(notices)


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
