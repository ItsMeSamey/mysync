#!/usr/bin/env python3
"""Build and package standalone Sync for Linux with notices for its observed Cargo units."""

from __future__ import annotations

import argparse
from collections import defaultdict
import hashlib
import io
import json
import os
from pathlib import Path, PurePosixPath
import platform
import re
import runpy
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import tomllib
from types import SimpleNamespace
from zipfile import BadZipFile, ZIP_DEFLATED, ZipFile

ROOT = Path(__file__).resolve().parents[1]
MAIN = ROOT.parent / "centeral"
CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index"
TARGETS = {"x86_64-unknown-linux-gnu": 62, "aarch64-unknown-linux-gnu": 183}
LICENSE_PREFIXES = ("LICENSE", "LICENCE", "COPYING", "UNLICENSE")
NOTICE_PREFIXES = (
    "NOTICE", "COPYRIGHT", "AUTHORS", "PATENTS", "SOURCE-NOTICE", "SOURCE_NOTICE",
    "THIRD-PARTY", "THIRD_PARTY",
)
FONT_SHA256 = "cd2f8455099d37a7962b71dac82e9af434b7095f18c28d507c6f951eae25470a"
FONT_NOTICE_SHA256 = "564ce565c371c5e5bbf286006565a7c9aa55a9f56e7ca58d56e05d649dd61a72"
WGPU_NOTICE = ROOT / "distribution/iced-wgpu-0.14.0-notice.json"

# The sibling Main build and the UI import are distinct sources of attribution.
UI_SOURCES = "distribution/ui-sources.json"
UI_SOURCE_SHA256 = "0e9a36c14c9c3280409ca2a86f4761be719235b07a522884ed1cfbc024a413d6"
SCREEN = "smallthingz-sync-choice-review"
ADAPTER = "native-ui-iced"
PANEL = "native-ui-panel-layout"
UI_PACKAGES = {
    SCREEN: ("native-ui-components/app/centeralsync/linux", "0.1.0"),
    ADAPTER: ("native-ui/adapters/iced", "0.5.1"),
    PANEL: ("native-ui/crates/native-ui-panel-layout", "0.5.1"),
}


def json_bytes(value) -> bytes:
    return (json.dumps(value, indent=2, sort_keys=True) + "\n").encode("utf-8")


def sha(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def regular_bytes(path: Path) -> bytes:
    if not stat.S_ISREG(path.lstat().st_mode):
        raise ValueError(f"Expected a regular non-symlink file: {path}")
    data = path.read_bytes()
    if not data.strip():
        raise ValueError(f"Empty input: {path}")
    return data


def ui_sources(root):
    """Verify this exact import before Cargo, including every namespace entry."""
    record = root / UI_SOURCES
    if record.resolve() != record:
        raise ValueError("Aliased UI source inventory")
    raw = regular_bytes(record)
    if sha(raw) != UI_SOURCE_SHA256:
        raise ValueError("Unreviewed UI source inventory")
    sources = json.loads(raw)
    vendor = root / "vendor"
    remaining = {
        vendor / supplier / path: digest
        for supplier, origin in sources.items()
        for group in ("files", "downstream") for path, digest in origin.get(group, {}).items()
    }
    dirs = {d for path in remaining for d in path.parents if d.is_relative_to(vendor)}
    pending = [vendor]
    while pending:
        directory = pending.pop()
        if not stat.S_ISDIR(directory.lstat().st_mode) or directory.resolve() != directory:
            raise ValueError(f"Invalid UI source directory: {directory}")
        for path in directory.iterdir():
            if path in dirs:
                pending.append(path)
                continue
            expected = remaining.pop(path, None)
            if expected is None:
                raise ValueError(f"Unexpected UI source entry: {path}")
            info = path.lstat()
            if (not stat.S_ISREG(info.st_mode) or info.st_mode & stat.S_IXUSR
                    or info.st_nlink != 1 or sha(path.read_bytes()) != expected):
                raise ValueError(f"Changed UI source: {path}")
    if remaining:
        raise ValueError(f"Missing UI source: {min(remaining)}")
    app = tomllib.loads(regular_bytes(root / "Cargo.toml").decode())
    path, version = UI_PACKAGES[SCREEN]
    # The root package is implicit. An explicit "." member overrides every
    # nested exclusion during Cargo's workspace-root search for inherited fields.
    workspace = app["workspace"]
    if (set(workspace["members"]) != {"crates/centeralsync-core", "crates/centeralsync-mode"}
            or set(workspace.get("exclude", [])) != {"vendor/" + rel for rel, _ in UI_PACKAGES.values()}):
        raise ValueError("Expected Sync members and reviewed vendor exclusions")
    if app["dependencies"].get(SCREEN) != {"version": "=" + version, "path": "vendor/" + path}:
        raise ValueError("Unreviewed Sync UI source binding")
    return sources


def ui_origin(package, root):
    """None for unrelated crates. A partial match is a refusal, not a fallback."""
    name = package["name"]
    manifest = Path(package["manifest_path"])
    vendor = root / "vendor"
    if name not in UI_PACKAGES:
        if manifest.is_relative_to(vendor) or manifest.resolve().is_relative_to(vendor):
            raise ValueError(f"Unknown vendored UI package: {manifest}")
        return None
    path, version = UI_PACKAGES[name]
    if (package["source"] is not None or package["version"] != version
            or package["license"] != "Apache-2.0"
            or manifest != vendor / path / "Cargo.toml" or manifest.resolve() != manifest):
        raise ValueError(f"Unreviewed source for UI package {name}")
    return path.split("/", 1)[0]


def ui_graph(packages, graph, root_id, root):
    # Cargo owns the spelling of its package IDs (including path URL escaping).
    # Establish identity from the actual package and verified physical manifest.
    ids = {}
    for key, package in packages.items():
        if ui_origin(package, root) is not None:
            name = package["name"]
            if name in ids or package["id"] != key:
                raise ValueError(f"Ambiguous UI package identity: {name}")
            ids[name] = key
    core = f"{CRATES_IO}#iced_core@0.14.0"
    widget = f"{CRATES_IO}#iced_widget@0.14.2"
    if (ids.keys() != UI_PACKAGES.keys() or not set(ids.values()) <= graph.keys()
            or set(graph[root_id]["dependencies"]).intersection(ids.values()) != {ids[SCREEN]}
            or set(graph[ids[SCREEN]]["dependencies"]) != {core, widget, ids[ADAPTER]}
            or set(graph[ids[ADAPTER]]["dependencies"]) != {core, ids[PANEL]}
            or graph[ids[PANEL]]["dependencies"]):
        raise ValueError("Expected the reviewed Sync UI dependency chain")


def main_collector():
    # Use the same reviewed component boundaries, feature traversal and registry supplements as Main.
    path = MAIN / "scripts/package-linux.py"
    if not path.is_file():
        raise ValueError(f"Missing sibling Centeral notice collector: {path}")
    return SimpleNamespace(**runpy.run_path(str(path)))


def resolved_graph(metadata, collector, compiled=None):
    if Path(metadata["workspace_root"]).resolve() != ROOT:
        raise ValueError("Cargo metadata is for another workspace")
    packages = {package["id"]: package for package in metadata["packages"]}
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    root = metadata["resolve"]["root"]
    if (root not in packages or packages[root]["name"] != "centeralsync"
        or Path(packages[root]["manifest_path"]) != ROOT / "Cargo.toml"
        or nodes[root]["features"]):
        raise ValueError("Expected the standalone production Sync root with no features")
    if compiled is not None and (not compiled.keys() <= packages.keys() or root not in compiled):
        raise ValueError("Compiler artifacts do not match the locked Sync metadata")
    graph = {}
    pending = [root]
    while pending:
        key = pending.pop()
        if key in graph:
            continue
        node = nodes[key]
        features = set(node["features"])
        if compiled is not None:
            actual = set().union(*compiled[key])
            if not actual <= features:
                raise ValueError(f"Compiler features differ from resolved metadata: {key}")
            node = {**node, "features": sorted(actual)}
        edges = [
            dep for dep in node["deps"]
            if (compiled is None or dep["pkg"] in compiled)
            and collector.dependency_enabled(packages[key], node, dep, packages[dep["pkg"]])
        ]
        graph[key] = {
            "name": packages[key]["name"],
            "version": packages[key]["version"],
            "source": packages[key]["source"],
            "license_expression": packages[key]["license"],
            "repository": packages[key]["repository"],
            "authors": packages[key]["authors"],
            "features": sorted(node["features"]),
            "dependencies": sorted({edge["pkg"] for edge in edges}),
        }
        if compiled is not None:
            graph[key]["observed_feature_sets"] = [list(unit) for unit in sorted(compiled[key])]
        pending.extend(graph[key]["dependencies"])
    if compiled is not None and graph.keys() != compiled.keys():
        raise ValueError(f"Compiler packages outside the production root graph: {sorted(compiled.keys() - graph.keys())}")
    return packages, graph, root


def read_build_output(output: bytes, root: str, target: str):
    messages = [json.loads(line) for line in output.splitlines() if line.strip()]
    if not messages or messages[-1] != {"reason": "build-finished", "success": True}:
        raise ValueError("Cargo output does not end with a successful build receipt")
    if sum(msg["reason"] == "build-finished" for msg in messages) != 1:
        raise ValueError("Expected one Cargo invocation in the build receipt")
    compiled = defaultdict(set)
    binaries = []
    for msg in messages:
        if msg["reason"] != "compiler-artifact":
            continue
        compiled[msg["package_id"]].add(tuple(sorted(msg["features"])))
        if msg["package_id"] == root and msg.get("executable"):
            profile = msg["profile"]
            if (msg["target"]["kind"] != ["bin"] or msg["target"]["name"] != "centeralsync"
                or profile["test"] or profile["debug_assertions"] or profile["opt_level"] != "3"
                or msg["features"]):
                raise ValueError("Unexpected Sync compiler target, profile or feature selection")
            binaries.append(Path(msg["executable"]))
    if len(binaries) != 1 or binaries[0].parts[-3:] != (target, "release", "centeralsync"):
        raise ValueError("Cargo did not report one release executable for the requested Linux target")
    return binaries[0], compiled


def safe_path(name: str) -> PurePosixPath:
    path = PurePosixPath(name)
    if (not path.parts or path.is_absolute() or ".." in path.parts or "\\" in name
        or any(":" in part or any(ord(char) < 32 for char in part) for part in path.parts)):
        raise ValueError(f"Unsafe notice path: {name!r}")
    return path


def notice_name(path: PurePosixPath) -> bool:
    return (path.name.upper().startswith(LICENSE_PREFIXES + NOTICE_PREFIXES)
            or any(part.upper() in ("LICENSES", "LICENCES") for part in path.parts[:-1]))


def declared_path(package, directory: Path):
    value = package.get("license_file")
    if value is None:
        return None
    path = Path(value)
    return safe_path((path.relative_to(directory) if path.is_absolute() else path).as_posix())


def registry_notices(package, checksum: str, collector):
    name = f'{package["name"]}-{package["version"]}'
    directory = Path(package["manifest_path"]).parent
    # Cargo records the registry index directory in each manifest path. Resolve the matching .crate.
    if directory.name != name or directory.parent.parent.name != "src":
        raise ValueError("Expected the Cargo registry cache layout")
    archive_path = directory.parents[2] / "cache" / directory.parent.name / (name + ".crate")
    archive = regular_bytes(archive_path)
    if sha(archive) != checksum:
        raise ValueError(f"Published archive does not match Sync Cargo.lock: {archive_path}")
    declared = declared_path(package, directory)
    files = {}
    has_license = False
    with tarfile.open(fileobj=io.BytesIO(archive), mode="r:gz") as source:
        members = {}
        for item in source:
            path = safe_path(item.name)
            if path.parts[0] != name:
                raise ValueError(f"Unexpected crate archive member: {item.name}")
            if len(path.parts) == 1:
                continue
            relative = PurePosixPath(*path.parts[1:])
            if relative in members:
                raise ValueError(f"Duplicate crate archive member: {item.name}")
            members[relative] = item

        def read(relative: PurePosixPath) -> bytes:
            item = members.get(relative)
            if item is None or not item.isfile() or item.size == 0:
                raise ValueError(f"Missing or empty regular file in the locked crate: {relative}")
            with source.extractfile(item) as stream:
                data = stream.read()
            if not data.strip():
                raise ValueError(f"Blank file in the locked crate: {relative}")
            return data

        if read(PurePosixPath("Cargo.toml")) != regular_bytes(directory / "Cargo.toml"):
            raise ValueError("Expanded registry manifest differs from the locked crate")
        if declared is not None:
            files[declared.as_posix()] = read(declared)
            has_license = True
        for relative, item in members.items():
            if not item.isdir() and notice_name(relative):
                files[relative.as_posix()] = read(relative)
                if len(relative.parts) == 1 and relative.name.upper().startswith(LICENSE_PREFIXES):
                    has_license = True

        if package["id"] == f"{CRATES_IO}#iced_wgpu@0.14.0":
            provenance = regular_bytes(WGPU_NOTICE)
            note = json.loads(provenance)
            if (note["package"] != package["id"] or note["registry_checksum"] != checksum
                or note["license"] != package["license"] or note["repository"] != package["repository"]):
                raise ValueError("Sync's iced_wgpu supplement does not match the locked package")
            for filename, digest in note["published_fingerprints"].items():
                if sha(read(safe_path(filename))) != digest:
                    raise ValueError(f"iced_wgpu published fingerprint mismatch: {filename}")
            vcs = json.loads(read(PurePosixPath(".cargo_vcs_info.json")))
            if vcs["git"]["sha1"] != note["revision"] or vcs["path_in_vcs"] != note["member"]:
                raise ValueError("iced_wgpu upstream revision mismatch")
            upstream = note["upstream_license"]
            license_text = regular_bytes(MAIN / safe_path(upstream["path_in_centeral"]))
            if sha(license_text) != upstream["sha256"]:
                raise ValueError("iced_wgpu upstream license bytes changed")
            files["upstream/LICENSE"] = license_text
            files["upstream/PROVENANCE.json"] = provenance
            has_license = True

    # Main validates each reused supplement against its own lock and published fingerprints.
    # The independently verified Sync lock/archive above binds that exact registry package here.
    supplement, provenance = collector.locked_registry_notices(package, directory)
    if not has_license and not supplement:
        supplement, provenance = collector.declared_license_supplement(package, directory)
    if supplement:
        for index, path in enumerate(sorted(supplement)):
            files[f"reviewed/{index:02d}-{path.name}"] = regular_bytes(path)
        files["reviewed/PROVENANCE.json"] = json_bytes(provenance)
        has_license = True
    if not has_license:
        raise ValueError("No package license file or reviewed supplement")
    return files


def local_notices(package, collector, ui, root=ROOT):
    supplier = ui_origin(package, root)
    if supplier is not None:
        origin = ui[supplier]
        notices = {}
        for name in origin["notices"]:
            text = regular_bytes(root / "vendor" / supplier / name)
            if sha(text) != origin["files"][name]:
                raise ValueError(f"UI notice differs from its reviewed source: {supplier}/{name}")
            notices["upstream/" + name] = text
        return notices
    directory = Path(package["manifest_path"]).resolve().parent
    if not (directory.is_relative_to(ROOT) or directory.is_relative_to(MAIN)):
        raise ValueError(f"Unreviewed local crate root: {directory}")
    shared_licenses, shared_notices = collector.shared_component_notices(package)
    paths = {}
    if shared_licenses:
        paths.update({f"project/{path.name}": path for path in shared_licenses | shared_notices})
    else:
        # Imported local crates must bring their own grant; never borrow the application's GPL.
        licenses = collector.notice_files(directory, LICENSE_PREFIXES)
        declared = declared_path(package, directory)
        if declared is not None:
            path = directory / declared
            if not path.resolve().is_relative_to(directory):
                raise ValueError("Declared license is outside the imported local crate")
            licenses.add(path)
        if not licenses:
            raise ValueError("Imported local crate has no package license")
        paths.update({path.relative_to(directory).as_posix(): path for path in licenses})
    for path in collector.notice_files(directory, NOTICE_PREFIXES):
        paths[path.name] = path
    return {name: regular_bytes(path) for name, path in paths.items()}


def sync_mode_notice_refs(package, root, files):
    """The maintained Sync mode crate shares the Sync repository's own grant."""
    directory = root / "crates/centeralsync-mode"
    manifest = Path(package["manifest_path"])
    expected = directory / "Cargo.toml"
    if package["name"] != "centeralsync-mode" and manifest != expected and manifest.resolve() != expected:
        return None
    if (package["name"] != "centeralsync-mode" or package["version"] != "0.1.0-alpha"
            or package["source"] is not None or package["license"] != "GPL-3.0-only"
            or manifest != expected or manifest.resolve() != expected):
        raise ValueError("Unreviewed centeralsync-mode source or grant")
    # These are first-party files, not an arbitrary local package with a GPL label.
    owned = {
        "Cargo.toml": "f06edf8cbb8bdff70dd133fddee0408ef0f0149b2ebcda7e01a8046f0456e5f0",
        "src/lib.rs": "2b7dbed3821d0d533e1961bdf6625e6bbb572adf569e124747f99e2aa3b44ba2",
    }
    if ({p.name for p in directory.iterdir()} != {"src", "Cargo.toml"}
            or (directory / "src").resolve() != directory / "src"
            or {p.name for p in (directory / "src").iterdir()} != {"lib.rs"}
            or any(sha(regular_bytes(directory / n)) != digest for n, digest in owned.items())):
        raise ValueError("Changed first-party mode crate")
    refs = []
    for name, digest in (
        ("LICENSE", "3972dc9744f6499f0f9b2dbf76696f2ae7ad8af9b23dde66d6af86c9dfb36986"),
        ("NOTICE", "75442504dff4a3d6da892a917cb9d209be6c6f8545e26da8a08766874ad2a895"),
    ):
        path = "notices/centeralsync/" + name
        if path not in files or sha(files[path]) != digest:
            raise ValueError(f"Unreviewed first-party mode notice: {name}")
        refs.append({"path": path, "sha256": digest})
    return refs


def collect(packages, graph, collector, lock: bytes, ui):
    locked = {(item.get("source"), item["name"], item["version"]): item.get("checksum")
              for item in tomllib.loads(lock.decode("utf-8"))["package"]}
    files = {}
    first_party = runpy.run_path(str(ROOT / "scripts/package-sync-notices.py"))
    notices = first_party["approved_notices"](ROOT)
    if not {"LICENSE", "NOTICE"} <= notices.keys():
        raise ValueError("Sync's first-party notice list must include LICENSE and NOTICE")
    files.update({first_party["NAMESPACE"] + name: data for name, data in notices.items()})
    gaps = []
    for key, info in sorted(graph.items()):
        package = packages[key]
        source = package["source"]
        try:
            refs = sync_mode_notice_refs(package, ROOT, files)
            if refs is not None:
                info["notice_files"] = refs  # Refer to the actual bundled files; do not duplicate them.
                continue
            if source is None:
                notices = local_notices(package, collector, ui)
            elif source == CRATES_IO:
                expected = f'{source}#{package["name"]}@{package["version"]}'
                checksum = locked.get((source, package["name"], package["version"]))
                if key != expected or not re.fullmatch(r"[a-f0-9]{64}", checksum or ""):
                    raise ValueError("Registry package identity is missing from Sync Cargo.lock")
                info["registry_checksum"] = checksum
                notices = registry_notices(package, checksum, collector)
            else:
                raise ValueError(f"No reviewed attribution source for {source}")
            info["notice_files"] = []
            for name, content in sorted(notices.items()):
                path = f"notices/dependencies/{sha(key.encode())[:16]}/{safe_path(name)}"
                if path in files:
                    raise ValueError(f"Duplicate notice output: {path}")
                files[path] = content
                info["notice_files"].append({"path": path, "sha256": sha(content)})
        except (OSError, ValueError, tarfile.TarError) as exc:
            gaps.append(f"{key}: {exc}")
    if gaps:
        raise ValueError("Incomplete dependency attribution:\n" + "\n".join(gaps))
    font_notice = regular_bytes(MAIN / "assets/OFL-SpaceGrotesk.txt")
    if sha(font_notice) != FONT_NOTICE_SHA256:
        raise ValueError("Expected the pinned Space Grotesk license and attribution")
    files["notices/assets/SpaceGrotesk/OFL-SpaceGrotesk.txt"] = font_notice
    return files


def validate_elf(binary: Path, target: str) -> str:
    if not stat.S_ISREG(binary.lstat().st_mode) or not binary.stat().st_mode & 0o111:
        raise ValueError("Cargo release output is not a regular executable")
    with binary.open("rb") as stream:
        header = stream.read(20)
        if len(header) != 20 or header[:6] != b"\x7fELF\x02\x01":
            raise ValueError("Expected a 64-bit little-endian ELF executable")
        kind, machine = struct.unpack_from("<HH", header, 16)
        if kind not in (2, 3) or machine != TARGETS[target]:
            raise ValueError("ELF target does not match the requested Linux architecture")
        stream.seek(0)
        return hashlib.file_digest(stream, "sha256").hexdigest()


def bundle(output: Path, binary: Path, binary_hash: str, files):
    expected = {path: sha(data) for path, data in files.items()}
    expected["centeralsync"] = binary_hash
    # Publish only after verification. The final name is exclusive even if another process races.
    with tempfile.NamedTemporaryFile(prefix=".centeralsync-", dir=output.parent) as staging:
        with ZipFile(staging, "w", compression=ZIP_DEFLATED) as archive:
            archive.write(binary, "centeralsync")
            for path, data in sorted(files.items()):
                archive.writestr(path, data)
        staging.flush()
        with ZipFile(staging.name) as archive:
            if sorted(archive.namelist()) != sorted(expected):
                raise ValueError("Packaged notice or executable entries differ")
            if not (archive.getinfo("centeralsync").external_attr >> 16) & 0o111:
                raise ValueError("Packaged Sync binary lost its executable mode")
            for path, digest in expected.items():
                with archive.open(path) as stream:
                    if hashlib.file_digest(stream, "sha256").hexdigest() != digest:
                        raise ValueError(f"Packaged bytes differ: {path}")
        os.chmod(staging.name, 0o644)
        os.link(staging.name, output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--check-notices", action="store_true", help="audit the locked metadata graph without building")
    mode.add_argument("--output", type=Path, help="new release ZIP; runs Cargo build and verifies the packaged bytes")
    parser.add_argument("--target", choices=TARGETS, default=(
        "aarch64-unknown-linux-gnu" if platform.machine() == "aarch64" else "x86_64-unknown-linux-gnu"
    ))
    parser.add_argument("--jobs", type=int, default=1)
    args = parser.parse_args()
    if args.jobs < 1:
        parser.error("--jobs must be positive")
    output = args.output
    if output is not None and (output.suffix != ".zip" or not output.parent.is_dir() or os.path.lexists(output)):
        parser.error("--output must be a new .zip path in an existing directory")

    lock_path = ROOT / "Cargo.lock"
    lock = regular_bytes(lock_path)
    ui = ui_sources(ROOT)
    collector = main_collector()
    flags = ["--offline", "--locked", "--no-default-features"]
    metadata_args = ["cargo", "metadata", *flags, "--format-version", "1", "--filter-platform", args.target]
    metadata_bytes = subprocess.check_output(metadata_args, cwd=ROOT)
    metadata = json.loads(metadata_bytes)
    packages, selected, root = resolved_graph(metadata, collector)
    ui_graph(packages, selected, root, ROOT)
    expected_members = {ROOT / p / "Cargo.toml" for p in (".", "crates/centeralsync-core", "crates/centeralsync-mode")}
    if {Path(packages[k]["manifest_path"]) for k in metadata["workspace_members"]} != expected_members:
        raise ValueError("Unexpected Sync workspace members")
    if args.check_notices:
        files = collect(packages, selected, collector, lock, ui)
        print(f"Notice sources verified: {len(selected)} candidate packages, {len(files)} notice files ({args.target}).")
        return

    if platform.system() != "Linux":
        raise ValueError("Packaging a Linux release requires a Linux build host")
    font = MAIN / "assets/SpaceGrotesk.ttf"
    if not font.is_file() or sha(regular_bytes(font)) != FONT_SHA256:
        raise ValueError("Restore the pinned Space Grotesk font in the sibling Centeral checkout")
    command = ["cargo", "build", *flags, "--release", "--target", args.target,
               "--jobs", str(args.jobs), "--package", "centeralsync", "--bin", "centeralsync",
               "--message-format=json-render-diagnostics"]
    build = subprocess.check_output(command, cwd=ROOT)
    binary, compiled = read_build_output(build, root, args.target)
    binary_hash = validate_elf(binary, args.target)
    packages, selected, _ = resolved_graph(metadata, collector, compiled)
    ui_graph(packages, selected, root, ROOT)
    files = collect(packages, selected, collector, lock, ui_sources(ROOT))
    if lock != regular_bytes(lock_path) or sha(regular_bytes(font)) != FONT_SHA256:
        raise ValueError("The lockfile or embedded font changed during release packaging")
    files["notices/ui-sources.json"] = regular_bytes(ROOT / UI_SOURCES)
    if sha(files["notices/ui-sources.json"]) != UI_SOURCE_SHA256:
        raise ValueError("UI source inventory changed during packaging")
    files["manifest.json"] = json_bytes({
        "format": "centeralsync.linux.v1",
        "target": args.target,
        "binary_sha256": binary_hash,
        "cargo_lock_sha256": sha(lock),
        "cargo_metadata_sha256": sha(metadata_bytes),
        "cargo_build_output_sha256": sha(build),
        "cargo_build_command": command,
        "root_package": root,
        "embedded_font_sha256": FONT_SHA256,
        "ui_source_inventory": "notices/ui-sources.json",
        "ui_source_inventory_sha256": UI_SOURCE_SHA256,
        "packages": selected,
        "files": {path: sha(content) for path, content in files.items()},
    })
    bundle(output, binary, binary_hash, files)
    print(f"Wrote {output}: {len(selected)} observed packages with verified notices.")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, subprocess.SubprocessError, tarfile.TarError, BadZipFile) as exc:
        sys.exit(f"error: {exc}")
