#!/usr/bin/env python3
"""Stage license notices for the locked Cargo graph of the Main Android JNI library."""

from __future__ import annotations

import argparse
from collections import defaultdict
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import zipfile

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from distribution_notices import _read_regular, dependency_notice_collector

PACKAGE = "centeral-android-bridge"
LIBRARY = "libcenteral_android_bridge.so"
SUBTREE = Path("legal/rust-jni")
REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"
ABIS = {
    "arm64-v8a": ("aarch64-linux-android", 2, 183),
    "armeabi-v7a": ("armv7-linux-androideabi", 1, 40),
    "x86": ("i686-linux-android", 1, 3),
    "x86_64": ("x86_64-linux-android", 2, 62),
}
VARIANTS = {
    "debug": ("android-debug", ["android-exit-host"]),
    "release": ("release", ["android-exit-host"]),
    "qa": ("android-debug", ["android-exit-host", "qa-app-id"]),
}
NOTICE_NAMES = ("LICENSE", "LICENCE", "COPYING", "NOTICE", "COPYRIGHT")
SOURCE_SCOPE = "Main .rs, .toml, .lock and .cargo inputs in Cargo.toml, Cargo.lock, .cargo, src, crates, examples, tests and third_party"


def sha(content: bytes) -> str:
    return hashlib.sha256(content).hexdigest()


def json_bytes(value) -> bytes:
    return (json.dumps(value, indent=2, sort_keys=True) + "\n").encode()


def build_recipe(abi: str, variant: str) -> dict:
    profile, features = VARIANTS[variant]
    return {"abi": abi, "target": ABIS[abi][0], "package": PACKAGE, "profile": profile,
            "features": features, "default_features": True}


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
        if json.loads(_read_regular(fresh_source)) != source:
            raise ValueError("Rust inputs changed after the fresh JNI build began")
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
        collector.package_selected_dependency_notices(packages, collected)
        index = collected / "share/dependency-notices.json"
        rows = json.loads(_read_regular(index))
        index.unlink()
        for package, row in zip(packages, rows, strict=True):
            row["cargo_id"] = package["id"]
            if package["checksum"]:
                row["registry_checksum"] = package["checksum"]
            for entry in row["files"]:
                entry["bytes"] = (collected / entry["path"]).stat().st_size
        manifest = {"format": "centeral.android-rust-jni-notices.v1",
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


def verify(apk: Path, assets: Path, packaged_jni: Path | None) -> None:
    subtree = assets / SUBTREE
    manifest_path = subtree / "manifest.json"
    manifest_bytes = _read_regular(manifest_path)
    manifest = json.loads(manifest_bytes)
    if manifest["format"] != "centeral.android-rust-jni-notices.v1":
        raise ValueError("Unrecognized Android Rust JNI notice manifest")
    prefix = f"assets/{SUBTREE.as_posix()}/"
    expected = {prefix + "manifest.json": manifest_bytes}
    for package in manifest["packages"]:
        for notice in package["files"]:
            path = Path(notice["path"])
            if path.is_absolute() or ".." in path.parts or not path.is_relative_to("share/dependency-notices"):
                raise ValueError(f"Invalid Rust notice path: {path}")
            name = prefix + path.as_posix()
            content = _read_regular(subtree / path)
            if name in expected or len(content) != notice["bytes"] or sha(content) != notice["sha256"]:
                raise ValueError(f"Invalid Rust notice hash or duplicate manifest entry: {path}")
            expected[name] = content
    with zipfile.ZipFile(apk) as archive:
        entries = [entry for entry in archive.infolist() if entry.filename.startswith(prefix) and not entry.is_dir()]
        if sorted(entry.filename for entry in entries) != sorted(expected):
            raise ValueError("APK Rust JNI notice entries differ from the generated inventory")
        for entry in entries:
            if archive.read(entry) != expected[entry.filename]:
                raise ValueError(f"APK Rust notice bytes differ: {entry.filename}")
        abi = manifest["recipe"]["abi"]
        entry_name = f"lib/{abi}/{LIBRARY}"
        matches = [entry for entry in archive.infolist() if entry.filename == entry_name]
        if len(matches) != 1:
            raise ValueError(f"Expected one packaged JNI entry for {abi}")
        # AGP may strip the producer ELF. Compare against AGP's packaging output.
        packaged = jni_identity(archive.read(matches[0]), abi)
        if packaged_jni is not None and packaged != checked_jni(packaged_jni, abi):
            raise ValueError("APK JNI differs from the AGP packaging input")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(required=True, dest="command")
    collect = commands.add_parser("collect")
    collect.add_argument("--abi", choices=ABIS, required=True)
    collect.add_argument("--variant", choices=VARIANTS, required=True)
    collect.add_argument("--jni", type=Path, required=True)
    collect.add_argument("--assets", type=Path, required=True)
    origin = collect.add_mutually_exclusive_group(required=True)
    origin.add_argument("--fresh-source", type=Path, help="Source fingerprint recorded before the successful buildRust task")
    origin.add_argument("--reuse-receipt", type=Path)
    commands.add_parser("source-fingerprint")
    inspect = commands.add_parser("verify")
    inspect.add_argument("--apk", type=Path, required=True)
    inspect.add_argument("--assets", type=Path, required=True)
    inspect.add_argument("--packaged-jni", type=Path, help="AGP's actual JNI input after optional stripping")
    args = parser.parse_args()
    if args.command == "source-fingerprint":
        print(json_bytes(source_fingerprint(ROOT)).decode(), end="")
    elif args.command == "collect":
        print(stage(ROOT, args.assets, args.abi, args.variant, args.jni,
                    receipt=args.reuse_receipt, fresh_source=args.fresh_source))
    else:
        verify(args.apk, args.assets, args.packaged_jni)


if __name__ == "__main__":
    main()
