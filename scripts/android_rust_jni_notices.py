#!/usr/bin/env python3
"""Stage license notices for the locked Cargo graph of the Main Android JNI library."""

from __future__ import annotations

import argparse
from collections import defaultdict
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import zipfile

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from distribution_notices import _read_regular, _regular_file, dependency_notice_collector
from android_bridge_recipe import ABIS, PACKAGE, VARIANTS, build_recipe
LIBRARY = "libcenteral_android_bridge.so"
SUBTREE = Path("legal/rust-jni")
REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"
NOTICE_NAMES = ("LICENSE", "LICENCE", "COPYING", "NOTICE", "COPYRIGHT")
SOURCE_SCOPE = "Main .rs, .toml, .lock and .cargo inputs in Cargo.toml, Cargo.lock, .cargo, src, crates, examples, tests and third_party"


def sha(content: bytes) -> str:
    return hashlib.sha256(content).hexdigest()


def json_bytes(value) -> bytes:
    return (json.dumps(value, indent=2, sort_keys=True) + "\n").encode()


def source_fingerprint(root: Path) -> dict:
    inputs = [root / "Cargo.toml", root / "Cargo.lock"]
    for directory in (".cargo", "src", "crates", "examples", "tests", "third_party"):
        for folder, subdirs, files in os.walk(root / directory):
            subdirs[:] = [name for name in subdirs if name not in {"target", "build", ".git", ".gradle"}]
            for name in files:
                path = Path(folder) / name
                if path.suffix in {".rs", ".toml", ".lock"} or ".cargo" in path.relative_to(root).parts:
                    inputs.append(path)
    pairs = {path.relative_to(root).as_posix(): sha(_read_regular(path)) for path in sorted(inputs)}
    return {"scope": SOURCE_SCOPE, "files": len(pairs), "inputs_sha256": sha(json_bytes(pairs)),
            "cargo_lock_sha256": pairs["Cargo.lock"]}


def jni_identity(data: bytes, abi: str) -> dict:
    _, elf_class, machine = ABIS[abi]
    if (data[:6] != b"\x7fELF" + bytes((elf_class, 1)) or data[16:18] != b"\x03\x00"
            or int.from_bytes(data[18:20], "little") != machine):
        raise ValueError(f"JNI is not an ELF shared library for {abi}")
    return {"filename": LIBRARY, "bytes": len(data), "sha256": sha(data)}


def checked_jni(jni: Path, abi: str) -> dict:
    if jni.name != LIBRARY:
        raise ValueError(f"Expected {LIBRARY}")
    return jni_identity(_read_regular(jni), abi)


def producer(source: dict, recipe: dict, library: dict, receipt: Path | None, fresh_source: Path | None) -> dict:
    if (receipt is None) == (fresh_source is None):
        raise ValueError("Provide exactly one JNI origin")
    if fresh_source is not None:
        if json.loads(_read_regular(fresh_source)) != {"source": source, "recipe": recipe}:
            raise ValueError("Rust inputs changed after the fresh JNI build began, or its exact recipe differs")
        return {"kind": "fresh"}
    receipt_bytes = _read_regular(receipt)
    qualified = json.loads(receipt_bytes)
    expected = {"format": "centeral.android-rust-jni-reuse.v1", "source": source,
                "recipe": recipe, "jni": library}
    if any(qualified.get(key) != value for key, value in expected.items()):
        raise ValueError("Qualified JNI receipt does not match the current inputs, recipe and library")
    revisions = {key: qualified.get(key) for key in ("producer_revision", "equivalent_revision")}
    evidence = qualified.get("evidence", {})
    if (any(not isinstance(value, str) or not re.fullmatch(r"[a-f0-9]{40}", value)
            for value in revisions.values())
            or not isinstance(evidence, dict)
            or set(evidence) != {"reuse_chain_sha256", "producer_receipt_sha256", "source_equivalence_sha256"}
            or any(not isinstance(value, str) or not re.fullmatch(r"[a-f0-9]{64}", value)
                   for value in evidence.values())):
        raise ValueError("Qualified JNI receipt needs pinned revisions and qualification evidence hashes")
    return {"kind": "qualified-retained", **revisions, "evidence": evidence,
            "receipt_sha256": sha(receipt_bytes)}


def cargo_lines(root: Path, recipe: dict) -> tuple[str, list[str]]:
    command = ["cargo", "tree", "--locked", "--offline", "--package", PACKAGE,
               "--target", recipe["target"], "--features",
               ",".join(f"{PACKAGE}/{feature}" for feature in recipe["features"]),
               "--edges", "normal,build", "--prefix", "none", "--format", "{p}", "--color", "never"]
    result = subprocess.check_output(command, cwd=root, text=True)
    return subprocess.check_output(["cargo", "--version"], cwd=root, text=True).strip(), result.splitlines()


def tree_row(line: str) -> tuple[str, str, str | None]:
    line = line.removesuffix(" (*)").removesuffix(" (proc-macro)")
    match = re.fullmatch(r"([A-Za-z0-9_-]+) v([^\s]+)(?: \((.+)\))?", line)
    if not match:
        raise ValueError(f"Unrecognized Cargo package identity: {line}")
    return match.groups()


def declared_package(path: Path, root: Path) -> dict:
    package = tomllib.loads(_read_regular(path).decode())["package"]
    inherited = [name for name, value in package.items() if value == {"workspace": True}]
    if not inherited:
        return package
    explicit = package.get("workspace")
    workspace = None
    candidates = [(path.parent / explicit).resolve()] if explicit else [path.parent, *path.parent.parents]
    for owner in candidates:
        if not owner.is_relative_to(root):
            break
        manifest = owner / "Cargo.toml"
        if manifest.is_file():
            workspace = tomllib.loads(_read_regular(manifest).decode()).get("workspace")
            if workspace is not None:
                break
    if workspace is None or not owner.is_relative_to(root):
        raise ValueError(f"Cargo workspace declarations could not be resolved: {path}")
    for key in inherited:
        value = workspace["package"][key]
        package[key] = str(owner / value) if key == "license-file" else value
    return package


def registry_manifest(cargo_home: Path, name: str, version: str, checksum: str) -> Path:
    crate = f"{name}-{version}"
    registry = cargo_home / "registry"
    candidates = []
    for directory in (registry / "src").glob(f"*/{crate}"):
        archive = registry / "cache" / directory.parent.name / f"{crate}.crate"
        if archive.is_file() and sha(_read_regular(archive)) == checksum:
            candidates.append((directory, archive))
    if len(candidates) != 1:
        raise ValueError(f"Expected one checksum-matched Cargo archive for {crate}")
    directory, archive = candidates[0]
    manifest = directory / "Cargo.toml"
    declared = tomllib.loads(_read_regular(manifest).decode())["package"].get("license-file")
    files = {manifest}
    files.update(path for path in directory.iterdir()
                 if path.is_file() and path.name.upper().startswith(NOTICE_NAMES))
    if declared:
        files.add((directory / declared).resolve())
    with tarfile.open(archive, "r:gz") as published:
        for path in files:
            member = published.getmember(f"{crate}/{path.relative_to(directory).as_posix()}")
            if not member.isfile() or published.extractfile(member).read() != _read_regular(path):
                raise ValueError(f"Extracted notice input differs from the locked crate: {crate}/{path.name}")
    return manifest


def select_packages(root: Path, cargo_home: Path, lines: list[str]) -> list[dict]:
    records = defaultdict(list)
    for entry in tomllib.loads(_read_regular(root / "Cargo.lock").decode())["package"]:
        records[(entry["name"], entry["version"])].append(entry)
    selected = {}
    for line in lines:
        name, version, location = tree_row(line)
        key = (name, version, location)
        if key in selected:
            continue
        matches = [entry for entry in records[(name, version)] if bool(entry.get("source")) == (location is None)]
        if len(matches) != 1:
            raise ValueError(f"Invalid or ambiguous locked package: {line}")
        entry, = matches
        if location is None:
            if entry["source"] != REGISTRY:
                raise ValueError(f"Unsupported Cargo registry identity: {line}")
            manifest = registry_manifest(cargo_home, name, version, entry["checksum"])
            identity = f"{REGISTRY}#{name}@{version}"
        else:
            directory = Path(location)
            if not directory.is_absolute() or not directory.resolve().is_relative_to(root):
                raise ValueError(f"Cargo path package is outside the Main source scope: {line}")
            manifest = directory / "Cargo.toml"
            identity = f"path:{directory.relative_to(root).as_posix()}#{name}@{version}"
        package = declared_package(manifest, root)
        if (package.get("name"), package.get("version")) != (name, version):
            raise ValueError(f"Cargo package declaration differs from its graph identity: {line}")
        selected[key] = {"id": identity, "name": name, "version": version, "manifest_path": str(manifest),
                         "source": entry.get("source"), "checksum": entry.get("checksum"),
                         "license": package.get("license"), "license_file": package.get("license-file"),
                         "authors": package.get("authors", []), "repository": package.get("repository"),
                         "homepage": package.get("homepage")}
    expected = root / "crates" / PACKAGE / "Cargo.toml"
    if not lines or not any(item["name"] == PACKAGE and Path(item["manifest_path"]) == expected
                            for item in selected.values()):
        raise ValueError("Cargo tree does not contain the Main JNI root")
    return sorted(selected.values(), key=lambda item: item["id"])


def stage(root: Path, output: Path, abi: str, variant: str, jni: Path, *,
          receipt: Path | None = None, fresh_source: Path | None = None) -> Path:
    recipe = build_recipe(abi, variant)
    source = source_fingerprint(root)
    library = checked_jni(jni, abi)
    provenance = producer(source, recipe, library, receipt, fresh_source)
    cargo_version, lines = cargo_lines(root, recipe)
    cargo_home = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")).resolve()
    packages = select_packages(root, cargo_home, lines)
    collector = dependency_notice_collector()
    collector.ROOT = root
    collector.NOTICE_CATALOG = root / "third_party/linux-registry-notices/catalog.json"

    output = output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    destination = output / SUBTREE
    destination.parent.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=".rust-jni-", dir=destination.parent) as scratch:
        scratch = Path(scratch)
        collected = scratch / "assets"
        collector.package_selected_dependency_notices(packages, collected, content_addressed=True)
        index = collected / "share/dependency-notices.json"
        rows = json.loads(_read_regular(index))
        index.unlink()
        for package, row in zip(packages, rows, strict=True):
            row["cargo_id"] = package["id"]
            if package["checksum"]:
                row["registry_checksum"] = package["checksum"]
            for entry in row["files"]:
                entry["bytes"] = (collected / entry["path"]).stat().st_size
        manifest = {"format": "centeral.android-rust-jni-notices.v2",
                    "scope": "Locked Cargo target graph with normal and build edges, including host build inputs and proc macros. The inventory describes build inputs and is broader than a linked-code inventory.",
                    "recipe": recipe, "source": source, "producer": provenance,
                    "cargo": cargo_version, "producer_jni": library, "packages": rows}
        (collected / "manifest.json").write_bytes(json_bytes(manifest))
        if source_fingerprint(root) != source or checked_jni(jni, abi) != library:
            raise ValueError("Rust inputs or JNI changed during notice collection")
        # Replace only this generated subtree, after the entire inventory succeeds.
        previous = scratch / "previous"
        if destination.exists():
            destination.rename(previous)
        try:
            collected.rename(destination)
        except OSError:
            if previous.exists():
                previous.rename(destination)
            raise
    return destination / "manifest.json"


_VERIFY_CHUNK = 64 * 1024


@contextmanager
def _original(path: Path):
    # Preserve the collector's no-symlink/regular-file rule for streamed inputs.
    path = _regular_file(path)
    flags = os.O_RDONLY | getattr(os, "O_BINARY", 0) | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    with os.fdopen(os.open(path, flags), "rb", buffering=0) as stream:
        before = os.fstat(stream.fileno())
        if not stat.S_ISREG(before.st_mode):
            raise ValueError(f"Expected a regular file: {path}")
        yield stream
        after = path.lstat()
        if (before.st_dev, before.st_ino, before.st_size, before.st_mtime_ns, before.st_ctime_ns) != (
            after.st_dev, after.st_ino, after.st_size, after.st_mtime_ns, after.st_ctime_ns
        ):
            raise ValueError(f"Changed verification input: {path}")


def _verify_member(archive, entry, buffer, label, *, size, digest=None, original=None, abi=None):
    # Android's stored/deflated members support bounded reads; do not rely on
    # arbitrary ZIP codecs bounding the amount of data inflated per call.
    if entry.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED):
        raise ValueError(f"{label}: unsupported APK compression")
    if type(size) is not int or size < 0 or entry.file_size != size:
        raise ValueError(f"{label}: size differs")
    data, reference = buffer[:_VERIFY_CHUNK], buffer[_VERIFY_CHUNK:]
    hashed = hashlib.sha256() if digest is not None else None
    total = 0
    header = bytearray()
    with archive.open(entry) as payload:
        while n := payload.readinto(data):
            total += n
            if total > size:
                raise ValueError(f"{label}: oversized member")
            block = data[:n]
            if original is not None and (original.readinto(reference[:n]) != n or block != reference[:n]):
                raise ValueError(f"{label}: bytes differ")
            if hashed is not None:
                hashed.update(block)
            if abi is not None and len(header) < 64:
                header.extend(block[:64 - len(header)])
    # ZipExtFile has reached EOF (including its CRC check); check the loose EOF too.
    if total != size or (original is not None and original.readinto(reference[:1])):
        raise ValueError(f"{label}: length differs")
    if hashed is not None and hashed.hexdigest() != digest:
        raise ValueError(f"{label}: SHA-256 differs")
    if abi is not None:
        # Use the producer's class/endianness/ET_DYN/machine check, not its full-file digest.
        jni_identity(header, abi)
        ehsize = 64 if ABIS[abi][1] == 2 else 52
        off = 52 if ehsize == 64 else 40
        if (len(header) < ehsize or header[6] != 1 or header[20:24] != b"\x01\x00\x00\x00"
                or int.from_bytes(header[off:off + 2], "little") != ehsize):
            raise ValueError(f"{label}: invalid ELF header for {abi}")


def verify(apk: Path, assets: Path, packaged_jni: Path | None) -> None:
    subtree = assets / SUBTREE
    manifest_bytes = _read_regular(subtree / "manifest.json")
    manifest = json.loads(manifest_bytes)
    if manifest["format"] != "centeral.android-rust-jni-notices.v2":
        raise ValueError("Unrecognized Android Rust JNI notice manifest")
    prefix = f"assets/{SUBTREE.as_posix()}/"
    manifest_name = prefix + "manifest.json"
    notices = {}
    original_paths = set()
    package_ids = set()
    packages = manifest["packages"]
    if not isinstance(packages, list) or not packages:
        raise ValueError("Missing Rust JNI package notice attribution")
    for package in packages:
        identity = package["cargo_id"]
        if not isinstance(identity, str) or not identity or identity in package_ids:
            raise ValueError("Invalid or repeated Rust JNI package identity")
        package_ids.add(identity)
        label = sha(identity.encode())[:16]
        files = package["files"]
        if not isinstance(files, list) or not files:
            raise ValueError("Missing Rust JNI package notice files")
        for ordinal, notice in enumerate(files):
            if set(notice) != {"path", "sha256", "bytes", "original_path", "original_filename"}:
                raise ValueError("Invalid Rust notice attribution fields")
            digest = notice["sha256"]
            size = notice["bytes"]
            filename = notice["original_filename"]
            original = notice["original_path"]
            if (not isinstance(digest, str) or not re.fullmatch("[0-9a-f]{64}", digest)
                    or type(size) is not int or size < 0
                    or not isinstance(filename, str) or filename in ("", ".", "..")
                    or Path(filename).name != filename or chr(92) in filename
                    or any(ord(c) < 32 or ord(c) == 127 for c in filename)
                    or original != f"share/dependency-notices/{label}/{ordinal:02d}-{filename}"
                    or original in original_paths):
                raise ValueError("Invalid or repeated original Rust notice attribution")
            original_paths.add(original)
            relative = f"share/dependency-notices/sha256/{digest}"
            if notice["path"] != relative:
                raise ValueError("Rust notice content path differs from SHA-256")
            name = prefix + relative
            item = (subtree / relative, size, digest)
            if name in notices and notices[name] != item:
                raise ValueError("Conflicting repeated Rust notice content identity")
            notices[name] = item
    # Independently reject unindexed loose members, not just extra APK entries.
    # Staged assets are generated only by the exact source-checked collector.
    actual = {prefix + item.relative_to(subtree).as_posix()
              for item in (subtree / "share/dependency-notices").rglob("*")
              if not item.is_dir() or item.is_symlink()}
    if actual != set(notices):
        raise ValueError("Unindexed or missing staged Rust notice content")

    abi = manifest["recipe"]["abi"]
    producer_jni = manifest["producer_jni"]
    if abi not in ABIS or manifest["recipe"] not in [build_recipe(abi, v) for v in VARIANTS]:
        raise ValueError("APK JNI recipe is not a current exact Android variant")
    if (producer_jni["filename"] != LIBRARY
            or type(producer_jni["bytes"]) is not int or producer_jni["bytes"] <= 0
            or not isinstance(producer_jni["sha256"], str) or not re.fullmatch("[0-9a-f]{64}", producer_jni["sha256"])):
        raise ValueError("Invalid producer JNI identity")
    buffer = memoryview(bytearray(2 * _VERIFY_CHUNK))
    with zipfile.ZipFile(apk) as archive:
        entries = [e for e in archive.infolist() if e.filename.startswith(prefix) and not e.is_dir()]
        if sorted(e.filename for e in entries) != sorted([manifest_name, *notices]):
            raise ValueError("APK Rust JNI notice entries differ from the generated inventory")
        for entry in entries:
            label = f"APK Rust notice {entry.filename}"
            if entry.filename == manifest_name:
                _verify_member(archive, entry, buffer, label, size=len(manifest_bytes), digest=sha(manifest_bytes))
            else:
                path, size, digest = notices[entry.filename]
                with _original(path) as stream:
                    _verify_member(archive, entry, buffer, label, size=size, digest=digest, original=stream)
        # One ABI per Main APK. Other DSOs have distinct basenames/ownership.
        bridge = re.compile(r"lib/[^/]+/" + re.escape(LIBRARY))
        matches = [e for e in archive.infolist() if bridge.fullmatch(e.filename)]
        if len(matches) != 1 or matches[0].filename != f"lib/{abi}/{LIBRARY}":
            raise ValueError(f"Expected exactly one packaged {LIBRARY}, for {abi}")
        entry = matches[0]
        if packaged_jni is None:
            _verify_member(archive, entry, buffer, "APK JNI differs from producer; stripped JNI requires --packaged-jni",
                           size=producer_jni["bytes"], digest=producer_jni["sha256"], abi=abi)
        else:
            # The caller must supply the trusted AGP post-strip input. Equality
            # identifies that artifact; it does not prove the strip transformation.
            if packaged_jni.name != LIBRARY:
                raise ValueError(f"Expected {LIBRARY}")
            with _original(packaged_jni) as stream:
                _verify_member(archive, entry, buffer, "APK JNI vs AGP packaging input",
                               size=os.fstat(stream.fileno()).st_size, original=stream, abi=abi)
        if "android-release-pruned-jni" in manifest["recipe"]["features"]:
            from android_jni_export_policy import verify_release_jni
            count = verify_release_jni(archive, archive.read(entry))
            print(f"Exact release DEX and JNI ELF native exports: {count}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(required=True, dest="command")
    collect = commands.add_parser("collect")
    collect.add_argument("--abi", choices=ABIS, required=True)
    collect.add_argument("--variant", choices=VARIANTS, required=True)
    collect.add_argument("--jni", type=Path, required=True)
    collect.add_argument("--assets", type=Path, required=True)
    origin = collect.add_mutually_exclusive_group(required=True)
    origin.add_argument("--fresh-source", type=Path, help="Exact source and recipe recorded before the successful buildRust task")
    origin.add_argument("--reuse-receipt", type=Path)
    fingerprint = commands.add_parser("source-fingerprint")
    fingerprint.add_argument("--abi", choices=ABIS, required=True)
    fingerprint.add_argument("--variant", choices=VARIANTS, required=True)
    inspect = commands.add_parser("verify")
    inspect.add_argument("--apk", type=Path, required=True)
    inspect.add_argument("--assets", type=Path, required=True)
    inspect.add_argument("--packaged-jni", type=Path, help="AGP's actual JNI input after optional stripping")
    args = parser.parse_args()
    if args.command == "source-fingerprint":
        print(json_bytes({"source": source_fingerprint(ROOT),
                          "recipe": build_recipe(args.abi, args.variant)}).decode(), end="")
    elif args.command == "collect":
        print(stage(ROOT, args.assets, args.abi, args.variant, args.jni,
                    receipt=args.reuse_receipt, fresh_source=args.fresh_source))
    else:
        verify(args.apk, args.assets, args.packaged_jni)


if __name__ == "__main__":
    main()
